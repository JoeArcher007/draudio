//! Work done away from the screen, which keeps drawing: reading the library's tags, calculating
//! albums with `scan::prepare`, saving them with `scan::commit`, listening to files, drawing
//! graphs, reading the runs on record, and undoing one with `undo::undo_album`. Each job reports
//! back by message.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread;

use draudio::compare;
use draudio::grouping::{DiscsApart, Group};
use draudio::health::{self, Decoders};
use draudio::journal::Journal;
use draudio::library;
use draudio::record::{Basis, Earlier, Past, RunRecord};
use draudio::scan::{self, AlbumReport, Library, Prepared, Scanned};
use draudio::settings::Settings;
use draudio::sound::graph::{self, Size};
use draudio::tags;
use draudio::text::shown;
use draudio::undo::{self, AlbumUndo, Undone};

use super::app::{InspectQueue, SaveQueue};
use super::compared::CompareScreen;
use super::graph_view::{Drawing, Graphed, How, Wanted};
use super::graphics::{self, Protocol};
use super::heard::Heard;
use super::runs::RunsScreen;
use crate::Said;

pub enum Message {
    /// How many files' tags have been read, of how many.
    Reading(usize, usize),
    Loaded(Box<Loaded>),
    LoadFailed(String),
    /// Work on the album at this index has begun.
    Started(usize),
    /// None if it was stopped before it was ready.
    Calculated(usize, Option<Result<Prepared, AlbumReport>>),
    /// One file of the album at this index has been listened to, and if graphs were being drawn,
    /// where its graph went or why it has none.
    Inspected(usize, PathBuf, Heard, Option<Result<PathBuf, String>>),
    /// What the rip logs beside the files of the album at this index say of each, or why they
    /// couldn't be read.
    RipLogs(usize, Result<HashMap<PathBuf, (Said, String)>, String>),
    /// A graph for the viewer, of a file of the album at this index.
    Graphed(usize, Box<Graphed>),
    /// The album at this index has been saved, and these are its written files' tags, read again.
    Saved(usize, Box<AlbumReport>, Vec<Scanned>),
    /// Which albums an earlier run finished, as `--resume` goes by, in the albums' order, for the
    /// question asked under this number.
    Finished(u64, Vec<bool>),
    /// The runs on record, or why they can't be read.
    Runs(Result<Box<RunsScreen>, String>),
    /// An undo has its run and its own record, and will go through these albums.
    Undoing {
        record: PathBuf,
        albums: Vec<String>,
    },
    /// An undo couldn't start, and put nothing back.
    UndoRefused(String),
    /// What an undo did to the album of its run at this index, and the tags of the files it put
    /// back, read again.
    Undid(usize, Box<AlbumUndo>, Vec<Scanned>),
    /// Two albums compared, as `draudio compare` compares them.
    Compared(Box<CompareScreen>),
    /// One worker has nothing left to do.
    WorkerDone,
}

pub struct Loaded {
    pub library: Library,
    pub files: usize,
    pub hidden: Vec<PathBuf>,
    /// Pipes, sockets and devices with a music file's name, left out.
    pub special: Vec<PathBuf>,
}

/// Reads the tags of every audio file in `paths`, and groups them into albums, with the discs of
/// the releases `apart` names each an album of its own.
pub fn load(paths: Vec<PathBuf>, apart: DiscsApart, sender: Sender<Message>) {
    thread::spawn(move || {
        let message = match library::audio_files(&paths) {
            Ok(found) => {
                let files = found.files.len();
                let progress = |done| {
                    let _ = sender.send(Message::Reading(done, files));
                };
                Message::Loaded(Box::new(Loaded {
                    library: scan::read_library_with(found.files, &apart, progress),
                    files,
                    hidden: found.hidden,
                    special: found.special,
                }))
            }
            Err(error) => Message::LoadFailed(error.to_string()),
        };
        let _ = sender.send(message);
    });
}

/// Says a worker is done when it's dropped, so a job ends even if a worker panics on the way.
struct Done(Sender<Message>);

impl Drop for Done {
    fn drop(&mut self) {
        let _ = self.0.send(Message::WorkerDone);
    }
}

/// What every worker of a job shares.
#[derive(Clone)]
pub struct Shared {
    pub settings: Arc<Settings>,
    pub decoders: Arc<Decoders>,
    pub stop: Arc<AtomicBool>,
    pub sender: Sender<Message>,
}

/// Calculates the albums in `queue`, `jobs` at a time, writing nothing. With `inspect`, each file
/// keeps everything its health check found, for the report.
pub fn calculate(
    groups: Arc<Vec<Group<Scanned>>>,
    queue: Arc<Mutex<VecDeque<usize>>>,
    shared: &Shared,
    (jobs, inspect): (usize, bool),
) {
    for _ in 0..jobs {
        let (groups, queue, shared) = (groups.clone(), queue.clone(), shared.clone());
        thread::spawn(move || {
            let _done = Done(shared.sender.clone());
            while !shared.stop.load(Ordering::Relaxed) {
                let Some(index) = queue.lock().unwrap().pop_front() else {
                    break;
                };
                let _ = shared.sender.send(Message::Started(index));
                let stop = &shared.stop;
                let prepared = scan::prepare(
                    &shared.settings,
                    &groups[index],
                    &shared.decoders,
                    false,
                    inspect,
                    stop,
                );
                let _ = shared.sender.send(Message::Calculated(index, prepared));
            }
        });
    }
}

/// Listens to the files in `queue`, `jobs` at a time, as `draudio inspect` does: decodes each,
/// checks that it's whole, and measures how it sounds. It needs no rsgain. With `drawing`, each
/// file's graph is saved beside it at that size, as `scan --graphs` does, which is all it writes.
pub fn inspect(queue: InspectQueue, shared: &Shared, jobs: usize, drawing: Option<Size>) {
    for _ in 0..jobs {
        let (queue, shared) = (queue.clone(), shared.clone());
        thread::spawn(move || {
            let _done = Done(shared.sender.clone());
            while !shared.stop.load(Ordering::Relaxed) {
                let Some((index, path)) = queue.lock().unwrap().pop_front() else {
                    break;
                };
                let _ = shared.sender.send(Message::Started(index));
                let examined = health::examine(&path, &shared.decoders, drawing.map(Size::drawing));
                let saved = drawing.map(|size| match &examined {
                    Ok(Some(examined)) => {
                        let saved = graph::beside(&path);
                        let written = examined.graph(&path, size).replace(&saved);
                        written.map(|()| saved).map_err(|error| error.to_string())
                    }
                    Ok(None) => Err("Dr. Audiofile can't decode this format yet".to_string()),
                    Err(error) => Err(error.to_string()),
                });
                let graph = saved.as_ref().and_then(|saved| saved.as_deref().ok());
                let heard = match &examined {
                    Ok(Some(examined)) => Heard::of(&path, examined, graph),
                    Ok(None) => Heard::not_covered(),
                    Err(error) => Heard::unreadable(&error.to_string()),
                };
                // The audio is let go of before the next file's is read.
                drop(examined);
                let _ = shared
                    .sender
                    .send(Message::Inspected(index, path, heard, saved));
            }
        });
    }
}

/// Compares each album's files with the rip logs beside them, as `draudio logs` does, an album at
/// a time on a thread of its own, while they're listened to. It only reads. It's one of the job's
/// workers, so the albums it numbers can't be grouped again under it.
pub fn rip_logs(albums: Vec<(usize, Vec<PathBuf>)>, shared: &Shared) {
    let shared = shared.clone();
    thread::spawn(move || {
        let _done = Done(shared.sender.clone());
        for (index, files) in albums {
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            let found = crate::rip_lines(&files, &shared.decoders, 1, &shared.stop)
                .map_err(|error| error.to_string());
            if shared.stop.load(Ordering::Relaxed) {
                break;
            }
            let _ = shared.sender.send(Message::RipLogs(index, found));
        }
    });
}

/// Compares two albums' files, each in the order they play, as `draudio compare` compares two
/// folders. It reads every file's audio and writes nothing, so it has no stop: quitting leaves it.
pub fn compare(
    mut screen: CompareScreen,
    a: (PathBuf, Vec<PathBuf>),
    b: (PathBuf, Vec<PathBuf>),
    shared: &Shared,
) {
    let shared = shared.clone();
    thread::spawn(move || {
        let _done = Done(shared.sender.clone());
        let a = compare::side_of_files(&a.0, a.1);
        let b = compare::side_of_files(&b.0, b.1);
        screen.result = Some(crate::compare_command::compared(&a, &b, &shared.settings));
        let _ = shared.sender.send(Message::Compared(Box::new(screen)));
    });
}

/// What the graph viewer wants drawn, and what it'll want next if nothing else comes first.
pub struct GraphRequest {
    pub album: usize,
    pub wanted: Wanted,
    pub then: Option<Wanted>,
    pub decoders: Decoders,
}

/// Starts the thread that draws graphs for the viewer, one at a time. Only the newest request
/// matters, since the viewer may have moved on while one was drawn, so any older ones waiting are
/// passed over. Once a drawing is sent, the next file is drawn too, unless something is asked
/// for first, so that moving on is quick.
pub fn grapher(sender: Sender<Message>) -> Sender<GraphRequest> {
    let (requests, received) = mpsc::channel::<GraphRequest>();
    thread::spawn(move || {
        let mut waiting = None;
        loop {
            let mut request = match waiting.take() {
                Some(request) => request,
                None => match received.recv() {
                    Ok(request) => request,
                    Err(_) => return,
                },
            };
            while let Ok(newer) = received.try_recv() {
                request = newer;
            }
            let send = |wanted: Wanted| {
                let graphed = draw_for_viewer(wanted, &request.decoders);
                sender
                    .send(Message::Graphed(request.album, Box::new(graphed)))
                    .is_ok()
            };
            if !send(request.wanted.clone()) {
                return;
            }
            if let Some(then) = request.then.clone() {
                match received.try_recv() {
                    Ok(newer) => waiting = Some(newer),
                    Err(TryRecvError::Disconnected) => return,
                    Err(TryRecvError::Empty) => {
                        if !send(then) {
                            return;
                        }
                    }
                }
            }
        }
    });
    requests
}

/// Decodes a file and draws it the way that's wanted. The audio is let go of once it's drawn: a
/// long track at a high rate is hundreds of megabytes.
fn draw_for_viewer(wanted: Wanted, decoders: &Decoders) -> Graphed {
    let path: &Path = &wanted.path;
    // Only what's drawn is kept: the picture's plot, or the blocks', two rows to a cell.
    let wanted_drawing = match wanted.how {
        How::Picture { width, height, .. } => Size { width, height }.drawing(),
        How::Blocks { columns, rows } => graph::Drawing {
            columns: usize::from(columns),
            rows: usize::from(rows) * 2,
        },
    };
    let (drawing, heard) = match health::examine(path, decoders, Some(wanted_drawing)) {
        Ok(Some(examined)) => {
            let drawing = match wanted.how {
                How::Picture {
                    protocol,
                    width,
                    height,
                    columns,
                    rows,
                } => {
                    let picture = examined.graph(path, Size { width, height });
                    match protocol {
                        Protocol::Kitty => picture
                            .png()
                            .map(|png| Drawing::Escapes(graphics::kitty(&png, columns, rows)))
                            .map_err(|error| error.to_string()),
                        Protocol::Sixel | Protocol::Blocks => {
                            Ok(Drawing::Escapes(graphics::sixel(&picture)))
                        }
                    }
                }
                How::Blocks { columns, rows } => {
                    Ok(
                        examined.plotted(path, Size::default(), |plot| Drawing::Blocks {
                            colours: graph::draw_plot(
                                plot,
                                usize::from(columns),
                                usize::from(rows) * 2,
                            ),
                            seconds: plot.length(),
                            top_hz: f64::from(plot.sample_rate) / 2.0,
                        }),
                    )
                }
            };
            (drawing, Heard::of(path, &examined, None))
        }
        Ok(None) => (
            Err("Dr. Audiofile can't decode this format yet".to_string()),
            Heard::not_covered(),
        ),
        Err(error) => (
            Err(error.to_string()),
            Heard::unreadable(&error.to_string()),
        ),
    };
    Graphed {
        wanted,
        drawing,
        heard: Some(heard),
    }
}

/// Writes the calculated albums in `queue`, `jobs` at a time. Once an album has started it's
/// finished, so stopping only keeps new ones from starting.
pub fn save(
    queue: SaveQueue,
    journal: Arc<Journal>,
    record: Arc<RunRecord>,
    shared: &Shared,
    jobs: usize,
) {
    for _ in 0..jobs {
        let (queue, journal, record, shared) = (
            queue.clone(),
            journal.clone(),
            record.clone(),
            shared.clone(),
        );
        thread::spawn(move || {
            let _done = Done(shared.sender.clone());
            while !shared.stop.load(Ordering::Relaxed) {
                let Some((index, prepared)) = queue.lock().unwrap().pop_front() else {
                    break;
                };
                let _ = shared.sender.send(Message::Started(index));
                let report = scan::commit(
                    Ok(prepared),
                    &shared.settings,
                    &shared.decoders,
                    &journal,
                    &record,
                    &shared.stop,
                );
                let written = report
                    .files
                    .iter()
                    .filter(|file| file.error.is_none() && !file.changes.is_empty())
                    .map(|file| file.path.as_path());
                let fresh = read_again(written);
                let message = Message::Saved(index, Box::new(report), fresh);
                let _ = shared.sender.send(message);
            }
        });
    }
}

/// The tags of `paths` as they are now, after a write. A file that can't be read is passed over,
/// and keeps the tags it was last read with.
fn read_again<'a>(paths: impl Iterator<Item = &'a Path>) -> Vec<Scanned> {
    paths
        .filter_map(|path| tags::read(path).ok().map(Scanned::from))
        .collect()
}

/// Works out which of `albums`, each its files, an earlier run finished under `basis`, from the
/// records in `dir`, as `scan --resume` does, and says so under `asked`.
pub fn finished(
    asked: u64,
    albums: Vec<Vec<PathBuf>>,
    basis: Basis,
    dir: PathBuf,
    sender: Sender<Message>,
) {
    thread::spawn(move || {
        // No records yet means nothing was finished. Records that can't be read stop
        // `--resume`; here they just leave nothing finished, and `r` selects every album.
        let earlier = Earlier::load(&dir).unwrap_or_default();
        let finished = albums
            .iter()
            .map(|files| {
                let paths: Vec<&Path> = files.iter().map(PathBuf::as_path).collect();
                earlier.finished(&basis, &paths)
            })
            .collect();
        let _ = sender.send(Message::Finished(asked, finished));
    });
}

/// Reads the runs on record in `dir`, as `draudio undo --list` does.
pub fn runs(dir: PathBuf, sender: Sender<Message>) {
    thread::spawn(move || {
        let screen = RunsScreen::load(&dir)
            .map(Box::new)
            .map_err(|error| format!("can't read {}: {error}", shown(&dir)));
        let _ = sender.send(Message::Runs(screen));
    });
}

/// Puts back what the run recorded at `run` changed, `jobs` albums at a time, as `draudio undo`
/// does: through the journal, with each file's old values on record before it's written, and a
/// record of its own in `dir`, so it can be undone in turn. Once an album has started it's
/// finished, so stopping only keeps new ones from starting.
pub fn undo(run: PathBuf, dir: PathBuf, journal: Arc<Journal>, shared: &Shared, jobs: usize) {
    let shared = shared.clone();
    thread::spawn(move || {
        let _done = Done(shared.sender.clone());
        let past = match Past::read(&run) {
            Ok(past) => past,
            Err(error) => {
                let error = format!("{}: {error}", shown(&run));
                let _ = shared.sender.send(Message::UndoRefused(error));
                return;
            }
        };
        let record = Basis::new("none", &shared.settings)
            .and_then(|basis| RunRecord::create_undo(&dir, &basis, &past));
        let record = match record {
            Ok(record) => record,
            Err(error) => {
                let error = format!("can't start a record in {}: {error}", shown(&dir));
                let _ = shared.sender.send(Message::UndoRefused(error));
                return;
            }
        };
        let albums = past
            .albums
            .iter()
            .map(|album| album.label.clone())
            .collect();
        let _ = shared.sender.send(Message::Undoing {
            record: record.path().to_path_buf(),
            albums,
        });
        let undoes = past.name();
        let writing = undo::Writing {
            journal: &journal,
            record: &record,
            undoes: &undoes,
        };
        let next = std::sync::atomic::AtomicUsize::new(0);
        thread::scope(|scope| {
            for _ in 0..jobs.clamp(1, past.albums.len().max(1)) {
                scope.spawn(|| {
                    while !shared.stop.load(Ordering::Relaxed) {
                        let index = next.fetch_add(1, Ordering::Relaxed);
                        let Some(album) = past.albums.get(index) else {
                            break;
                        };
                        let _ = shared.sender.send(Message::Started(index));
                        let undone = undo::undo_album(
                            album,
                            &shared.settings,
                            &shared.decoders,
                            Some(&writing),
                            &shared.stop,
                        );
                        let put_back = undone
                            .files
                            .iter()
                            .filter(|file| matches!(file.undone, Undone::PutBack(_)))
                            .map(|file| file.path.as_path());
                        let fresh = read_again(put_back);
                        let message = Message::Undid(index, Box::new(undone), fresh);
                        let _ = shared.sender.send(message);
                    }
                });
            }
        });
    });
}
