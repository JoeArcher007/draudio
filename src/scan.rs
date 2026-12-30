//! What a run does to a set of files: read them, group them into albums, measure each album, and
//! ask each writer what it would change, or have it make the change.

use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::SystemTime;

use crate::content;
use crate::grouping::{DiscsApart, Group, Identity, group_files, release_key};
use crate::health::{self, Decoders, Examined, Health, Problem};
use crate::journal::{Guard, Journal};
use crate::library;
use crate::medic::heal_report::{self, FileChanges};
use crate::record::{Basis, Earlier, Ending, Outcome, RunRecord};
use crate::rsgain;
use crate::settings::{HardLinks, Settings, SkipDamaged};
use crate::sound::{Finding, graph};
use crate::tags::mp3::ID3_VERSION;
use crate::tags::trailer::LEGACY_TAGS;
use crate::tags::{self, Change, Info, Stored, Tidy, is_complete};
use crate::values::{Wanted, expected_tags, wanted_tags};

/// A file that's been read, ready to go into an album.
#[derive(Clone)]
pub struct Scanned {
    identity: Identity,
    stored: Vec<Stored>,
    is_opus: bool,
}

impl Scanned {
    pub fn identity(&self) -> &Identity {
        &self.identity
    }

    /// Its gain tags, as they are now.
    pub fn stored(&self) -> &[Stored] {
        &self.stored
    }
}

impl AsRef<Identity> for Scanned {
    fn as_ref(&self) -> &Identity {
        &self.identity
    }
}

impl From<Info> for Scanned {
    fn from(info: Info) -> Scanned {
        Scanned {
            identity: info.identity,
            stored: info.stored,
            is_opus: info.is_opus,
        }
    }
}

/// What came of reading a list of files.
#[derive(Default)]
pub struct Library {
    pub albums: Vec<Group<Scanned>>,
    pub unsupported: Vec<PathBuf>,
    /// Pictures and videos with an audio file's name, and what each one is. They're left alone.
    pub not_audio: Vec<(PathBuf, &'static str)>,
    /// Files that couldn't be read, and why.
    pub unreadable: Vec<(PathBuf, String)>,
}

/// Reads every file and groups them into albums, with the discs of the releases `apart` names
/// each an album of its own.
pub fn read_library(paths: Vec<PathBuf>, apart: &DiscsApart) -> Library {
    read_library_with(paths, apart, |_| {})
}

/// `read_library`, telling `progress` how many files have been read every so often.
pub fn read_library_with(
    paths: Vec<PathBuf>,
    apart: &DiscsApart,
    mut progress: impl FnMut(usize),
) -> Library {
    let mut library = Library::default();
    let mut scanned = Vec::new();
    for (done, path) in paths.into_iter().enumerate() {
        if done % 100 == 0 {
            progress(done);
        }
        match content::not_audio(&path) {
            Ok(Some(kind)) => {
                library.not_audio.push((path, kind));
                continue;
            }
            Ok(None) => {}
            Err(error) => {
                library.unreadable.push((path, error.to_string()));
                continue;
            }
        }
        if !tags::is_supported(&path) {
            library.unsupported.push(path);
            continue;
        }
        match tags::read(&path) {
            Ok(info) => scanned.push(Scanned::from(info)),
            Err(error) => library.unreadable.push((path, error.to_string())),
        }
    }
    library.albums = group_files(scanned, apart);
    library
}

/// The files that make up the rest of each release `folders` hold part of, by §4's one release,
/// all discs, though Picard and others give each disc a folder of its own. A scan of only the
/// folders CUE Medic cut would give each such disc an album gain of its own.
///
/// A release is looked for only when the folders don't hold every disc its tags count, or its tags
/// don't count them: in the folders beside each folder, and in the folder they're all in, by their
/// own files, not their subfolders'. Each of those is read in full only if its first file is of a
/// release looked for, so a single disc's neighbours aren't read at all. What comes back is what
/// §4's grouping puts in one album with the folders' own files, so a second copy of a disc stays out.
/// A release `apart` names is never looked for, since each of its discs is an album already.
pub fn rest_of_releases(folders: &[PathBuf], apart: &DiscsApart) -> Vec<PathBuf> {
    let identities = |paths: &[PathBuf]| -> Vec<Identity> {
        paths
            .iter()
            .filter(|path| tags::is_supported(path))
            .filter_map(|path| tags::read(path).ok())
            .map(|info| info.identity)
            .collect()
    };
    let release = |identity: &Identity| release_key(&identity.albumid);
    let Ok(found) = library::audio_files(folders) else {
        return Vec::new();
    };
    let ours = identities(&found.files);
    let mut discs: BTreeMap<String, (BTreeSet<u32>, Option<u32>)> = BTreeMap::new();
    for identity in ours.iter().filter(|identity| !release(identity).is_empty()) {
        let (here, count) = discs.entry(release(identity)).or_default();
        here.insert(identity.disc_number());
        *count = (*count).max(identity.disc_count());
    }
    let wanted: BTreeSet<String> = discs
        .into_iter()
        .filter(|(release, _)| !apart.contains(release))
        .filter(|(_, (here, count))| {
            count.is_none_or(|count| !(1..=count).all(|n| here.contains(&n)))
        })
        .map(|(release, _)| release)
        .collect();
    if wanted.is_empty() {
        return Vec::new();
    }

    let mut looked: BTreeSet<PathBuf> = folders.iter().cloned().collect();
    let mut theirs = Vec::new();
    for folder in folders {
        let Some(parent) = folder.parent() else {
            continue;
        };
        let mut nearby = vec![parent.to_path_buf()];
        nearby.extend(own_entries(parent, true));
        for near in nearby {
            if !looked.insert(near.clone()) {
                continue;
            }
            let files = own_entries(&near, false);
            let Some(first) = files.first() else {
                continue;
            };
            let of_wanted = |identity: &Identity| wanted.contains(&release(identity));
            if identities(std::slice::from_ref(first))
                .iter()
                .any(of_wanted)
            {
                theirs.extend(identities(&files).into_iter().filter(of_wanted));
            }
        }
    }
    let ours_paths: BTreeSet<PathBuf> = ours.iter().map(|identity| identity.path.clone()).collect();
    theirs.retain(|identity| !ours_paths.contains(&identity.path));
    if theirs.is_empty() {
        return Vec::new();
    }
    let mut rest: Vec<PathBuf> = group_files(ours.into_iter().chain(theirs).collect(), apart)
        .into_iter()
        .filter(|album| {
            album
                .files
                .iter()
                .any(|file| ours_paths.contains(&file.path))
        })
        .flat_map(|album| album.files)
        .map(|identity| identity.path)
        .filter(|path| !ours_paths.contains(path))
        .collect();
    rest.sort();
    rest.dedup();
    rest
}

/// A folder's own audio files, or with `folders` its own subfolders, sorted, as the library walk
/// takes them: through symlinks, and leaving out hidden folders and those a NAS keeps for itself.
fn own_entries(folder: &Path, folders: bool) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| match std::fs::metadata(path) {
            Ok(metadata) if folders => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                metadata.is_dir() && !library::is_hidden(&name) && !library::is_skipped(&name)
            }
            Ok(metadata) => metadata.is_file() && library::is_audio(path),
            Err(_) => false,
        })
        .collect();
    found.sort();
    found
}

/// True if every file already has every tag, which is what "missing only" skips.
pub fn is_album_complete(settings: &Settings, album: &Group<Scanned>) -> bool {
    album.files.iter().all(|file| {
        let expected = expected_tags(settings, file.is_opus);
        is_complete(&file.stored, &expected)
    })
}

fn paths_of(album: &Group<Scanned>) -> Vec<&Path> {
    album
        .files
        .iter()
        .map(|file| file.identity.path.as_path())
        .collect()
}

/// True if an earlier run finished this album, and nothing has changed it since.
pub fn was_finished(earlier: &Earlier, basis: &Basis, album: &Group<Scanned>) -> bool {
    earlier.finished(basis, &paths_of(album))
}

/// Why a file was left alone. The run record keeps it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Left {
    /// Its audio is damaged, or another file's in its album is, and `skip_damaged` says to.
    Damage,
    /// It has other names (hard links), or another file in its album has, and `hard_links` says
    /// to leave them.
    Links,
    /// It's read-only, or another file in its album is. Whoever made it so meant it to stay as it
    /// is, and an album with some files tagged and not others plays at odd levels.
    ReadOnly,
}

pub use crate::attributes::{Links, links_of, read_only};

/// The files one album has written so far, so that a file with two names in it is written once,
/// as `hard_links` at "keep" leaves it: its other name holds the new tags already. A file split
/// from its other names, or with only one, is never found here.
#[derive(Default)]
pub(crate) struct WrittenHere(Vec<(u64, u64)>);

impl WrittenHere {
    /// True if the file at `path` is one written already. Its names are only counted if a file
    /// with more than one has been written, which few albums have.
    pub fn has(&self, path: &Path) -> bool {
        !self.0.is_empty()
            && links_of(path).is_some_and(|links| self.0.contains(&(links.device, links.inode)))
    }

    /// Notes the file at `path` once it's written, if it had other names as it was: the file it is
    /// now, which `split` makes a new one with only this name, so its other names, still on the
    /// old file, are written in their turn.
    pub fn add(&mut self, path: &Path, links: Option<Links>) {
        if links.is_some()
            && let Some(now) = links_of(path)
        {
            self.0.push((now.device, now.inode));
        }
    }
}

pub struct FileReport {
    pub path: PathBuf,
    pub changes: Vec<Change>,
    pub problems: Vec<Problem>,
    /// What stands out about how it sounds.
    pub findings: Vec<Finding>,
    /// Why it couldn't be planned or checked, if it couldn't.
    pub error: Option<String>,
    /// True if it was written, and came out as healthy as it went in.
    pub proved: bool,
    /// True if a write failed that test, which leaves the file as it was.
    pub undone: bool,
    /// True if its write couldn't be finished or put back, which stops the run.
    pub unfinished: bool,
    /// Why it was left alone, if it was.
    pub left: Option<Left>,
    /// Its names, when it had more than one: as it was written, or as it was planned if it wasn't.
    pub links: Option<Links>,
    /// True if it was read-only, which left its album alone.
    pub read_only: bool,
    /// Everything its check found, for `scan --inspect`. None unless that's asked for.
    pub examined: Option<Examined>,
    /// Where its graph went or why it has none, if graphs were asked for.
    pub graph: Option<Result<PathBuf, String>>,
}

pub struct AlbumReport {
    pub label: PathBuf,
    pub standalone: bool,
    /// Which disc it is, if it's one disc of a release whose discs are albums of their own.
    pub disc: Option<u32>,
    pub album_gain: Option<String>,
    pub files: Vec<FileReport>,
    /// Why the album couldn't be measured, in which case nothing else here is known.
    pub error: Option<String>,
    /// Why the run record couldn't be added to, which stops the run.
    pub unrecorded: Option<String>,
    /// What `hard_links` said as it was planned, which is what happened to files with other names.
    pub hard_links: HardLinks,
    /// The heal reports what was written went into, in folders CUE Medic healed, or why one
    /// couldn't be added to.
    pub heal_reports: Vec<Result<PathBuf, String>>,
}

fn failed(album: &Group<Scanned>, settings: &Settings, error: String) -> AlbumReport {
    AlbumReport {
        label: album.label.clone(),
        standalone: album.standalone,
        disc: album.disc,
        album_gain: None,
        files: Vec::new(),
        error: Some(error),
        unrecorded: None,
        hard_links: settings.hard_links,
        heal_reports: Vec::new(),
    }
}

/// What a run does once it knows what each file needs.
pub enum Mode<'a> {
    DryRun,
    Write {
        journal: &'a Journal,
        record: &'a RunRecord,
        /// Draw a graph beside each file.
        graphs: bool,
    },
}

/// What makes a write to `name` count: the file has to come out as healthy as it went in.
fn proof(name: &Path, before: Health, decoders: &Decoders) -> Guard {
    let (name, decoders) = (name.to_path_buf(), decoders.clone());
    Arc::new(move |file: &Path| {
        let after = health::check_as(file, &name, &decoders)
            .map_err(|error| format!("it can't be read back: {error}"))?;
        match after.and_then(|after| health::got_worse(&before, &after)) {
            Some(problem) => Err(problem),
            None => Ok(()),
        }
    })
}

/// Draws a file's graph beside it, then lets go of the audio that took, or an album's worth would
/// stay in memory until its writes are over. Audio can't change after this: only tags get written.
fn draw_beside(
    path: &Path,
    checked: &mut io::Result<Option<Examined>>,
    size: graph::Size,
) -> Result<PathBuf, String> {
    let examined = match checked {
        Ok(Some(examined)) => examined,
        Ok(None) => return Err("Dr. Audiofile can't decode this format yet".to_string()),
        Err(error) => return Err(error.to_string()),
    };
    let saved = graph::beside(path);
    let drawn = examined.graph(path, size).replace(&saved);
    examined.audio = Default::default();
    drawn.map(|()| saved).map_err(|error| error.to_string())
}

/// How a write to one file ended.
pub(crate) struct Written {
    pub changes: Vec<Change>,
    pub error: Option<String>,
    pub proved: bool,
    /// True if it failed its proof and was put back.
    pub undone: bool,
    /// True if the run has to stop: a write failed its proof, or couldn't be finished or put back.
    pub stops: bool,
    /// Its names as it was written, if it had more than one then.
    pub links: Option<Links>,
}

impl Written {
    fn planned(changes: Vec<Change>) -> Written {
        Written {
            changes,
            error: None,
            proved: false,
            undone: false,
            stops: false,
            links: None,
        }
    }

    fn failed(error: String) -> Written {
        Written {
            changes: Vec::new(),
            error: Some(error),
            proved: false,
            undone: false,
            stops: false,
            links: None,
        }
    }

    fn stopping(error: String, undone: bool) -> Written {
        Written {
            undone,
            stops: true,
            ..Written::failed(error)
        }
    }
}

/// Cleans and writes a file as one edit, so that a crash can't leave it cleaned but not written.
/// With `before` to compare against, the edit then has to prove itself or it's undone. No other
/// draudio can write the file meanwhile, and if `stamp` says how it was when it was planned, a file
/// changed since is left alone.
pub(crate) fn write_file(
    path: &Path,
    want: &Wanted,
    before: Option<Health>,
    stamp: Option<Stamp>,
    settings: &Settings,
    decoders: &Decoders,
    journal: &Journal,
) -> Written {
    let _hold = match journal.hold(path) {
        Ok(hold) => hold,
        Err(error) => {
            return Written::failed(format!("can't be kept to itself for writing: {error}"));
        }
    };
    if stamp.is_some() && stamp_of(path) != stamp {
        return Written::failed(
            "changed since it was calculated, so it wasn't written. Calculate it again".to_string(),
        );
    }
    // Under the hold, so it's what the write found: a name that was split from its others, or
    // whose others were split from it, earlier in the run has only itself now.
    let links = links_of(path);
    Written {
        links,
        ..write_held(path, want, before, settings, decoders, journal)
    }
}

/// `write_file`, once the file is held and known to be as it was planned.
fn write_held(
    path: &Path,
    want: &Wanted,
    before: Option<Health>,
    settings: &Settings,
    decoders: &Decoders,
    journal: &Journal,
) -> Written {
    let before = before.filter(|_| settings.prove_writes);
    let proving = before.is_some();
    if let Some(before) = before {
        journal.guard(path, proof(path, before, decoders));
    }
    let changes = match tags::apply(path, want, settings, journal) {
        Ok(changes) => changes,
        Err(error) => {
            let unproven = matches!(error, tags::TagError::Unproven(_));
            return match tags::undo(path, settings, journal) {
                Ok(()) if unproven => Written::stopping(error.to_string(), true),
                Ok(()) => Written::failed(error.to_string()),
                Err(undo) => Written::stopping(
                    format!("{error}, and it couldn't be put back: {undo}"),
                    false,
                ),
            };
        }
    };
    match tags::prove(path, settings, journal) {
        Ok(None) => Written {
            proved: proving && !changes.is_empty(),
            ..Written::planned(changes)
        },
        Ok(Some(problem)) => Written::stopping(format!("put back, because {problem}"), true),
        Err(error) => Written::stopping(format!("its write can't be finished: {error}"), false),
    }
}

/// Runs an album, and on a real run enters how it ended in the record.
/// With `inspect`, each file's report keeps everything its check found, for `scan --inspect`.
pub fn analyze(
    settings: &Settings,
    album: &Group<Scanned>,
    mode: &Mode,
    decoders: &Decoders,
    inspect: bool,
    stop: &AtomicBool,
) -> Option<AlbumReport> {
    let drawing = matches!(mode, Mode::Write { graphs: true, .. });
    let prepared = prepare(settings, album, decoders, drawing, inspect, stop)?;
    Some(match (mode, prepared) {
        (Mode::DryRun, Ok(prepared)) => prepared.into_report(),
        (Mode::DryRun, Err(report)) => report,
        (
            Mode::Write {
                journal, record, ..
            },
            prepared,
        ) => commit(prepared, settings, decoders, journal, record, stop),
    })
}

/// Writes an album `prepare` made ready, and enters how it ended in the record. One that failed to
/// be prepared is only entered.
pub fn commit(
    prepared: Result<Prepared, AlbumReport>,
    settings: &Settings,
    decoders: &Decoders,
    journal: &Journal,
    record: &RunRecord,
    stop: &AtomicBool,
) -> AlbumReport {
    let mut report = match prepared {
        Ok(prepared) => write_prepared(prepared, settings, decoders, journal, record, stop),
        Err(report) => report,
    };
    if report.unrecorded.is_none()
        && let Err(error) = enter_ending(record, &report)
    {
        stop.store(true, Ordering::Relaxed);
        report.unrecorded = Some(error.to_string());
    }
    if report.unrecorded.is_none() && report.error.is_none() {
        report.heal_reports = add_to_heal_reports(&report, journal, record.path());
    }
    report
}

/// Adds what was written to the heal report of each of the album's folders that has one, so a
/// folder CUE Medic healed tells all that was done in it (`docs/SPEC.md` §10).
fn add_to_heal_reports(
    report: &AlbumReport,
    journal: &Journal,
    record: &Path,
) -> Vec<Result<PathBuf, String>> {
    let written = |file: &&FileReport| {
        file.error.is_none()
            && file.left.is_none()
            && !file.undone
            && !file.unfinished
            && !file.changes.is_empty()
    };
    let mut folders: Vec<&Path> = report
        .files
        .iter()
        .filter_map(|file| file.path.parent())
        .collect();
    folders.sort();
    folders.dedup();
    let measured = report
        .files
        .iter()
        .filter(|file| file.left.is_none())
        .count();
    let album_gain = report.album_gain.as_deref().filter(|_| !report.standalone);
    let mut added = Vec::new();
    for folder in &folders {
        if !heal_report::is_in(folder) {
            continue;
        }
        let changed: Vec<FileChanges> = report
            .files
            .iter()
            .filter(written)
            .filter(|file| file.path.parent() == Some(*folder))
            .map(|file| FileChanges {
                path: &file.path,
                changes: file
                    .changes
                    .iter()
                    .map(|change| (change.name, change.old.as_deref(), change.new.as_deref()))
                    .collect(),
            })
            .collect();
        if changed.is_empty() {
            continue;
        }
        let entry = heal_report::scanned(&changed, album_gain, measured, folders.len(), record);
        added.push(heal_report::add(journal, folder, &entry));
    }
    added
}

fn enter_ending(record: &RunRecord, report: &AlbumReport) -> io::Result<()> {
    if let Some(error) = &report.error {
        return record.failed(&report.label, error);
    }
    let files = report.files.iter().map(|file| {
        let outcome = if file.error.is_some() {
            Outcome::Failed
        } else if file.left.is_some() {
            Outcome::Skipped
        } else if file.changes.is_empty() {
            Outcome::Unchanged
        } else {
            Outcome::Written
        };
        let problems: Vec<String> = file.problems.iter().map(ToString::to_string).collect();
        Ending {
            path: &file.path,
            outcome,
            error: file.error.as_deref(),
            damaged: (!problems.is_empty()).then(|| problems.join("; ")),
            links: file.links,
            left: file.left,
        }
    });
    record.finished(&report.label, files)
}

/// What a file's health check found, ready for its write and its report.
struct Checked {
    before: Option<Health>,
    findings: Vec<Finding>,
    /// Why it couldn't be checked, if it couldn't.
    error: Option<String>,
    /// Everything that was found, kept for `--inspect` to report.
    examined: Option<Examined>,
}

impl Checked {
    /// What `checked` found. With `judge` off, as with `check_health` off, none of it counts
    /// against the file, and with `keep` on it's all kept for the report.
    fn new(path: &Path, checked: io::Result<Option<Examined>>, judge: bool, keep: bool) -> Checked {
        let mut check = Checked {
            before: None,
            findings: Vec::new(),
            error: None,
            examined: None,
        };
        match checked {
            Ok(Some(examined)) => {
                if judge {
                    check.findings = examined.findings(path);
                    check.before = Some(examined.health.clone());
                }
                check.examined = keep.then_some(examined);
            }
            Ok(None) => {}
            Err(error) if judge => check.error = Some(error.to_string()),
            Err(_) => {}
        }
        check
    }

    fn problems(&self) -> &[Problem] {
        self.before.as_ref().map_or(&[], |health| &health.0)
    }
}

/// A file's size and modification time, to tell whether anything has changed it.
pub(crate) type Stamp = (u64, SystemTime);

pub(crate) fn stamp_of(path: &Path) -> Option<Stamp> {
    let metadata = std::fs::metadata(path).ok()?;
    Some((metadata.len(), metadata.modified().ok()?))
}

/// One file of a prepared album: everything its write needs.
pub struct PreparedFile {
    path: PathBuf,
    want: Option<Wanted>,
    plan: Option<Result<Vec<Change>, tags::TagError>>,
    check: Checked,
    left: Option<Left>,
    links: Option<Links>,
    /// True if it's read-only, which leaves its album alone.
    read_only: bool,
    graph: Option<Result<PathBuf, String>>,
    /// How it was when it was planned, so that a file changed since isn't written from old values.
    stamp: Option<Stamp>,
}

impl PreparedFile {
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// What writing it would change, or why it can't be written. None if it's left alone, as
    /// `left` says why.
    pub fn planned(&self) -> Option<Result<&[Change], String>> {
        let plan = self.plan.as_ref()?;
        Some(
            plan.as_ref()
                .map(Vec::as_slice)
                .map_err(ToString::to_string),
        )
    }

    pub fn problems(&self) -> &[Problem] {
        self.check.problems()
    }

    /// Why it's left alone, if it is.
    pub fn left(&self) -> Option<Left> {
        self.left
    }

    /// Its names, if it has more than one.
    pub fn links(&self) -> Option<Links> {
        self.links
    }

    /// True if it's read-only, which leaves its album alone.
    pub fn read_only(&self) -> bool {
        self.read_only
    }

    /// Everything its check found, if it was prepared with `inspect`.
    pub fn examined(&self) -> Option<&Examined> {
        self.check.examined.as_ref()
    }
}

/// An album measured, checked and planned, with nothing written yet: what *Calculate* leaves for
/// *Save* in the TUI, and the first half of every album a scan writes.
pub struct Prepared {
    pub label: PathBuf,
    pub standalone: bool,
    /// Which disc it is, if it's one disc of a release whose discs are albums of their own.
    pub disc: Option<u32>,
    pub album_gain: Option<String>,
    files: Vec<PreparedFile>,
    hard_links: HardLinks,
}

impl Prepared {
    pub fn files(&self) -> &[PreparedFile] {
        &self.files
    }

    /// What `hard_links` said as it was planned, which its writes follow.
    pub fn hard_links(&self) -> HardLinks {
        self.hard_links
    }

    /// How many files writing it would change.
    pub fn changing(&self) -> usize {
        let changes = |file: &PreparedFile| {
            file.planned()
                .is_some_and(|p| p.is_ok_and(|c| !c.is_empty()))
        };
        self.files.iter().filter(|file| changes(file)).count()
    }

    /// What writing it would do, as a dry run reports it.
    pub fn into_report(self) -> AlbumReport {
        let files = self.files.into_iter().map(|file| {
            let written = match file.plan {
                None => Written::planned(Vec::new()),
                Some(Err(error)) => Written::failed(error.to_string()),
                Some(Ok(changes)) => Written::planned(changes),
            };
            file_report(
                file.path,
                file.check,
                (file.left, file.links, file.read_only),
                file.graph,
                written,
            )
        });
        AlbumReport {
            label: self.label,
            standalone: self.standalone,
            disc: self.disc,
            album_gain: self.album_gain,
            files: files.collect(),
            error: None,
            unrecorded: None,
            hard_links: self.hard_links,
            heal_reports: Vec::new(),
        }
    }
}

fn file_report(
    path: PathBuf,
    check: Checked,
    (left, links, read_only): (Option<Left>, Option<Links>, bool),
    graph: Option<Result<PathBuf, String>>,
    written: Written,
) -> FileReport {
    FileReport {
        path,
        changes: written.changes,
        problems: check.problems().to_vec(),
        findings: check.findings,
        error: written.error.or(check.error),
        proved: written.proved,
        undone: written.undone,
        unfinished: written.stops && !written.undone,
        left,
        links,
        read_only,
        graph,
        examined: check.examined,
    }
}

/// Gets an album ready to write. Every file has its audio checked, then the ones to be tagged are
/// measured and planned, all before anything is written, so that stopping leaves the album as it
/// was, returning None, and the writes that follow are over quickly. A damaged file is left out of
/// the measuring when `skip_damaged` leaves it alone, since rsgain only hears what's left of it
/// (`docs/SPEC.md` §9). With `drawing`, each file's graph is saved beside it. An album that can't
/// be measured comes back as its report. An album with a read-only file, or with other names
/// for a file that `hard_links` leaves, is left whole, before anything is checked.
pub fn prepare(
    settings: &Settings,
    album: &Group<Scanned>,
    decoders: &Decoders,
    drawing: bool,
    inspect: bool,
    stop: &AtomicBool,
) -> Option<Result<Prepared, AlbumReport>> {
    let paths = paths_of(album);
    let links: Vec<Option<Links>> = paths.iter().map(|path| links_of(path)).collect();
    let read_only: Vec<bool> = paths.iter().map(|path| read_only(path)).collect();
    if read_only.contains(&true) {
        let hard_links = settings.hard_links;
        return Some(Ok(left_whole(
            album,
            &paths,
            (links, read_only),
            Left::ReadOnly,
            hard_links,
        )));
    }
    if settings.hard_links == HardLinks::Leave && links.iter().any(Option::is_some) {
        let read_only = vec![false; paths.len()];
        let leave = HardLinks::Leave;
        return Some(Ok(left_whole(
            album,
            &paths,
            (links, read_only),
            Left::Links,
            leave,
        )));
    }
    let mut checks = Vec::new();
    let mut graphs = Vec::new();
    for file in &album.files {
        if stop.load(Ordering::Relaxed) {
            return None;
        }
        let path = &file.identity.path;
        let mut checked = if settings.check_health || drawing || inspect {
            health::examine(path, decoders, drawing.then(|| settings.graphs.drawing()))
        } else {
            Ok(None)
        };
        graphs.push(drawing.then(|| draw_beside(path, &mut checked, settings.graphs)));
        checks.push(Checked::new(path, checked, settings.check_health, inspect));
    }
    if stop.load(Ordering::Relaxed) {
        return None;
    }

    let damaged: Vec<bool> = checks
        .iter()
        .map(|check| !check.problems().is_empty())
        .collect();
    let skipped = match settings.skip_damaged {
        SkipDamaged::File => damaged.clone(),
        SkipDamaged::Album => vec![damaged.contains(&true); damaged.len()],
        SkipDamaged::Nothing => vec![false; damaged.len()],
    };
    let measured: Vec<usize> = (0..paths.len()).filter(|&index| !skipped[index]).collect();
    let scans = if measured.is_empty() {
        None
    } else {
        let measured_paths: Vec<&Path> = measured.iter().map(|&index| paths[index]).collect();
        let is_opus: Vec<bool> = measured
            .iter()
            .map(|&index| album.files[index].is_opus)
            .collect();
        match rsgain::scan_album(settings, &measured_paths, &is_opus) {
            Ok(scans) => Some(scans),
            Err(_) if stop.load(Ordering::Relaxed) => return None,
            Err(error) => return Some(Err(failed(album, settings, error.to_string()))),
        }
    };

    // All of them before any is written, so that one bad value fails the album cleanly.
    let mut wants: Vec<Option<Wanted>> = paths.iter().map(|_| None).collect();
    if let Some(scans) = &scans {
        for (position, &index) in measured.iter().enumerate() {
            let file = &album.files[index];
            match wanted_tags(settings, scans, position, file.is_opus, album.standalone) {
                Ok(want) => wants[index] = Some(want),
                Err(error) => return Some(Err(failed(album, settings, error.to_string()))),
            }
        }
    }

    let files = checks.into_iter().zip(graphs).zip(wants).enumerate();
    let files = files.map(|(index, ((check, graph), want))| {
        let path = paths[index];
        PreparedFile {
            path: path.to_path_buf(),
            plan: want
                .as_ref()
                .map(|want| tags::plan(path, want, Tidy::of(settings))),
            want,
            check,
            left: skipped[index].then_some(Left::Damage),
            links: links[index],
            read_only: false,
            graph,
            stamp: stamp_of(path),
        }
    });
    Some(Ok(Prepared {
        label: album.label.clone(),
        standalone: album.standalone,
        disc: album.disc,
        album_gain: scans
            .as_ref()
            .and_then(|scans| scans.replaygain.as_ref().or(scans.r128.as_ref()))
            .and_then(|scan| scan.album.as_ref())
            .map(|album| album.gain.clone()),
        files: files.collect(),
        hard_links: settings.hard_links,
    }))
}

/// An album left alone because a file in it is read-only, or has other names that `hard_links`
/// leaves: nothing in it is checked, measured, drawn or written, since whoever made the file so
/// may need it exactly as it is, and an album with some files tagged and not others plays at odd
/// levels. It isn't a failure, so a long run goes on past it, and its report says why.
fn left_whole(
    album: &Group<Scanned>,
    paths: &[&Path],
    (links, read_only): (Vec<Option<Links>>, Vec<bool>),
    left: Left,
    hard_links: HardLinks,
) -> Prepared {
    let files = paths.iter().zip(links).zip(read_only);
    let files = files.map(|((path, links), read_only)| PreparedFile {
        path: path.to_path_buf(),
        want: None,
        plan: None,
        check: Checked::new(path, Ok(None), false, false),
        left: Some(left),
        links,
        read_only,
        graph: None,
        stamp: stamp_of(path),
    });
    Prepared {
        label: album.label.clone(),
        standalone: album.standalone,
        disc: album.disc,
        album_gain: None,
        files: files.collect(),
        hard_links,
    }
}

/// A prepared album found at its write to have a file that leaves it alone, as `prepare` would
/// have: its report, with nothing written. What its files' checks found is kept.
fn left_at_write(prepared: Prepared, left: Left) -> AlbumReport {
    let hard_links = match left {
        Left::Links => HardLinks::Leave,
        _ => prepared.hard_links,
    };
    let files = prepared.files.into_iter().map(|file| {
        let read_only = left == Left::ReadOnly && read_only(&file.path);
        let links = links_of(&file.path);
        let written = Written::planned(Vec::new());
        file_report(
            file.path,
            file.check,
            (Some(left), links, read_only),
            file.graph,
            written,
        )
    });
    AlbumReport {
        label: prepared.label,
        standalone: prepared.standalone,
        disc: prepared.disc,
        album_gain: None,
        files: files.collect(),
        error: None,
        unrecorded: None,
        hard_links,
        heal_reports: Vec::new(),
    }
}

/// Cleans, writes and proves each file of a prepared album. The old values go on record first, so
/// that no file is written without them. Once writing has started the album is finished, so that
/// it can't end up with mixed album gains, but a write that fails its proof sets `stop` so no new
/// album starts. Nothing in the album is written if a file has changed since it was planned, which
/// fails it, or if a file is read-only now, or has other names that `hard_links` leaves alone,
/// which leaves it alone as `prepare` would have.
fn write_prepared(
    prepared: Prepared,
    settings: &Settings,
    decoders: &Decoders,
    journal: &Journal,
    record: &RunRecord,
    stop: &AtomicBool,
) -> AlbumReport {
    let failed = |prepared: &Prepared, error: String| AlbumReport {
        label: prepared.label.clone(),
        standalone: prepared.standalone,
        disc: prepared.disc,
        album_gain: None,
        files: Vec::new(),
        error: Some(error),
        unrecorded: None,
        hard_links: prepared.hard_links,
        heal_reports: Vec::new(),
    };
    let writes = |file: &&PreparedFile| {
        file.want.is_some()
            && file
                .planned()
                .is_some_and(|p| p.is_ok_and(|c| !c.is_empty()))
    };
    let name = |file: &PreparedFile| {
        crate::text::shown(Path::new(file.path.file_name().unwrap_or_default()))
    };
    if let Some(changed) = prepared
        .files
        .iter()
        .filter(writes)
        .find(|file| stamp_of(&file.path) != file.stamp)
    {
        let error = format!(
            "{} changed since it was calculated, so nothing in its album was written. Calculate \
             it again",
            name(changed)
        );
        return failed(&prepared, error);
    }
    // An album with nothing to write, like one `prepare` left alone already, is no worry.
    let writing = prepared.files.iter().any(|file| writes(&file));
    if writing && prepared.files.iter().any(|file| read_only(&file.path)) {
        return left_at_write(prepared, Left::ReadOnly);
    }
    if writing
        && settings.hard_links == HardLinks::Leave
        && prepared
            .files
            .iter()
            .any(|file| links_of(&file.path).is_some())
    {
        return left_at_write(prepared, Left::Links);
    }

    let planned = prepared.files.iter().filter_map(|file| {
        let changes = file
            .plan
            .as_ref()?
            .as_ref()
            .ok()
            .filter(|changes| !changes.is_empty())?;
        Some((file.path.as_path(), changes.as_slice()))
    });
    if let Err(error) = record.writing(&prepared.label, planned) {
        stop.store(true, Ordering::Relaxed);
        let error = format!("the run record can't be added to: {error}");
        return AlbumReport {
            unrecorded: Some(error.clone()),
            ..failed(&prepared, format!("nothing was written, because {error}"))
        };
    }

    let mut files = Vec::new();
    let mut here = WrittenHere::default();
    for file in prepared.files {
        let (written, links) = match (&file.want, file.plan) {
            // Left alone, for its own damage or another file's.
            (None, _) | (_, None) => (Written::planned(Vec::new()), file.links),
            (_, Some(Err(error))) => (Written::failed(error.to_string()), file.links),
            (_, Some(Ok(changes))) if changes.is_empty() => (Written::planned(changes), file.links),
            (Some(_), Some(Ok(changes))) if here.has(&file.path) => {
                (Written::planned(changes), links_of(&file.path))
            }
            (Some(want), Some(Ok(_))) => {
                let before = file.check.before.clone();
                let stamp = file.stamp;
                let written =
                    write_file(&file.path, want, before, stamp, settings, decoders, journal);
                if written.error.is_none() {
                    here.add(&file.path, written.links);
                }
                let links = written.links;
                (written, links)
            }
        };
        if written.stops {
            stop.store(true, Ordering::Relaxed);
        }
        files.push(file_report(
            file.path,
            file.check,
            (file.left, links, file.read_only),
            file.graph,
            written,
        ));
    }
    AlbumReport {
        label: prepared.label,
        standalone: prepared.standalone,
        disc: prepared.disc,
        album_gain: prepared.album_gain,
        files,
        error: None,
        unrecorded: None,
        hard_links: prepared.hard_links,
        heal_reports: Vec::new(),
    }
}

/// The number at the start of a tag's value. Old tools left the unit off and put a `+` on.
fn number_of(text: &str) -> Option<f64> {
    text.split_whitespace().next()?.parse().ok()
}

/// Bigger than this is a real difference, not two ways of rounding the same value.
const SAME_GAIN: f64 = 0.011;
const SAME_PEAK: f64 = 0.000_002;

fn is_gain(change: &Change) -> bool {
    change.name.ends_with("_gain")
}

/// A gain tag's value in dB. R128 tags hold 256ths of one (RFC 7845).
fn decibels(change: &Change, value: &str) -> Option<f64> {
    let scale = if change.name.starts_with("r128_") {
        256.0
    } else {
        1.0
    };
    Some(number_of(value)? / scale)
}

/// What a change is, for the summary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// A tag the file doesn't have.
    Added,
    /// A tag with a different value.
    Changed,
    /// The same value, written the way the specification says.
    Reformatted,
    /// A tag with the right value under another spelling, or more than once.
    Tidied,
    /// A tag that shouldn't be there.
    Removed,
    /// An old tag brought up to date.
    Upgraded,
    /// ID3v1, Lyrics3 or MusicMatch coming off.
    OldTags,
    /// Padding moved right after the tags, or the gain tags moved last, by `force_tidy`.
    Layout,
}

pub fn kind_of(change: &Change) -> Kind {
    if change.name == LEGACY_TAGS {
        Kind::OldTags
    } else if change.name == tags::LAYOUT {
        Kind::Layout
    } else if change.name == ID3_VERSION || change.name == "ape_version" {
        Kind::Upgraded
    } else {
        match (&change.old, &change.new) {
            (None, _) => Kind::Added,
            (Some(_), None) => Kind::Removed,
            (Some(old), Some(new)) if old == new => Kind::Tidied,
            // The same value twice shows up as both, separated.
            (Some(old), Some(new)) if old.split("; ").all(|value| value == new) => Kind::Tidied,
            (Some(old), Some(new)) => {
                let limit = if is_gain(change) {
                    SAME_GAIN
                } else {
                    SAME_PEAK
                };
                // Two values that disagree can't be the same value reformatted.
                let single = !old.contains(';');
                match (number_of(old), number_of(new)) {
                    (Some(old), Some(new)) if single && (old - new).abs() <= limit => {
                        Kind::Reformatted
                    }
                    _ => Kind::Changed,
                }
            }
        }
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Summary {
    pub albums: usize,
    pub files: usize,
    pub skipped_albums: usize,
    /// Albums an earlier run finished, passed over by `--resume`.
    pub resumed_albums: usize,
    pub failed_albums: usize,
    pub failed_files: usize,
    pub files_changing: usize,
    pub added: usize,
    pub changed: usize,
    pub reformatted: usize,
    pub tidied: usize,
    /// Files laid out tidily, with no other change needed.
    pub laid_out: usize,
    pub removed: usize,
    pub upgraded: usize,
    pub old_tags: usize,
    pub proved: usize,
    pub undone: usize,
    /// Files whose write couldn't be finished or put back.
    pub unfinished: usize,
    pub unrecorded: usize,
    /// Heal reports what was written couldn't be added to.
    pub no_heal_reports: usize,
    pub damaged: usize,
    /// Damaged files left alone in albums that were measured without them.
    pub left_alone: usize,
    /// Albums where every file was left alone, and the damaged and other files in them.
    pub albums_left_alone: usize,
    pub damaged_in_albums_left: usize,
    pub left_with_album: usize,
    /// Albums left alone for a file with other names (hard links), and the files that have them.
    pub linked_albums: usize,
    pub linked_left: usize,
    /// Albums left alone for a read-only file, and the files that are.
    pub read_only_albums: usize,
    pub read_only: usize,
    /// Files with other names that were written, or would be: kept as one file with them, or
    /// split off, as `hard_links` says.
    pub linked_written: usize,
    /// Files with no sound in them, that aren't meant to be silent.
    pub silent: usize,
    /// Files with the marks of a lossy encoder, or of a lower sample rate.
    pub suspect: usize,
    pub graphs: usize,
    /// Files whose graph couldn't be drawn or saved.
    pub no_graphs: usize,
    /// How far each gain tag that really changes would move, in dB. Up is louder.
    pub gain_moves: Vec<f64>,
}

impl Summary {
    /// The typical move and the two extremes, if any gain would move.
    pub fn gain_range(&self) -> Option<(f64, f64, f64)> {
        let mut moves = self.gain_moves.clone();
        moves.sort_by(f64::total_cmp);
        let middle = *moves.get(moves.len() / 2)?;
        Some((middle, moves[0], moves[moves.len() - 1]))
    }

    pub fn add(&mut self, report: &AlbumReport) {
        self.albums += 1;
        self.unrecorded += usize::from(report.unrecorded.is_some());
        self.no_heal_reports += report
            .heal_reports
            .iter()
            .filter(|added| added.is_err())
            .count();
        if report.error.is_some() {
            self.failed_albums += 1;
            return;
        }
        let all_left = |why| {
            !report.files.is_empty() && report.files.iter().all(|file| file.left == Some(why))
        };
        if all_left(Left::Links) {
            self.linked_albums += 1;
            self.linked_left += report
                .files
                .iter()
                .filter(|file| file.links.is_some())
                .count();
        }
        if all_left(Left::ReadOnly) {
            self.read_only_albums += 1;
            self.read_only += report.files.iter().filter(|file| file.read_only).count();
        }
        let all_left = all_left(Left::Damage);
        self.albums_left_alone += usize::from(all_left);
        for file in &report.files {
            self.files += 1;
            self.failed_files += usize::from(file.error.is_some());
            self.files_changing += usize::from(!file.changes.is_empty());
            self.proved += usize::from(file.proved);
            self.undone += usize::from(file.undone);
            self.unfinished += usize::from(file.unfinished);
            self.damaged += usize::from(!file.problems.is_empty());
            let written = file.error.is_none() && !file.changes.is_empty();
            self.linked_written += usize::from(written && file.links.is_some());
            if file.left == Some(Left::Damage) {
                match (all_left, file.problems.is_empty()) {
                    (false, _) => self.left_alone += 1,
                    (true, false) => self.damaged_in_albums_left += 1,
                    (true, true) => self.left_with_album += 1,
                }
            }
            let is_suspect = |finding: &Finding| finding.label().is_some() && !finding.is_problem();
            self.silent += usize::from(file.findings.iter().any(Finding::is_problem));
            self.suspect += usize::from(file.findings.iter().any(is_suspect));
            self.graphs += usize::from(matches!(file.graph, Some(Ok(_))));
            self.no_graphs += usize::from(matches!(file.graph, Some(Err(_))));
            for change in &file.changes {
                match kind_of(change) {
                    Kind::Added => self.added += 1,
                    Kind::Changed => self.changed += 1,
                    Kind::Reformatted => self.reformatted += 1,
                    Kind::Tidied => self.tidied += 1,
                    Kind::Layout => self.laid_out += 1,
                    Kind::Removed => self.removed += 1,
                    Kind::Upgraded => self.upgraded += 1,
                    Kind::OldTags => self.old_tags += 1,
                }
                let old = change.old.as_deref().and_then(|old| decibels(change, old));
                let new = change.new.as_deref().and_then(|new| decibels(change, new));
                if let (true, Some(old), Some(new)) = (is_gain(change), old, new)
                    && (new - old).abs() > SAME_GAIN
                {
                    self.gain_moves.push(new - old);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(name: &'static str, old: Option<&str>, new: Option<&str>) -> Change {
        Change {
            name,
            old: old.map(str::to_string),
            new: new.map(str::to_string),
        }
    }

    #[test]
    fn changes_are_told_apart() {
        let cases = [
            (
                change(
                    "replaygain_track_gain",
                    Some("-15.201426"),
                    Some("-10.20 dB"),
                ),
                Kind::Changed,
            ),
            (
                change(
                    "replaygain_track_gain",
                    Some("-10.201426"),
                    Some("-10.20 dB"),
                ),
                Kind::Reformatted,
            ),
            (
                change("replaygain_track_gain", Some("+1.50 dB"), Some("1.50 dB")),
                Kind::Reformatted,
            ),
            (
                change(
                    "replaygain_track_peak",
                    Some("0.98855591"),
                    Some("0.988556"),
                ),
                Kind::Reformatted,
            ),
            (
                change(
                    "replaygain_track_peak",
                    Some("0.98855591"),
                    Some("0.998556"),
                ),
                Kind::Changed,
            ),
            (
                change("replaygain_track_gain", None, Some("-1.00 dB")),
                Kind::Added,
            ),
            (
                change("replaygain_track_gain", Some("-2.00 dB"), Some("-1.00 dB")),
                Kind::Changed,
            ),
            (
                change("replaygain_track_gain", Some("-1.00 dB"), Some("-1.00 dB")),
                Kind::Tidied,
            ),
            (
                change(
                    "replaygain_track_gain",
                    Some("-1.00 dB; -1.00 dB"),
                    Some("-1.00 dB"),
                ),
                Kind::Tidied,
            ),
            (
                change(
                    "replaygain_track_gain",
                    Some("-1.00 dB; -2.00 dB"),
                    Some("-1.00 dB"),
                ),
                Kind::Changed,
            ),
            (
                change("replaygain_reference_loudness", Some("-18.00 LUFS"), None),
                Kind::Removed,
            ),
            (
                change(ID3_VERSION, Some("2.3"), Some("2.4")),
                Kind::Upgraded,
            ),
            (change(LEGACY_TAGS, Some("ID3v1"), None), Kind::OldTags),
        ];
        for (change, kind) in cases {
            assert_eq!(kind_of(&change), kind, "{change:?}");
        }
    }

    fn report(changes: Vec<Change>, problems: Vec<Problem>) -> AlbumReport {
        AlbumReport {
            label: PathBuf::from("Album"),
            standalone: false,
            disc: None,
            album_gain: Some("-7.10".to_string()),
            files: vec![FileReport {
                path: PathBuf::from("Album/01.flac"),
                changes,
                problems,
                findings: Vec::new(),
                error: None,
                proved: false,
                undone: false,
                unfinished: false,
                left: None,
                links: None,
                read_only: false,
                graph: None,
                examined: None,
            }],
            error: None,
            unrecorded: None,
            hard_links: HardLinks::Leave,
            heal_reports: Vec::new(),
        }
    }

    #[test]
    fn a_summary_adds_up() {
        let mut summary = Summary::default();
        summary.add(&report(
            vec![
                change("replaygain_track_gain", Some("-2.00 dB"), Some("-1.50 dB")),
                change("replaygain_album_gain", Some("-2.00 dB"), Some("-2.01 dB")),
                change("replaygain_reference_loudness", Some("-18.00 LUFS"), None),
            ],
            vec![Problem::NoAudio],
        ));
        summary.add(&report(Vec::new(), Vec::new()));
        assert_eq!(summary.albums, 2);
        assert_eq!(summary.files, 2);
        assert_eq!(summary.files_changing, 1);
        assert_eq!(summary.changed, 1);
        assert_eq!(summary.reformatted, 1, "a rounding step isn't a real move");
        assert_eq!(summary.removed, 1);
        assert_eq!(summary.damaged, 1);
        assert_eq!(summary.gain_moves, [0.5]);
    }

    #[test]
    fn an_r128_gain_moves_by_decibels_and_not_by_its_raw_number() {
        let mut summary = Summary::default();
        summary.add(&report(
            vec![change("r128_track_gain", Some("-512"), Some("-1024"))],
            Vec::new(),
        ));
        assert_eq!(summary.gain_moves, [-2.0]);
    }

    #[test]
    fn a_failed_album_is_counted_as_that() {
        let mut summary = Summary::default();
        summary.add(&AlbumReport {
            label: PathBuf::from("Album"),
            standalone: false,
            disc: None,
            album_gain: None,
            files: Vec::new(),
            error: Some("no".to_string()),
            unrecorded: None,
            hard_links: HardLinks::Leave,
            heal_reports: Vec::new(),
        });
        assert_eq!(summary.failed_albums, 1);
        assert_eq!(summary.files, 0);
    }

    #[test]
    fn graphs_are_counted_only_when_they_were_asked_for() {
        let mut album = report(Vec::new(), Vec::new());
        let mut summary = Summary::default();
        summary.add(&album);
        assert_eq!((summary.graphs, summary.no_graphs), (0, 0));
        album.files[0].graph = Some(Ok(PathBuf::from("Album/01-spectrograph.png")));
        summary.add(&album);
        assert_eq!((summary.graphs, summary.no_graphs), (1, 0));
        album.files[0].graph = Some(Err("no".to_string()));
        summary.add(&album);
        assert_eq!((summary.graphs, summary.no_graphs), (1, 1));
    }
}
