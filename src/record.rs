//! The record of a run, kept for good in `~/.local/state/draudio/runs`, one file per run.
//!
//! The journal covers a write that goes wrong, and its entries go as soon as a write is proved.
//! This covers one that went right: it says what every changed tag held before, and which albums
//! finished, so that a stopped run can pick up where it left off (`docs/SPEC.md` §6).
//!
//! Each line is one JSON object, on disk before the run goes on, so a crash can only cut short the
//! line it interrupted. A file's old values are saved before the file is touched.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{self, Path, PathBuf};
use std::sync::Mutex;
use std::time::SystemTime;

use serde::{Deserialize, Serialize};

use crate::attributes::Links;
use crate::journal;
use crate::scan::Left;
use crate::settings::Settings;
use crate::tags::Change;
use crate::text;
use crate::xdg;

/// Goes up if a line changes meaning, so that `--resume` can't misread an older record.
const FORMAT: u32 = 1;

/// ~/.local/state/draudio/runs
pub fn default_dir() -> Option<PathBuf> {
    Some(journal::state_dir()?.join("runs"))
}

/// What an album's tags depend on, besides its audio. An album only counts as finished for a run
/// with the same basis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Basis {
    draudio: String,
    rsgain: String,
    settings: String,
    /// The `flac` a CUE Medic run encoded with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    flac: Option<String>,
}

impl Basis {
    pub fn new(rsgain: &str, settings: &Settings) -> io::Result<Basis> {
        Ok(Basis {
            draudio: env!("CARGO_PKG_VERSION").to_string(),
            rsgain: rsgain.to_string(),
            settings: settings.fingerprint()?,
            flac: None,
        })
    }

    /// A CUE Medic run's: no rsgain, and the `flac` that encoded its tracks.
    pub fn for_medic(flac: &str, settings: &Settings) -> io::Result<Basis> {
        Ok(Basis {
            flac: Some(flac.to_string()),
            ..Basis::new("", settings)?
        })
    }
}

/// How a CUE Medic swap ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CutOutcome {
    Done,
    Failed,
    /// An undo that couldn't put the album back, which a later undo tries again.
    Left,
}

/// A CUE Medic swap as a past run's record has it.
pub struct PastSwap {
    pub album: PathBuf,
    pub swap: crate::medic::SwapRecord,
    pub done: bool,
    /// False if the record never says how it ended: the run stopped before it could, and the swap
    /// may or may not have been made, as a crash's recovery decided.
    pub ended: bool,
}

/// How a file looked when its album finished, to tell if anything has changed it since.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Stamp {
    size: u64,
    mtime: i64,
    mtime_ns: i64,
}

impl Stamp {
    fn of(path: &Path) -> io::Result<Stamp> {
        let metadata = fs::metadata(path)?;
        Ok(Stamp {
            size: metadata.len(),
            mtime: metadata.mtime(),
            mtime_ns: metadata.mtime_nsec(),
        })
    }
}

/// How a file ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Written,
    Unchanged,
    Failed,
    /// Left alone, for the reason its `left` gives. Records from before that was kept only left
    /// files alone for damaged audio.
    Skipped,
}

#[derive(Debug, Serialize, Deserialize)]
struct TagChange {
    tag: String,
    old: Option<String>,
    new: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PlannedFile {
    path: String,
    /// The path's bytes as hex, if it isn't text, so that `undo` finds exactly that file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw: Option<String>,
    changes: Vec<TagChange>,
}

#[derive(Debug, Serialize, Deserialize)]
struct FinishedFile {
    path: String,
    outcome: Outcome,
    #[serde(skip_serializing_if = "Option::is_none")]
    stamp: Option<Stamp>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    /// What's wrong with its audio, if anything, whatever was done with it.
    #[serde(skip_serializing_if = "Option::is_none")]
    damaged: Option<String>,
    /// Its names, if it had more than one as it was written, or as it was planned if it wasn't.
    /// Written, with `hard_links` at "split", the other names keep the old file, which is still
    /// this inode on this device, so `find MOUNT -xdev -inum INODE` lists them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    links: Option<Links>,
    /// Why it was left alone, if it was: `damage`, `links` or `read-only`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    left: Option<Left>,
}

/// How one file ended, for `RunRecord::finished`.
pub struct Ending<'a> {
    pub path: &'a Path,
    pub outcome: Outcome,
    pub error: Option<&'a str>,
    pub damaged: Option<String>,
    pub links: Option<Links>,
    pub left: Option<Left>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Line {
    Run {
        format: u32,
        started: String,
        basis: Basis,
        paths: Vec<String>,
        /// The record an undo puts back, by its file name.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        undoes: Option<String>,
    },
    /// The album's files are about to be written. Without a `finished` after it, the writes may or
    /// may not have happened.
    Writing {
        album: String,
        files: Vec<PlannedFile>,
    },
    Finished {
        album: String,
        at: String,
        files: Vec<FinishedFile>,
    },
    /// The album couldn't be measured, so nothing happened to it.
    Failed { album: String, error: String },
    /// CUE Medic is about to swap an album's old audio for new. Without a `cut` after it, the swap
    /// may or may not have happened.
    Cutting {
        album: RecordedPath,
        swap: crate::medic::SwapRecord,
    },
    Cut {
        album: RecordedPath,
        at: String,
        outcome: CutOutcome,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
}

fn now() -> String {
    humantime::format_rfc3339_seconds(SystemTime::now()).to_string()
}

/// Named after the time, so that records sort oldest first.
fn new_name() -> String {
    format!("{}-{}.jsonl", now().replace(':', "-"), std::process::id())
}

/// The path as a record holds it. None if it isn't text, and so couldn't be told from a similar one.
fn key_of(path: &Path) -> Option<String> {
    path::absolute(path).ok()?.to_str().map(str::to_string)
}

fn shown(path: &Path) -> String {
    key_of(path).unwrap_or_else(|| text::shown(path))
}

/// A path that isn't text, as hex: what `shown` makes of it can't be turned back.
fn raw_of(path: &Path) -> Option<String> {
    if key_of(path).is_some() {
        return None;
    }
    let path = path::absolute(path).ok()?;
    Some(
        path.as_os_str()
            .as_bytes()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect(),
    )
}

fn from_raw(raw: &str) -> Option<PathBuf> {
    let bytes = (0..raw.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(raw.get(at..at + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    Some(PathBuf::from(OsString::from_vec(bytes)))
}

/// A path as a record or a journal entry keeps it: as text if it is text, and otherwise as hex, with
/// what it looks like beside it, since what's shown of it can't be turned back.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct RecordedPath(pub PathBuf);

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum PathRepr {
    Text(String),
    Raw { raw: String, shown: String },
}

impl Serialize for RecordedPath {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let repr = match self.0.to_str() {
            Some(text) => PathRepr::Text(text.to_string()),
            None => PathRepr::Raw {
                raw: self
                    .0
                    .as_os_str()
                    .as_bytes()
                    .iter()
                    .map(|byte| format!("{byte:02x}"))
                    .collect(),
                shown: text::shown(&self.0),
            },
        };
        repr.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for RecordedPath {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        match PathRepr::deserialize(deserializer)? {
            PathRepr::Text(text) => Ok(RecordedPath(PathBuf::from(text))),
            PathRepr::Raw { raw, .. } => from_raw(&raw)
                .map(RecordedPath)
                .ok_or_else(|| serde::de::Error::custom("a raw path that isn't hex")),
        }
    }
}

impl From<&Path> for RecordedPath {
    fn from(path: &Path) -> RecordedPath {
        RecordedPath(path.to_path_buf())
    }
}

/// This run's record, open for adding to.
pub struct RunRecord {
    path: PathBuf,
    file: Mutex<File>,
}

impl RunRecord {
    /// Starts a new record in `dir`, named after the time so that records sort oldest first.
    pub fn create(dir: &Path, basis: &Basis, paths: &[PathBuf]) -> io::Result<RunRecord> {
        Self::create_fresh(dir, basis, paths, None)
    }

    /// Starts the record of an undo, which names the run it puts back.
    pub fn create_undo(dir: &Path, basis: &Basis, of: &Past) -> io::Result<RunRecord> {
        let paths = std::slice::from_ref(&of.path);
        Self::create_fresh(dir, basis, paths, Some(of.name()))
    }

    /// A record named after now. One process can start two in a second, as CUE Medic does with
    /// the scan after it, so a name that's taken waits for the next second, which keeps the
    /// records in the order they started.
    fn create_fresh(
        dir: &Path,
        basis: &Basis,
        paths: &[PathBuf],
        undoes: Option<String>,
    ) -> io::Result<RunRecord> {
        for _ in 0..30 {
            match Self::create_named(dir, &new_name(), basis, paths, undoes.clone()) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                }
                other => return other,
            }
        }
        Self::create_named(dir, &new_name(), basis, paths, undoes)
    }

    fn create_named(
        dir: &Path,
        name: &str,
        basis: &Basis,
        paths: &[PathBuf],
        undoes: Option<String>,
    ) -> io::Result<RunRecord> {
        xdg::create_dir(dir)?;
        let path = dir.join(name);
        let file = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(&path)?;
        File::open(dir)?.sync_all()?;
        let record = RunRecord {
            path,
            file: Mutex::new(file),
        };
        record.add(&Line::Run {
            format: FORMAT,
            started: now(),
            basis: basis.clone(),
            paths: paths.iter().map(|path| shown(path)).collect(),
            undoes,
        })?;
        Ok(record)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn add(&self, line: &Line) -> io::Result<()> {
        let mut text = serde_json::to_vec(line)?;
        text.push(b'\n');
        let mut file = self.file.lock().unwrap();
        file.write_all(&text)?;
        file.sync_data()
    }

    /// Saves what's about to change in an album's files, old values included.
    pub fn writing<'a>(
        &self,
        album: &Path,
        files: impl Iterator<Item = (&'a Path, &'a [Change])>,
    ) -> io::Result<()> {
        let files: Vec<_> = files
            .map(|(path, changes)| PlannedFile {
                path: shown(path),
                raw: raw_of(path),
                changes: changes
                    .iter()
                    .map(|change| TagChange {
                        tag: change.name.to_string(),
                        old: change.old.as_deref().map(text::without_boxes),
                        new: change.new.clone(),
                    })
                    .collect(),
            })
            .collect();
        if files.is_empty() {
            return Ok(());
        }
        self.add(&Line::Writing {
            album: shown(album),
            files,
        })
    }

    /// Saves how an album's files ended, as they stand now.
    pub fn finished<'a>(
        &self,
        album: &Path,
        files: impl Iterator<Item = Ending<'a>>,
    ) -> io::Result<()> {
        let files = files
            .map(|ending| {
                let path = ending.path;
                // Making a file writable leaves its size and time as they were, so a stamp
                // wouldn't see it. With none, `--resume` tries a read-only file's album again.
                let stamped =
                    ending.outcome != Outcome::Failed && ending.left != Some(Left::ReadOnly);
                let stamp = stamped.then(|| Stamp::of(path));
                let (outcome, stamp, error) = match stamp {
                    Some(Ok(stamp)) => (ending.outcome, Some(stamp), None),
                    Some(Err(error)) => (Outcome::Failed, None, Some(error.to_string())),
                    None => (ending.outcome, None, ending.error.map(text::without_boxes)),
                };
                FinishedFile {
                    path: shown(path),
                    outcome,
                    stamp,
                    error,
                    damaged: ending.damaged.as_deref().map(text::without_boxes),
                    links: ending.links,
                    left: ending.left,
                }
            })
            .collect();
        self.add(&Line::Finished {
            album: shown(album),
            at: now(),
            files,
        })
    }

    /// Saves the swap CUE Medic is about to make in an album, before it's made.
    pub fn cutting(&self, album: &Path, swap: &crate::medic::SwapRecord) -> io::Result<()> {
        self.add(&Line::Cutting {
            album: album.into(),
            swap: swap.clone(),
        })
    }

    /// How a swap ended, or why an undo left an album alone.
    pub fn cut(&self, album: &Path, outcome: CutOutcome, error: Option<&str>) -> io::Result<()> {
        self.add(&Line::Cut {
            album: album.into(),
            at: now(),
            outcome,
            error: error.map(text::without_boxes),
        })
    }

    pub fn failed(&self, album: &Path, error: &str) -> io::Result<()> {
        self.add(&Line::Failed {
            album: shown(album),
            error: text::without_boxes(error),
        })
    }
}

struct Done {
    basis: usize,
    album: usize,
    tracks: usize,
    stamp: Stamp,
}

/// Every record in `dir`, oldest first. No folder just means no records.
fn records_in(dir: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut names = entries
        .map(|entry| Ok(entry?.path()))
        .collect::<io::Result<Vec<_>>>()?;
    names.retain(|name| name.extension().is_some_and(|kind| kind == "jsonl"));
    names.sort();
    Ok(names)
}

/// A run as its record tells it, for putting back what it changed.
pub struct Past {
    pub path: PathBuf,
    pub started: String,
    /// The paths the run was given.
    pub paths: Vec<String>,
    /// The record this run undid, if it was an undo.
    pub undoes: Option<String>,
    /// What was about to change in each album, old values included.
    pub albums: Vec<PastAlbum>,
    /// How many files finished written.
    pub written: usize,
    /// How many files it left alone, as an undo does when `hard_links` leaves an album's files,
    /// or albums, for an undo of CUE Medic.
    pub left: usize,
    /// What CUE Medic swapped, album by album.
    pub swaps: Vec<PastSwap>,
}

pub struct PastAlbum {
    pub label: String,
    pub files: Vec<PastFile>,
}

pub struct PastFile {
    pub path: PathBuf,
    pub changes: Vec<PastChange>,
}

/// One change as the record holds it: a tag's name from `RG_TAGS`, or the name of a change that
/// isn't a value, like an upgrade to ID3v2.4.
pub struct PastChange {
    pub tag: String,
    pub old: Option<String>,
    pub new: Option<String>,
}

impl From<PlannedFile> for PastFile {
    fn from(file: PlannedFile) -> PastFile {
        let path = file.raw.as_deref().and_then(from_raw);
        PastFile {
            path: path.unwrap_or_else(|| PathBuf::from(file.path)),
            changes: file
                .changes
                .into_iter()
                .map(|change| PastChange {
                    tag: change.tag,
                    old: change.old,
                    new: change.new,
                })
                .collect(),
        }
    }
}

impl Past {
    /// The record's file name, which is how an undo names the run it put back.
    pub fn name(&self) -> String {
        let name = self.path.file_name().unwrap_or_default();
        name.to_string_lossy().into_owned()
    }

    /// Reads a record. A line a crash cut short is passed over, as `--resume` does.
    pub fn read(path: &Path) -> io::Result<Past> {
        let mut past = Past {
            path: path.to_path_buf(),
            started: String::new(),
            paths: Vec::new(),
            undoes: None,
            albums: Vec::new(),
            written: 0,
            left: 0,
            swaps: Vec::new(),
        };
        for line in fs::read(path)?.split(|&byte| byte == b'\n') {
            let Ok(line) = serde_json::from_slice::<Line>(line) else {
                continue;
            };
            match line {
                Line::Run {
                    started,
                    paths,
                    undoes,
                    ..
                } => {
                    past.started = started;
                    past.paths = paths;
                    past.undoes = undoes;
                }
                Line::Writing { album, files } => past.albums.push(PastAlbum {
                    label: album,
                    files: files.into_iter().map(PastFile::from).collect(),
                }),
                Line::Finished { files, .. } => {
                    let written = files.iter().filter(|file| file.outcome == Outcome::Written);
                    past.written += written.count();
                    let left = files.iter().filter(|file| file.outcome == Outcome::Skipped);
                    past.left += left.count();
                }
                Line::Failed { .. } => {}
                Line::Cutting { album, swap } => past.swaps.push(PastSwap {
                    album: album.0,
                    swap,
                    done: false,
                    ended: false,
                }),
                Line::Cut { album, outcome, .. } => {
                    let swap = past
                        .swaps
                        .iter_mut()
                        .rev()
                        .find(|swap| swap.album == album.0 && !swap.ended);
                    match outcome {
                        CutOutcome::Done => {
                            if let Some(swap) = swap {
                                swap.done = true;
                                swap.ended = true;
                            }
                        }
                        CutOutcome::Left => past.left += 1,
                        CutOutcome::Failed => {
                            if let Some(swap) = swap {
                                swap.ended = true;
                            }
                        }
                    }
                }
            }
        }
        Ok(past)
    }
}

/// Every run on record in `dir`, oldest first.
pub fn runs(dir: &Path) -> io::Result<Vec<Past>> {
    records_in(dir)?
        .iter()
        .map(|path| Past::read(path))
        .collect()
}

/// What earlier runs finished. The latest word on a file is the one that counts, so a later run
/// that started writing it and never finished rules out an older finish.
#[derive(Default)]
pub struct Earlier {
    bases: Vec<Basis>,
    albums: usize,
    files: HashMap<String, Option<Done>>,
}

impl Earlier {
    /// Reads every record in `dir`, oldest first. No records just means nothing's finished.
    pub fn load(dir: &Path) -> io::Result<Earlier> {
        let mut earlier = Earlier::default();
        for name in records_in(dir)? {
            earlier.read(&fs::read(name)?);
        }
        Ok(earlier)
    }

    fn read(&mut self, text: &[u8]) {
        let mut basis = None;
        for line in text.split(|&byte| byte == b'\n') {
            // Anything else is the line a crash cut short, which leaves its album unfinished.
            let Ok(line) = serde_json::from_slice::<Line>(line) else {
                continue;
            };
            match line {
                Line::Run {
                    format,
                    basis: new,
                    undoes,
                    ..
                } => {
                    // An undo's finishes put old values back, so none counts as an album done.
                    basis = (format == FORMAT && undoes.is_none()).then_some(self.bases.len());
                    self.bases.push(new);
                }
                Line::Writing { files, .. } => {
                    for file in files {
                        self.files.insert(file.path, None);
                    }
                }
                Line::Finished { files, .. } => {
                    let Some(basis) = basis else { continue };
                    self.albums += 1;
                    let album = self.albums;
                    let tracks = files.len();
                    for file in files {
                        let stamp = file.stamp.filter(|_| file.outcome != Outcome::Failed);
                        let done = stamp.map(|stamp| Done {
                            basis,
                            album,
                            tracks,
                            stamp,
                        });
                        self.files.insert(file.path, done);
                    }
                }
                Line::Failed { .. } | Line::Cutting { .. } | Line::Cut { .. } => {}
            }
        }
    }

    /// True if these are exactly the files of an album that finished under `basis`, and each is
    /// as that run left it.
    pub fn finished(&self, basis: &Basis, paths: &[&Path]) -> bool {
        let mut album = None;
        !paths.is_empty()
            && paths.iter().all(|path| {
                let Some(Some(done)) = key_of(path).and_then(|key| self.files.get(&key)) else {
                    return false;
                };
                self.bases[done.basis] == *basis
                    && done.tracks == paths.len()
                    && *album.get_or_insert(done.album) == done.album
                    && Stamp::of(path).is_ok_and(|stamp| stamp == done.stamp)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::time::Duration;

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("draudio-record-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }

        fn song(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            fs::write(&path, b"audio").unwrap();
            path
        }

        fn runs(&self) -> PathBuf {
            self.0.join("runs")
        }

        fn record(&self, name: &str, basis: &Basis) -> RunRecord {
            let paths = std::slice::from_ref(&self.0);
            RunRecord::create_named(&self.runs(), name, basis, paths, None).unwrap()
        }

        fn earlier(&self) -> Earlier {
            Earlier::load(&self.runs()).unwrap()
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn basis() -> Basis {
        Basis::new("rsgain 3.8", &Settings::default()).unwrap()
    }

    fn change() -> Change {
        Change {
            name: "replaygain_track_gain",
            old: Some("-15.201426".to_string()),
            new: Some("-10.20 dB".to_string()),
        }
    }

    fn lines(path: &Path) -> Vec<serde_json::Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    fn ending<'a>(path: &'a Path, outcome: Outcome, error: Option<&'a str>) -> Ending<'a> {
        Ending {
            path,
            outcome,
            error,
            damaged: None,
            links: None,
            left: None,
        }
    }

    /// Finishes an album with every file as `outcome`.
    fn finish(record: &RunRecord, songs: &[&Path], outcome: Outcome) {
        let files = songs.iter().map(|song| ending(song, outcome, None));
        record.finished(Path::new("album"), files).unwrap();
    }

    fn plan(record: &RunRecord, song: &Path, changes: &[Change]) {
        let files = std::iter::once((song, changes));
        record.writing(Path::new("album"), files).unwrap();
    }

    #[test]
    fn two_records_started_in_one_second_both_start_in_order() {
        let dir = std::env::temp_dir().join(format!("draudio-record-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let basis = Basis::new("rsgain 3.8", &Settings::default()).unwrap();
        let first = RunRecord::create(&dir, &basis, &[]).unwrap();
        let second = RunRecord::create(&dir, &basis, &[]).unwrap();
        assert!(first.path() < second.path());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn old_values_are_on_disk_before_the_write() {
        let temp = Temp::new("old");
        let song = temp.song("a.flac");
        let record = temp.record("1.jsonl", &basis());
        plan(&record, &song, &[change()]);

        let lines = lines(record.path());
        assert_eq!(lines[0]["type"], "run");
        assert_eq!(lines[0]["format"], FORMAT);
        assert_eq!(lines[1]["type"], "writing");
        let file = &lines[1]["files"][0];
        assert_eq!(file["path"], song.to_str().unwrap());
        assert_eq!(file["changes"][0]["tag"], "replaygain_track_gain");
        assert_eq!(file["changes"][0]["old"], "-15.201426");
        assert_eq!(file["changes"][0]["new"], "-10.20 dB");
    }

    #[test]
    fn a_tag_that_is_new_has_no_old_value() {
        let temp = Temp::new("new");
        let song = temp.song("a.flac");
        let record = temp.record("1.jsonl", &basis());
        let added = Change {
            old: None,
            ..change()
        };
        plan(&record, &song, &[added]);
        assert!(lines(record.path())[1]["files"][0]["changes"][0]["old"].is_null());
    }

    #[test]
    fn an_album_with_nothing_to_write_adds_no_line() {
        let temp = Temp::new("nothing");
        let record = temp.record("1.jsonl", &basis());
        record
            .writing(Path::new("album"), std::iter::empty())
            .unwrap();
        assert_eq!(lines(record.path()).len(), 1);
    }

    #[test]
    fn a_finished_album_counts() {
        let temp = Temp::new("finished");
        let (one, two) = (temp.song("a.flac"), temp.song("b.flac"));
        let record = temp.record("1.jsonl", &basis());
        plan(&record, &one, &[change()]);
        finish(&record, &[&one, &two], Outcome::Written);
        assert!(temp.earlier().finished(&basis(), &[&one, &two]));
        assert!(temp.earlier().finished(&basis(), &[&two, &one]));
    }

    #[test]
    fn an_album_with_nothing_to_change_counts_too() {
        let temp = Temp::new("unchanged");
        let song = temp.song("a.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&song],
            Outcome::Unchanged,
        );
        assert!(temp.earlier().finished(&basis(), &[&song]));
    }

    #[test]
    fn no_records_means_nothing_is_finished() {
        let temp = Temp::new("none");
        let song = temp.song("a.flac");
        assert!(!temp.earlier().finished(&basis(), &[&song]));
        assert!(!temp.earlier().finished(&basis(), &[]));
    }

    #[test]
    fn a_crash_before_the_end_of_the_album_leaves_it_unfinished() {
        let temp = Temp::new("crash");
        let song = temp.song("a.flac");
        plan(&temp.record("1.jsonl", &basis()), &song, &[change()]);
        assert!(!temp.earlier().finished(&basis(), &[&song]));
    }

    #[test]
    fn one_failed_file_leaves_the_album_unfinished() {
        let temp = Temp::new("failed");
        let (one, two) = (temp.song("a.flac"), temp.song("b.flac"));
        let record = temp.record("1.jsonl", &basis());
        let files = [
            ending(&one, Outcome::Written, None),
            ending(&two, Outcome::Failed, Some("put back")),
        ];
        record
            .finished(Path::new("album"), files.into_iter())
            .unwrap();

        let lines = lines(record.path());
        assert_eq!(lines[1]["files"][1]["error"], "put back");
        assert!(lines[1]["files"][1].get("stamp").is_none());
        assert!(!temp.earlier().finished(&basis(), &[&one, &two]));
    }

    #[test]
    fn a_record_reads_back_as_what_was_planned() {
        let temp = Temp::new("past");
        let song = temp.song("a.flac");
        let record = temp.record("1.jsonl", &basis());
        plan(&record, &song, &[change()]);
        finish(&record, &[&song], Outcome::Written);
        let past = Past::read(record.path()).unwrap();
        assert_eq!(past.name(), "1.jsonl");
        assert_eq!(past.undoes, None);
        assert_eq!(past.written, 1);
        let file = &past.albums[0].files[0];
        assert_eq!(file.path, path::absolute(&song).unwrap());
        assert_eq!(file.changes[0].tag, "replaygain_track_gain");
        assert_eq!(file.changes[0].old.as_deref(), Some("-15.201426"));
        assert_eq!(file.changes[0].new.as_deref(), Some("-10.20 dB"));
    }

    #[test]
    fn a_name_that_isnt_text_comes_back_exactly() {
        let temp = Temp::new("raw");
        let song = temp.0.join(OsStr::from_bytes(b"caf\xe9 \\xe9.flac"));
        fs::write(&song, b"audio").unwrap();
        let record = temp.record("1.jsonl", &basis());
        plan(&record, &song, &[change()]);
        let past = Past::read(record.path()).unwrap();
        assert_eq!(past.albums[0].files[0].path, path::absolute(&song).unwrap());
    }

    #[test]
    fn an_undo_names_its_run_and_finishes_no_album() {
        let temp = Temp::new("undo");
        let song = temp.song("a.flac");
        let record = temp.record("1.jsonl", &basis());
        plan(&record, &song, &[change()]);
        finish(&record, &[&song], Outcome::Written);
        assert!(temp.earlier().finished(&basis(), &[&song]));
        let past = Past::read(record.path()).unwrap();
        let undo = RunRecord::create_undo(&temp.runs(), &basis(), &past).unwrap();
        plan(&undo, &song, &[change()]);
        finish(&undo, &[&song], Outcome::Written);
        assert_eq!(
            Past::read(undo.path()).unwrap().undoes.as_deref(),
            Some("1.jsonl")
        );
        // Its tags are as they were before the run, so its album has to be measured again.
        assert!(!temp.earlier().finished(&basis(), &[&song]));
        let names: Vec<_> = runs(&temp.runs()).unwrap().iter().map(Past::name).collect();
        assert_eq!(
            names,
            [
                "1.jsonl".to_string(),
                undo.path()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            ]
        );
    }

    #[test]
    fn a_file_with_other_names_has_its_inode_on_record() {
        let temp = Temp::new("links");
        let (one, two) = (temp.song("a.flac"), temp.song("b.flac"));
        let record = temp.record("1.jsonl", &basis());
        let links = Links {
            names: 2,
            device: 64770,
            inode: 3208315,
        };
        let files = [
            ending(&one, Outcome::Written, None),
            Ending {
                links: Some(links),
                ..ending(&two, Outcome::Written, None)
            },
        ];
        record
            .finished(Path::new("album"), files.into_iter())
            .unwrap();

        let lines = lines(record.path());
        let seen = &lines[1]["files"][1]["links"];
        assert_eq!(
            (&seen["names"], &seen["device"], &seen["inode"]),
            (&2.into(), &64770.into(), &3208315.into())
        );
        assert!(lines[1]["files"][0].get("links").is_none());
    }

    #[test]
    fn a_damaged_file_left_alone_is_on_record_and_its_album_finished() {
        let temp = Temp::new("damaged");
        let (one, two) = (temp.song("a.flac"), temp.song("b.flac"));
        let record = temp.record("1.jsonl", &basis());
        let files = [
            ending(&one, Outcome::Written, None),
            Ending {
                damaged: Some("9.7 seconds missing at 0:56".to_string()),
                left: Some(Left::Damage),
                ..ending(&two, Outcome::Skipped, None)
            },
        ];
        record
            .finished(Path::new("album"), files.into_iter())
            .unwrap();

        let lines = lines(record.path());
        assert_eq!(lines[1]["files"][1]["outcome"], "skipped");
        assert_eq!(
            lines[1]["files"][1]["damaged"],
            "9.7 seconds missing at 0:56"
        );
        assert!(lines[1]["files"][0].get("damaged").is_none());
        assert_eq!(lines[1]["files"][1]["left"], "damage");
        assert!(lines[1]["files"][0].get("left").is_none());
        // Until a better copy changes the file, there's nothing to go back for.
        assert!(temp.earlier().finished(&basis(), &[&one, &two]));
        fs::write(&two, b"a better copy").unwrap();
        assert!(!temp.earlier().finished(&basis(), &[&one, &two]));
    }

    #[test]
    fn a_read_only_album_left_alone_is_tried_again_by_resume() {
        let temp = Temp::new("read-only");
        let (one, two) = (temp.song("a.flac"), temp.song("b.flac"));
        let record = temp.record("1.jsonl", &basis());
        let left = |path| Ending {
            left: Some(Left::ReadOnly),
            ..ending(path, Outcome::Skipped, None)
        };
        record
            .finished(Path::new("album"), [left(&one), left(&two)].into_iter())
            .unwrap();

        let lines = lines(record.path());
        assert_eq!(lines[1]["files"][1]["outcome"], "skipped");
        assert_eq!(lines[1]["files"][1]["left"], "read-only");
        // Made writable, a file looks just as it did, so only no stamp sends `--resume` back.
        assert!(lines[1]["files"][1].get("stamp").is_none());
        assert!(!temp.earlier().finished(&basis(), &[&one, &two]));
    }

    #[test]
    fn a_file_gone_when_its_album_ends_counts_as_failed() {
        let temp = Temp::new("gone");
        let song = temp.song("a.flac");
        fs::remove_file(&song).unwrap();
        let record = temp.record("1.jsonl", &basis());
        finish(&record, &[&song], Outcome::Written);
        assert_eq!(lines(record.path())[1]["files"][0]["outcome"], "failed");
    }

    #[test]
    fn a_measuring_failure_changes_nothing_about_an_earlier_finish() {
        let temp = Temp::new("measure");
        let song = temp.song("a.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&song],
            Outcome::Written,
        );
        let record = temp.record("2.jsonl", &basis());
        record.failed(Path::new("album"), "rsgain died").unwrap();
        assert!(temp.earlier().finished(&basis(), &[&song]));
    }

    #[test]
    fn a_file_that_changed_size_is_unfinished() {
        let temp = Temp::new("size");
        let song = temp.song("a.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&song],
            Outcome::Written,
        );
        let time = fs::metadata(&song).unwrap().modified().unwrap();
        let mut file = OpenOptions::new().append(true).open(&song).unwrap();
        file.write_all(b"more").unwrap();
        file.set_modified(time).unwrap();
        assert!(!temp.earlier().finished(&basis(), &[&song]));
    }

    #[test]
    fn a_file_with_a_new_time_is_unfinished() {
        let temp = Temp::new("time");
        let song = temp.song("a.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&song],
            Outcome::Written,
        );
        let time = fs::metadata(&song).unwrap().modified().unwrap();
        let file = OpenOptions::new().write(true).open(&song).unwrap();
        file.set_modified(time + Duration::from_nanos(1000))
            .unwrap();
        assert!(!temp.earlier().finished(&basis(), &[&song]));
    }

    #[test]
    fn a_missing_file_is_unfinished() {
        let temp = Temp::new("missing");
        let song = temp.song("a.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&song],
            Outcome::Written,
        );
        fs::remove_file(&song).unwrap();
        assert!(!temp.earlier().finished(&basis(), &[&song]));
    }

    #[test]
    fn other_settings_mean_unfinished() {
        let temp = Temp::new("settings");
        let song = temp.song("a.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&song],
            Outcome::Written,
        );
        let settings = Settings {
            target_loudness: -16.0,
            ..Settings::default()
        };
        let other = Basis::new("rsgain 3.8", &settings).unwrap();
        assert!(!temp.earlier().finished(&other, &[&song]));
    }

    #[test]
    fn another_rsgain_means_unfinished() {
        let temp = Temp::new("rsgain");
        let song = temp.song("a.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&song],
            Outcome::Written,
        );
        let other = Basis::new("rsgain 3.6", &Settings::default()).unwrap();
        assert!(!temp.earlier().finished(&other, &[&song]));
    }

    #[test]
    fn jobs_change_nothing_about_the_tags() {
        let settings = Settings {
            jobs: Some(4),
            ..Settings::default()
        };
        assert_eq!(Basis::new("rsgain 3.8", &settings).unwrap(), basis());
    }

    #[test]
    fn where_rsgain_is_changes_nothing_about_the_tags() {
        let settings = Settings {
            rsgain_command: "/opt/rsgain-3.8-Linux/rsgain".to_string(),
            ..Settings::default()
        };
        assert_eq!(Basis::new("rsgain 3.8", &settings).unwrap(), basis());
    }

    #[test]
    fn the_size_of_graphs_changes_nothing_about_the_tags() {
        let settings = Settings {
            graphs: crate::sound::graph::Size {
                width: 3840,
                height: 2160,
            },
            ..Settings::default()
        };
        assert_eq!(Basis::new("rsgain 3.8", &settings).unwrap(), basis());
    }

    #[test]
    fn a_track_added_or_taken_away_means_unfinished() {
        let temp = Temp::new("tracks");
        let (one, two) = (temp.song("a.flac"), temp.song("b.flac"));
        let three = temp.song("c.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&one, &two],
            Outcome::Written,
        );
        let earlier = temp.earlier();
        assert!(!earlier.finished(&basis(), &[&one, &two, &three]));
        assert!(!earlier.finished(&basis(), &[&one]));
    }

    #[test]
    fn two_finished_albums_arent_one_album() {
        let temp = Temp::new("two");
        let (one, two) = (temp.song("a.flac"), temp.song("b.flac"));
        let record = temp.record("1.jsonl", &basis());
        finish(&record, &[&one], Outcome::Written);
        finish(&record, &[&two], Outcome::Written);
        assert!(temp.earlier().finished(&basis(), &[&one]));
        assert!(!temp.earlier().finished(&basis(), &[&one, &two]));
    }

    #[test]
    fn a_later_unfinished_run_rules_out_an_older_finish() {
        let temp = Temp::new("later");
        let song = temp.song("a.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&song],
            Outcome::Written,
        );
        let settings = Settings {
            target_loudness: -16.0,
            ..Settings::default()
        };
        let other = Basis::new("rsgain 3.8", &settings).unwrap();
        plan(&temp.record("2.jsonl", &other), &song, &[change()]);
        assert!(!temp.earlier().finished(&basis(), &[&song]));
        assert!(!temp.earlier().finished(&other, &[&song]));
    }

    #[test]
    fn a_later_finish_replaces_an_older_one() {
        let temp = Temp::new("replace");
        let song = temp.song("a.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&song],
            Outcome::Written,
        );
        let settings = Settings {
            target_loudness: -16.0,
            ..Settings::default()
        };
        let other = Basis::new("rsgain 3.8", &settings).unwrap();
        finish(&temp.record("2.jsonl", &other), &[&song], Outcome::Written);
        assert!(!temp.earlier().finished(&basis(), &[&song]));
        assert!(temp.earlier().finished(&other, &[&song]));
    }

    #[test]
    fn a_line_cut_short_is_passed_over() {
        let temp = Temp::new("cut");
        let (one, two) = (temp.song("a.flac"), temp.song("b.flac"));
        let record = temp.record("1.jsonl", &basis());
        finish(&record, &[&one], Outcome::Written);
        finish(&record, &[&two], Outcome::Written);
        let text = fs::read(record.path()).unwrap();
        fs::write(record.path(), &text[..text.len() - 10]).unwrap();

        let earlier = temp.earlier();
        assert!(earlier.finished(&basis(), &[&one]));
        assert!(!earlier.finished(&basis(), &[&two]));
    }

    #[test]
    fn a_record_in_a_newer_format_isnt_trusted() {
        let temp = Temp::new("format");
        let song = temp.song("a.flac");
        let record = temp.record("1.jsonl", &basis());
        finish(&record, &[&song], Outcome::Written);
        let text = fs::read_to_string(record.path()).unwrap();
        let newer = text.replace(&format!("\"format\":{FORMAT}"), "\"format\":999");
        assert_ne!(text, newer);
        fs::write(record.path(), newer).unwrap();
        assert!(!temp.earlier().finished(&basis(), &[&song]));
    }

    #[test]
    fn other_files_in_the_folder_are_ignored() {
        let temp = Temp::new("others");
        let song = temp.song("a.flac");
        finish(
            &temp.record("1.jsonl", &basis()),
            &[&song],
            Outcome::Written,
        );
        fs::write(temp.runs().join("notes.txt"), b"not a record").unwrap();
        fs::write(temp.runs().join("broken.jsonl"), [0xff, 0xfe, b'\n', 0]).unwrap();
        assert!(temp.earlier().finished(&basis(), &[&song]));
    }

    #[test]
    fn a_value_that_didnt_decode_is_recorded_without_a_box() {
        let temp = Temp::new("box");
        let song = temp.song("a.flac");
        let record = temp.record("1.jsonl", &basis());
        let change = Change {
            name: "replaygain_track_gain",
            old: Some("caf\u{fffd} dB".to_string()),
            new: Some("-1.00 dB".to_string()),
        };
        plan(&record, &song, &[change]);
        let line = fs::read_to_string(record.path()).unwrap();
        assert!(!line.contains('\u{fffd}'), "{line}");
        assert!(line.contains("caf\\\\u{fffd} dB"), "{line}");
    }

    #[test]
    fn a_name_that_isnt_text_is_recorded_but_never_skipped() {
        let temp = Temp::new("bytes");
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9.flac");
        let song = temp.0.join(name);
        fs::write(&song, b"audio").unwrap();
        let record = temp.record("1.jsonl", &basis());
        finish(&record, &[&song], Outcome::Written);
        assert_eq!(lines(record.path()).len(), 2);
        assert!(!temp.earlier().finished(&basis(), &[&song]));
    }

    #[test]
    fn records_are_named_to_sort_by_time() {
        let temp = Temp::new("name");
        let record = RunRecord::create(&temp.runs(), &basis(), &[]).unwrap();
        let name = record.path().file_name().unwrap().to_str().unwrap();
        let (year, rest) = name.split_once('-').unwrap();
        assert_eq!(year.len(), 4);
        assert!(rest.ends_with(".jsonl") && !name.contains(':'), "{name}");
    }
}
