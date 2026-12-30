//! Reading and writing gain tags. No tag library kept everything else in a file byte-identical
//! (`docs/SPEC.md` §3), so each container gets a small writer of its own.

pub mod ape;
pub mod flac;
pub mod id3;
pub mod mp3;
pub mod mp4;
pub mod ogg;
pub mod riff;
pub mod trailer;
pub mod vorbis;

use std::fmt;
use std::fs::{self, File, FileTimes, OpenOptions};
use std::io;
use std::ops::Range;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use crate::attributes;
use crate::grouping::Identity;
use crate::journal::{Edit, Journal};
use crate::settings::{HardLinks, Settings};
use crate::values::{RG_TAGS, Wanted};

#[derive(Debug)]
pub enum TagError {
    Io(io::Error),
    /// Not a file we can safely edit.
    Invalid(String),
    /// The tags didn't read back as written.
    Unverified(String),
    /// A whole new file didn't pass its guard, so the old one was left in place.
    Unproven(String),
}

impl fmt::Display for TagError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TagError::Io(error) => write!(f, "{error}"),
            TagError::Invalid(message) => f.write_str(message),
            TagError::Unverified(message) => write!(f, "tags did not stick: {message}"),
            TagError::Unproven(message) => write!(f, "write abandoned: {message}"),
        }
    }
}

impl std::error::Error for TagError {}

impl From<io::Error> for TagError {
    fn from(error: io::Error) -> TagError {
        TagError::Io(error)
    }
}

/// One gain tag as it sits in a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    pub key: String,
    pub value: String,
}

/// One tag that needs to change. `name` is the lower-case name from `RG_TAGS`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub name: &'static str,
    pub old: Option<String>,
    pub new: Option<String>,
}

fn matching<'a>(stored: &'a [Stored], name: &'a str) -> impl Iterator<Item = &'a Stored> {
    stored
        .iter()
        .filter(|tag| tag.key.eq_ignore_ascii_case(name))
}

/// What has to change for a file to hold exactly `want`: one upper-case entry per tag. `R128_*`
/// outside Opus isn't ours to touch, so it's left out.
pub fn diff(stored: &[Stored], want: &Wanted, is_opus: bool) -> Vec<Change> {
    let mut changes = Vec::new();
    for (name, new) in want.iter() {
        if name.starts_with("r128_") && !is_opus {
            continue;
        }
        let entries: Vec<_> = matching(stored, name).collect();
        let right = match new {
            None => entries.is_empty(),
            Some(new) => {
                let upper = name.to_ascii_uppercase();
                matches!(entries[..], [only] if only.key == upper && only.value == new)
            }
        };
        if !right {
            let values: Vec<_> = entries.iter().map(|tag| tag.value.as_str()).collect();
            changes.push(Change {
                name,
                old: (!values.is_empty()).then(|| values.join("; ")),
                new: new.map(str::to_string),
            });
        }
    }
    changes
}

/// One tag in a format that keeps a list of them.
trait Entry: Clone {
    /// Its name, if it's a user-defined text tag.
    fn key(&self) -> Option<String>;
    /// How many bytes it takes up.
    fn size(&self) -> usize;
}

/// `R128_*` outside Opus belongs to whatever wrote it, so it isn't one of ours here.
fn is_gain_key(key: &str) -> bool {
    RG_TAGS
        .iter()
        .any(|name| name.starts_with("replaygain_") && key.eq_ignore_ascii_case(name))
}

/// A list of tags once `changes` are made. A change of the same length stays where it is, and new
/// tags go last, so neither shifts a picture. Any other change has to shift what follows, so all
/// the gain tags move to the end of the list, where later edits won't disturb it.
/// With `tidy`, the gain tags move to the end even if nothing else would make them, which is the
/// layout `force_tidy` asks for.
fn edited<T: Entry>(
    entries: &[T],
    changes: &[Change],
    tidy: bool,
    new_entry: impl Fn(&str, &str) -> T,
) -> Vec<T> {
    let holds = |entry: &T, name: &str| {
        entry
            .key()
            .is_some_and(|key| key.eq_ignore_ascii_case(name))
    };
    let is_gain = |entry: &T| entry.key().is_some_and(|key| is_gain_key(&key));
    let new_one = |change: &Change| {
        let value = change.new.as_ref()?;
        Some(new_entry(&change.name.to_ascii_uppercase(), value))
    };
    let stays = |change: &Change| {
        let mut old = entries.iter().filter(|entry| holds(entry, change.name));
        match (old.next(), old.next(), new_one(change)) {
            (None, _, _) => true,
            (Some(only), None, Some(new)) => only.size() == new.size(),
            _ => false,
        }
    };

    if !tidy && changes.iter().all(stays) {
        let is_new = |change: &&Change| !entries.iter().any(|entry| holds(entry, change.name));
        let replaced = entries.iter().map(|entry| {
            changes
                .iter()
                .find(|change| holds(entry, change.name))
                .and_then(new_one)
                .unwrap_or_else(|| entry.clone())
        });
        let added = changes.iter().filter(is_new).filter_map(new_one);
        replaced.chain(added).collect()
    } else {
        let changed = |entry: &T| changes.iter().any(|change| holds(entry, change.name));
        let others = entries.iter().filter(|entry| !is_gain(entry));
        let unchanged = entries.iter().filter(|e| is_gain(e) && !changed(e));
        others
            .chain(unchanged)
            .cloned()
            .chain(changes.iter().filter_map(new_one))
            .collect()
    }
}

/// True if no other tag comes after a gain tag, which is where `edited` leaves them.
fn gains_last<T: Entry>(entries: &[T]) -> bool {
    let is_gain = |entry: &T| entry.key().is_some_and(|key| is_gain_key(&key));
    entries
        .iter()
        .skip_while(|entry| !is_gain(entry))
        .all(is_gain)
}

/// Shows up in the changes when `force_tidy` lays a file out the way an edit would leave it,
/// though none of its tags need to change.
pub const LAYOUT: &str = "layout";

/// How far `force_tidy` goes (`docs/SPEC.md` §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tidy {
    /// Files are laid out only as edits leave them.
    No,
    /// Whatever can be tidied without moving the audio is.
    InPlace,
    /// Everything is, with `tidy_moves_audio`: a FLAC with no padding gets some, and so does an
    /// Ogg file with no room after its comments, by copying the audio into a new file.
    MovingAudio,
}

impl Tidy {
    pub fn of(settings: &Settings) -> Tidy {
        match (settings.force_tidy, settings.tidy_moves_audio) {
            (false, _) => Tidy::No,
            (true, false) => Tidy::InPlace,
            (true, true) => Tidy::MovingAudio,
        }
    }

    fn wanted(self) -> bool {
        self != Tidy::No
    }
}

fn layout(old: &str, new: &str) -> Change {
    Change {
        name: LAYOUT,
        old: Some(old.to_string()),
        new: Some(new.to_string()),
    }
}

/// The parts of an in-place edit that really differ, so that they're all that gets written. Gaps
/// smaller than a filesystem block aren't worth keeping apart.
fn changed_ranges(old: &[u8], new: &[u8]) -> Vec<Range<usize>> {
    const SMALLEST_GAP: usize = 4096;
    let mut ranges: Vec<Range<usize>> = Vec::new();
    for at in 0..old.len() {
        if old[at] != new[at] {
            match ranges.last_mut() {
                Some(last) if at - last.end < SMALLEST_GAP => last.end = at + 1,
                _ => ranges.push(at..at + 1),
            }
        }
    }
    ranges
}

/// The part of an in-place edit that really differs, so that it's all that gets written.
fn changed_range(old: &[u8], new: &[u8]) -> Range<usize> {
    let same_start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let same_end = old[same_start..]
        .iter()
        .rev()
        .zip(new[same_start..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    same_start..old.len() - same_end
}

/// Build a whole new file beside the original and swap it in, so that a failure leaves the
/// original as it was. `build` gets the original to read from and the new file to write to. The
/// new file has to pass any guard on `path` first, so a swap never needs undoing.
fn swap_in(
    path: &Path,
    journal: &Journal,
    build: impl FnOnce(&mut File, &mut File) -> Result<(), TagError>,
) -> Result<(), TagError> {
    swap_in_checked(path, journal, build, |_, _| Ok(()))
}

/// The file a write to `path` changes: the one it points to, if it's a symlink, which stays one.
fn real_path(path: &Path) -> io::Result<PathBuf> {
    if fs::symlink_metadata(path)?.file_type().is_symlink() {
        fs::canonicalize(path)
    } else {
        Ok(path.to_path_buf())
    }
}

/// A new file beside the one at `real`, which only this process can read until `attributes::keep`
/// gives it what the original allows.
fn new_beside(temp: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp)
}

/// `attributes::keep` or `same`'s refusal, which leaves the file as it was and lets the run go on.
fn not_kept(problem: String) -> TagError {
    TagError::Invalid(format!("{problem}, so it was left as it was"))
}

/// Puts `new` in `real`'s place, once it has passed any guard on `path` and has everything `real`
/// has but its bytes, then makes the rename last.
fn put_in_place(path: &Path, real: &Path, temp: &Path, journal: &Journal) -> Result<(), TagError> {
    journal.check_new(path, temp).map_err(TagError::Unproven)?;
    attributes::finish(&File::open(real)?, &File::open(temp)?).map_err(not_kept)?;
    fs::rename(temp, real)?;
    let parent = real.parent().filter(|p| !p.as_os_str().is_empty());
    File::open(parent.unwrap_or(Path::new(".")))?.sync_all()?;
    Ok(())
}

/// Writes `new` over `old`, the bytes of the file at `path`, in place, through the journal, as
/// every other in-place edit is. Only what differs is written, and its proof comes after, in
/// `prove`.
fn write_back(path: &Path, old: &[u8], new: &[u8], journal: &Journal) -> Result<(), TagError> {
    if old.len() == new.len() {
        let edits: Vec<Edit> = changed_ranges(old, new)
            .into_iter()
            .map(|range| Edit {
                offset: range.start as u64,
                old: &old[range.clone()],
                new: &new[range],
            })
            .collect();
        if !edits.is_empty() {
            journal.replace_all(path, &edits)?;
        }
    } else {
        // Everything after the first difference moves, so that's the edit.
        let start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        journal.replace_tail(
            path,
            &[Edit {
                offset: start as u64,
                old: &old[start..],
                new: &new[start..],
            }],
        )?;
    }
    Ok(())
}

/// `swap_in`, where the new file has to pass `check` against the old one, as they stand on disk,
/// before the audio check and before it takes the old one's place. A copy that fails stops the run.
/// A symlink stays a symlink: the file it points to is the one replaced. The new file gets the
/// old one's owner, permissions, ACL and extended attributes, or it doesn't take its place. It's on
/// record in the journal until it's in place, so a crash can't leave it lying in the folder.
///
/// A file with other names (hard links) is never swapped, which would quietly leave them on the
/// old file: `apply` has already chosen to keep them, so the new bytes go back into the one file,
/// in place. This looks again rather than taking `apply`'s word, so that it holds whatever calls
/// it, and for a link made in between.
fn swap_in_checked(
    path: &Path,
    journal: &Journal,
    build: impl FnOnce(&mut File, &mut File) -> Result<(), TagError>,
    check: impl FnOnce(&[u8], &[u8]) -> Result<(), String>,
) -> Result<(), TagError> {
    let real = real_path(path)?;
    let linked = attributes::links_of(&real).is_some();
    let temp = journal.temp_beside(&real)?;

    let result = (|| {
        let mut source = File::open(&real)?;
        let mut out = new_beside(&temp)?;
        if !linked {
            attributes::keep(&source, &out).map_err(not_kept)?;
        }
        build(&mut source, &mut out)?;
        out.sync_all()?;
        let (old, new) = (fs::read(&real)?, fs::read(&temp)?);
        check(&old, &new).map_err(|problem| {
            TagError::Unproven(format!("the new copy was refused: {problem}"))
        })?;
        if linked {
            return write_back(path, &old, &new, journal);
        }
        put_in_place(path, &real, &temp, journal)
    })();
    if result.is_err() || linked {
        let _ = fs::remove_file(&temp);
    }
    // Gone either way now. If this can't be cleared, a later `recover` finds nothing to remove.
    let _ = journal.temp_gone(&temp);
    result
}

/// Run `edit`, then put the file's timestamps back if the settings ask for that.
fn keeping_times(
    path: &Path,
    settings: &Settings,
    edit: impl FnOnce() -> Result<(), TagError>,
) -> Result<(), TagError> {
    let times = if settings.preserve_timestamps {
        let metadata = fs::metadata(path)?;
        Some(
            FileTimes::new()
                .set_accessed(metadata.accessed()?)
                .set_modified(metadata.modified()?),
        )
    } else {
        None
    };
    edit()?;
    if let Some(times) = times {
        OpenOptions::new()
            .write(true)
            .open(path)?
            .set_times(times)?;
    }
    Ok(())
}

/// Tests the edit `journal` is holding for `path`, keeping its timestamps if it has to go back.
/// Returns what was wrong, if it did.
pub fn prove(
    path: &Path,
    settings: &Settings,
    journal: &Journal,
) -> Result<Option<String>, TagError> {
    let mut problem = None;
    keeping_times(path, settings, || {
        problem = journal.prove(path)?;
        Ok(())
    })?;
    Ok(problem)
}

/// Puts back anything `journal` is holding for `path`, after a write that failed.
pub fn undo(path: &Path, settings: &Settings, journal: &Journal) -> Result<(), TagError> {
    keeping_times(path, settings, || Ok(journal.undo(path)?))
}

/// Which writer a file goes to, by its extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Flac,
    Mp3,
    Mp4,
    Riff,
    Ogg,
    Ape,
}

fn format_of(path: &Path) -> Option<Format> {
    let extension = path.extension()?.to_ascii_lowercase();
    match extension.to_str()? {
        "flac" => Some(Format::Flac),
        "mp3" | "mp2" => Some(Format::Mp3),
        "m4a" | "mp4" => Some(Format::Mp4),
        "wav" | "aif" | "aiff" | "aifc" => Some(Format::Riff),
        "ogg" | "oga" | "opus" | "spx" => Some(Format::Ogg),
        "wv" | "ape" | "mpc" | "tak" => Some(Format::Ape),
        _ => None,
    }
}

/// True if a file holds Opus, whatever its extension says. That decides which tags it gets.
pub fn is_opus(path: &Path) -> Result<bool, TagError> {
    match format_of(path) {
        Some(Format::Ogg) => Ok(ogg::OggFile::open(path)?.is_opus()),
        _ => Ok(false),
    }
}

/// What a run needs to know about a file before it can group it.
pub struct Info {
    pub identity: Identity,
    pub stored: Vec<Stored>,
    pub is_opus: bool,
}

/// True if draudio can tag this file.
pub fn is_supported(path: &Path) -> bool {
    format_of(path).is_some()
}

fn unsupported(path: &Path) -> TagError {
    TagError::Invalid(format!(
        "{}: not a format Dr. Audiofile can tag",
        crate::text::shown(path)
    ))
}

/// A file's tags, for any supported format.
pub fn read(path: &Path) -> Result<Info, TagError> {
    let info = |identity, stored, is_opus| Info {
        identity,
        stored,
        is_opus,
    };
    match format_of(path).ok_or_else(|| unsupported(path))? {
        Format::Flac => {
            let file = flac::FlacFile::open(path)?;
            Ok(info(file.identity(), file.stored(), false))
        }
        Format::Mp3 => {
            let file = mp3::Mp3File::open(path)?;
            Ok(info(file.identity(), file.stored(), false))
        }
        Format::Mp4 => {
            let file = mp4::Mp4File::open(path)?;
            Ok(info(file.identity(), file.stored(), false))
        }
        Format::Riff => {
            let file = riff::RiffFile::open(path)?;
            Ok(info(file.identity(), file.stored(), false))
        }
        Format::Ogg => {
            let file = ogg::OggFile::open(path)?;
            Ok(info(file.identity(), file.stored(), file.is_opus()))
        }
        Format::Ape => {
            let file = ape::ApeFile::open(path)?;
            Ok(info(file.identity(), file.stored(), false))
        }
    }
}

/// What `apply` would change in any supported file, without writing anything.
///
/// With `tidy`, as `force_tidy` asks, a file whose layout isn't the one an edit would leave gets a
/// `LAYOUT` change, even if its tags are right.
pub fn plan(path: &Path, want: &Wanted, tidy: Tidy) -> Result<Vec<Change>, TagError> {
    match format_of(path).ok_or_else(|| unsupported(path))? {
        Format::Flac => flac::plan(path, want, tidy),
        Format::Mp3 => mp3::plan(path, want, tidy),
        Format::Mp4 => mp4::plan(path, want, tidy),
        Format::Riff => riff::plan(path, want, tidy),
        Format::Ogg => ogg::plan(path, want, tidy),
        Format::Ape => ape::plan(path, want, tidy),
    }
}

/// Bring any supported file's gain tags in line with `want`. See each format's `apply`. A file
/// this process can't write is left alone, however it would be written. A file with other names
/// (hard links) is written as `hard_links` says: refused, kept as one file, or split off into a
/// file of its own.
pub fn apply(
    path: &Path,
    want: &Wanted,
    settings: &Settings,
    journal: &Journal,
) -> Result<Vec<Change>, TagError> {
    let format = format_of(path).ok_or_else(|| unsupported(path))?;
    if attributes::read_only(path) {
        return Err(TagError::Invalid(READ_ONLY.to_string()));
    }
    let Some(links) = attributes::links_of(path) else {
        return apply_as(format, path, want, settings, journal);
    };
    match settings.hard_links {
        HardLinks::Leave => Err(TagError::Invalid(format!(
            "it has {} names (hard links) now, and hard_links leaves those alone",
            links.names
        ))),
        // In place, or `swap_in_checked` puts the new bytes back into the one file.
        HardLinks::Keep => apply_as(format, path, want, settings, journal),
        HardLinks::Split => split(format, path, want, settings, journal),
    }
}

/// Why a file that can't be written is left alone.
pub const READ_ONLY: &str = "it's read-only, so it was left as it was";

fn apply_as(
    format: Format,
    path: &Path,
    want: &Wanted,
    settings: &Settings,
    journal: &Journal,
) -> Result<Vec<Change>, TagError> {
    match format {
        Format::Flac => flac::apply(path, want, settings, journal),
        Format::Mp3 => mp3::apply(path, want, settings, journal),
        Format::Mp4 => mp4::apply(path, want, settings, journal),
        Format::Riff => riff::apply(path, want, settings, journal),
        Format::Ogg => ogg::apply(path, want, settings, journal),
        Format::Ape => ape::apply(path, want, settings, journal),
    }
}

/// Writes the file at `path`, which has other names, as a new file of its own, so that the other
/// names keep the old one untouched: a copy (a reflink, where the filesystem has them) is made
/// beside it with everything the old one has, written as any file of its format is, and swapped
/// in once it passes `path`'s guard. Nothing is copied if nothing would change.
fn split(
    format: Format,
    path: &Path,
    want: &Wanted,
    settings: &Settings,
    journal: &Journal,
) -> Result<Vec<Change>, TagError> {
    if plan(path, want, Tidy::of(settings))?.is_empty() {
        return Ok(Vec::new());
    }
    let real = real_path(path)?;
    let temp = journal.temp_beside(&real)?;
    let result = (|| {
        let mut source = File::open(&real)?;
        let mut out = new_beside(&temp)?;
        attributes::keep(&source, &out).map_err(not_kept)?;
        // A File to File copy, which Linux makes with copy_file_range: a reflink on btrfs and XFS,
        // and a copy on the server on a network share.
        io::copy(&mut source, &mut out)?;
        if settings.preserve_timestamps {
            let metadata = source.metadata()?;
            out.set_times(
                FileTimes::new()
                    .set_accessed(metadata.accessed()?)
                    .set_modified(metadata.modified()?),
            )?;
        }
        out.sync_all()?;
        drop(out);
        // The copy has one name and no guard, so it's written as any file is, and proved below.
        let changes = apply_as(format, &temp, want, settings, journal)?;
        put_in_place(path, &real, &temp, journal)?;
        Ok(changes)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    let _ = journal.temp_gone(&temp);
    result
}

/// True if every expected tag is there, in any case, and equal where a value is given.
pub fn is_complete(stored: &[Stored], expected: &[(&str, Option<String>)]) -> bool {
    expected.iter().all(|(name, value)| {
        let entries: Vec<_> = matching(stored, name).collect();
        let present = entries.iter().any(|tag| !tag.value.trim().is_empty());
        let equal = match value {
            None => true,
            Some(value) => matches!(entries[..], [only] if only.value == *value),
        };
        present && equal
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rsgain::{AlbumScans, Measurement, Scan};
    use crate::settings::Settings;
    use crate::values::{expected_tags, wanted_tags};

    #[derive(Clone, Debug, PartialEq)]
    struct Tag(&'static str);

    impl Entry for Tag {
        fn key(&self) -> Option<String> {
            Some(self.0.to_string())
        }
        fn size(&self) -> usize {
            self.0.len()
        }
    }

    #[test]
    fn tidy_puts_the_gain_tags_last_and_only_when_asked() {
        let gain = Tag("REPLAYGAIN_TRACK_GAIN");
        let tags = vec![Tag("TITLE"), gain.clone(), Tag("PICTURE")];
        assert!(!gains_last(&tags));
        assert!(gains_last(&[Tag("TITLE"), gain.clone()]));
        assert!(gains_last(&[Tag("TITLE")]), "no gain tags is tidy too");
        let new_tag = |_: &str, _: &str| Tag("NEW");
        assert_eq!(edited(&tags, &[], false, new_tag), tags);
        assert_eq!(
            edited(&tags, &[], true, new_tag),
            [Tag("TITLE"), Tag("PICTURE"), gain]
        );
    }

    fn stored(pairs: &[(&str, &str)]) -> Vec<Stored> {
        pairs
            .iter()
            .map(|(key, value)| Stored {
                key: key.to_string(),
                value: value.to_string(),
            })
            .collect()
    }

    fn want() -> Wanted {
        let scan = Scan {
            tracks: vec![Measurement {
                gain: "-6.54".to_string(),
                peak: "0.988553".to_string(),
            }],
            album: Some(Measurement {
                gain: "-7.10".to_string(),
                peak: "1.020000".to_string(),
            }),
        };
        let scans = AlbumScans {
            replaygain: Some(scan),
            r128: None,
        };
        wanted_tags(&Settings::default(), &scans, 0, false, false).unwrap()
    }

    const RIGHT: [(&str, &str); 4] = [
        ("REPLAYGAIN_TRACK_GAIN", "-6.54 dB"),
        ("REPLAYGAIN_TRACK_PEAK", "0.988553"),
        ("REPLAYGAIN_ALBUM_GAIN", "-7.10 dB"),
        ("REPLAYGAIN_ALBUM_PEAK", "1.020000"),
    ];

    fn names(changes: &[Change]) -> Vec<&str> {
        changes.iter().map(|change| change.name).collect()
    }

    #[test]
    fn differences_a_block_apart_stay_apart() {
        let old = vec![0; 20_000];
        let mut new = old.clone();
        new[10] = 1;
        new[12] = 1;
        new[15_000] = 1;
        assert_eq!(changed_ranges(&old, &new), [10..13, 15_000..15_001]);
        assert_eq!(changed_ranges(&old, &old), []);
    }

    #[test]
    fn nothing_to_do_when_every_tag_is_right() {
        assert_eq!(diff(&stored(&RIGHT), &want(), false), []);
    }

    #[test]
    fn missing_tags_are_added() {
        let changes = diff(&stored(&RIGHT[..3]), &want(), false);
        assert_eq!(names(&changes), ["replaygain_album_peak"]);
        assert_eq!(changes[0].old, None);
        assert_eq!(changes[0].new.as_deref(), Some("1.020000"));
    }

    #[test]
    fn a_wrong_value_is_a_change() {
        let mut tags = RIGHT.to_vec();
        tags[0].1 = "-1.00 dB";
        let changes = diff(&stored(&tags), &want(), false);
        assert_eq!(names(&changes), ["replaygain_track_gain"]);
        assert_eq!(changes[0].old.as_deref(), Some("-1.00 dB"));
    }

    #[test]
    fn a_right_value_under_another_spelling_is_a_change() {
        let mut tags = RIGHT.to_vec();
        tags[0].0 = "replaygain_track_gain";
        assert_eq!(
            names(&diff(&stored(&tags), &want(), false)),
            ["replaygain_track_gain"]
        );
    }

    #[test]
    fn the_same_tag_twice_is_a_change_and_shows_both_values() {
        let mut tags = RIGHT.to_vec();
        tags.push(("replaygain_track_gain", "-2.00 dB"));
        let changes = diff(&stored(&tags), &want(), false);
        assert_eq!(names(&changes), ["replaygain_track_gain"]);
        assert_eq!(changes[0].old.as_deref(), Some("-6.54 dB; -2.00 dB"));
    }

    #[test]
    fn stale_tags_are_removed() {
        let mut tags = RIGHT.to_vec();
        tags.push(("REPLAYGAIN_TRACK_RANGE", "5 dB"));
        tags.push(("REPLAYGAIN_REFERENCE_LOUDNESS", "-18.00 LUFS"));
        let changes = diff(&stored(&tags), &want(), false);
        assert_eq!(
            names(&changes),
            ["replaygain_reference_loudness", "replaygain_track_range"]
        );
        assert!(changes.iter().all(|change| change.new.is_none()));
    }

    #[test]
    fn r128_outside_opus_is_left_alone() {
        let mut tags = RIGHT.to_vec();
        tags.push(("R128_TRACK_GAIN", "-100"));
        assert_eq!(diff(&stored(&tags), &want(), false), []);
        assert_eq!(
            names(&diff(&stored(&tags), &want(), true)),
            ["r128_track_gain"]
        );
    }

    #[test]
    fn completeness_ignores_case_but_not_emptiness() {
        let settings = Settings::default();
        let expected = expected_tags(&settings, false);
        assert!(is_complete(&stored(&RIGHT), &expected));

        let mut lower = RIGHT.to_vec();
        lower[0].0 = "replaygain_track_gain";
        assert!(is_complete(&stored(&lower), &expected));

        let mut empty = RIGHT.to_vec();
        empty[0].1 = "  ";
        assert!(!is_complete(&stored(&empty), &expected));
        assert!(!is_complete(&stored(&RIGHT[..3]), &expected));
    }

    #[test]
    fn completeness_pins_the_reference_loudness() {
        let settings = Settings {
            reference_loudness: true,
            ..Settings::default()
        };
        let expected = expected_tags(&settings, false);
        let mut tags = RIGHT.to_vec();
        tags.push(("REPLAYGAIN_REFERENCE_LOUDNESS", "-20.00 LUFS"));
        assert!(!is_complete(&stored(&tags), &expected));
        tags[4].1 = "-18.00 LUFS";
        assert!(is_complete(&stored(&tags), &expected));
    }
}
