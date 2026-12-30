//! What the TUI knows and does: the library as a tree of artists and albums, what's selected, and
//! how far each album has got through *Calculate* and *Save*. Drawing is `view`'s job.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use draudio::grouping::{DiscsApart, Group, group_files, releases_of};
use draudio::health::Decoders;
use draudio::journal::Journal;
use draudio::record::{self, Basis, RunRecord};
use draudio::scan::{self, AlbumReport, Left, Prepared, Scanned};
use draudio::settings::Settings;
use draudio::sound::graph::Size;
use draudio::text::{printable, shown};
use draudio::undo::AlbumUndo;
use ratatui::DefaultTerminal;
use ratatui::crossterm::event::{
    self, Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton,
    MouseEvent, MouseEventKind,
};
use ratatui::layout::{Position, Rect};

use super::compared::{self, CompareScreen};
use super::graph_view::{self, Drawing, GraphView, How, Wanted};
use super::graphics::{Graphics, KITTY_CLEAR, Protocol};
use super::heard::{self, Heard};
use super::runs::{self, Run, RunsScreen};
use super::settings_screen::{Outcome, SettingsScreen};
use super::work::{self, GraphRequest, Loaded, Message, Shared};
use super::{Env, view};
use crate::{Said, UndoTotals, undo_album_lines, undo_summary_lines};

/// Calculated albums waiting to be written, by their index.
pub type SaveQueue = Arc<Mutex<VecDeque<(usize, Prepared)>>>;

/// Files waiting to be listened to, with their album's index.
pub type InspectQueue = Arc<Mutex<VecDeque<(usize, PathBuf)>>>;

/// How many lines of the log are kept.
const LOG_LINES: usize = 2000;

/// What an album's files hold before it's calculated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagState {
    Missing,
    Partial,
    Present,
}

pub enum Stage {
    Idle,
    /// Calculated under settings that have changed since, so its plan can't be saved.
    Stale,
    Queued,
    Calculating,
    Calculated(Box<Prepared>),
    Failed(String),
    Saving,
    Saved(Box<AlbumReport>),
}

pub struct Album {
    pub artist: String,
    pub title: String,
    pub folder: PathBuf,
    pub files: usize,
    /// Its files' extensions, like "FLAC" or "MP3, M4A".
    pub formats: String,
    /// What sets it apart from an album of the same artist and title: where their folders differ.
    pub edition: Option<String>,
    pub tags: TagState,
    pub stage: Stage,
    pub selected: bool,
    /// Whether an earlier run finished it, under the settings and rsgain in use, with its files as
    /// that run left them: the albums `scan --resume` passes over.
    pub finished: bool,
    /// What listening to each file found, from Calculate or Inspect. The audio never changes, so
    /// it stays true after a save.
    pub heard: BTreeMap<PathBuf, Heard>,
    /// How many of its files are still to be listened to.
    pub listening: usize,
    /// What the rip logs beside its files say of each, since Inspect last compared them.
    pub rips: HashMap<PathBuf, (Said, String)>,
    /// Graphs saved beside its files, and files that got none, since graphs were last drawn.
    pub graphs: (usize, usize),
}

pub struct Artist {
    pub name: String,
    pub albums: Vec<usize>,
    pub expanded: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Row {
    Artist(usize),
    Album(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Library,
    Review,
}

pub enum Overlay {
    None,
    Help,
    ConfirmSave { albums: usize, files: usize },
    ConfirmGraphs { albums: Vec<usize>, files: usize },
    ConfirmUndo(Box<Run>),
    Settings(Box<SettingsScreen>),
    Runs(Box<RunsScreen>),
    Graph(Box<GraphView>),
    Compare(Box<CompareScreen>),
}

/// What a click or the wheel acts on at a place on the screen, as it was last drawn. Where two
/// overlap, the one drawn last is on top.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// The library pane, anywhere, and one of its rows.
    Library,
    Row(usize),
    /// An album's box, which selects it.
    Check(usize),
    Review,
    /// What a key does, from the bar of keys or a popup's buttons.
    Key(KeyCode),
    /// A popup, which keeps clicks from what's under it.
    Popup,
    /// A setting of the settings screen, or a run of the list of runs.
    Setting(usize),
    Run(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Calculate,
    Inspect,
    /// Inspect, saving each file's graph beside it.
    Graphs,
    Save,
    /// Putting back what a run changed, album by album of its record.
    Undo,
    /// Two albums compared, as `draudio compare` compares them.
    Compare,
}

impl JobKind {
    /// What the job counts: albums, or files for Inspect and graphs, which take each on its own.
    pub fn unit(self) -> &'static str {
        match self {
            JobKind::Inspect | JobKind::Graphs => "file",
            JobKind::Calculate | JobKind::Save | JobKind::Undo | JobKind::Compare => "album",
        }
    }
}

/// An undo under way.
pub struct UndoJob {
    /// The run it puts back.
    pub run: Run,
    /// The albums of its record, by their labels, once the record has been read.
    pub albums: Vec<String>,
    /// The undo's own record, once it's begun.
    pub record: Option<PathBuf>,
    pub totals: UndoTotals,
    /// Where each file of the library is, as album and place in it, to find what's put back.
    places: Option<HashMap<PathBuf, (usize, usize)>>,
}

pub struct Job {
    pub kind: JobKind,
    pub total: usize,
    pub done: usize,
    pub started: Instant,
    pub running: Vec<usize>,
    pub stop: Arc<AtomicBool>,
    workers: usize,
    calculating: Option<Arc<Mutex<VecDeque<usize>>>>,
    saving: Option<SaveQueue>,
    listening: Option<InspectQueue>,
    /// Albums a save has written to, and albums it found with nothing to write.
    saved: (usize, usize),
    pub undo: Option<Box<UndoJob>>,
}

impl Job {
    /// How long the rest should take, going by how long the albums so far took.
    pub fn left(&self) -> Option<Duration> {
        let per_album = self
            .started
            .elapsed()
            .checked_div(u32::try_from(self.done).ok()?)?;
        per_album.checked_mul(u32::try_from(self.total - self.done).ok()?)
    }
}

/// How a status should look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tone {
    Plain,
    Quiet,
    Good,
    Busy,
    Changes,
    Bad,
}

pub struct App {
    pub env: Env,
    journal: Arc<Journal>,
    pub paths: Vec<PathBuf>,
    pub groups: Arc<Vec<Group<Scanned>>>,
    pub albums: Vec<Album>,
    pub artists: Vec<Artist>,
    pub rows: Vec<Row>,
    pub cursor: usize,
    pub filter: String,
    pub editing_filter: bool,
    pub focus: Focus,
    pub review_scroll: usize,
    pub job: Option<Job>,
    pub log: VecDeque<String>,
    pub overlay: Overlay,
    pub auto_save: bool,
    /// Whether the review shows all of each file's report, or only what stands out.
    pub whole_report: bool,
    pub loading: bool,
    /// How many files' tags have been read, of how many, while the library loads.
    pub reading: Option<(usize, usize)>,
    /// What the terminal can draw.
    pub graphics: Graphics,
    /// The thread that draws graphs for the viewer, once it's been opened.
    grapher: Option<mpsc::Sender<GraphRequest>>,
    /// What the viewer wants to show now, worked out before each frame.
    pub graph_wanted: Option<Wanted>,
    /// The picture sent to the terminal and where, which stays until it's taken down.
    on_screen: Option<(Wanted, Rect)>,
    quitting: bool,
    pub done: bool,
    /// The `discs_apart` the albums were grouped by, which the settings may since have changed.
    grouped_by: DiscsApart,
    /// Where run records are kept, if there's anywhere.
    records: Option<PathBuf>,
    /// The number of the last question of which albums earlier runs finished, so that an answer
    /// to an older one, about albums since grouped again, is passed over.
    finished_asked: u64,
    /// Whether the answer to the last one has come.
    pub finished_known: bool,
    /// Where each thing a click acts on was drawn, filled in by `view::draw`.
    pub clickable: RefCell<Vec<(Rect, Hit)>>,
    sender: Sender<Message>,
    receiver: Receiver<Message>,
}

impl App {
    pub fn new(
        env: Env,
        journal: Arc<Journal>,
        paths: Vec<PathBuf>,
        notes: Vec<String>,
        graphics: Graphics,
    ) -> App {
        let mut app = App::empty(env, journal, paths);
        app.graphics = graphics;
        for note in notes {
            app.note(note);
        }
        let shown_paths: Vec<String> = app.paths.iter().map(|path| shown(path)).collect();
        app.note(format!(
            "Reading the tags of the files in {}",
            shown_paths.join(", ")
        ));
        app.loading = true;
        app.grouped_by = app.env.settings.discs_apart();
        work::load(
            app.paths.clone(),
            app.grouped_by.clone(),
            app.sender.clone(),
        );
        app
    }

    fn empty(env: Env, journal: Arc<Journal>, paths: Vec<PathBuf>) -> App {
        let (sender, receiver) = mpsc::channel();
        App {
            env,
            journal,
            paths,
            groups: Arc::new(Vec::new()),
            albums: Vec::new(),
            artists: Vec::new(),
            rows: Vec::new(),
            cursor: 0,
            filter: String::new(),
            editing_filter: false,
            focus: Focus::Library,
            review_scroll: 0,
            job: None,
            log: VecDeque::new(),
            overlay: Overlay::None,
            auto_save: false,
            whole_report: true,
            loading: false,
            reading: None,
            graphics: Graphics::blocks(),
            grapher: None,
            graph_wanted: None,
            on_screen: None,
            quitting: false,
            done: false,
            grouped_by: DiscsApart::default(),
            records: record::default_dir(),
            finished_asked: 0,
            finished_known: false,
            clickable: RefCell::new(Vec::new()),
            sender,
            receiver,
        }
    }

    pub fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        while !self.done {
            let area = Rect::from((Position::ORIGIN, terminal.size()?));
            self.ready_graph(area, terminal)?;
            terminal.draw(|frame| view::draw(frame, self))?;
            self.show_graph(terminal)?;
            while let Ok(message) = self.receiver.try_recv() {
                self.message(message);
            }
            if event::poll(Duration::from_millis(100))? {
                match event::read()? {
                    Event::Key(key) if key.kind != KeyEventKind::Release => self.key(key),
                    Event::Mouse(mouse) => self.mouse(mouse),
                    _ => {}
                }
            }
        }
        self.graph_wanted = None;
        self.take_graph_down(terminal)
    }

    // Graphs in the terminal. A picture isn't part of ratatui's frame: it's sent after the frame,
    // over cells the frame leaves alone, and stays until it's taken down.

    /// Works out what the viewer wants to show, takes down a picture that's no longer it, and asks
    /// for a drawing that hasn't been made.
    fn ready_graph(&mut self, area: Rect, terminal: &mut DefaultTerminal) -> io::Result<()> {
        self.graph_wanted = None;
        let mut request = None;
        if let Overlay::Graph(graph) = &mut self.overlay {
            let inside = graph_view::areas(area).inside;
            let window = ratatui::crossterm::terminal::window_size().ok();
            let how = graph.how(
                inside,
                &self.graphics,
                graph_view::cell_pixels(window, &self.graphics),
            );
            let wanted = graph.wanted(how);
            if graph.drawing(&wanted).is_none() && graph.asked.as_ref() != Some(&wanted) {
                graph.asked = Some(wanted.clone());
                request = Some(GraphRequest {
                    album: graph.album,
                    wanted: wanted.clone(),
                    then: graph.after(how),
                    decoders: self.env.decoders.clone(),
                });
            }
            self.graph_wanted = Some(wanted);
        }
        let inside = graph_view::areas(area).inside;
        let stale = self.on_screen.as_ref().is_some_and(|(shown, shown_in)| {
            self.graph_wanted.as_ref() != Some(shown) || *shown_in != inside
        });
        if stale {
            self.take_graph_down(terminal)?;
        }
        if let Some(request) = request {
            let sender = self.sender.clone();
            let grapher = self.grapher.get_or_insert_with(|| work::grapher(sender));
            let _ = grapher.send(request);
        }
        Ok(())
    }

    /// Sends the wanted picture to the terminal, if it's been drawn and isn't up already.
    fn show_graph(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        let (Overlay::Graph(graph), Some(wanted), None) =
            (&self.overlay, &self.graph_wanted, &self.on_screen)
        else {
            return Ok(());
        };
        let Some(Ok(Drawing::Escapes(picture))) = graph.drawing(wanted) else {
            return Ok(());
        };
        let inside = graph_view::areas(Rect::from((Position::ORIGIN, terminal.size()?))).inside;
        let out = terminal.backend_mut();
        // Whatever was in the cells goes first, so that nothing shows past the picture's edge.
        out.write_all(b"\x1b[0m")?;
        for y in inside.top()..inside.bottom() {
            write!(
                out,
                "\x1b[{};{}H\x1b[{}X",
                y + 1,
                inside.x + 1,
                inside.width
            )?;
        }
        write!(out, "\x1b[{};{}H", inside.y + 1, inside.x + 1)?;
        out.write_all(picture)?;
        out.flush()?;
        self.on_screen = Some((wanted.clone(), inside));
        Ok(())
    }

    /// Takes the picture off the screen: kitty's protocol has to be told, and clearing the
    /// screen takes away Sixel and has every cell drawn again.
    fn take_graph_down(&mut self, terminal: &mut DefaultTerminal) -> io::Result<()> {
        if let Some((shown, _)) = self.on_screen.take() {
            if matches!(
                shown.how,
                How::Picture {
                    protocol: Protocol::Kitty,
                    ..
                }
            ) {
                terminal.backend_mut().write_all(KITTY_CLEAR)?;
            }
            terminal.clear()?;
        }
        Ok(())
    }

    /// Adds a line to the log, made safe to show whatever names are in it.
    pub fn note(&mut self, line: String) {
        if self.log.len() == LOG_LINES {
            self.log.pop_front();
        }
        self.log.push_back(printable(&line));
    }

    // The library.

    fn loaded(&mut self, loaded: Loaded) {
        let Loaded {
            library,
            files,
            hidden,
            special,
        } = loaded;
        self.loading = false;
        self.reading = None;
        self.note(format!(
            "{} in {}",
            plural(files, "file"),
            plural(library.albums.len(), "album")
        ));
        if let Some(first) = hidden.first() {
            self.note(format!(
                "Left out {}, such as {}. Name one to include it",
                plural(hidden.len(), "hidden folder"),
                shown(first)
            ));
        }
        if let Some(first) = special.first() {
            self.note(format!(
                "Left out {} with a music file's name, such as {}",
                draudio::library::special_count(special.len()),
                shown(first)
            ));
        }
        if !library.unsupported.is_empty() {
            let count = plural(library.unsupported.len(), "file");
            self.note(format!("{count} in formats Dr. Audiofile can't tag"));
        }
        for (path, kind) in &library.not_audio {
            self.note(format!("Not audio: {}: {kind}", shown(path)));
        }
        for (path, error) in &library.unreadable {
            self.note(format!("Unreadable: {}: {error}", shown(path)));
        }
        self.set_library(library.albums);
        // In case discs_apart changed while it loaded.
        self.regroup_when_free();
    }

    /// Makes the tree from albums whose tags have been read.
    pub fn set_library(&mut self, groups: Vec<Group<Scanned>>) {
        self.albums = groups
            .iter()
            .map(|group| Album {
                artist: printable(&artist_of(group)),
                title: printable(&shown_title(group)),
                folder: group.label.clone(),
                files: group.files.len(),
                formats: formats_of(group),
                edition: None,
                heard: BTreeMap::new(),
                listening: 0,
                rips: HashMap::new(),
                graphs: (0, 0),
                tags: tag_state(&self.env.settings, group),
                stage: Stage::Idle,
                selected: false,
                finished: false,
            })
            .collect();
        self.groups = Arc::new(groups);
        let mut artists: BTreeMap<String, Artist> = BTreeMap::new();
        for (index, album) in self.albums.iter().enumerate() {
            let artist = artists
                .entry(album.artist.to_lowercase())
                .or_insert_with(|| Artist {
                    name: album.artist.clone(),
                    albums: Vec::new(),
                    expanded: false,
                });
            artist.albums.push(index);
        }
        let few = artists.len() <= 20;
        self.artists = artists
            .into_values()
            .map(|mut artist| {
                // A box set's discs in order: disc 2 before disc 10.
                artist.albums.sort_by_key(|&index| {
                    let group = &self.groups[index];
                    (title_of(group).to_lowercase(), group.disc)
                });
                artist.expanded = few;
                artist
            })
            .collect();
        self.tell_apart();
        self.cursor = 0;
        self.rebuild_rows();
        self.ask_finished();
    }

    /// Asks which albums an earlier run finished, under the settings and rsgain in use, as
    /// `scan --resume` works it out. The answer comes by message; until then each album keeps what
    /// was last known of it.
    pub fn ask_finished(&mut self) {
        self.finished_asked += 1;
        self.finished_known = false;
        let (Ok(version), Some(dir)) = (&self.env.rsgain, &self.records) else {
            return;
        };
        let Ok(basis) = Basis::new(version, &self.env.settings) else {
            return;
        };
        // Only the paths go, so the library isn't held by the question, and a save can change
        // its tags without copying it.
        let albums = self
            .groups
            .iter()
            .map(|group| {
                group
                    .files
                    .iter()
                    .map(|file| file.identity().path.clone())
                    .collect()
            })
            .collect();
        work::finished(
            self.finished_asked,
            albums,
            basis,
            dir.clone(),
            self.sender.clone(),
        );
    }

    /// Puts what was just read of some of an album's files in place of what was read before, as
    /// after a save.
    fn read_again(&mut self, index: usize, fresh: Vec<Scanned>) {
        if fresh.is_empty() {
            return;
        }
        let groups = Arc::make_mut(&mut self.groups);
        for new in fresh {
            let path = &new.identity().path;
            if let Some(file) = groups[index]
                .files
                .iter_mut()
                .find(|file| file.identity().path == *path)
            {
                *file = new;
            }
        }
        self.albums[index].tags = tag_state(&self.env.settings, &self.groups[index]);
    }

    /// Gives each album that shares its artist and title with another the part of its folder's
    /// path that differs, such as "[2011] Remaster" or "ogg/vorbis/…".
    fn tell_apart(&mut self) {
        for artist in &self.artists {
            let mut titles: BTreeMap<String, Vec<usize>> = BTreeMap::new();
            for &index in &artist.albums {
                titles
                    .entry(self.albums[index].title.to_lowercase())
                    .or_default()
                    .push(index);
            }
            for same in titles.values().filter(|same| same.len() > 1) {
                let folders: Vec<&Path> = same
                    .iter()
                    .map(|&i| self.albums[i].folder.as_path())
                    .collect();
                for (&index, edition) in same.iter().zip(differences(&folders)) {
                    self.albums[index].edition = Some(edition);
                }
            }
        }
    }

    fn matches(&self, album: &Album) -> bool {
        let needle = self.filter.to_lowercase();
        needle.is_empty()
            || album.artist.to_lowercase().contains(&needle)
            || album.title.to_lowercase().contains(&needle)
            || shown(&album.folder).to_lowercase().contains(&needle)
    }

    pub fn rebuild_rows(&mut self) {
        let current = self.rows.get(self.cursor).copied();
        let mut rows = Vec::new();
        for (index, artist) in self.artists.iter().enumerate() {
            let shown: Vec<usize> = artist
                .albums
                .iter()
                .copied()
                .filter(|&album| self.matches(&self.albums[album]))
                .collect();
            if shown.is_empty() {
                continue;
            }
            rows.push(Row::Artist(index));
            if artist.expanded || !self.filter.is_empty() {
                rows.extend(shown.into_iter().map(Row::Album));
            }
        }
        self.rows = rows;
        let kept = current.and_then(|row| self.rows.iter().position(|other| *other == row));
        self.cursor = kept.unwrap_or(self.cursor.min(self.rows.len().saturating_sub(1)));
        self.review_scroll = 0;
    }

    /// The albums that match the filter, folded away or not.
    fn shown_albums(&self) -> Vec<usize> {
        (0..self.albums.len())
            .filter(|&index| self.matches(&self.albums[index]))
            .collect()
    }

    /// The album the cursor is on, or the first of the artist it's on.
    pub fn current_album(&self) -> Option<usize> {
        match self.rows.get(self.cursor)? {
            Row::Album(index) => Some(*index),
            Row::Artist(index) => self.artists[*index].albums.first().copied(),
        }
    }

    /// The selected albums, or else the album or artist under the cursor.
    fn chosen(&self) -> Vec<usize> {
        let selected: Vec<usize> = (0..self.albums.len())
            .filter(|&i| self.albums[i].selected)
            .collect();
        if !selected.is_empty() {
            return selected;
        }
        match self.rows.get(self.cursor) {
            Some(Row::Album(index)) => vec![*index],
            Some(Row::Artist(index)) => self.artists[*index].albums.clone(),
            None => Vec::new(),
        }
    }

    pub fn selected_count(&self) -> usize {
        self.albums.iter().filter(|album| album.selected).count()
    }

    // Keys.

    pub fn key(&mut self, key: KeyEvent) {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        if control && key.code == KeyCode::Char('c') {
            if self.quitting {
                // A second press quits at once. The journal covers any edit that's cut short.
                super::restore();
                std::process::exit(130);
            }
            self.quit();
            return;
        }
        match &mut self.overlay {
            Overlay::None => {}
            Overlay::Help => {
                self.overlay = Overlay::None;
                return;
            }
            Overlay::ConfirmSave { .. } => {
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    self.overlay = Overlay::None;
                    self.save();
                } else {
                    self.overlay = Overlay::None;
                    self.note("Nothing was saved".to_string());
                }
                return;
            }
            Overlay::ConfirmGraphs { albums, .. } => {
                let albums = std::mem::take(albums);
                self.overlay = Overlay::None;
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    self.listen(albums, Some(self.env.settings.graphs));
                } else {
                    self.note("No graphs were drawn".to_string());
                }
                return;
            }
            Overlay::ConfirmUndo(_) => {
                let Overlay::ConfirmUndo(run) = std::mem::replace(&mut self.overlay, Overlay::None)
                else {
                    return;
                };
                if matches!(key.code, KeyCode::Char('y' | 'Y')) {
                    self.undo(*run);
                } else {
                    self.note("Nothing was put back".to_string());
                }
                return;
            }
            Overlay::Graph(_) => {
                self.graph_key(key);
                return;
            }
            Overlay::Compare(screen) => {
                if let compared::Outcome::Close = screen.key(key) {
                    self.overlay = Overlay::None;
                }
                return;
            }
            Overlay::Runs(screen) => {
                match screen.key(key) {
                    runs::Outcome::Stay => {}
                    runs::Outcome::Close => self.overlay = Overlay::None,
                    runs::Outcome::Undo(run) => match why_not_undo(self.job.is_some(), &run) {
                        Some(why) => screen.message = Some(why),
                        None => self.overlay = Overlay::ConfirmUndo(Box::new(run)),
                    },
                }
                return;
            }
            Overlay::Settings(screen) => {
                match screen.key(key, &self.env) {
                    Outcome::Stay => {}
                    Outcome::Close => self.overlay = Overlay::None,
                    Outcome::Changed(notes) => {
                        for note in notes {
                            self.note(note);
                        }
                        self.reload();
                    }
                }
                return;
            }
        }
        if self.editing_filter {
            match key.code {
                KeyCode::Enter => self.editing_filter = false,
                KeyCode::Esc => {
                    self.editing_filter = false;
                    self.filter.clear();
                    self.rebuild_rows();
                }
                KeyCode::Backspace => {
                    self.filter.pop();
                    self.rebuild_rows();
                }
                KeyCode::Char(c) if !control => {
                    self.filter.push(c);
                    self.rebuild_rows();
                }
                _ => {}
            }
            return;
        }
        match key.code {
            KeyCode::Char('q') => self.quit(),
            KeyCode::Char('?') => self.overlay = Overlay::Help,
            KeyCode::Char('s') => self.open_settings(),
            KeyCode::Char('/') => self.editing_filter = true,
            KeyCode::Esc if !self.filter.is_empty() => {
                self.filter.clear();
                self.rebuild_rows();
            }
            KeyCode::Tab | KeyCode::BackTab => {
                self.focus = match self.focus {
                    Focus::Library => Focus::Review,
                    Focus::Review => Focus::Library,
                }
            }
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::PageUp => self.step(-20),
            KeyCode::PageDown => self.step(20),
            KeyCode::Home | KeyCode::Char('g') => self.step(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.step(isize::MAX / 2),
            KeyCode::Left | KeyCode::Char('h') => self.fold(false),
            KeyCode::Right | KeyCode::Char('l') => self.fold(true),
            KeyCode::Enter => match self.rows.get(self.cursor) {
                Some(Row::Artist(index)) => {
                    let expanded = self.artists[*index].expanded;
                    self.fold(!expanded);
                }
                Some(Row::Album(_)) => self.focus = Focus::Review,
                None => {}
            },
            KeyCode::Char(' ') => self.toggle(),
            KeyCode::Char('a') => self.select(|_| true),
            KeyCode::Char('m') => self.select(|album| album.tags != TagState::Present),
            KeyCode::Char('r') => self.select_unfinished(),
            KeyCode::Char('u') => self.open_runs(),
            KeyCode::Char('n') => {
                for album in &mut self.albums {
                    album.selected = false;
                }
            }
            KeyCode::Char('c') => self.calculate(),
            KeyCode::Char('i') => self.inspect(),
            KeyCode::Char('p') => self.open_graphs(),
            KeyCode::Char('d') => self.ask_to_draw(),
            KeyCode::Char('v') => {
                self.whole_report = !self.whole_report;
                let shown = if self.whole_report {
                    "all of each file's report"
                } else {
                    "only what stands out"
                };
                self.note(format!("The review shows {shown}"));
            }
            KeyCode::Char('w') => self.ask_to_save(),
            KeyCode::Char('B') => self.discs_apart_or_together(),
            KeyCode::Char('C') => self.compare(),
            KeyCode::Char('A') => {
                self.auto_save = !self.auto_save;
                let state = if self.auto_save { "on" } else { "off" };
                self.note(format!("Saving automatically after calculating is {state}"));
            }
            _ => {}
        }
    }

    /// The viewer's keys: files across, albums up and down, in the library's order.
    fn graph_key(&mut self, key: KeyEvent) {
        let order = self.album_order();
        let protocol = self.graphics.protocol;
        let Overlay::Graph(graph) = &mut self.overlay else {
            return;
        };
        let last = graph.files.len() - 1;
        let album = match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'p') => {
                self.overlay = Overlay::None;
                return;
            }
            KeyCode::Left | KeyCode::Char('h') => {
                graph.at = graph.at.saturating_sub(1);
                return;
            }
            KeyCode::Right | KeyCode::Char('l' | ' ') => {
                graph.at = (graph.at + 1).min(last);
                return;
            }
            KeyCode::Home | KeyCode::Char('g') => {
                graph.at = 0;
                return;
            }
            KeyCode::End | KeyCode::Char('G') => {
                graph.at = last;
                return;
            }
            KeyCode::Char('b') if protocol == Protocol::Blocks => {
                self.note("This terminal can only show graphs in blocks".to_string());
                return;
            }
            KeyCode::Char('b') => {
                graph.blocks = !graph.blocks;
                return;
            }
            KeyCode::Char('v') => {
                self.whole_report = !self.whole_report;
                return;
            }
            KeyCode::Up | KeyCode::Char('k') => order
                .iter()
                .position(|&index| index == graph.album)
                .and_then(|at| at.checked_sub(1))
                .map(|at| order[at]),
            KeyCode::Down | KeyCode::Char('j') => order
                .iter()
                .position(|&index| index == graph.album)
                .and_then(|at| order.get(at + 1).copied()),
            _ => return,
        };
        if let Some(album) = album {
            let files = self.files_of(album);
            if let Overlay::Graph(graph) = &mut self.overlay {
                graph.show_album(album, files);
            }
            // The library follows, so that leaving the viewer is leaving it on this album.
            let row = self
                .rows
                .iter()
                .position(|row| *row == Row::Album(album))
                .or_else(|| {
                    let artist = self
                        .artists
                        .iter()
                        .position(|artist| artist.albums.contains(&album))?;
                    self.rows.iter().position(|row| *row == Row::Artist(artist))
                });
            if let Some(row) = row {
                self.cursor = row;
                self.review_scroll = 0;
            }
        }
    }

    /// Every album the filter lets through, in the library's order, folded away or not.
    fn album_order(&self) -> Vec<usize> {
        let albums = self
            .artists
            .iter()
            .flat_map(|artist| artist.albums.iter().copied());
        albums
            .filter(|&index| self.matches(&self.albums[index]))
            .collect()
    }

    fn files_of(&self, album: usize) -> Vec<PathBuf> {
        self.groups[album]
            .files
            .iter()
            .map(|file| file.identity().path.clone())
            .collect()
    }

    /// Opens the viewer on the album under the cursor. Graphs come from FFmpeg's decoded audio.
    fn open_graphs(&mut self) {
        let Some(album) = self.current_album() else {
            self.note("There's no album here to draw".to_string());
            return;
        };
        if self.env.decoders.ffmpeg.is_none() {
            self.note("Graphs need FFmpeg, which wasn't found. s shows what was found".to_string());
            return;
        }
        self.overlay = Overlay::Graph(Box::new(GraphView::new(album, self.files_of(album))));
    }

    fn ask_to_draw(&mut self) {
        if self.job.is_some() {
            self.note("Albums are already being worked on".to_string());
            return;
        }
        let albums = self.chosen();
        if albums.is_empty() {
            self.note("Nothing to draw: select albums with space, or a for all".to_string());
            return;
        }
        if self.env.decoders.ffmpeg.is_none() {
            self.note("Graphs need FFmpeg, which wasn't found. s shows what was found".to_string());
            return;
        }
        let files = albums
            .iter()
            .map(|&index| self.groups[index].files.len())
            .sum();
        self.overlay = Overlay::ConfirmGraphs { albums, files };
    }

    fn step(&mut self, by: isize) {
        match self.focus {
            Focus::Library => self.move_cursor(by),
            Focus::Review => self.scroll_review(by),
        }
    }

    fn move_cursor(&mut self, by: isize) {
        let last = self.rows.len().saturating_sub(1) as isize;
        let cursor = (self.cursor as isize + by).clamp(0, last) as usize;
        if cursor != self.cursor {
            self.cursor = cursor;
            self.review_scroll = 0;
        }
    }

    fn scroll_review(&mut self, by: isize) {
        self.review_scroll = (self.review_scroll as isize + by).max(0) as usize;
    }

    // The mouse: a click does what's under it, and the wheel moves through what's under it.

    pub fn mouse(&mut self, mouse: MouseEvent) {
        let at = Position::new(mouse.column, mouse.row);
        let hit = self
            .clickable
            .borrow()
            .iter()
            .rev()
            .find(|(area, _)| area.contains(at))
            .map(|(_, hit)| *hit);
        match mouse.kind {
            MouseEventKind::ScrollUp => self.wheel(hit, -3),
            MouseEventKind::ScrollDown => self.wheel(hit, 3),
            MouseEventKind::Down(MouseButton::Left) => self.click(hit),
            _ => {}
        }
    }

    fn wheel(&mut self, hit: Option<Hit>, by: isize) {
        match &mut self.overlay {
            // Through the album's files, as ← and → go.
            Overlay::Graph(_) => {
                let code = if by > 0 {
                    KeyCode::Right
                } else {
                    KeyCode::Left
                };
                self.graph_key(pressed(code));
            }
            Overlay::Settings(screen) if screen.input.is_none() && !screen.confirming_defaults => {
                screen.step(by);
            }
            Overlay::Runs(screen) => screen.step(by),
            Overlay::Compare(screen) => screen.step(by),
            Overlay::None => match hit {
                Some(Hit::Review) => self.scroll_review(by),
                Some(Hit::Library | Hit::Row(_) | Hit::Check(_)) => self.move_cursor(by),
                _ => {}
            },
            _ => {}
        }
    }

    fn click(&mut self, hit: Option<Hit>) {
        match &mut self.overlay {
            Overlay::Help => {
                self.overlay = Overlay::None;
                return;
            }
            // Its own buttons, or anything else to leave it, as any other key does.
            Overlay::ConfirmSave { .. }
            | Overlay::ConfirmGraphs { .. }
            | Overlay::ConfirmUndo(_) => {
                let code = match hit {
                    Some(Hit::Key(code)) => code,
                    _ => KeyCode::Esc,
                };
                self.key(pressed(code));
                return;
            }
            Overlay::Settings(screen) => {
                if let Some(Hit::Setting(entry)) = hit
                    && screen.input.is_none()
                    && !screen.confirming_defaults
                {
                    screen.cursor = entry;
                } else if let Some(Hit::Key(code)) = hit {
                    self.key(pressed(code));
                }
                // Nothing under it takes a click while it's open.
                return;
            }
            Overlay::Runs(screen) => {
                if let Some(Hit::Run(run)) = hit {
                    screen.cursor = run;
                    screen.message = None;
                } else if let Some(Hit::Key(code)) = hit {
                    self.key(pressed(code));
                }
                return;
            }
            Overlay::Compare(_) => {
                if let Some(Hit::Key(code)) = hit {
                    self.key(pressed(code));
                }
                return;
            }
            Overlay::Graph(_) | Overlay::None => {}
        }
        match hit {
            Some(Hit::Key(code)) => self.key(pressed(code)),
            Some(Hit::Row(row)) => {
                self.focus = Focus::Library;
                self.move_cursor(row as isize - self.cursor as isize);
                // An artist opens or closes with one click, as enter does.
                if let Some(Row::Artist(index)) = self.rows.get(row) {
                    let expanded = self.artists[*index].expanded;
                    self.fold(!expanded);
                }
            }
            Some(Hit::Check(row)) => {
                self.focus = Focus::Library;
                self.move_cursor(row as isize - self.cursor as isize);
                if let Some(Row::Album(index)) = self.rows.get(row) {
                    let album = &mut self.albums[*index];
                    album.selected = !album.selected;
                }
            }
            Some(Hit::Review) => self.focus = Focus::Review,
            Some(Hit::Library) => self.focus = Focus::Library,
            Some(Hit::Popup | Hit::Setting(_) | Hit::Run(_)) | None => {}
        }
    }

    fn fold(&mut self, open: bool) {
        let artist = match self.rows.get(self.cursor) {
            Some(Row::Artist(index)) => *index,
            Some(Row::Album(album)) if !open => {
                let Some(index) = self.artists.iter().position(|a| a.albums.contains(album)) else {
                    return;
                };
                index
            }
            _ => return,
        };
        self.artists[artist].expanded = open;
        self.rebuild_rows();
        if let Some(at) = self.rows.iter().position(|row| *row == Row::Artist(artist)) {
            self.cursor = at;
        }
    }

    fn toggle(&mut self) {
        let albums: Vec<usize> = match self.rows.get(self.cursor) {
            Some(Row::Album(index)) => vec![*index],
            Some(Row::Artist(index)) => self.artists[*index]
                .albums
                .iter()
                .copied()
                .filter(|&album| self.matches(&self.albums[album]))
                .collect(),
            None => return,
        };
        let select = !albums.iter().all(|&index| self.albums[index].selected);
        for index in albums {
            self.albums[index].selected = select;
        }
        if matches!(self.rows.get(self.cursor), Some(Row::Album(_))) {
            self.step(1);
        }
    }

    fn select(&mut self, wanted: impl Fn(&Album) -> bool) {
        for index in self.shown_albums() {
            if wanted(&self.albums[index]) {
                self.albums[index].selected = true;
            }
        }
    }

    /// r: selects every album shown that no earlier run finished, which `scan --resume` would
    /// measure. Which ones those are depends on rsgain's version, as a run's basis does.
    fn select_unfinished(&mut self) {
        if let Err(error) = &self.env.rsgain {
            let error = error.clone();
            self.note(format!(
                "Can't tell which albums earlier runs finished, since each run is known by its \
                 rsgain and rsgain can't be used: {error}"
            ));
            return;
        }
        if !self.finished_known {
            self.note(
                "Still reading what earlier runs finished. Try again in a moment".to_string(),
            );
            return;
        }
        let before = self.selected_count();
        self.select(|album| !album.finished);
        let finished = self
            .shown_albums()
            .into_iter()
            .filter(|&index| self.albums[index].finished)
            .count();
        let added = self.selected_count() - before;
        self.note(format!(
            "Selected {} no earlier run finished. {} finished, under these settings and rsgain, \
             with nothing changed since",
            plural(added, "album"),
            plural(finished, "album"),
        ));
    }

    /// u: the runs on record, to undo one.
    fn open_runs(&mut self) {
        let Some(dir) = self.records.clone() else {
            self.note("There's no folder for run records, so there's nothing to undo".to_string());
            return;
        };
        work::runs(dir, self.sender.clone());
    }

    fn quit(&mut self) {
        match &self.job {
            None => self.done = true,
            // A comparison only reads, and can't be stopped partway, so it's left.
            Some(job) if job.kind == JobKind::Compare => self.done = true,
            Some(_) if self.quitting => {
                self.note(
                    "Still finishing the albums already started. Ctrl-C quits at once".to_string(),
                );
            }
            Some(job) => {
                job.stop.store(true, Ordering::Relaxed);
                self.quitting = true;
                let note = match job.kind {
                    JobKind::Save => "Stopping: finishing the albums being written, then quitting",
                    JobKind::Calculate => {
                        "Stopping: finishing the albums being calculated, then quitting"
                    }
                    JobKind::Inspect => {
                        "Stopping: finishing the files being listened to, then quitting"
                    }
                    JobKind::Graphs => "Stopping: finishing the graphs being drawn, then quitting",
                    JobKind::Undo => "Stopping: finishing the albums being put back, then quitting",
                    JobKind::Compare => "Stopping",
                };
                self.note(note.to_string());
            }
        }
    }

    fn open_settings(&mut self) {
        if self.job.is_some() {
            self.note(
                "Settings can't change while albums are being calculated or saved".to_string(),
            );
            return;
        }
        self.overlay = Overlay::Settings(Box::new(SettingsScreen::new(&self.env)));
    }

    /// Reads the settings again, after the settings screen has changed them. Calculated albums
    /// were planned under the old ones, so they have to be calculated again.
    fn reload(&mut self) {
        let before = Settings {
            discs_apart: Vec::new(),
            ..self.env.settings.clone()
        };
        let rsgain = self.env.rsgain.clone();
        let mut notes = Vec::new();
        let loaded = Env::load(self.env.config.as_deref(), &mut |line| notes.push(line));
        for note in notes {
            self.note(note);
        }
        match loaded {
            Ok(env) => {
                if env.tools != self.env.tools {
                    for line in &env.tools {
                        self.note(line.clone());
                    }
                }
                self.env = env;
            }
            Err(error) => {
                self.note(error);
                return;
            }
        }
        // Which files make an album changes only the albums it groups again, which come out of
        // the regroup needing calculating anyway.
        let after = Settings {
            discs_apart: Vec::new(),
            ..self.env.settings.clone()
        };
        let changed = before != after || rsgain != self.env.rsgain;
        let mut stale = 0;
        for (album, group) in self.albums.iter_mut().zip(self.groups.iter()) {
            album.tags = tag_state(&self.env.settings, group);
            if changed && matches!(album.stage, Stage::Calculated(_)) {
                album.stage = Stage::Stale;
                stale += 1;
            }
        }
        if stale > 0 {
            let need = if stale == 1 { "needs" } else { "need" };
            self.note(format!(
                "{} {need} calculating again, under the new settings",
                plural(stale, "album")
            ));
        }
        self.regroup_when_free();
    }

    /// B: makes each disc of the release of the album under the cursor an album of its own, or all
    /// its discs one album again, in the settings, as `draudio settings discs-apart` does. The
    /// reload that follows groups the library again to match.
    fn discs_apart_or_together(&mut self) {
        if self.job.is_some() {
            self.note("Albums can't be grouped again while albums are being worked on".to_string());
            return;
        }
        let Some(Row::Album(index)) = self.rows.get(self.cursor).copied() else {
            self.note(
                "Put the cursor on an album to take its discs apart or put them together"
                    .to_string(),
            );
            return;
        };
        let group = &self.groups[index];
        let apart = group.disc.is_none();
        let (releases, _) = releases_of(group.files.iter().map(Scanned::identity));
        let Some(release) = releases.into_iter().next() else {
            self.note(format!(
                "{} has no MusicBrainz release ID, so it's grouped by folder and album name, and a \
                 disc in a folder of its own is an album already",
                self.albums[index].title
            ));
            return;
        };
        let mut notes = Vec::new();
        let result = crate::set_discs_apart(
            self.env.config.as_deref(),
            std::slice::from_ref(&release),
            apart,
            &mut |line| notes.push(line),
        );
        for note in notes {
            self.note(note);
        }
        match result {
            Ok(true) => self.reload(),
            Ok(false) => {}
            Err(error) => self.note(error),
        }
    }

    /// Groups the library again if `discs_apart` has changed since it was grouped, once nothing
    /// holds on to its albums: not while it's loading, since what's loaded comes here, nor while
    /// a job runs, since its albums are known by their places, and it comes here when it ends.
    fn regroup_when_free(&mut self) {
        if self.env.settings.discs_apart() == self.grouped_by || self.loading {
            return;
        }
        if self.job.is_some() {
            self.note(
                "Albums are grouped again under the new discs_apart once the albums being \
                 worked on are done"
                    .to_string(),
            );
            return;
        }
        self.regroup();
    }

    /// Groups the library's files into albums again under the settings, without reading them
    /// again. An album whose files are the same keeps all it had, calculated or not, and a new
    /// one is selected if any of its files' albums was. The cursor stays with the album under it,
    /// or with whichever album now holds its first file, or with its artist.
    fn regroup(&mut self) {
        let apart = self.env.settings.discs_apart();
        let groups = Arc::try_unwrap(std::mem::take(&mut self.groups))
            .unwrap_or_else(|shared| (*shared).clone());
        let paths = |group: &Group<Scanned>| -> Vec<PathBuf> {
            group
                .files
                .iter()
                .map(|file| file.identity().path.clone())
                .collect()
        };
        let (under, artist_under) = match self.rows.get(self.cursor) {
            Some(Row::Album(index)) => (paths(&groups[*index]).into_iter().next(), None),
            Some(Row::Artist(index)) => (None, Some(self.artists[*index].name.to_lowercase())),
            None => (None, None),
        };
        let mut before: BTreeMap<Vec<PathBuf>, Album> = BTreeMap::new();
        let mut selected = BTreeSet::new();
        for (group, album) in groups.iter().zip(std::mem::take(&mut self.albums)) {
            if album.selected {
                selected.extend(paths(group));
            }
            before.insert(paths(group), album);
        }
        let expanded: BTreeSet<String> = self
            .artists
            .iter()
            .filter(|artist| artist.expanded)
            .map(|artist| artist.name.to_lowercase())
            .collect();
        let files: Vec<Scanned> = groups.into_iter().flat_map(|group| group.files).collect();
        self.set_library(group_files(files, &apart));
        self.grouped_by = apart;

        let groups = Arc::clone(&self.groups);
        for (group, album) in groups.iter().zip(self.albums.iter_mut()) {
            let files = paths(group);
            match before.remove(&files) {
                Some(old) => {
                    album.stage = old.stage;
                    album.selected = old.selected;
                    album.heard = old.heard;
                    album.listening = old.listening;
                    album.graphs = old.graphs;
                    album.rips = old.rips;
                }
                None => album.selected = files.iter().any(|path| selected.contains(path)),
            }
        }
        let holding = under.and_then(|file| {
            groups
                .iter()
                .position(|group| group.files.iter().any(|f| f.identity().path == file))
        });
        for artist in &mut self.artists {
            let holds = holding.is_some_and(|album| artist.albums.contains(&album));
            artist.expanded = holds || expanded.contains(&artist.name.to_lowercase());
        }
        self.rebuild_rows();
        let row = match (holding, artist_under) {
            (Some(album), _) => self.rows.iter().position(|row| *row == Row::Album(album)),
            (None, Some(name)) => self.rows.iter().position(|row| {
                matches!(row, Row::Artist(index) if self.artists[*index].name.to_lowercase() == name)
            }),
            (None, None) => None,
        };
        if let Some(row) = row {
            self.cursor = row;
        }
    }

    // Jobs.

    fn shared(&self, stop: &Arc<AtomicBool>) -> Shared {
        Shared {
            settings: Arc::new(self.env.settings.clone()),
            decoders: Arc::new(self.env.decoders.clone()),
            stop: stop.clone(),
            sender: self.sender.clone(),
        }
    }

    fn calculate(&mut self) {
        if self.job.is_some() {
            self.note("Albums are already being worked on".to_string());
            return;
        }
        if let Err(error) = &self.env.rsgain {
            let error = error.clone();
            self.note(format!("Can't calculate: {error}"));
            return;
        }
        let chosen: Vec<usize> = self
            .chosen()
            .into_iter()
            .filter(|&index| !matches!(self.albums[index].stage, Stage::Saving))
            .collect();
        if chosen.is_empty() {
            self.note("Nothing to calculate: select albums with space, or a for all".to_string());
            return;
        }
        for &index in &chosen {
            self.albums[index].stage = Stage::Queued;
        }
        let jobs = self.env.settings.effective_jobs().clamp(1, chosen.len());
        let queue = Arc::new(Mutex::new(chosen.iter().copied().collect::<VecDeque<_>>()));
        let stop = Arc::new(AtomicBool::new(false));
        let inspect = self.env.settings.check_health;
        work::calculate(
            self.groups.clone(),
            queue.clone(),
            &self.shared(&stop),
            (jobs, inspect),
        );
        self.note(format!(
            "Calculating {}, {jobs} at a time. Nothing is written yet",
            plural(chosen.len(), "album")
        ));
        self.job = Some(Job {
            kind: JobKind::Calculate,
            total: chosen.len(),
            done: 0,
            started: Instant::now(),
            running: Vec::new(),
            stop,
            workers: jobs,
            calculating: Some(queue),
            saving: None,
            listening: None,
            saved: (0, 0),
            undo: None,
        });
    }

    /// Listens to every file of the chosen albums, as `draudio inspect` does. It only reads, so
    /// it needs no rsgain, and goes file by file so that one long album doesn't take a single job.
    fn inspect(&mut self) {
        if self.job.is_some() {
            self.note("Albums are already being worked on".to_string());
            return;
        }
        let chosen = self.chosen();
        if chosen.is_empty() {
            self.note("Nothing to inspect: select albums with space, or a for all".to_string());
            return;
        }
        if self.env.decoders.ffmpeg.is_none() && self.env.decoders.flac.is_none() {
            self.note(
                "Nothing can be listened to without FFmpeg or flac. s shows what was found"
                    .to_string(),
            );
            return;
        }
        self.listen(chosen, None);
    }

    /// Compares the two albums selected, as `draudio compare` compares two folders: A is the one
    /// the library lists first. It reads their audio and writes nothing.
    fn compare(&mut self) {
        if self.job.is_some() {
            self.note("Albums are already being worked on".to_string());
            return;
        }
        let mut selected: Vec<usize> = (0..self.albums.len())
            .filter(|&index| self.albums[index].selected)
            .collect();
        if selected.len() != 2 {
            let now = match selected.len() {
                0 => String::new(),
                1 => ": one is selected".to_string(),
                count => format!(": {count} are selected"),
            };
            self.note(format!("Select two albums with space to compare them{now}"));
            return;
        }
        let order: Vec<usize> = self
            .artists
            .iter()
            .flat_map(|artist| artist.albums.iter().copied())
            .collect();
        selected.sort_by_key(|index| order.iter().position(|listed| listed == index));
        let (a, b) = (selected[0], selected[1]);
        let side = |index: usize| {
            let files = self.groups[index].files.iter();
            (
                self.albums[index].folder.clone(),
                files.map(|file| file.identity().path.clone()).collect(),
            )
        };
        let (a_name, b_name) = (self.name(a), self.name(b));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = self.shared(&stop);
        let screen = CompareScreen::new(a_name.clone(), b_name.clone());
        work::compare(screen, side(a), side(b), &shared);
        self.overlay =
            Overlay::Compare(Box::new(CompareScreen::new(a_name.clone(), b_name.clone())));
        self.note(format!(
            "Comparing {a_name} with {b_name}, every file's audio. Nothing is written"
        ));
        self.job = Some(Job {
            kind: JobKind::Compare,
            total: 2,
            done: 0,
            started: Instant::now(),
            running: vec![a, b],
            stop,
            workers: 1,
            calculating: None,
            saving: None,
            listening: None,
            saved: (0, 0),
            undo: None,
        });
    }

    /// Listens to every file of `chosen`, and with `drawing`, saves each one's graph beside it
    /// at that size, as `scan --graphs` does.
    fn listen(&mut self, chosen: Vec<usize>, drawing: Option<Size>) {
        let mut queue = VecDeque::new();
        for &index in &chosen {
            let album = &mut self.albums[index];
            album.listening = self.groups[index].files.len();
            album.graphs = (0, 0);
            queue.extend(
                self.groups[index]
                    .files
                    .iter()
                    .map(|file| (index, file.identity().path.clone())),
            );
        }
        let total = queue.len();
        let jobs = self.env.settings.effective_jobs().clamp(1, total.max(1));
        let queue = Arc::new(Mutex::new(queue));
        let stop = Arc::new(AtomicBool::new(false));
        let shared = self.shared(&stop);
        work::inspect(queue.clone(), &shared, jobs, drawing);
        let mut workers = jobs;
        if drawing.is_none() {
            let albums = chosen
                .iter()
                .map(|&index| {
                    let files = self.groups[index].files.iter();
                    (
                        index,
                        files.map(|file| file.identity().path.clone()).collect(),
                    )
                })
                .collect();
            work::rip_logs(albums, &shared);
            workers += 1;
        }
        let (files, albums) = (plural(total, "file"), plural(chosen.len(), "album"));
        self.note(match drawing {
            None => {
                format!("Listening to {files} in {albums}, {jobs} at a time. Nothing is written")
            }
            Some(size) => format!(
                "Drawing graphs of {files} in {albums}, {jobs} at a time, {}x{}, beside each file",
                size.width, size.height
            ),
        });
        self.job = Some(Job {
            kind: if drawing.is_some() {
                JobKind::Graphs
            } else {
                JobKind::Inspect
            },
            total,
            done: 0,
            started: Instant::now(),
            running: Vec::new(),
            stop,
            workers,
            calculating: None,
            saving: None,
            listening: Some(queue),
            saved: (0, 0),
            undo: None,
        });
    }

    /// Puts back what `run` changed, as `draudio undo` does: only into files that still hold what
    /// it wrote, through the journal and the proof, under a record of its own.
    fn undo(&mut self, run: Run) {
        if let Some(why) = why_not_undo(self.job.is_some(), &run) {
            self.note(why);
            return;
        }
        let Some(dir) = self.records.clone() else {
            self.note(
                "Nothing was put back, because there's no folder for run records".to_string(),
            );
            return;
        };
        // Only the run's values go back, so nothing gets tidied on the way.
        let settings = Settings {
            force_tidy: false,
            ..self.env.settings.clone()
        };
        let decoders = if settings.check_health && settings.prove_writes {
            self.env.decoders.clone()
        } else {
            Decoders::default()
        };
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Shared {
            settings: Arc::new(settings),
            decoders: Arc::new(decoders),
            stop: stop.clone(),
            sender: self.sender.clone(),
        };
        let jobs = self.env.settings.effective_jobs().max(1);
        work::undo(run.path.clone(), dir, self.journal.clone(), &shared, jobs);
        self.note(format!("Undoing {}, from {}", run.name, run.started));
        if let Some(of) = &run.undoes {
            self.note(format!(
                "That was an undo of {of}, so this puts that run's values back on"
            ));
        }
        self.job = Some(Job {
            kind: JobKind::Undo,
            total: run.albums,
            done: 0,
            started: Instant::now(),
            running: Vec::new(),
            stop,
            workers: 1,
            calculating: None,
            saving: None,
            listening: None,
            saved: (0, 0),
            undo: Some(Box::new(UndoJob {
                run,
                albums: Vec::new(),
                record: None,
                totals: UndoTotals::default(),
                places: None,
            })),
        });
    }

    /// What an undo did to an album of its run: logged as `draudio undo` prints it, and the
    /// library's albums holding what it put back read again, to be calculated afresh.
    fn undid(&mut self, index: usize, undone: AlbumUndo, fresh: Vec<Scanned>) {
        self.finished(index);
        let mut lines = Vec::new();
        if !undone.files.is_empty() || undone.unrecorded.is_some() {
            lines = undo_album_lines(&undone, false, false);
        }
        for line in lines {
            self.note(line);
        }
        let Some(undo) = self.job.as_mut().and_then(|job| job.undo.as_mut()) else {
            return;
        };
        undo.totals.add(&undone);
        if fresh.is_empty() {
            return;
        }
        let places = undo.places.get_or_insert_with(|| {
            let mut places = HashMap::new();
            for (album, group) in self.groups.iter().enumerate() {
                for (at, file) in group.files.iter().enumerate() {
                    places.insert(file.identity().path.clone(), (album, at));
                }
            }
            places
        });
        let found: Vec<(usize, usize, Scanned)> = fresh
            .into_iter()
            .filter_map(|new| {
                let &(album, at) = places.get(&new.identity().path)?;
                Some((album, at, new))
            })
            .collect();
        if found.is_empty() {
            return;
        }
        let groups = Arc::make_mut(&mut self.groups);
        let mut touched = BTreeSet::new();
        for (album, at, new) in found {
            groups[album].files[at] = new;
            touched.insert(album);
        }
        for album in touched {
            let group = &self.groups[album];
            let album = &mut self.albums[album];
            album.tags = tag_state(&self.env.settings, group);
            // What it was calculated or saved from isn't so any more. What was heard stays, since
            // the audio is the same.
            album.stage = Stage::Idle;
        }
    }

    /// The calculated albums with changes, and how many files they'd change.
    pub fn to_save(&self) -> (usize, usize) {
        let changing = self.albums.iter().filter_map(|album| match &album.stage {
            Stage::Calculated(prepared) if prepared.changing() > 0 => Some(prepared.changing()),
            _ => None,
        });
        changing.fold((0, 0), |(albums, files), count| (albums + 1, files + count))
    }

    fn ask_to_save(&mut self) {
        if self.job.is_some() {
            self.note("Albums are already being worked on".to_string());
            return;
        }
        let (albums, files) = self.to_save();
        if albums == 0 {
            self.note(
                "Nothing to save: calculate some albums first, or they're up to date".to_string(),
            );
            return;
        }
        self.overlay = Overlay::ConfirmSave { albums, files };
    }

    fn save(&mut self) {
        let Ok(version) = self.env.rsgain.clone() else {
            return;
        };
        let record = self
            .records
            .clone()
            .ok_or_else(|| "there's no folder for run records".to_string())
            .and_then(|dir| {
                let basis = Basis::new(&version, &self.env.settings).map_err(|e| e.to_string())?;
                RunRecord::create(&dir, &basis, &self.paths)
                    .map_err(|error| format!("can't start a record in {}: {error}", shown(&dir)))
            });
        let record = match record {
            Ok(record) => Arc::new(record),
            Err(error) => {
                self.note(format!("Nothing was saved, because {error}"));
                return;
            }
        };
        // Every calculated album goes, those with nothing to write last, as a scan enters each
        // album it measures in its record: so `--resume`, and r, pass over them too.
        let (mut changing, mut rest) = (VecDeque::new(), VecDeque::new());
        for (index, album) in self.albums.iter_mut().enumerate() {
            if matches!(&album.stage, Stage::Calculated(_))
                && let Stage::Calculated(prepared) =
                    std::mem::replace(&mut album.stage, Stage::Saving)
            {
                if prepared.changing() > 0 {
                    changing.push_back((index, *prepared));
                } else {
                    rest.push_back((index, *prepared));
                }
            }
        }
        let (writing, unchanged) = (changing.len(), rest.len());
        changing.append(&mut rest);
        let queue = changing;
        let total = queue.len();
        let jobs = self.env.settings.effective_jobs().clamp(1, writing.max(1));
        let queue = Arc::new(Mutex::new(queue));
        let stop = Arc::new(AtomicBool::new(false));
        work::save(
            queue.clone(),
            self.journal.clone(),
            record.clone(),
            &self.shared(&stop),
            jobs,
        );
        let also = if unchanged > 0 {
            format!(", and recording {} up to date", plural(unchanged, "album"))
        } else {
            String::new()
        };
        self.note(format!(
            "Saving {}{also}. Record: {}",
            plural(writing, "album"),
            shown(record.path())
        ));
        self.job = Some(Job {
            kind: JobKind::Save,
            total,
            done: 0,
            started: Instant::now(),
            running: Vec::new(),
            stop,
            workers: jobs,
            calculating: None,
            saving: Some(queue),
            listening: None,
            saved: (0, 0),
            undo: None,
        });
    }

    pub fn message(&mut self, message: Message) {
        match message {
            Message::Reading(done, total) => self.reading = Some((done, total)),
            Message::Loaded(loaded) => self.loaded(*loaded),
            Message::LoadFailed(error) => {
                self.loading = false;
                self.note(format!("Can't read the library: {error}"));
            }
            Message::Started(index) => {
                if let Some(job) = &mut self.job {
                    job.running.push(index);
                    if job.kind == JobKind::Calculate {
                        self.albums[index].stage = Stage::Calculating;
                    }
                }
            }
            Message::Calculated(index, result) => {
                self.finished(index);
                let name = self.name(index);
                let Some(result) = result else {
                    self.albums[index].stage = Stage::Idle;
                    self.note(format!("{name}: stopped before it was calculated"));
                    return;
                };
                if let Ok(prepared) = &result {
                    for file in prepared.files() {
                        if let Some(examined) = file.examined() {
                            let mut heard = Heard::of(file.path(), examined, None);
                            let album = &mut self.albums[index];
                            heard.with_rip(album.rips.get(file.path()));
                            album.heard.insert(file.path().to_path_buf(), heard);
                        }
                    }
                }
                self.albums[index].stage = match result {
                    Ok(prepared) => Stage::Calculated(Box::new(prepared)),
                    Err(report) => Stage::Failed(report.error.unwrap_or_default()),
                };
                let (status, _) = self.status(index);
                let marks = self
                    .marks(index)
                    .map(|(marks, _)| format!(" · {marks}"))
                    .unwrap_or_default();
                self.note(format!("{name}: {status}{marks}"));
            }
            Message::RipLogs(index, found) => {
                let name = self.name(index);
                // What was said before goes, even with nothing said now: the log may be gone.
                let album = &mut self.albums[index];
                album.rips = found.as_ref().cloned().unwrap_or_default();
                for (path, heard) in &mut album.heard {
                    heard.with_rip(album.rips.get(path));
                }
                match found {
                    Ok(found) if found.is_empty() => {}
                    Ok(found) => {
                        let mut counts = [0; 3];
                        for rip in found.values() {
                            counts[match rip.0 {
                                Said::Whole => 0,
                                Said::Finding | Said::Damaged => 1,
                                Said::Measured => 2,
                            }] += 1;
                        }
                        let said: Vec<String> = [
                            (counts[0], "proved as ripped"),
                            (counts[1], "not as ripped"),
                            (counts[2], "not proved"),
                        ]
                        .into_iter()
                        .filter(|(count, _)| *count > 0)
                        .map(|(count, what)| format!("{} {what}", plural(count, "file")))
                        .collect();
                        self.note(format!("{name}: by its rip logs, {}", said.join(", ")));
                    }
                    Err(error) => self.note(format!("{name}: rip logs not read: {error}")),
                }
            }
            Message::Inspected(index, path, heard, graph) => {
                self.finished(index);
                if let Some(Err(error)) = &graph {
                    let error = format!("No graph for {}: {error}", shown(&path));
                    self.note(error);
                }
                let album = &mut self.albums[index];
                match graph {
                    Some(Ok(_)) => album.graphs.0 += 1,
                    Some(Err(_)) => album.graphs.1 += 1,
                    None => {}
                }
                let mut heard = heard;
                heard.with_rip(album.rips.get(&path));
                album.heard.insert(path, heard);
                album.listening = album.listening.saturating_sub(1);
                if album.listening == 0 {
                    let files = plural(self.groups[index].files.len(), "file");
                    let said = match self.marks(index) {
                        Some((marks, _)) => marks,
                        None => "nothing stands out".to_string(),
                    };
                    let graphs = match self.albums[index].graphs {
                        (0, 0) => String::new(),
                        (drawn, 0) => format!(" · {} beside the files", plural(drawn, "graph")),
                        (drawn, none) => format!(
                            " · {} beside the files, {none} got none",
                            plural(drawn, "graph")
                        ),
                    };
                    let name = self.name(index);
                    self.note(format!("{name}: listened to {files}: {said}{graphs}"));
                }
            }
            Message::Graphed(index, mut graphed) => {
                if let Some(heard) = graphed.heard.take() {
                    self.albums[index]
                        .heard
                        .insert(graphed.wanted.path.clone(), heard);
                }
                if let Overlay::Graph(graph) = &mut self.overlay {
                    // Answered, so if it's let go of to make room, it can be asked for again.
                    if graph.asked.as_ref() == Some(&graphed.wanted) {
                        graph.asked = None;
                    }
                    graph.keep(*graphed);
                }
            }
            Message::Saved(index, report, fresh) => {
                self.finished(index);
                let failed =
                    report.error.is_some() || report.files.iter().any(|f| f.error.is_some());
                if report.files.iter().any(|file| file.undone) {
                    self.note(
                        "Stopped, because a write made a file less healthy. It was put back"
                            .to_string(),
                    );
                }
                self.read_again(index, fresh);
                let whole = !failed && report.files.iter().all(|file| file.left.is_none());
                if whole {
                    self.albums[index].tags = TagState::Present;
                }
                let wrote = report
                    .files
                    .iter()
                    .any(|f| f.error.is_none() && !f.changes.is_empty());
                if let Some(job) = &mut self.job {
                    if wrote {
                        job.saved.0 += 1;
                    } else if whole {
                        job.saved.1 += 1;
                    }
                }
                self.albums[index].stage = Stage::Saved(report);
                // One with nothing to write, as it was calculated, needs no line of its own.
                if wrote || !whole {
                    let (status, _) = self.status(index);
                    let name = self.name(index);
                    self.note(format!("{name}: {status}"));
                }
            }
            Message::Finished(asked, finished) => {
                if asked == self.finished_asked && finished.len() == self.albums.len() {
                    for (album, finished) in self.albums.iter_mut().zip(finished) {
                        album.finished = finished;
                    }
                    self.finished_known = true;
                }
            }
            Message::Runs(Ok(screen)) => {
                // Unless something else has been opened since it was asked for.
                if matches!(self.overlay, Overlay::None) {
                    self.overlay = Overlay::Runs(screen);
                }
            }
            Message::Runs(Err(error)) => self.note(format!("Nothing to undo: {error}")),
            Message::Undoing { record, albums } => {
                self.note(format!("Record of this undo: {}", shown(&record)));
                if let Some(job) = &mut self.job
                    && let Some(undo) = &mut job.undo
                {
                    job.total = albums.len();
                    undo.albums = albums;
                    undo.record = Some(record);
                }
            }
            Message::UndoRefused(error) => {
                self.note(format!("Nothing was put back, because {error}"));
            }
            Message::Undid(index, undone, fresh) => self.undid(index, *undone, fresh),
            Message::Compared(screen) => {
                if let Some(job) = &mut self.job {
                    job.done = job.total;
                    job.running.clear();
                }
                if let Some(result) = &screen.result {
                    let said = compared::headline(result);
                    self.note(format!("{} and {}: {said}", screen.a, screen.b));
                }
                match self.overlay {
                    // It opens when it's done if nothing else is open, since it was asked for.
                    Overlay::Compare(_) | Overlay::None => self.overlay = Overlay::Compare(screen),
                    _ => self.note("Its report was closed: C compares them again".to_string()),
                }
            }
            Message::WorkerDone => {
                let finished = self.job.as_mut().is_some_and(|job| {
                    job.workers -= 1;
                    job.workers == 0
                });
                if finished {
                    self.finish_job();
                }
            }
        }
    }

    fn finished(&mut self, index: usize) {
        if let Some(job) = &mut self.job {
            // Inspect runs one album's files side by side, so only one of them is done.
            if let Some(at) = job.running.iter().position(|&running| running == index) {
                job.running.remove(at);
            }
            job.done += 1;
        }
    }

    fn finish_job(&mut self) {
        let Some(job) = self.job.take() else { return };
        // What the job didn't reach goes back to how it was.
        if let Some(queue) = &job.calculating {
            for index in queue.lock().unwrap().drain(..) {
                self.albums[index].stage = Stage::Idle;
            }
        }
        if let Some(queue) = &job.saving {
            for (index, prepared) in queue.lock().unwrap().drain(..) {
                self.albums[index].stage = Stage::Calculated(Box::new(prepared));
            }
        }
        if let Some(queue) = &job.listening {
            for (index, _) in queue.lock().unwrap().drain(..) {
                self.albums[index].listening = 0;
            }
        }
        if job.kind == JobKind::Compare
            && let Overlay::Compare(screen) = &self.overlay
            && screen.result.is_none()
        {
            self.overlay = Overlay::None;
            self.note("The comparison ended with no report".to_string());
        }
        let seconds = job.started.elapsed().as_secs();
        let stopped = job.stop.load(Ordering::Relaxed);
        if let Some(undo) = &job.undo {
            self.undo_finished(undo, seconds, stopped);
        } else {
            self.job_finished(&job, seconds, stopped);
        }
        if matches!(job.kind, JobKind::Save | JobKind::Undo) {
            self.ask_finished();
        }
        if job.kind == JobKind::Calculate && !stopped {
            let (albums, files) = self.to_save();
            if self.auto_save && albums > 0 && !self.quitting {
                self.save();
            } else if albums > 0 {
                self.note(format!(
                    "{} in {} would change. Press w to save them",
                    plural(files, "file"),
                    plural(albums, "album")
                ));
            }
        }
        if self.quitting {
            self.done = true;
        } else {
            self.regroup_when_free();
        }
    }

    /// The line that says how a job went.
    fn job_finished(&mut self, job: &Job, seconds: u64, stopped: bool) {
        let verb = match job.kind {
            JobKind::Calculate => "Calculated",
            JobKind::Inspect => "Listened to",
            JobKind::Graphs => "Drew graphs of",
            JobKind::Save | JobKind::Undo => "Saved",
            JobKind::Compare => "Compared",
        };
        let ending = if stopped { ", and stopped" } else { "" };
        let up_to_date = match job.saved.1 {
            0 => String::new(),
            count => format!(", {count} of them up to date"),
        };
        self.note(format!(
            "{verb} {} of {}{up_to_date} in {}m {:02}s{ending}",
            job.done,
            plural(job.total, job.kind.unit()),
            seconds / 60,
            seconds % 60
        ));
    }

    /// An undo's summary, as `draudio undo` prints it, and why it stopped, if it did.
    fn undo_finished(&mut self, undo: &UndoJob, seconds: u64, stopped: bool) {
        if undo.record.is_none() {
            // It never began: what stopped it has been said.
            return;
        }
        for line in undo_summary_lines(&undo.totals, seconds, false) {
            if !line.is_empty() {
                self.note(line);
            }
        }
        let totals = &undo.totals;
        let why = if totals.unproved > 0 {
            Some(
                "Stopped, because a write made a file less healthy. It was put back as it was"
                    .to_string(),
            )
        } else if totals.unrecorded > 0 {
            Some("Stopped, because the undo's record can't be added to".to_string())
        } else if stopped {
            Some(format!(
                "Stopped early. Undo {} again to finish: files already put back are passed over",
                undo.run.name
            ))
        } else {
            None
        };
        if let Some(why) = why {
            self.note(why);
        }
    }

    // What's shown about an album.

    /// "Artist · Title", and what sets it apart from a namesake, if it has one.
    pub fn name(&self, index: usize) -> String {
        let album = &self.albums[index];
        match &album.edition {
            Some(edition) => format!("{} · {} ({edition})", album.artist, album.title),
            None => format!("{} · {}", album.artist, album.title),
        }
    }

    /// What stands out in what's been heard of an album's files, like "2 lossy, 1 damaged".
    pub fn marks(&self, index: usize) -> Option<(String, Tone)> {
        let (said, bad) = heard::summary(self.albums[index].heard.values())?;
        Some((said, if bad { Tone::Bad } else { Tone::Changes }))
    }

    pub fn status(&self, index: usize) -> (String, Tone) {
        let album = &self.albums[index];
        if album.listening > 0 {
            let drawing = self
                .job
                .as_ref()
                .is_some_and(|job| job.kind == JobKind::Graphs);
            let doing = if drawing {
                "drawing graphs"
            } else {
                "listening"
            };
            return (doing.to_string(), Tone::Busy);
        }
        match &album.stage {
            Stage::Idle if album.finished => match album.tags {
                TagState::Missing => (
                    "no gain tags, finished by an earlier run".to_string(),
                    Tone::Quiet,
                ),
                TagState::Partial => (
                    "some gain tags, finished by an earlier run".to_string(),
                    Tone::Quiet,
                ),
                TagState::Present => ("finished by an earlier run".to_string(), Tone::Good),
            },
            Stage::Idle => match album.tags {
                TagState::Missing => ("no gain tags".to_string(), Tone::Changes),
                TagState::Partial => ("some gain tags".to_string(), Tone::Changes),
                TagState::Present => ("tagged".to_string(), Tone::Plain),
            },
            Stage::Stale => ("settings changed: calculate again".to_string(), Tone::Quiet),
            Stage::Queued => ("waiting".to_string(), Tone::Busy),
            Stage::Calculating => ("calculating".to_string(), Tone::Busy),
            Stage::Saving => ("saving".to_string(), Tone::Busy),
            Stage::Failed(error) => (format!("failed: {error}"), Tone::Bad),
            Stage::Calculated(prepared) => {
                let left = prepared
                    .files()
                    .iter()
                    .filter(|file| file.left().is_some())
                    .count();
                let changing = prepared.changing();
                if left == prepared.files().len() && left > 0 {
                    let why = match prepared.files()[0].left() {
                        Some(Left::Links) => "hard links",
                        Some(Left::ReadOnly) => "read-only",
                        _ => "damaged audio",
                    };
                    (format!("left alone: {why}"), Tone::Bad)
                } else if changing == 0 && left == 0 {
                    ("up to date".to_string(), Tone::Good)
                } else {
                    let left = if left > 0 {
                        format!(", {left} left alone")
                    } else {
                        String::new()
                    };
                    (format!("{changing} would change{left}"), Tone::Changes)
                }
            }
            Stage::Saved(report) => {
                if let Some(error) = &report.error {
                    return (format!("failed: {error}"), Tone::Bad);
                }
                // Found read-only, or with other names, as it was saved.
                if !report.files.is_empty() && report.files.iter().all(|f| f.left.is_some()) {
                    let why = match report.files[0].left {
                        Some(Left::Links) => "hard links",
                        Some(Left::ReadOnly) => "read-only",
                        _ => "damaged audio",
                    };
                    return (format!("left alone: {why}"), Tone::Bad);
                }
                let failed = report.files.iter().filter(|f| f.error.is_some()).count();
                let written = report
                    .files
                    .iter()
                    .filter(|f| f.error.is_none() && !f.changes.is_empty())
                    .count();
                if failed > 0 {
                    (format!("{written} written, {failed} failed"), Tone::Bad)
                } else if written == 0 && report.files.iter().all(|f| f.left.is_none()) {
                    ("up to date".to_string(), Tone::Good)
                } else {
                    (format!("saved: {written} written"), Tone::Good)
                }
            }
        }
    }
}

/// A key as though it was pressed, for what a click stands in for.
fn pressed(code: KeyCode) -> KeyEvent {
    KeyEvent {
        code,
        modifiers: KeyModifiers::NONE,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    }
}

/// Why `run` can't be undone here and now, if it can't.
fn why_not_undo(working: bool, run: &Run) -> Option<String> {
    if working {
        Some("Albums are being worked on: undo once they're done".to_string())
    } else if run.medic {
        Some(format!(
            "{0} is a run of CUE Medic, which `draudio undo {0}` takes back",
            run.name
        ))
    } else if run.files == 0 {
        Some(format!(
            "{} wrote nothing, so there's nothing to put back",
            run.name
        ))
    } else {
        None
    }
}

/// The album artist the files agree on most, or the folder above the album's if none says.
fn artist_of(group: &Group<Scanned>) -> String {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for file in &group.files {
        let artist = file.identity().artist.trim();
        if !artist.is_empty() {
            *counts.entry(artist).or_default() += 1;
        }
    }
    let most = counts
        .into_iter()
        .max_by_key(|(_, count)| *count)
        .map(|(name, _)| name.to_string());
    most.unwrap_or_else(|| {
        folder_name(group.label.parent()).unwrap_or_else(|| "Unknown artist".to_string())
    })
}

/// Its title as the library shows it, with its disc if it's one disc of a release whose discs are
/// albums of their own.
fn shown_title(group: &Group<Scanned>) -> String {
    match group.disc {
        Some(disc) => format!("{} (disc {disc})", title_of(group)),
        None => title_of(group),
    }
}

fn title_of(group: &Group<Scanned>) -> String {
    let named = group
        .files
        .iter()
        .map(|file| file.identity().album.trim())
        .find(|album| !album.is_empty());
    named
        .map(str::to_string)
        .or_else(|| folder_name(Some(&group.label)))
        .unwrap_or_else(|| "Untitled".to_string())
}

/// "1 album", "2 albums".
pub fn plural(count: usize, word: &str) -> String {
    if count == 1 {
        format!("1 {word}")
    } else {
        format!("{count} {word}s")
    }
}

/// The extensions of an album's files, upper case, in the order they first come.
fn formats_of(group: &Group<Scanned>) -> String {
    let mut formats: Vec<String> = Vec::new();
    for file in &group.files {
        let path = &file.identity().path;
        let extension = path
            .extension()
            .map(|e| shown(Path::new(e)).to_uppercase())
            .unwrap_or_default();
        if !extension.is_empty() && !formats.contains(&extension) {
            formats.push(extension);
        }
    }
    printable(&formats.join(", "))
}

/// What sets each of `folders` apart: its path without the folders they all start with or all end
/// with. `music/X/Album` and `ogg/flac/X/Album` come out as `music` and `ogg/flac`.
fn differences(folders: &[&Path]) -> Vec<String> {
    use std::ffi::OsStr;
    let parts: Vec<Vec<&OsStr>> = folders
        .iter()
        .map(|folder| folder.iter().collect())
        .collect();
    let Some(shortest) = parts.iter().map(Vec::len).min() else {
        return Vec::new();
    };
    let first = &parts[0];
    let head = (0..shortest)
        .take_while(|&i| parts.iter().all(|part| part[i] == first[i]))
        .count();
    let tail = (0..shortest - head)
        .take_while(|&i| {
            parts
                .iter()
                .all(|part| part[part.len() - 1 - i] == first[first.len() - 1 - i])
        })
        .count();
    parts
        .iter()
        .map(|part| {
            let middle = &part[head..part.len() - tail];
            // One folder inside another: say the inner one's own name, or the outer one's.
            let middle = if middle.is_empty() {
                &part[part.len().saturating_sub(1)..]
            } else {
                middle
            };
            printable(&shown(&middle.iter().collect::<PathBuf>()))
        })
        .collect()
}

fn folder_name(path: Option<&Path>) -> Option<String> {
    path?.file_name().map(|name| shown(Path::new(name)))
}

fn tag_state(settings: &Settings, group: &Group<Scanned>) -> TagState {
    if scan::is_album_complete(settings, group) {
        TagState::Present
    } else if group.files.iter().any(|file| !file.stored().is_empty()) {
        TagState::Partial
    } else {
        TagState::Missing
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use draudio::grouping::{DiscsApart, Identity};
    use draudio::health::Decoders;
    use draudio::settings::Layers;
    use draudio::tags::{Info, Stored};
    use ratatui::crossterm::event::KeyEventState;

    /// Grouped as every release is unless its discs are set apart.
    fn group_files<T: AsRef<Identity>>(files: Vec<T>) -> Vec<Group<T>> {
        draudio::grouping::group_files(files, &DiscsApart::default())
    }

    pub(crate) fn env() -> Env {
        Env {
            config: None,
            layers: Layers::default(),
            settings: Settings::default(),
            rsgain: Err("rsgain isn't run in these tests".to_string()),
            decoders: Decoders::default(),
            tools: Vec::new(),
        }
    }

    /// Every tag a file needs under the default settings.
    const ALL: &[(&str, &str)] = &[
        ("REPLAYGAIN_TRACK_GAIN", "-6.54 dB"),
        ("REPLAYGAIN_TRACK_PEAK", "0.988525"),
        ("REPLAYGAIN_ALBUM_GAIN", "-7.10 dB"),
        ("REPLAYGAIN_ALBUM_PEAK", "1.000000"),
    ];

    fn scanned(path: &str, artist: &str, album: &str, tags: &[(&str, &str)]) -> Scanned {
        let stored = tags
            .iter()
            .map(|(key, value)| Stored {
                key: key.to_string(),
                value: value.to_string(),
            })
            .collect();
        Scanned::from(Info {
            identity: Identity {
                path: PathBuf::from(path),
                album: album.to_string(),
                artist: artist.to_string(),
                ..Identity::default()
            },
            stored,
            is_opus: false,
        })
    }

    pub(crate) fn app() -> App {
        let journal = std::env::temp_dir().join(format!("draudio-tui-{}", std::process::id()));
        let mut app = App::empty(
            env(),
            Arc::new(Journal::open(&journal).unwrap()),
            Vec::new(),
        );
        // Never the user's own runs: a test that wants some makes its own.
        app.records = None;
        app.set_library(group_files(vec![
            scanned("/m/Brackish/Lowlands/01.flac", "Brackish", "Lowlands", &[]),
            scanned("/m/Brackish/Lowlands/02.flac", "Brackish", "Lowlands", &[]),
            scanned(
                "/m/Bright Harbor/WTGO/01.flac",
                "Bright Harbor",
                "Where the Tide Goes Out",
                ALL,
            ),
            scanned(
                "/m/Bright Harbor/Dont Count/01.flac",
                "Bright Harbor",
                "Don't Count on It",
                &[],
            ),
            scanned("/m/Cog/Spare Parts/01.mp3", "Cog", "Spare Parts", &ALL[..1]),
        ]));
        app
    }

    pub(crate) fn press(app: &mut App, code: KeyCode) {
        app.key(KeyEvent {
            code,
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Press,
            state: KeyEventState::NONE,
        });
    }

    fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            press(app, KeyCode::Char(c));
        }
    }

    /// A file of a release, with no gain tags.
    fn of_release(path: &str, album: &str, release: &str, disc: &str) -> Scanned {
        Scanned::from(Info {
            identity: Identity {
                path: PathBuf::from(path),
                album: album.to_string(),
                artist: "Paper Lanterns".to_string(),
                albumid: release.to_string(),
                disc: disc.to_string(),
                track: path.rsplit('/').next().unwrap_or_default().to_string(),
                ..Identity::default()
            },
            stored: Vec::new(),
            is_opus: false,
        })
    }

    #[test]
    fn b_takes_a_releases_discs_apart_and_puts_them_together_again() {
        // Made up, in the form MusicBrainz gives.
        const BOX: &str = "5d3a4f0e-1c2b-4a5d-9e8f-00000000b0c5";
        const SINGLE: &str = "5d3a4f0e-1c2b-4a5d-9e8f-0000000051e1";
        let folder = std::env::temp_dir().join(format!("draudio-tui-discs-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&folder);
        std::fs::create_dir_all(&folder).unwrap();
        let config = folder.join("config.toml");
        std::fs::write(&config, "").unwrap();

        let mut app = app();
        app.env.config = Some(config.clone());
        app.set_library(group_files(vec![
            of_release("/m/Paper Lanterns/Box/DISC 01/01.flac", "Box", BOX, "1/2"),
            of_release("/m/Paper Lanterns/Box/DISC 02/01.flac", "Box", BOX, "2/2"),
            of_release("/m/Paper Lanterns/Box/DISC 02/02.flac", "Box", BOX, "2/2"),
            of_release("/m/Paper Lanterns/One/01.flac", "One", SINGLE, "1/1"),
            scanned("/m/Cog/Spare Parts/01.mp3", "Cog", "Spare Parts", &[]),
        ]));
        let at = |app: &App, title: &str| app.albums.iter().position(|a| a.title == title);
        let go = |app: &mut App, title: &str| {
            let index = at(app, title).unwrap();
            app.cursor = app
                .rows
                .iter()
                .position(|row| *row == Row::Album(index))
                .unwrap();
        };
        // Another album's state isn't touched by grouping these again.
        let cog = at(&app, "Spare Parts").unwrap();
        app.albums[cog].selected = true;
        app.albums[cog].stage = Stage::Failed("as it was".to_string());
        let said = (Said::Whole, "Rip log: bit for bit as ripped".to_string());
        app.albums[cog].rips = HashMap::from([(PathBuf::from("01.flac"), said.clone())]);

        go(&mut app, "Box");
        press(&mut app, KeyCode::Char('B'));
        let titles: Vec<(&str, usize)> = app
            .albums
            .iter()
            .map(|a| (a.title.as_str(), a.files))
            .collect();
        assert!(
            titles.contains(&("Box (disc 1)", 1)) && titles.contains(&("Box (disc 2)", 2)),
            "{titles:?}"
        );
        assert!(!titles.iter().any(|(title, _)| *title == "Box"));
        let saved = std::fs::read_to_string(&config).unwrap();
        assert!(
            saved.contains(&format!("discs_apart = [\"{BOX}\"]")),
            "{saved}"
        );
        assert_eq!(app.env.settings.discs_apart, [BOX]);
        assert_eq!(
            app.rows.get(app.cursor),
            Some(&Row::Album(at(&app, "Box (disc 1)").unwrap())),
            "the cursor stays with the release"
        );
        let cog = at(&app, "Spare Parts").unwrap();
        assert!(app.albums[cog].selected);
        assert!(matches!(&app.albums[cog].stage, Stage::Failed(why) if why == "as it was"));
        assert_eq!(app.albums[cog].rips.get(Path::new("01.flac")), Some(&said));

        // B on either disc puts them together again.
        go(&mut app, "Box (disc 2)");
        press(&mut app, KeyCode::Char('B'));
        let titles: Vec<&str> = app.albums.iter().map(|a| a.title.as_str()).collect();
        assert!(
            titles.contains(&"Box") && !titles.iter().any(|t| t.contains("disc")),
            "{titles:?}"
        );
        assert_eq!(app.albums[at(&app, "Box").unwrap()].files, 3);
        let saved = std::fs::read_to_string(&config).unwrap();
        assert!(!saved.contains(BOX), "{saved}");
        assert!(app.env.settings.discs_apart.is_empty());

        // A release with one disc, and an album with no release ID, are left as they are.
        go(&mut app, "One");
        press(&mut app, KeyCode::Char('B'));
        go(&mut app, "Spare Parts");
        press(&mut app, KeyCode::Char('B'));
        assert!(!std::fs::read_to_string(&config).unwrap().contains(SINGLE));
        let log: Vec<&String> = app.log.iter().collect();
        assert!(
            log.iter().any(|line| line.contains("has one disc")),
            "{log:?}"
        );
        assert!(
            log.iter()
                .any(|line| line.contains("has no MusicBrainz release ID")),
            "{log:?}"
        );

        // Set some other way, as on the settings screen, it's the same, but not while a job
        // holds on to the albums: they're grouped again once it ends.
        std::fs::write(&config, format!("discs_apart = [\"{BOX}\"]\n")).unwrap();
        app.job = Some(Job {
            kind: JobKind::Inspect,
            total: 1,
            done: 1,
            started: Instant::now(),
            running: Vec::new(),
            stop: Arc::new(AtomicBool::new(false)),
            workers: 1,
            calculating: None,
            saving: None,
            listening: None,
            saved: (0, 0),
            undo: None,
        });
        app.reload();
        assert!(at(&app, "Box").is_some(), "not while the job runs");
        assert!(
            app.log
                .iter()
                .any(|line| line.contains("once the albums being worked on are done")),
            "{:?}",
            app.log
        );
        app.finish_job();
        assert!(at(&app, "Box").is_none());
        assert!(at(&app, "Box (disc 1)").is_some() && at(&app, "Box (disc 2)").is_some());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn the_library_is_a_tree_of_artists_and_their_albums() {
        let app = app();
        let names: Vec<&str> = app
            .artists
            .iter()
            .map(|artist| artist.name.as_str())
            .collect();
        assert_eq!(names, ["Brackish", "Bright Harbor", "Cog"]);
        let harbor = &app.artists[1];
        let titles: Vec<&str> = harbor
            .albums
            .iter()
            .map(|&i| app.albums[i].title.as_str())
            .collect();
        assert_eq!(titles, ["Don't Count on It", "Where the Tide Goes Out"]);
        // Few artists, so they start unfolded: three artists and four albums.
        assert_eq!(app.rows.len(), 7);
        let lowlands = app
            .albums
            .iter()
            .find(|album| album.title == "Lowlands")
            .unwrap();
        assert_eq!((lowlands.files, lowlands.tags), (2, TagState::Missing));
    }

    #[test]
    fn albums_with_one_title_are_told_apart_by_their_folders() {
        let mut app = app();
        app.set_library(group_files(vec![
            scanned(
                "/m/flac/Brackish/[1999] Lowlands/01.flac",
                "Brackish",
                "Lowlands",
                &[],
            ),
            scanned(
                "/m/ogg/vorbis/Brackish/[1999] Lowlands/01.ogg",
                "Brackish",
                "Lowlands",
                &[],
            ),
            scanned(
                "/m/Brackish/[2002] Lowlands [Remaster]/01.flac",
                "Brackish",
                "Lowlands",
                &[],
            ),
            scanned("/m/Brackish/Other/01.mp3", "Brackish", "Other", &[]),
        ]));
        let mut editions: Vec<(String, Option<String>)> = app
            .albums
            .iter()
            .map(|album| (album.formats.clone(), album.edition.clone()))
            .collect();
        editions.sort();
        assert_eq!(
            editions,
            [
                (
                    "FLAC".to_string(),
                    Some("Brackish/[2002] Lowlands [Remaster]".to_string())
                ),
                (
                    "FLAC".to_string(),
                    Some("flac/Brackish/[1999] Lowlands".to_string())
                ),
                ("MP3".to_string(), None),
                (
                    "OGG".to_string(),
                    Some("ogg/vorbis/Brackish/[1999] Lowlands".to_string())
                ),
            ]
        );
        let paths = |list: &[&str]| differences(&list.iter().map(Path::new).collect::<Vec<_>>());
        assert_eq!(
            paths(&["/w/music/X/COMP/Mix", "/w/ogg/flac/X/COMP/Mix"]),
            ["music", "ogg/flac"]
        );
        assert_eq!(
            paths(&["/m/X/[1999] Lowlands", "/m/X/[2002] Lowlands"]),
            ["[1999] Lowlands", "[2002] Lowlands"]
        );
        assert_eq!(
            paths(&["/m/X/Album", "/m/X/Album/Bonus"]),
            ["Album", "Bonus"]
        );
        assert_eq!(plural(1, "album"), "1 album");
        assert_eq!(plural(0, "album"), "0 albums");
    }

    #[test]
    fn folding_hides_an_artists_albums() {
        let mut app = app();
        press(&mut app, KeyCode::Left);
        assert_eq!(app.rows.len(), 6);
        assert_eq!(app.rows[0], Row::Artist(0));
        press(&mut app, KeyCode::Right);
        assert_eq!(app.rows.len(), 7);
    }

    #[test]
    fn space_selects_an_album_or_a_whole_artist() {
        let mut app = app();
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(
            app.selected_count(),
            1,
            "the artist under the cursor: Brackish has one album"
        );
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char(' '));
        assert_eq!(app.selected_count(), 3, "and now Bright Harbor's two");
        press(&mut app, KeyCode::Char('n'));
        assert_eq!(app.selected_count(), 0);
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.selected_count(), 4);
        press(&mut app, KeyCode::Char('n'));
        press(&mut app, KeyCode::Char('m'));
        assert_eq!(app.selected_count(), 3, "only those without every tag");
    }

    #[test]
    fn the_filter_narrows_the_tree_and_select_all_follows_it() {
        let mut app = app();
        press(&mut app, KeyCode::Char('/'));
        typed(&mut app, "harbor");
        assert_eq!(app.rows.len(), 3);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Char('a'));
        assert_eq!(app.selected_count(), 2);
        press(&mut app, KeyCode::Esc);
        assert!(app.filter.is_empty());
        assert_eq!(app.rows.len(), 7);
    }

    #[test]
    fn inspect_says_why_it_cant_listen_without_a_decoder() {
        let mut app = app();
        press(&mut app, KeyCode::Char('i'));
        assert!(app.job.is_none());
        assert!(
            app.log
                .back()
                .unwrap()
                .starts_with("Nothing can be listened to")
        );
    }

    #[test]
    fn what_was_heard_shows_in_the_status_and_the_log() {
        let mut app = app();
        let lowlands = app
            .albums
            .iter()
            .position(|album| album.title == "Lowlands")
            .unwrap();
        app.albums[lowlands].listening = 2;
        assert_eq!(app.status(lowlands).0, "listening");
        let paths: Vec<PathBuf> = app.groups[lowlands]
            .files
            .iter()
            .map(|f| f.identity().path.clone())
            .collect();
        let lossy = Heard {
            lines: Vec::new(),
            marks: vec!["lossy"],
        };
        app.message(Message::Inspected(lowlands, paths[0].clone(), lossy, None));
        assert!(
            app.log
                .back()
                .is_none_or(|line| !line.contains("listened to")),
            "one file is still to come"
        );
        app.message(Message::Inspected(
            lowlands,
            paths[1].clone(),
            Heard::unreadable("gone"),
            None,
        ));
        assert_eq!(app.status(lowlands).0, "no gain tags");
        assert_eq!(
            app.marks(lowlands),
            Some(("1 unreadable, 1 lossy".to_string(), Tone::Bad))
        );
        assert_eq!(
            app.log.back().unwrap(),
            "Brackish · Lowlands: listened to 2 files: 1 unreadable, 1 lossy"
        );
        press(&mut app, KeyCode::Char('v'));
        assert!(!app.whole_report);
    }

    #[test]
    fn what_the_rip_logs_say_joins_each_file_s_report_whenever_it_comes() {
        let mut app = app();
        let lowlands = app
            .albums
            .iter()
            .position(|album| album.title == "Lowlands")
            .unwrap();
        let paths: Vec<PathBuf> = app.groups[lowlands]
            .files
            .iter()
            .map(|f| f.identity().path.clone())
            .collect();
        let quiet = || Heard {
            lines: vec![(Said::Measured, "44.1 kHz".to_string())],
            marks: Vec::new(),
        };
        app.albums[lowlands].listening = 2;
        app.message(Message::Inspected(
            lowlands,
            paths[0].clone(),
            quiet(),
            None,
        ));
        let rips = HashMap::from([
            (
                paths[0].clone(),
                (
                    Said::Whole,
                    "Rip log: bit for bit as ripped, track 1 of EAC V1.3's rip".to_string(),
                ),
            ),
            (
                paths[1].clone(),
                (
                    Said::Finding,
                    "Rip log: not the rip: track 2 of EAC V1.3's, \x1b[31m".to_string(),
                ),
            ),
        ]);
        app.message(Message::RipLogs(lowlands, Ok(rips.clone())));
        assert_eq!(
            app.log.back().unwrap(),
            "Brackish · Lowlands: by its rip logs, 1 file proved as ripped, 1 file not as ripped"
        );
        // Heard before the logs were compared, and after.
        app.message(Message::Inspected(
            lowlands,
            paths[1].clone(),
            quiet(),
            None,
        ));
        let lines = |app: &App, path: &PathBuf| app.albums[lowlands].heard[path].lines.clone();
        assert_eq!(
            lines(&app, &paths[0]).last().unwrap().1,
            "Rip log: bit for bit as ripped, track 1 of EAC V1.3's rip"
        );
        let second = lines(&app, &paths[1]);
        assert_eq!(second.len(), 2);
        assert!(!second[1].1.contains('\x1b'), "printable, as every line is");
        assert_eq!(
            app.marks(lowlands),
            Some(("1 not as ripped".to_string(), Tone::Changes))
        );
        // Compared again, nothing is said twice.
        app.message(Message::RipLogs(lowlands, Ok(rips)));
        assert_eq!(lines(&app, &paths[1]).len(), 2);
        assert_eq!(
            app.marks(lowlands),
            Some(("1 not as ripped".to_string(), Tone::Changes))
        );
        // With the log gone, what it said goes too, from files heard before or after.
        app.message(Message::RipLogs(lowlands, Ok(HashMap::new())));
        assert_eq!(lines(&app, &paths[1]).len(), 1);
        assert_eq!(app.marks(lowlands), None);
        app.message(Message::Inspected(
            lowlands,
            paths[1].clone(),
            quiet(),
            None,
        ));
        assert_eq!(lines(&app, &paths[1]).len(), 1);
    }

    #[test]
    fn calculate_says_why_it_cant_run_without_rsgain() {
        let mut app = app();
        press(&mut app, KeyCode::Char('c'));
        assert!(app.job.is_none());
        assert!(app.log.back().unwrap().starts_with("Can't calculate"));
    }

    #[test]
    fn save_with_nothing_calculated_says_so_and_asks_nothing() {
        let mut app = app();
        press(&mut app, KeyCode::Char('w'));
        assert!(matches!(app.overlay, Overlay::None));
        assert!(app.log.back().unwrap().starts_with("Nothing to save"));
    }

    #[test]
    fn statuses_say_what_the_tags_hold() {
        let app = app();
        let status = |title: &str| {
            let index = app
                .albums
                .iter()
                .position(|album| album.title == title)
                .unwrap();
            app.status(index).0
        };
        assert_eq!(status("Lowlands"), "no gain tags");
        assert_eq!(status("Spare Parts"), "some gain tags");
        assert_eq!(status("Where the Tide Goes Out"), "tagged");
    }

    fn lowlands(app: &App) -> usize {
        app.albums
            .iter()
            .position(|album| album.title == "Lowlands")
            .unwrap()
    }

    #[test]
    fn the_viewer_needs_ffmpeg_and_goes_through_files_and_albums() {
        let mut app = app();
        press(&mut app, KeyCode::Char('p'));
        assert!(matches!(app.overlay, Overlay::None));
        assert!(app.log.back().unwrap().starts_with("Graphs need FFmpeg"));
        app.env.decoders.ffmpeg = Some("ffmpeg".to_string());
        // The cursor is on Brackish, so it's Brackish's album.
        press(&mut app, KeyCode::Char('p'));
        let at = |app: &App| match &app.overlay {
            Overlay::Graph(graph) => (app.albums[graph.album].title.clone(), graph.at),
            _ => panic!("the viewer isn't open"),
        };
        assert_eq!(at(&app), ("Lowlands".to_string(), 0));
        press(&mut app, KeyCode::Right);
        press(&mut app, KeyCode::Right);
        assert_eq!(
            at(&app),
            ("Lowlands".to_string(), 1),
            "it has only two files"
        );
        press(&mut app, KeyCode::Left);
        assert_eq!(at(&app).1, 0);
        // Down is the next album in the library, and the library's cursor goes with it.
        press(&mut app, KeyCode::Down);
        assert_eq!(at(&app), ("Don't Count on It".to_string(), 0));
        assert_eq!(
            app.current_album()
                .map(|index| app.albums[index].title.as_str()),
            Some("Don't Count on It")
        );
        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Up);
        assert_eq!(at(&app).0, "Lowlands", "it's the first album");
        press(&mut app, KeyCode::Char('b'));
        assert_eq!(
            app.log.back().unwrap(),
            "This terminal can only show graphs in blocks"
        );
        press(&mut app, KeyCode::Char('v'));
        assert!(!app.whole_report);
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.overlay, Overlay::None));
        assert!(!app.done, "q and esc leave the viewer, not the TUI");
    }

    #[test]
    fn a_drawing_comes_back_with_what_was_heard() {
        let mut app = app();
        app.env.decoders.ffmpeg = Some("ffmpeg".to_string());
        press(&mut app, KeyCode::Char('p'));
        let Overlay::Graph(graph) = &app.overlay else {
            panic!()
        };
        let wanted = graph.wanted(How::Blocks {
            columns: 10,
            rows: 4,
        });
        let graphed = graph_view::Graphed {
            wanted: wanted.clone(),
            drawing: Err("can't".to_string()),
            heard: Some(Heard {
                lines: Vec::new(),
                marks: vec!["upsampled"],
            }),
        };
        app.message(Message::Graphed(lowlands(&app), Box::new(graphed)));
        let Overlay::Graph(graph) = &app.overlay else {
            panic!()
        };
        assert!(matches!(graph.drawing(&wanted), Some(Err(_))));
        assert_eq!(
            app.marks(lowlands(&app)),
            Some(("1 upsampled".to_string(), Tone::Changes))
        );
    }

    #[test]
    fn graphs_beside_the_files_are_asked_about_first() {
        let mut app = app();
        press(&mut app, KeyCode::Char('d'));
        assert!(app.log.back().unwrap().starts_with("Graphs need FFmpeg"));
        app.env.decoders.ffmpeg = Some("ffmpeg".to_string());
        press(&mut app, KeyCode::Char('d'));
        assert!(
            matches!(&app.overlay, Overlay::ConfirmGraphs { albums, files: 2 } if albums == &[lowlands(&app)])
        );
        press(&mut app, KeyCode::Char('x'));
        assert!(matches!(app.overlay, Overlay::None));
        assert!(app.job.is_none());
        assert_eq!(app.log.back().unwrap(), "No graphs were drawn");
    }

    #[test]
    fn graphs_drawn_beside_files_are_counted_in_the_log() {
        let mut app = app();
        let index = lowlands(&app);
        app.albums[index].listening = 2;
        let paths: Vec<PathBuf> = app.groups[index]
            .files
            .iter()
            .map(|f| f.identity().path.clone())
            .collect();
        let quiet = || Heard {
            lines: Vec::new(),
            marks: Vec::new(),
        };
        let saved = Some(Ok(PathBuf::from(
            "/m/Brackish/Lowlands/01-spectrograph.png",
        )));
        app.message(Message::Inspected(index, paths[0].clone(), quiet(), saved));
        app.message(Message::Inspected(
            index,
            paths[1].clone(),
            quiet(),
            Some(Err("disk full".to_string())),
        ));
        let log: Vec<&String> = app.log.iter().rev().take(2).collect();
        assert_eq!(
            log[1],
            "No graph for /m/Brackish/Lowlands/02.flac: disk full"
        );
        assert_eq!(
            log[0],
            "Brackish · Lowlands: listened to 2 files: nothing stands out · 1 graph beside the files, 1 got none"
        );
    }

    /// A folder of its own under the system's temporary folder, gone when it's dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Scratch {
            let dir =
                std::env::temp_dir().join(format!("draudio-tui-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A 16-bit stereo WAV at 44.1 kHz of these samples, and its folders.
    fn write_wav(path: &Path, samples: &[i16]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let data: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        let mut bytes = Vec::new();
        bytes.extend(b"RIFF");
        bytes.extend((36 + data.len() as u32).to_le_bytes());
        bytes.extend(b"WAVEfmt ");
        bytes.extend(16u32.to_le_bytes());
        bytes.extend(1u16.to_le_bytes());
        bytes.extend(2u16.to_le_bytes());
        bytes.extend(44_100u32.to_le_bytes());
        bytes.extend((44_100u32 * 4).to_le_bytes());
        bytes.extend(4u16.to_le_bytes());
        bytes.extend(16u16.to_le_bytes());
        bytes.extend(b"data");
        bytes.extend((data.len() as u32).to_le_bytes());
        bytes.extend(&data);
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn compares_the_two_albums_selected_as_draudio_compare_does() {
        let scratch = Scratch::new("compare");
        // Two seconds of noise, and a copy of it in another album.
        let mut seed = 12_345u32;
        let noise: Vec<i16> = (0..2 * 44_100 * 2)
            .map(|_| {
                seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                (seed >> 16) as i16 / 4
            })
            .collect();
        let a = scratch
            .0
            .join("Paper Lanterns/Second Wind/01. Night Train Home.wav");
        let b = scratch
            .0
            .join("Paper Lanterns/Second Wind Again/01 Night Train Home.wav");
        write_wav(&a, &noise);
        write_wav(&b, &noise);
        let mut app = app();
        app.set_library(group_files(vec![
            scanned(a.to_str().unwrap(), "Paper Lanterns", "Second Wind", &[]),
            scanned(
                b.to_str().unwrap(),
                "Paper Lanterns",
                "Second Wind Again",
                &[],
            ),
        ]));

        press(&mut app, KeyCode::Char('C'));
        assert!(app.job.is_none());
        assert!(
            app.log
                .iter()
                .any(|line| line == "Select two albums with space to compare them")
        );
        press(&mut app, KeyCode::Char('a'));
        press(&mut app, KeyCode::Char('C'));
        assert!(matches!(
            app.job,
            Some(Job {
                kind: JobKind::Compare,
                ..
            })
        ));
        assert!(matches!(&app.overlay, Overlay::Compare(screen) if screen.result.is_none()));
        // Its screen can be closed while it reads, and nothing else starts.
        press(&mut app, KeyCode::Esc);
        assert!(matches!(app.overlay, Overlay::None));
        press(&mut app, KeyCode::Char('i'));
        assert_eq!(
            app.log.back().unwrap(),
            "Albums are already being worked on"
        );
        // The report opens by itself when it's done.

        until(&mut app, |app| app.job.is_none());
        let Overlay::Compare(screen) = &app.overlay else {
            panic!("no report: {:?}", app.log);
        };
        let result = screen.result.as_ref().unwrap();
        assert_eq!(result.code, 0, "{:?}", result.lines);
        // A is the album the library lists first.
        assert!(screen.a.ends_with("Second Wind"), "{}", screen.a);
        let printed = |line: &str| result.lines.iter().any(|said| said.starts_with(line));
        assert!(printed("A: "), "{:?}", result.lines);
        assert!(printed("Bit for bit:"), "{:?}", result.lines);
        assert!(
            app.log.iter().any(|line| line.ends_with(
                "Second Wind Again: Bit for bit: every file of A is a \
                                            file of B, sample for sample, and B has nothing more"
            )),
            "{:?}",
            app.log
        );
        assert!(result.whole.len() > result.lines.len());
    }

    /// Hands the app what its workers have said, until `done` or ten seconds.
    fn until(app: &mut App, done: impl Fn(&App) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        while !done(app) && Instant::now() < end {
            if let Ok(message) = app.receiver.recv_timeout(Duration::from_millis(20)) {
                app.message(message);
            }
        }
        assert!(done(app), "{:?}", app.log);
    }

    const RSGAIN: &str = "rsgain 3.8";

    /// A record in `dir` of a run under `settings` that finished an album of `files`, written with
    /// one gain tag each.
    fn finished_run(dir: &Path, settings: &Settings, files: &[&Path]) -> PathBuf {
        use draudio::record::{Ending, Outcome};
        use draudio::tags::Change;
        let basis = Basis::new(RSGAIN, settings).unwrap();
        let record = RunRecord::create(dir, &basis, &[dir.to_path_buf()]).unwrap();
        let change = [Change {
            name: "replaygain_track_gain",
            old: None,
            new: Some("-6.54 dB".to_string()),
        }];
        let label = files[0].parent().unwrap();
        record
            .writing(label, files.iter().map(|path| (*path, &change[..])))
            .unwrap();
        let endings = files.iter().map(|path| Ending {
            path,
            outcome: Outcome::Written,
            error: None,
            damaged: None,
            links: None,
            left: None,
        });
        record.finished(label, endings).unwrap();
        record.path().to_path_buf()
    }

    #[test]
    fn r_selects_the_albums_no_earlier_run_finished_as_resume_measures_them() {
        let scratch = Scratch::new("resume");
        let music = scratch.0.join("music");
        let records = scratch.0.join("runs");
        let paths: Vec<PathBuf> = [
            "Lowlands/01.flac",
            "Lowlands/02.flac",
            "Spare Parts/01.flac",
        ]
        .iter()
        .map(|name| music.join(name))
        .collect();
        for path in &paths {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"not really audio").unwrap();
        }
        let both: Vec<&Path> = paths[..2].iter().map(PathBuf::as_path).collect();
        finished_run(&records, &Settings::default(), &both);

        let mut app = app();
        app.env.rsgain = Ok(RSGAIN.to_string());
        app.records = Some(records.clone());
        let file = |at: usize, album: &str, tags: &[(&str, &str)]| {
            scanned(paths[at].to_str().unwrap(), "Brackish", album, tags)
        };
        app.set_library(group_files(vec![
            file(0, "Lowlands", ALL),
            file(1, "Lowlands", ALL),
            file(2, "Spare Parts", &[]),
        ]));
        until(&mut app, |app| app.finished_known);
        let lowlands = (0..2).find(|&i| app.albums[i].title == "Lowlands").unwrap();
        let spare = 1 - lowlands;
        assert!(app.albums[lowlands].finished);
        assert!(!app.albums[spare].finished);
        assert_eq!(app.status(lowlands).0, "finished by an earlier run");
        assert_eq!(app.status(spare).0, "no gain tags");

        press(&mut app, KeyCode::Char('r'));
        assert!(app.albums[spare].selected);
        assert!(!app.albums[lowlands].selected);
        assert!(
            app.log.back().unwrap().contains("1 album finished"),
            "{:?}",
            app.log
        );

        // Other settings, and it isn't finished under them.
        app.env.settings.target_loudness = -23.0;
        app.ask_finished();
        until(&mut app, |app| app.finished_known);
        assert!(!app.albums[lowlands].finished, "other settings");
        app.env.settings.target_loudness = Settings::default().target_loudness;
        app.ask_finished();
        until(&mut app, |app| app.finished_known);
        assert!(app.albums[lowlands].finished, "the same again");
        // Nor once anything has changed a file.
        let file = std::fs::OpenOptions::new()
            .append(true)
            .open(&paths[0])
            .unwrap();
        file.set_modified(std::time::SystemTime::UNIX_EPOCH)
            .unwrap();
        app.ask_finished();
        until(&mut app, |app| app.finished_known);
        assert!(!app.albums[lowlands].finished, "changed since");

        // An answer to an older question, about albums grouped another way, is passed over.
        app.finished_known = false;
        app.message(Message::Finished(app.finished_asked - 1, vec![true, true]));
        assert!(!app.finished_known);
        assert!(!app.albums[spare].finished);
    }

    #[test]
    fn r_says_why_it_cant_tell_without_rsgain() {
        let mut app = app();
        press(&mut app, KeyCode::Char('r'));
        assert!(
            app.log.back().unwrap().contains("rsgain can't be used"),
            "{:?}",
            app.log
        );
        assert_eq!(app.selected_count(), 0);
    }

    #[test]
    fn u_lists_the_runs_and_asks_before_undoing_one() {
        let scratch = Scratch::new("runs");
        let records = scratch.0.join("runs");
        let music = scratch.0.join("music");
        std::fs::create_dir_all(&music).unwrap();
        let file = music.join("01.flac");
        std::fs::write(&file, b"not really audio").unwrap();
        let wrote = finished_run(&records, &Settings::default(), &[&file]);
        // One that wrote nothing, which comes after.
        let basis = Basis::new(RSGAIN, &Settings::default()).unwrap();
        let nothing = RunRecord::create(&records, &basis, std::slice::from_ref(&music)).unwrap();

        let mut app = app();
        app.records = Some(records.clone());
        press(&mut app, KeyCode::Char('u'));
        until(&mut app, |app| matches!(app.overlay, Overlay::Runs(_)));
        let Overlay::Runs(screen) = &app.overlay else {
            unreachable!()
        };
        let names: Vec<&Path> = screen.runs.iter().map(|run| run.path.as_path()).collect();
        assert_eq!(names, [nothing.path(), wrote.as_path()], "newest first");
        assert_eq!(screen.cursor, 1, "on the one undo would pick");
        assert_eq!(screen.runs[1].files, 1);
        assert!(
            screen.runs[1]
                .what
                .starts_with("1 files written in 1 albums")
        );

        press(&mut app, KeyCode::Up);
        press(&mut app, KeyCode::Enter);
        let Overlay::Runs(screen) = &app.overlay else {
            panic!("it stays")
        };
        assert!(screen.message.as_deref().unwrap().contains("wrote nothing"));
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Enter);
        assert!(matches!(&app.overlay, Overlay::ConfirmUndo(run) if run.path == wrote));
        press(&mut app, KeyCode::Char('n'));
        assert!(matches!(app.overlay, Overlay::None));
        assert_eq!(app.log.back().unwrap(), "Nothing was put back");
        assert!(app.job.is_none());
    }

    #[test]
    fn a_run_of_cue_medic_or_one_while_albums_are_worked_on_isnt_undone_here() {
        let run = Run {
            path: PathBuf::from("/runs/a.jsonl"),
            name: "a.jsonl".to_string(),
            started: String::new(),
            what: String::new(),
            undone_by: Vec::new(),
            undoes: None,
            files: 3,
            albums: 1,
            medic: false,
        };
        assert_eq!(why_not_undo(false, &run), None);
        assert!(
            why_not_undo(true, &run)
                .unwrap()
                .contains("once they're done")
        );
        let medic = Run {
            medic: true,
            ..run.clone()
        };
        assert!(
            why_not_undo(false, &medic)
                .unwrap()
                .contains("`draudio undo a.jsonl`")
        );
        let nothing = Run { files: 0, ..run };
        assert!(
            why_not_undo(false, &nothing)
                .unwrap()
                .contains("nothing to put back")
        );
    }

    #[test]
    fn what_an_undo_puts_back_is_read_again_and_calculated_afresh() {
        use draudio::undo::{FileUndo, Undone};
        let mut app = app();
        let index = (0..app.albums.len())
            .find(|&i| app.albums[i].title == "Lowlands")
            .unwrap();
        app.albums[index].stage = Stage::Failed("whatever it was".to_string());
        let path = app.groups[index].files[0].identity().path.clone();
        app.job = Some(Job {
            kind: JobKind::Undo,
            total: 1,
            done: 0,
            started: Instant::now(),
            running: vec![0],
            stop: Arc::new(AtomicBool::new(false)),
            workers: 1,
            calculating: None,
            saving: None,
            listening: None,
            saved: (0, 0),
            undo: Some(Box::new(UndoJob {
                run: Run {
                    path: PathBuf::from("/runs/a.jsonl"),
                    name: "a.jsonl".to_string(),
                    started: String::new(),
                    what: String::new(),
                    undone_by: Vec::new(),
                    undoes: None,
                    files: 1,
                    albums: 1,
                    medic: false,
                },
                albums: vec!["/m/Brackish/Lowlands".to_string()],
                record: Some(PathBuf::from("/runs/b.jsonl")),
                totals: UndoTotals::default(),
                places: None,
            })),
        });
        let undone = AlbumUndo {
            label: "/m/Brackish/Lowlands".to_string(),
            files: vec![FileUndo {
                path: path.clone(),
                undone: Undone::PutBack(Vec::new()),
                kept: Vec::new(),
                first_only: false,
                proved: false,
                unproved: false,
                links: None,
            }],
            unrecorded: None,
            heal_reports: Vec::new(),
        };
        let fresh = scanned(path.to_str().unwrap(), "Brackish", "Lowlands", &ALL[..1]);
        app.undid(0, undone, vec![fresh]);
        assert!(matches!(app.albums[index].stage, Stage::Idle));
        assert_eq!(app.albums[index].tags, TagState::Partial);
        assert_eq!(app.groups[index].files[0].stored().len(), 1);
        assert!(
            app.log
                .iter()
                .any(|line| line.ends_with("Lowlands: 1 files, 1 put back")),
            "{:?}",
            app.log
        );
        app.finish_job();
        assert!(
            app.log.iter().any(|line| line.contains("Put back 1 files")),
            "{:?}",
            app.log
        );
    }

    #[test]
    fn a_save_that_wrote_nothing_is_up_to_date_and_says_nothing_of_its_own() {
        use draudio::scan::FileReport;
        use draudio::settings::HardLinks;
        let mut app = app();
        let index = (0..app.albums.len())
            .find(|&i| app.albums[i].title == "Lowlands")
            .unwrap();
        let files = app.groups[index].files.iter().map(|file| FileReport {
            path: file.identity().path.clone(),
            changes: Vec::new(),
            problems: Vec::new(),
            findings: Vec::new(),
            error: None,
            proved: false,
            undone: false,
            unfinished: false,
            left: None,
            links: None,
            read_only: false,
            examined: None,
            graph: None,
        });
        let report = AlbumReport {
            label: app.albums[index].folder.clone(),
            standalone: false,
            disc: None,
            album_gain: None,
            files: files.collect(),
            error: None,
            unrecorded: None,
            hard_links: HardLinks::Leave,
            heal_reports: Vec::new(),
        };
        let lines = app.log.len();
        // Read again after it was saved: the tags it already had.
        let fresh = app.groups[index]
            .files
            .iter()
            .map(|file| {
                scanned(
                    file.identity().path.to_str().unwrap(),
                    "Brackish",
                    "Lowlands",
                    ALL,
                )
            })
            .collect();
        app.message(Message::Saved(index, Box::new(report), fresh));
        assert_eq!(app.status(index).0, "up to date");
        assert_eq!(app.log.len(), lines);
        assert_eq!(app.albums[index].tags, TagState::Present);
        assert_eq!(app.groups[index].files[1].stored().len(), 4);
    }

    #[test]
    fn q_quits_when_nothing_is_running() {
        let mut app = app();
        press(&mut app, KeyCode::Char('?'));
        assert!(matches!(app.overlay, Overlay::Help));
        press(&mut app, KeyCode::Char('x'));
        assert!(matches!(app.overlay, Overlay::None));
        press(&mut app, KeyCode::Char('q'));
        assert!(app.done);
    }
}
