//! Rip logs: what a ripper wrote down about each track as it came off a CD, and whether the files
//! beside a log are still that audio (`docs/SPEC.md` §9).
//!
//! EAC, dBpoweramp, XLD, CUERipper, whipper and Rubyripper each keep a CRC-32 of every track's
//! samples, and most keep the track's AccurateRip checksum too, which others who ripped the same pressing can confirm. A file whose
//! samples give the log's CRC is bit for bit the audio that was ripped, whatever has happened to its
//! name, tags or encoding since. So files are matched to tracks by their audio, never by name:
//! names rarely survive tagging, and many logs were written on someone else's computer.
//!
//! Logs are read by their layout rather than their words wherever that's enough, because EAC
//! writes them in its user's language: a Russian log says `CRC копии`, not `Copy CRC`.

mod audio;
mod compare;
mod cueripper;
mod dbpoweramp;
mod eac;
mod rubyripper;
mod whipper;
mod xld;

use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use crate::grouping::Identity;

pub(crate) use audio::{Counter, silence};
pub use audio::{Fingerprint, NotCompared, fingerprint, needs_ffmpeg};
pub use audio::{Stretch, silence_crc};
pub use compare::{Disc, FolderReport, Outcome, Pregap, TrackReport, compare, may_have_silence};
pub(crate) use compare::{disc_in_name, number_in_name};

/// Frames in a CD sector: 2,352 bytes of 16-bit stereo.
pub const FRAMES_PER_SECTOR: u64 = 588;

/// Which program wrote a log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ripper {
    Eac,
    Dbpoweramp,
    Xld,
    CueRipper,
    Whipper,
    Rubyripper,
}

impl Ripper {
    pub fn name(self) -> &'static str {
        match self {
            Ripper::Eac => "EAC",
            Ripper::Dbpoweramp => "dBpoweramp",
            Ripper::Xld => "XLD",
            Ripper::CueRipper => "CUERipper",
            Ripper::Whipper => "whipper",
            Ripper::Rubyripper => "Rubyripper",
        }
    }
}

/// One disc's rip, as one log records it. A log file can hold more than one.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Rip {
    pub ripper: Option<Ripper>,
    /// The version the log names, like `V1.3` or `Release 17.7`, if it names one.
    pub version: Option<String>,
    /// The disc's table of contents, if the log has one, or of the range ripped, if that isn't all
    /// of it (`keep_range`).
    pub toc: Vec<Toc>,
    pub tracks: Vec<Track>,
    /// The whole disc ripped as one file, an image, which has one CRC for every track in turn.
    pub image: Option<Image>,
}

impl Rip {
    /// "EAC V1.3", or the ripper alone if the log names no version.
    pub fn describe(&self) -> String {
        let ripper = self.ripper.map_or("a ripper", Ripper::name);
        match &self.version {
            Some(version) => format!("{ripper} {version}"),
            None => ripper.to_string(),
        }
    }

    /// The CRC of the image a rip of each track on its own joins into, from track 1 to the end:
    /// each track's CRC combined over its length in the table of contents, with no audio read.
    /// Only a rip with a TOC and a CRC of every sample of every track has one. A rip that left the
    /// gaps out, or counted only samples that aren't zero, gives a CRC no join has, which fails
    /// safe.
    pub fn tracks_crc(&self) -> Option<u32> {
        if self.toc.is_empty() {
            return None;
        }
        let mut toc = self.toc.clone();
        toc.sort_by_key(|entry| entry.number);
        let mut joined = crc32fast::Hasher::new();
        for entry in &toc {
            let track = self
                .tracks
                .iter()
                .find(|track| track.number == entry.number)?;
            let crc = track.copy.or(track.test)?;
            let bytes = u64::from(self.sectors(entry.number)?) * FRAMES_PER_SECTOR * 4;
            joined.combine(&crc32fast::Hasher::new_with_initial_len(crc, bytes));
        }
        Some(joined.finalize())
    }

    /// Narrows a rip of a range of the disc to what the range holds, since its image's CRC is of
    /// that alone: the tracks in it, and the stretch before track 1 as track 0, the hidden track,
    /// if it's in it, counted from the range's first sector, where its image starts. A range that
    /// doesn't start and end where tracks do leaves no table of contents, so its files are judged
    /// as an image with none. A range of the whole disc, with or without that stretch, is no range.
    fn keep_range(&mut self) {
        let Some(image) = &mut self.image else {
            return;
        };
        let Some((first, last)) = image.range else {
            return;
        };
        let (Some(start), Some(end)) = (
            self.toc.iter().map(|entry| entry.start).min(),
            self.toc
                .iter()
                .map(|entry| entry.start + entry.sectors)
                .max(),
        ) else {
            return;
        };
        if (first == 0 || first == start) && last + 1 == end {
            image.range = None;
            return;
        }
        let mut pieces: Vec<Toc> = Vec::new();
        if start > 0 {
            pieces.push(Toc {
                number: 0,
                start: 0,
                sectors: start,
            });
        }
        pieces.extend(self.toc.iter().copied());
        pieces.sort_by_key(|piece| piece.start);
        let held: Vec<Toc> = pieces
            .into_iter()
            .filter(|piece| piece.start >= first && piece.start + piece.sectors <= last + 1)
            .collect();
        let tiles = held.first().is_some_and(|piece| piece.start == first)
            && held
                .last()
                .is_some_and(|piece| piece.start + piece.sectors == last + 1)
            && held
                .windows(2)
                .all(|pair| pair[0].start + pair[0].sectors == pair[1].start);
        self.toc = if tiles {
            held.into_iter()
                .map(|piece| Toc {
                    start: piece.start - first,
                    ..piece
                })
                .collect()
        } else {
            Vec::new()
        };
    }

    /// How long track `number` is in sectors, from the log's own figures.
    pub fn sectors(&self, number: u32) -> Option<u32> {
        let track = self.tracks.iter().find(|track| track.number == number);
        track.and_then(|track| track.sectors).or_else(|| {
            let toc = self.toc.iter().find(|toc| toc.number == number)?;
            Some(toc.sectors)
        })
    }
}

/// A track's place on the disc.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Toc {
    pub number: u32,
    pub start: u32,
    pub sectors: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Track {
    pub number: u32,
    /// The name the ripper gave its file, without its folder.
    pub filename: Option<String>,
    /// Its length in sectors, if the log gives it beside the track (dBpoweramp's LBAs).
    pub sectors: Option<u32>,
    /// The CRC-32 of its samples as written, and of the test read before, if there was one.
    pub copy: Option<u32>,
    pub test: Option<u32>,
    /// The CRC-32 of only the samples that aren't zero, which XLD gives beside the other.
    pub skip_zero: Option<u32>,
    pub accuraterip: Option<AccurateRip>,
}

impl Track {
    /// Every CRC-32 the log has for it.
    pub fn crcs(&self) -> impl Iterator<Item = u32> + '_ {
        [self.copy, self.test, self.skip_zero].into_iter().flatten()
    }
}

/// What a log says AccurateRip made of a track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AccurateRip {
    /// The track's AccurateRip checksums, worked out from the rip itself.
    pub v1: Option<u32>,
    pub v2: Option<u32>,
    pub verdict: Verdict,
    /// How many other rips agreed, if it says.
    pub confidence: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Verdict {
    /// The database had the same checksum from other rips of the disc.
    Accurate,
    /// The database had the disc, with other checksums for this track.
    NotAccurate,
    /// The database didn't have the disc.
    NotInDatabase,
    #[default]
    Unknown,
}

/// A whole disc ripped as one file, or a range of it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Image {
    pub filename: Option<String>,
    pub copy: Option<u32>,
    pub test: Option<u32>,
    /// The disc's sectors EAC was given to rip, first and last, when they aren't the whole disc,
    /// as `Selected range (Sectors 0-32999)` says: its CRC is of that range alone.
    pub range: Option<(u32, u32)>,
}

/// A log's text. EAC 1.x and dBpoweramp write UTF-16 with a byte order mark, others write UTF-8,
/// and older EAC logs are in the code page of the computer that ripped them, often Windows-1251
/// for Russian. Only the layout matters for reading one, which is plain ASCII in each.
pub fn text_of(bytes: &[u8]) -> String {
    if let Some((encoding, skip)) = encoding_rs::Encoding::for_bom(bytes) {
        return encoding
            .decode_without_bom_handling(&bytes[skip..])
            .0
            .into_owned();
    }
    // UTF-16 with no mark still has a zero byte beside every ASCII letter.
    let zeros = bytes
        .iter()
        .take(200)
        .skip(1)
        .step_by(2)
        .filter(|&&b| b == 0)
        .count();
    if bytes.len() > 40 && zeros * 10 > bytes.len().min(200) / 2 * 9 {
        return encoding_rs::UTF_16LE
            .decode_without_bom_handling(bytes)
            .0
            .into_owned();
    }
    match std::str::from_utf8(bytes) {
        Ok(text) => text.to_string(),
        Err(_) => {
            use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
            let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
            detector.feed(bytes, true);
            let encoding = detector.guess(None, Utf8Detection::Deny);
            encoding.decode_without_bom_handling(bytes).0.into_owned()
        }
    }
}

/// Every rip a log holds, or none if it isn't a rip log Dr. Audiofile knows.
pub fn parse(text: &str) -> Vec<Rip> {
    // CUE Medic's own report holds every track's CRC, and would prove its own heal.
    if crate::medic::heal_report::is_heal_report(text) {
        return Vec::new();
    }
    let head: String = text.chars().take(4000).collect();
    let opens = |words: &str| {
        head.lines()
            .filter(|line| !line.trim().is_empty())
            .take(3)
            .any(|line| line.contains(words))
    };
    let rips = if cueripper::is_cueripper(&head) {
        cueripper::parse(text)
    } else if head.contains("Exact Audio Copy V") || head.lines().any(eac::opening) {
        eac::parse(text)
    } else if head.contains("X Lossless Decoder") {
        xld::parse(text)
    } else if opens("Log created by: whipper") {
        whipper::parse(text)
    } else if opens("Rubyripper") {
        rubyripper::parse(text)
    } else if text.contains("Ripped LBA ") {
        dbpoweramp::parse(text)
    } else {
        Vec::new()
    };
    rips.into_iter()
        .filter(|rip| !rip.tracks.is_empty() || rip.image.is_some())
        .collect()
}

/// The largest file read as a log. Real ones are a few kilobytes.
const LARGEST_LOG: u64 = 4 << 20;

/// The rips in a file, if it's a rip log: `.log` or `.txt`, small, and in a ripper's layout.
pub fn read(path: &Path) -> io::Result<Vec<Rip>> {
    let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
    if extension != "log" && extension != "txt" {
        return Ok(Vec::new());
    }
    let metadata = fs::metadata(path)?;
    if !metadata.is_file() || metadata.len() > LARGEST_LOG {
        return Ok(Vec::new());
    }
    Ok(parse(&text_of(&fs::read(path)?)))
}

/// A folder with rip logs in it, and the audio files they may be about.
#[derive(Debug, Default)]
pub struct Folder {
    pub path: PathBuf,
    /// Each log, with the rips it holds.
    pub logs: Vec<(PathBuf, Vec<Rip>)>,
    /// Audio files in it, and in folders under it without logs of their own, like `DISC 01`.
    pub files: Vec<PathBuf>,
}

/// How far below a log its files can be: an album's log with its discs in folders of their own.
const DEPTH: usize = 2;

/// Every folder with a rip log under `paths`, each with the audio files it covers. A file belongs
/// to the nearest folder above it with a log, up to two folders up.
pub fn folders(paths: &[PathBuf]) -> io::Result<Vec<Folder>> {
    let mut found: Found = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for path in paths {
        let metadata = fs::metadata(path).map_err(|_| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("{}: no such folder", crate::text::shown(path)),
            )
        })?;
        if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{}: name folders, which logs sit in",
                    crate::text::shown(path)
                ),
            ));
        }
        walk(path, &mut found, &mut seen)?;
    }
    let with_logs: Vec<usize> = (0..found.len())
        .filter(|&i| !found[i].1.is_empty())
        .collect();
    let mut folders: Vec<Folder> = with_logs
        .iter()
        .map(|&i| Folder {
            path: found[i].0.clone(),
            logs: std::mem::take(&mut found[i].1),
            files: Vec::new(),
        })
        .collect();
    let mut alone = Vec::new();
    for (dir, _, files) in &found {
        let owner = dir
            .ancestors()
            .take(DEPTH + 1)
            .find_map(|above| folders.iter().position(|folder| folder.path == above));
        match owner {
            Some(owner) => folders[owner].files.extend(files.iter().cloned()),
            None if !files.is_empty() => alone.push((dir, files)),
            None => {}
        }
    }
    // Picard, giving each disc a folder, moves every disc's log into the first disc's. So audio
    // with no log of its own, or above it, is covered by the logs beside it, when they're another
    // disc's of the same release: then each disc is proved by whichever log its CRCs are of.
    for (dir, files) in alone {
        let Some(parent) = dir.parent() else {
            continue;
        };
        let has_sheet = || {
            fs::read_dir(dir).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    entry
                        .path()
                        .extension()
                        .is_some_and(|e| e.eq_ignore_ascii_case("cue"))
                })
            })
        };
        let beside = folders.iter().position(|folder| {
            let own = folder
                .files
                .iter()
                .filter(|file| file.parent() == Some(&folder.path));
            folder.path.parent() == Some(parent)
                && files
                    .iter()
                    .min()
                    .zip(own.min())
                    .is_some_and(|(first, own)| other_disc_of_release(first, own))
        });
        // A disc image is cut by its sheet, and a log covering it would be taken for the image's.
        if let Some(beside) = beside
            && !has_sheet()
        {
            folders[beside].files.extend(files.iter().cloned());
        }
    }
    for folder in &mut folders {
        folder.files.sort();
        folder.logs.sort_by(|a, b| a.0.cmp(&b.0));
    }
    folders.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(folders)
}

/// The folders with rip logs that cover `files`, as `folders` finds them, each with every file it
/// covers, which a disc's comparison needs: from the nearest folder above each file with a log in
/// it, up to two up, or failing that the file's own folder and each folder beside it with a log of
/// another disc of its release. Only those are read, not everything beside them, which in a library
/// kept in one flat folder is all of it. A file no log covers is in none of them.
pub fn covering(files: &[PathBuf]) -> io::Result<Vec<Folder>> {
    let mut logged = std::collections::HashMap::new();
    let mut has_log = |dir: &Path| -> bool {
        *logged.entry(dir.to_path_buf()).or_insert_with(|| {
            fs::read_dir(dir).is_ok_and(|entries| {
                entries.flatten().any(|entry| {
                    let path = entry.path();
                    !crate::library::is_audio(&path)
                        && read(&path).is_ok_and(|rips| !rips.is_empty())
                })
            })
        })
    };
    let mut roots: Vec<PathBuf> = Vec::new();
    let mut looked = std::collections::HashSet::new();
    for file in files {
        // A path as it was typed has no folders above the first it names.
        let mut parent = match std::path::absolute(file)?.parent() {
            Some(parent) => parent.to_path_buf(),
            None => continue,
        };
        if parent
            .components()
            .any(|part| part == std::path::Component::ParentDir)
        {
            parent = fs::canonicalize(&parent)?;
        }
        if !looked.insert(parent.clone()) {
            continue;
        }
        let covers = parent
            .ancestors()
            .take(DEPTH + 1)
            .find(|dir| has_log(dir))
            .map(Path::to_path_buf);
        let found = match covers {
            Some(root) => vec![root],
            None => {
                let mut discs = other_discs(&parent, &mut has_log);
                if !discs.is_empty() {
                    discs.push(parent);
                }
                discs
            }
        };
        for root in found {
            if !roots.iter().any(|known| root.starts_with(known)) {
                roots.retain(|known| !known.starts_with(&root));
                roots.push(root);
            }
        }
    }
    if roots.is_empty() {
        return Ok(Vec::new());
    }
    let wanted: std::collections::HashSet<(u64, u64)> =
        files.iter().filter_map(|file| identity(file)).collect();
    Ok(folders(&roots)?
        .into_iter()
        .filter(|folder| {
            folder
                .files
                .iter()
                .any(|file| identity(file).is_some_and(|id| wanted.contains(&id)))
        })
        .collect())
}

/// The folders beside `dir` with a log in them, whose audio is another disc of the release `dir`'s
/// is of. A release of one disc has no other, so nothing beside it is read.
fn other_discs(dir: &Path, has_log: &mut impl FnMut(&Path) -> bool) -> Vec<PathBuf> {
    let first = |dir: &Path| {
        fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| crate::library::is_audio(path))
            .min()
    };
    let Some(own) = first(dir) else {
        return Vec::new();
    };
    let several = crate::tags::read(&own).is_ok_and(|info| {
        let disc = info.identity.disc;
        let (number, total) = disc.split_once('/').unwrap_or((&disc, ""));
        !number.trim().is_empty() && total.trim() != "1"
    });
    let Some(entries) = dir.parent().and_then(|above| fs::read_dir(above).ok()) else {
        return Vec::new();
    };
    if !several {
        return Vec::new();
    }
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path != dir && path.is_dir() && has_log(path))
        .filter(|path| first(path).is_some_and(|theirs| other_disc_of_release(&own, &theirs)))
        .collect()
}

/// A file's device and inode, which no spelling of its path changes.
pub fn identity(path: &Path) -> Option<(u64, u64)> {
    fs::metadata(path).ok().map(|m| (m.dev(), m.ino()))
}

/// True if `one` is of another disc of the release `other` is of: the same MusicBrainz release,
/// or with neither having one, the same album; and each with a disc number, not the same one.
fn other_disc_of_release(one: &Path, other: &Path) -> bool {
    let read = |path: &Path| crate::tags::read(path).ok().map(|info| info.identity);
    let (Some(one), Some(other)) = (read(one), read(other)) else {
        return false;
    };
    let disc = |identity: &Identity| -> Option<u32> {
        let number = identity.disc.split('/').next()?.trim().parse().ok()?;
        (number > 0).then_some(number)
    };
    let release = |identity: &Identity| identity.albumid.trim().to_lowercase();
    let album = |identity: &Identity| crate::grouping::album_key(&identity.album);
    let same = if release(&one).is_empty() && release(&other).is_empty() {
        !album(&one).is_empty() && album(&one) == album(&other)
    } else {
        release(&one) == release(&other)
    };
    same && matches!((disc(&one), disc(&other)), (Some(a), Some(b)) if a != b)
}

/// Rip logs and audio put together by hand with `--log`, rather than found: only the logs named
/// prove anything, and only the audio named is proved.
#[derive(Debug)]
pub struct Named {
    /// The logs and audio, as if one folder held them, at the deepest folder above all the audio.
    pub folder: Folder,
    /// Rip logs beside the audio, or up to two folders above it, that weren't named, so aren't used.
    pub unused: Vec<PathBuf>,
}

/// Why a path named can't be used.
fn unusable(path: &Path, error: &io::Error) -> String {
    let why = if error.kind() == io::ErrorKind::NotFound {
        "no such file or folder".to_string()
    } else {
        error.to_string()
    };
    format!("{}: {why}", crate::text::shown(path))
}

/// The rips in a log named by hand, whatever its extension. Anything that isn't a rip log is an
/// error, since it was named to be one.
fn read_named(path: &Path) -> Result<Vec<Rip>, String> {
    let shown = crate::text::shown(path);
    let metadata = fs::metadata(path).map_err(|error| unusable(path, &error))?;
    if !metadata.is_file() {
        return Err(format!("{shown}: isn't a file, so it can't be a rip log"));
    }
    if metadata.len() > LARGEST_LOG {
        return Err(format!("{shown}: is too large to be a rip log"));
    }
    let bytes = fs::read(path).map_err(|error| unusable(path, &error))?;
    let text = text_of(&bytes);
    if crate::medic::heal_report::is_heal_report(&text) {
        return Err(format!(
            "{shown}: is CUE Medic's heal report, which proves nothing, not a rip log"
        ));
    }
    let rips = parse(&text);
    if rips.is_empty() {
        return Err(format!(
            "{shown}: isn't a rip log from EAC, dBpoweramp, XLD, CUERipper, whipper or Rubyripper"
        ));
    }
    Ok(rips)
}

/// The logs `logs` names, and the audio `audio` names: each file named, and the audio directly in
/// each folder named, but not in the folders under it. Anything named that can't be used is an
/// error, so that what's proved is exactly what was asked for, and nothing is left to a search.
pub fn named(logs: &[PathBuf], audio: &[PathBuf]) -> Result<Named, String> {
    let mut rips_named = Vec::new();
    let mut named_logs = std::collections::HashSet::new();
    for path in logs {
        let rips = read_named(path)?;
        let real = fs::canonicalize(path).map_err(|error| unusable(path, &error))?;
        if named_logs.insert(real) {
            rips_named.push((path.clone(), rips));
        }
    }
    let mut files = Vec::new();
    let mut named_files = std::collections::HashSet::new();
    let mut take = |path: PathBuf| -> Result<(), String> {
        let real = fs::canonicalize(&path).map_err(|error| unusable(&path, &error))?;
        if named_files.insert(real) {
            files.push(path);
        }
        Ok(())
    };
    for path in audio {
        // Whole paths, so that the folder above them all is one, however they were named.
        let path = std::path::absolute(path).map_err(|error| unusable(path, &error))?;
        let shown = crate::text::shown(&path);
        let metadata = fs::metadata(&path).map_err(|error| unusable(&path, &error))?;
        if metadata.is_dir() {
            let mut here = Vec::new();
            for entry in fs::read_dir(&path).map_err(|error| unusable(&path, &error))? {
                let entry = entry.map_err(|error| unusable(&path, &error))?.path();
                if fs::metadata(&entry).is_ok_and(|metadata| metadata.is_file())
                    && crate::library::is_audio(&entry)
                {
                    here.push(entry);
                }
            }
            if here.is_empty() {
                return Err(format!(
                    "{shown}: has no audio of its own. Name the folders under it that hold the \
                     audio, or the files"
                ));
            }
            here.sort();
            for file in here {
                take(file)?;
            }
        } else if metadata.is_file() {
            if !crate::library::is_audio(&path) {
                return Err(format!("{shown}: isn't audio"));
            }
            take(path)?;
        } else {
            return Err(format!("{shown}: isn't a file or a folder"));
        }
    }
    if files.is_empty() {
        return Err("name the audio the logs are of, as well as the logs".to_string());
    }
    files.sort();
    let mut folder = files[0].parent().unwrap_or(Path::new("/")).to_path_buf();
    while !files.iter().all(|file| file.starts_with(&folder)) && folder.pop() {}
    // The logs a search would have found, so that it's plain they weren't used.
    let mut looked = std::collections::HashSet::new();
    let mut unused = Vec::new();
    for file in &files {
        for above in file.ancestors().skip(1).take(DEPTH + 1) {
            if !looked.insert(above.to_path_buf()) {
                continue;
            }
            let Ok(entries) = fs::read_dir(above) else {
                continue;
            };
            // `read` looks at a name's extension before anything else, so a library's root with
            // thousands of folders in it costs no more than listing it.
            for entry in entries.flatten() {
                let path = entry.path();
                if read(&path).is_ok_and(|rips| !rips.is_empty())
                    && fs::canonicalize(&path).is_ok_and(|real| !named_logs.contains(&real))
                {
                    unused.push(path);
                }
            }
        }
    }
    unused.sort();
    rips_named.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(Named {
        folder: Folder {
            path: folder,
            logs: rips_named,
            files,
        },
        unused,
    })
}

/// Each folder walked, with its logs and audio files.
type Found = Vec<(PathBuf, Vec<(PathBuf, Vec<Rip>)>, Vec<PathBuf>)>;

fn walk(
    folder: &Path,
    found: &mut Found,
    seen: &mut std::collections::HashSet<(u64, u64)>,
) -> io::Result<()> {
    let metadata = fs::metadata(folder)?;
    if !seen.insert((metadata.dev(), metadata.ino())) {
        return Ok(());
    }
    let mut logs = Vec::new();
    let mut files = Vec::new();
    let mut folders = Vec::new();
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        match fs::metadata(&path).map(|metadata| metadata.file_type()) {
            Ok(kind) if kind.is_dir() => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if !crate::library::is_hidden(&name) && !crate::library::is_skipped(&name) {
                    folders.push(path);
                }
            }
            Ok(kind) if kind.is_file() => {
                if crate::library::is_audio(&path) {
                    files.push(path);
                } else if let Ok(rips) = read(&path)
                    && !rips.is_empty()
                {
                    logs.push((path, rips));
                }
            }
            _ => {}
        }
    }
    found.push((folder.to_path_buf(), logs, files));
    folders.sort();
    for path in folders {
        walk(&path, found, seen)?;
    }
    Ok(())
}

/// An 8-digit hexadecimal number, as logs write CRCs.
fn hex8(word: &str) -> Option<u32> {
    let word = word.trim();
    (word.len() == 8 && word.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(word, 16).ok())
        .flatten()
}

/// Every `[XXXXXXXX]` in a line, in order.
fn bracketed(line: &str) -> Vec<u32> {
    line.split('[')
        .skip(1)
        .filter_map(|part| hex8(part.split(']').next()?))
        .collect()
}

/// A row of the table of contents EAC and XLD both draw:
/// `  1  |  0:00.00 |  7:13.73 |   0    |  32547 `, with the last two its first and last sectors.
fn toc_row(line: &str) -> Option<Toc> {
    let cells: Vec<&str> = line.split('|').map(str::trim).collect();
    if cells.len() != 5 {
        return None;
    }
    let number = cells[0].parse().ok()?;
    let start: u32 = cells[3].parse().ok()?;
    let end: u32 = cells[4].parse().ok()?;
    let looks_like_time = |cell: &str| {
        cell.contains(':')
            && cell
                .bytes()
                .all(|b| b.is_ascii_digit() || b == b':' || b == b'.')
    };
    (looks_like_time(cells[1]) && looks_like_time(cells[2]) && end >= start).then_some(Toc {
        number,
        start,
        sectors: end - start + 1,
    })
}

/// The disc's audio tracks: a data track on an enhanced CD comes last in the table of contents,
/// after a gap of thousands of sectors for its session, and nothing is ripped from it.
fn audio_tracks(mut toc: Vec<Toc>) -> Vec<Toc> {
    if let [.., before, last] = toc.as_slice()
        && last.start > before.start + before.sectors + 150
    {
        toc.pop();
    }
    toc
}

/// The last part of a Windows or Unix path, as a log gives a file.
fn file_name(path: &str) -> String {
    let path = path.trim();
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_string()
}

/// The digits that end a line, like the `5` of `(confidence 5)`, before `)`.
fn number_before(text: &str, end: char) -> Option<u32> {
    let before = text.split(end).next()?;
    let digits: String = before
        .chars()
        .rev()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(char::is_ascii_digit)
        .collect();
    digits.chars().rev().collect::<String>().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_crc_of_each_track_adds_up_to_the_image_s() {
        let lengths = [3u32, 5, 2];
        let audio: Vec<Vec<u8>> = lengths
            .iter()
            .enumerate()
            .map(|(index, &sectors)| {
                let bytes = sectors as usize * FRAMES_PER_SECTOR as usize * 4;
                (0..bytes).map(|at| (at * 7 + index * 13) as u8).collect()
            })
            .collect();
        let mut start = 0;
        let toc: Vec<Toc> = (1..)
            .zip(lengths)
            .map(|(number, sectors)| {
                start += sectors;
                Toc {
                    number,
                    start: start - sectors,
                    sectors,
                }
            })
            .collect();
        let tracks: Vec<Track> = (1..)
            .zip(&audio)
            .map(|(number, bytes)| Track {
                number,
                copy: Some(crc32fast::hash(bytes)),
                ..Track::default()
            })
            .collect();
        let mut rip = Rip {
            ripper: Some(Ripper::Eac),
            version: None,
            toc,
            tracks,
            image: None,
        };
        assert_eq!(rip.tracks_crc(), Some(crc32fast::hash(&audio.concat())));
        rip.tracks[1].copy = None;
        rip.tracks[1].test = Some(crc32fast::hash(&audio[1]));
        assert_eq!(
            rip.tracks_crc(),
            Some(crc32fast::hash(&audio.concat())),
            "a test CRC does when there's no copy CRC"
        );
        rip.tracks[1].test = None;
        assert_eq!(rip.tracks_crc(), None, "a track with no CRC");
        rip.tracks[1].test = Some(1);
        rip.toc.clear();
        assert_eq!(rip.tracks_crc(), None, "no table of contents");
    }

    #[test]
    fn reads_each_way_a_log_can_be_written() {
        let line = "Track  1\r\n";
        let utf16: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain(line.encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        assert_eq!(text_of(&utf16), line);
        let bare: Vec<u8> = "Exact Audio Copy V1.0 beta 3 from 29. August 2011\r\n"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(text_of(&bare).starts_with("Exact Audio Copy V1.0"));
        assert_eq!(text_of("Трек  1".as_bytes()), "Трек  1");
        // Windows-1251, as an older Russian EAC wrote it.
        let cp1251 = encoding_rs::WINDOWS_1251
            .encode("Трек  1\r\nCRC копии 4B6D74D3")
            .0;
        assert!(text_of(&cp1251).contains("4B6D74D3"));
        // A whole log from EAC 0.95 in Russian, which names nothing in English and wrote its
        // code page: it's known by its first line alone.
        let old = encoding_rs::WINDOWS_1251
            .encode(
                "Отчёт EAC об извлечении, выполненном 14. февраля 2007, 10:53 для диска:\r\n\
                 Paper Lanterns / Pine Street\r\n\r\n\
                 Трек  1\r\n     Имя файла C:\\Музыка\\01 - Corner Store.wav\r\n\r\n\
                 \x20    Пиковый уровень 89.9 %\r\n     CRC копии 4B6D74D3\r\n     Копирование... OK\r\n",
            )
            .0;
        let rips = parse(&text_of(&old));
        assert_eq!(rips.len(), 1);
        assert_eq!(rips[0].tracks[0].copy, Some(0x4B6D_74D3));
    }

    #[test]
    fn reads_a_table_of_contents_in_any_language() {
        assert_eq!(
            toc_row("        2  |  7:13.73 |  5:29.05 |     32548    |    57227   "),
            Some(Toc {
                number: 2,
                start: 32548,
                sectors: 24680
            })
        );
        assert_eq!(
            toc_row("        1  | 00:00:00 | 06:15:18 |         0    |    28142   ")
                .map(|toc| toc.sectors),
            Some(28143)
        );
        assert_eq!(toc_row("Track | CTDB Status"), None);
        assert_eq!(toc_row("  1   | (45/45) Accurately ripped"), None);
    }

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const XLD: &str = "X Lossless Decoder version 20120908 (141.1)\n\nTrack 01\n    \
                       Filename : /Users/me/01 - Song.flac\n    CRC32 hash : 4E0C0C52\n";

    fn put(path: &Path, bytes: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    #[test]
    fn a_heal_report_is_never_a_rip_log_whatever_it_quotes() {
        use crate::medic::heal_report::FIRST_LINE;
        assert!(!parse(XLD).is_empty());
        // A report quotes names, and a name can be anything, even a whole log's lines.
        let report = format!("{FIRST_LINE}\n=========================\n{XLD}");
        assert!(parse(&report).is_empty(), "a heal report read as a rip log");
        let temp =
            Temp(std::env::temp_dir().join(format!("draudio-report-{}", std::process::id())));
        let path = temp.0.join(crate::medic::heal_report::NAME);
        put(&path, report.as_bytes());
        assert!(read(&path).unwrap().is_empty());
        let why = read_named(&path).unwrap_err();
        assert!(why.contains("heal report"), "{why}");
    }

    #[test]
    fn logs_and_audio_named_by_hand_are_exactly_what_is_used() {
        let temp = Temp(std::env::temp_dir().join(format!("draudio-named-{}", std::process::id())));
        let root = temp.0.clone();
        let album = root.join("Album");
        put(&root.join("Logs/Album.log"), XLD.as_bytes());
        put(&album.join("Beside.log"), XLD.as_bytes());
        put(&album.join("notes.txt"), b"not a log");
        put(&album.join("DISC 01/01 Song.flac"), b"");
        put(&album.join("DISC 01/cover.jpg"), b"");
        put(&album.join("DISC 02/01 Song.flac"), b"");
        put(&album.join("DISC 02/02 Song.wav"), b"");
        let log = root.join("Logs/Album.log");
        let discs = [album.join("DISC 01"), album.join("DISC 02/02 Song.wav")];

        let set = named(std::slice::from_ref(&log), &discs).unwrap();
        assert_eq!(set.folder.path, album, "the folder above all the audio");
        assert_eq!(set.folder.logs.len(), 1);
        assert_eq!(set.folder.logs[0].0, log);
        assert_eq!(
            set.folder.files,
            [
                album.join("DISC 01/01 Song.flac"),
                album.join("DISC 02/02 Song.wav")
            ],
            "a folder's own audio, and only the file named in the other"
        );
        assert_eq!(set.unused, [album.join("Beside.log")]);

        // Named twice, or by another way to it, it's still one.
        let again = album.join("DISC 01/../DISC 01/01 Song.flac");
        let set = named_twice(&log, &[album.join("DISC 01"), again]);
        assert_eq!(set.folder.files.len(), 1);
        assert_eq!(set.folder.logs.len(), 1);

        let refused = |logs: &[PathBuf], audio: &[PathBuf]| named(logs, audio).unwrap_err();
        let one = std::slice::from_ref(&log);
        assert!(refused(&[album.join("notes.txt")], &discs).contains("isn't a rip log"));
        assert!(refused(&[album.join("Nope.log")], &discs).contains("no such file or folder"));
        assert!(refused(std::slice::from_ref(&album), &discs).contains("isn't a file"));
        assert!(refused(one, std::slice::from_ref(&album)).contains("has no audio of its own"));
        assert!(refused(one, &[album.join("DISC 01/cover.jpg")]).contains("isn't audio"));
        assert!(refused(one, &[album.join("DISC 03")]).contains("no such file or folder"));
        assert!(refused(one, &[]).contains("name the audio"));
    }

    fn named_twice(log: &Path, audio: &[PathBuf]) -> Named {
        named(&[log.to_path_buf(), log.to_path_buf()], audio).unwrap()
    }

    #[test]
    fn small_readers() {
        assert_eq!(hex8("4B6D74D3"), Some(0x4B6D_74D3));
        assert_eq!(hex8("4B6D74D"), None);
        assert_eq!(hex8("4B6D74DX"), None);
        assert_eq!(
            bracketed(
                "Cannot be verified as accurate (confidence 1)  [56CA5A2B], AccurateRip returned [3BD95AE0]  (AR v2)"
            ),
            vec![0x56CA_5A2B, 0x3BD9_5AE0]
        );
        assert_eq!(file_name(r"C:\Rips\01 - Song.wav"), "01 - Song.wav");
        assert_eq!(file_name("/Users/me/01 - Song.flac"), "01 - Song.flac");
        assert_eq!(
            number_before("Accurately ripped (confidence 12)  [X]", ')'),
            Some(12)
        );
        assert_eq!(
            number_before("Точное извлечение (достоверность 5)  [X]", ')'),
            Some(5)
        );
    }
}
