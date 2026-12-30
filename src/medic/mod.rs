//! CUE Medic (`docs/SPEC.md` §10): cuts disc images into tracks by their CUE sheets, and heals
//! tracks a splitter cut wrongly, proving every track before it takes a place in its album. It's
//! the one part of Dr. Audiofile that encodes audio, because a track can't start on its own sample
//! any other way.

pub mod aside;
mod cover;
pub mod cue;
pub mod cut;
mod from_image;
pub mod heal_report;
pub mod packed;
pub mod pcm;
pub mod swap;
pub mod toc_source;

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

pub use aside::Place;
use cue::{Sheet, SheetTrack, Spot};
use cut::{Cut, Encode, Piece};
use packed::Codec;
use pcm::{CD, CUESHEET, Format, Source, Tools, VORBIS_COMMENT};
use swap::{Back, Info, Swap};

use crate::attributes;
use crate::health::Decoders;
use crate::journal::Journal;
use crate::library;
use crate::record::{CutOutcome, PastSwap, RecordedPath, RunRecord};
use crate::riplog::{self, Fingerprint, Outcome as Track, Rip};
use crate::settings::{CueMedicSettings, HardLinks};
use crate::tags;
use crate::text::shown;

/// How a file is known again, to tell whether it's still the one a run left.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Identity {
    /// A FLAC, by the MD5 of its audio, which tags written to it since don't change.
    Audio { md5: String, frames: u64 },
    /// Anything else, by its size and modification time.
    Stamp {
        size: u64,
        mtime: i64,
        mtime_ns: i64,
    },
}

impl Identity {
    pub fn of(path: &Path) -> io::Result<Identity> {
        if let Ok(source) = Source::open(path)
            && let (Some(md5), Some(frames)) = (source.md5, source.frames)
            && !path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("wav"))
        {
            let md5 = md5.iter().map(|byte| format!("{byte:02x}")).collect();
            return Ok(Identity::Audio { md5, frames });
        }
        let metadata = fs::metadata(path)?;
        Ok(Identity::Stamp {
            size: metadata.len(),
            mtime: metadata.mtime(),
            mtime_ns: metadata.mtime_nsec(),
        })
    }

    pub fn matches(&self, path: &Path) -> bool {
        Identity::of(path).is_ok_and(|now| now == *self)
    }
}

/// A swap as a run's record keeps it, so that `undo` can make the opposite one.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwapRecord {
    /// `image`, `bad split` or `undo`.
    pub what: String,
    /// Files taken out of the album, and where each went.
    pub out: Vec<OutFile>,
    /// Files put in.
    pub into: Vec<InFile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutFile {
    pub path: RecordedPath,
    pub place: Place,
    pub identity: Identity,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InFile {
    pub path: RecordedPath,
    pub identity: Identity,
}

/// What a run of CUE Medic goes by.
pub struct Options {
    pub tools: Tools,
    /// Threads each track's encoder may use.
    pub threads: usize,
    pub settings: CueMedicSettings,
    pub hard_links: HardLinks,
    /// Where else a split's tracks can be found to start, when its log has no table of contents.
    pub sources: toc_source::Sources,
}

/// Where a CUE sheet came from.
#[derive(Debug, Clone)]
pub enum SheetFrom {
    /// A `.cue` beside the image, which goes with it.
    File(PathBuf),
    /// A FLAC's `CUESHEET` tag or CUESHEET block.
    Inside(PathBuf),
}

/// Something CUE Medic may treat.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub folder: PathBuf,
    kind: Kind,
    /// The rip logs that cover it, to prove its tracks by.
    logs: Vec<(PathBuf, Vec<Rip>)>,
}

impl Candidate {
    /// The folder its audio is in, where its heal report goes and what the scan after takes. A
    /// split's logs can be in another: in the folder above its disc's, or in the first disc's,
    /// where Picard puts every disc's log. Audio in more than one folder goes by its logs'.
    fn audio_folder(&self) -> PathBuf {
        if let Kind::Split { files, .. } | Kind::FromImage { files, .. } = &self.kind
            && let Some(first) = files.first().and_then(|file| file.parent())
            && files.iter().all(|file| file.parent() == Some(first))
        {
            return first.to_path_buf();
        }
        self.folder.clone()
    }

    /// True if it's an image FFmpeg has to decode: Monkey's Audio, WavPack or TAK.
    pub fn needs_ffmpeg(&self) -> bool {
        match &self.kind {
            Kind::Image { files, .. } => files.iter().any(|file| Codec::of(file).is_some()),
            Kind::FromImage { image, .. } => Codec::of(image).is_some(),
            Kind::Split { .. } | Kind::Silent { .. } => false,
        }
    }
}

#[derive(Debug, Clone)]
enum Kind {
    Image {
        from: SheetFrom,
        sheet: Box<Sheet>,
        files: Vec<PathBuf>,
        /// Which disc it is, when a folder holds more than one image, so that their tracks' names
        /// don't meet.
        disc: Option<u32>,
    },
    Split {
        files: Vec<PathBuf>,
        /// Which disc they are, when a folder holds tracks of several discs and image logs of
        /// each: which log is which disc's is then up to the CRC.
        disc: Option<u32>,
    },
    /// Tracks beside a log, any of which the log may prove was silence: one with no file can be
    /// made again.
    Silent { files: Vec<PathBuf> },
    /// Tracks named to be cut again from the disc image they came from, which is only read, each
    /// keeping its name and tags (`--from`).
    FromImage { image: PathBuf, files: Vec<PathBuf> },
}

/// What a search found to treat, and what it passed over that looked like it might need it.
#[derive(Debug, Default)]
pub struct Found {
    pub candidates: Vec<Candidate>,
    pub passed: Vec<(PathBuf, String)>,
}

/// Each folder under `paths`, with its files, walked as a run walks: symlinks followed, each folder
/// once, and hidden and NAS folders left out unless named.
fn walk(paths: &[PathBuf]) -> io::Result<Vec<(PathBuf, Vec<PathBuf>)>> {
    let mut folders = Vec::new();
    let mut seen = HashSet::new();
    let mut stack: Vec<PathBuf> = paths.iter().rev().cloned().collect();
    while let Some(dir) = stack.pop() {
        let Ok(real) = fs::canonicalize(&dir) else {
            continue;
        };
        if !seen.insert(real) {
            continue;
        }
        let mut files = Vec::new();
        let mut dirs = Vec::new();
        let mut entries: Vec<PathBuf> = fs::read_dir(&dir)?
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .collect();
        entries.sort();
        for path in entries {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            match fs::metadata(&path) {
                Ok(metadata) if metadata.is_dir() => {
                    if !library::is_hidden(&name) && !library::is_skipped(&name) {
                        dirs.push(path);
                    }
                }
                Ok(metadata) if metadata.is_file() => files.push(path),
                _ => {}
            }
        }
        stack.extend(dirs.into_iter().rev());
        folders.push((dir, files));
    }
    Ok(folders)
}

fn extension(path: &Path) -> String {
    path.extension()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .to_string_lossy()
        .into_owned()
}

fn is_lossless(path: &Path) -> bool {
    matches!(extension(path).as_str(), "flac" | "wav")
}

/// Audio a CUE sheet can cut: FLAC and WAV, and the formats FFmpeg decodes for it, which downloaded
/// images often come in. Bad splits are only ever FLAC or WAV.
fn is_image(path: &Path) -> bool {
    is_lossless(path) || Codec::of(path).is_some()
}

/// The file a sheet's `FILE` names, among `audio`: by its name, in any case, or by its name with
/// another extension, as EAC names the `.wav` it ripped to. A sheet of one file whose name matches
/// nothing takes the folder's one lossless file, if it has only one.
fn resolve(name: &str, audio: &[PathBuf], only: bool) -> Option<PathBuf> {
    let name = name.rsplit(['\\', '/']).next().unwrap_or(name);
    let wanted = Path::new(name);
    let stem = wanted
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    let named = |path: &&PathBuf| {
        path.file_name()
            .is_some_and(|own| own == wanted.as_os_str())
    };
    let same = |path: &&PathBuf| {
        path.file_name()
            .is_some_and(|own| own.to_string_lossy().to_lowercase() == name.to_lowercase())
    };
    let stemmed = |path: &&PathBuf| {
        path.file_stem()
            .is_some_and(|own| own.to_string_lossy().to_lowercase() == stem)
    };
    audio
        .iter()
        .find(named)
        .or_else(|| audio.iter().find(same))
        .or_else(|| audio.iter().find(stemmed))
        .or_else(|| (only && audio.len() == 1).then(|| &audio[0]))
        .cloned()
}

/// False if every file of the sheet holds one track that starts at its very start: tracks already
/// cut, with nothing more to do.
fn cuts_anything(sheet: &Sheet) -> bool {
    let mut per_file = vec![0usize; sheet.files.len()];
    for track in sheet.audio_tracks() {
        per_file[track.file] += 1;
        let at_start = matches!(track.start(), Some(Spot::Frames(0) | Spot::Samples(0)));
        if !at_start {
            return true;
        }
    }
    per_file.iter().any(|&count| count > 1)
}

/// An image's own sheet: a FLAC's `CUESHEET` tag, or failing that its CUESHEET block, or the
/// `Cuesheet` item foobar2000 puts in the APEv2 tag of Monkey's Audio, WavPack and TAK.
fn sheet_inside(path: &Path) -> Option<Result<Sheet, String>> {
    if Codec::of(path).is_some() {
        let items = tags::ape::text_items(path).ok()?;
        let (_, sheet) = items
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case("CUESHEET"))?;
        return Some(cue::parse(&riplog::text_of(sheet)));
    }
    let (blocks, _) =
        pcm::flac_blocks(path, |kind| kind == VORBIS_COMMENT || kind == CUESHEET).ok()?;
    for block in &blocks {
        if block.kind == VORBIS_COMMENT
            && let Some((_, entries)) = cut::vorbis(&block.body)
            && let Some(entry) = entries
                .iter()
                .find(|entry| entry.len() > 9 && entry[..9].eq_ignore_ascii_case(b"CUESHEET="))
        {
            // In whatever code page it was written, as a `.cue` beside it is read.
            return Some(cue::parse(&riplog::text_of(&entry[9..])));
        }
    }
    let block = blocks.iter().find(|block| block.kind == CUESHEET)?;
    Some(cue::parse_block(&block.body))
}

/// Numbers the images in `folder` as discs, if it holds more than one: by each sheet's
/// `REM DISCNUMBER` if they all have different ones, and otherwise in the order of their names.
fn number_discs(candidates: &mut [Candidate], folder: &Path) {
    let images: Vec<usize> = (0..candidates.len())
        .filter(|&index| {
            candidates[index].folder == folder
                && matches!(candidates[index].kind, Kind::Image { .. })
        })
        .collect();
    if images.len() < 2 {
        return;
    }
    let named: Vec<Option<u32>> = images
        .iter()
        .map(|&index| match &candidates[index].kind {
            Kind::Image { sheet, .. } => {
                sheet.rem("DISCNUMBER").and_then(|n| n.trim().parse().ok())
            }
            Kind::Split { .. } | Kind::Silent { .. } | Kind::FromImage { .. } => None,
        })
        .collect();
    let distinct: HashSet<u32> = named.iter().flatten().copied().collect();
    let by_sheet = distinct.len() == images.len();
    for (order, &index) in images.iter().enumerate() {
        if let Kind::Image { disc, .. } = &mut candidates[index].kind {
            *disc = Some(if by_sheet {
                named[order].expect("every one named")
            } else {
                order as u32 + 1
            });
        }
    }
}

/// Tracks beside image logs of more than one disc, one set for each disc: by each file's disc
/// number, from its `DISCNUMBER` tag or failing that its name, like `02-03. Title.flac`. Unless every
/// file has one they're one set, which is left alone. Files all of one disc are that disc, which
/// any of the logs may be: Picard puts every disc's log in the first disc's folder.
fn by_disc(logs: &[(PathBuf, Vec<Rip>)], files: &[PathBuf]) -> Vec<(Option<u32>, Vec<PathBuf>)> {
    let one = || vec![(None, files.to_vec())];
    if one_of_each_disc(logs).len() < 2 {
        return one();
    }
    let mut discs: Vec<(u32, Vec<PathBuf>)> = Vec::new();
    for file in files {
        let Some(number) = disc_tag(file).or_else(|| riplog::disc_in_name(file)) else {
            return one();
        };
        match discs.iter_mut().find(|(disc, _)| *disc == number) {
            Some((_, files)) => files.push(file.clone()),
            None => discs.push((number, vec![file.clone()])),
        }
    }
    discs.sort_by_key(|(disc, _)| *disc);
    discs
        .into_iter()
        .map(|(disc, files)| (Some(disc), files))
        .collect()
}

/// A FLAC's `DISCNUMBER`, as `2` or `2/3`.
fn disc_tag(path: &Path) -> Option<u32> {
    if extension(path) != "flac" {
        return None;
    }
    let (blocks, _) = pcm::flac_blocks(path, |kind| kind == VORBIS_COMMENT).ok()?;
    let block = blocks.iter().find(|block| block.kind == VORBIS_COMMENT)?;
    let (_, entries) = cut::vorbis(&block.body)?;
    let entry = entries
        .iter()
        .find(|entry| entry.len() > 11 && entry[..11].eq_ignore_ascii_case(b"DISCNUMBER="))?;
    let value = std::str::from_utf8(&entry[11..]).ok()?;
    value
        .split('/')
        .next()?
        .trim()
        .parse()
        .ok()
        .filter(|&disc| disc > 0)
}

/// The largest `.cue` that's read.
const LARGEST_SHEET: u64 = 1 << 20;

/// Every image and possible bad split under `paths`.
pub fn find(paths: &[PathBuf]) -> Result<Found, String> {
    let folders = walk(paths).map_err(|error| error.to_string())?;
    let logs = riplog::folders(paths).map_err(|error| error.to_string())?;
    Ok(find_in(&folders, logs, false))
}

/// Every image and possible bad split among audio named by hand, proved only by the logs named
/// with it (`riplog::named`). Each folder the audio is in is looked at with only its audio named,
/// and the CUE sheets beside it.
pub fn find_named(set: riplog::Folder) -> Result<Found, String> {
    let mut folders: Vec<(PathBuf, Vec<PathBuf>)> = Vec::new();
    for file in &set.files {
        let folder = file.parent().unwrap_or(Path::new("/")).to_path_buf();
        match folders.iter_mut().find(|(path, _)| *path == folder) {
            Some((_, files)) => files.push(file.clone()),
            None => folders.push((folder, vec![file.clone()])),
        }
    }
    for (folder, files) in &mut folders {
        let entries = fs::read_dir(&*folder).map_err(|error| error.to_string())?;
        for entry in entries.flatten() {
            let path = entry.path();
            if extension(&path) == "cue" && fs::metadata(&path).is_ok_and(|m| m.is_file()) {
                files.push(path);
            }
        }
        files.sort();
    }
    folders.sort();
    Ok(find_in(&folders, vec![set], true))
}

/// The tracks named to heal from `image`, the disc they were cut from, proved only by the logs
/// named with them (`riplog::named`). The image is only read, and if it's among the audio named,
/// as when it's in the tracks' own folder, it's no track to heal.
pub fn find_from(image: &Path, set: riplog::Folder) -> Result<Found, String> {
    let image = std::path::absolute(image).map_err(|error| format!("{}: {error}", shown(image)))?;
    let metadata = fs::metadata(&image).map_err(|error| {
        let why = if error.kind() == io::ErrorKind::NotFound {
            "no such file".to_string()
        } else {
            error.to_string()
        };
        format!("{}: {why}", shown(&image))
    })?;
    if !metadata.is_file() || !is_image(&image) {
        return Err(format!(
            "{}: isn't a disc image, which is FLAC, WAV, Monkey's Audio, WavPack or TAK",
            shown(&image)
        ));
    }
    let mut files = Vec::new();
    for file in set.files {
        if fs::metadata(&file)
            .is_ok_and(|named| (named.dev(), named.ino()) == (metadata.dev(), metadata.ino()))
        {
            continue;
        }
        if !is_lossless(&file) {
            return Err(format!(
                "{}: isn't FLAC or WAV, and only those are healed from an image",
                shown(&file)
            ));
        }
        files.push(file);
    }
    if files.is_empty() {
        return Err("name the tracks to heal, as well as the image and its logs".to_string());
    }
    Ok(Found {
        candidates: vec![Candidate {
            folder: set.path,
            kind: Kind::FromImage { image, files },
            logs: set.logs,
        }],
        passed: Vec::new(),
    })
}

/// The images and possible bad splits in `folders`, proved by `logs`. `named` when both were
/// named by hand, rather than found.
fn find_in(folders: &[(PathBuf, Vec<PathBuf>)], logs: Vec<riplog::Folder>, named: bool) -> Found {
    // The logs covering a file: those of the nearest folder above it that has any.
    let logs_of = |path: &Path| -> Vec<(PathBuf, Vec<Rip>)> {
        logs.iter()
            .find(|folder| folder.files.iter().any(|file| file == path))
            .map(|folder| folder.logs.clone())
            .unwrap_or_default()
    };
    let mut found = Found::default();
    // Every file an image's sheet cuts, which is no track of a bad split.
    let mut imaged: HashSet<PathBuf> = HashSet::new();
    for (folder, files) in folders {
        let audio: Vec<PathBuf> = files
            .iter()
            .filter(|path| is_image(path))
            .cloned()
            .collect();
        let mut used: HashSet<PathBuf> = HashSet::new();
        // Which sheet each file is cut by: two sheets of one image, as `Album.cue` beside
        // `Album (CUETools).cue`, are one disc, cut once.
        let mut cut_by: HashMap<PathBuf, PathBuf> = HashMap::new();
        for sheet_path in files.iter().filter(|path| extension(path) == "cue") {
            let read = fs::metadata(sheet_path)
                .map_err(|error| error.to_string())
                .and_then(|metadata| {
                    if metadata.len() > LARGEST_SHEET {
                        return Err("it's too large to be a CUE sheet".to_string());
                    }
                    fs::read(sheet_path).map_err(|error| error.to_string())
                })
                .and_then(|bytes| cue::parse(&riplog::text_of(&bytes)));
            let sheet = match read {
                Ok(sheet) => sheet,
                Err(why) => {
                    found.passed.push((
                        sheet_path.clone(),
                        format!("its CUE sheet can't be cut by: {why}"),
                    ));
                    continue;
                }
            };
            let only = sheet.files.len() == 1;
            let resolved: Vec<Option<PathBuf>> = sheet
                .files
                .iter()
                .map(|name| resolve(name, &audio, only))
                .collect();
            if let Some(index) = resolved.iter().position(Option::is_none) {
                let place = if named {
                    "among the audio named"
                } else {
                    "here"
                };
                found.passed.push((
                    sheet_path.clone(),
                    format!("the audio it names, {}, isn't {place}", sheet.files[index]),
                ));
                continue;
            }
            if !cuts_anything(&sheet) {
                continue;
            }
            let files: Vec<PathBuf> = resolved.into_iter().flatten().collect();
            if let Some(other) = files.iter().find_map(|file| cut_by.get(file)) {
                found.passed.push((
                    sheet_path.clone(),
                    format!(
                        "its audio is cut by another CUE sheet here, {}",
                        shown(Path::new(other.file_name().unwrap_or_default()))
                    ),
                ));
                continue;
            }
            for file in &files {
                cut_by.insert(file.clone(), sheet_path.clone());
            }
            used.extend(files.iter().cloned());
            found.candidates.push(Candidate {
                folder: folder.clone(),
                logs: logs_of(&files[0]),
                kind: Kind::Image {
                    from: SheetFrom::File(sheet_path.clone()),
                    sheet: Box::new(sheet),
                    files,
                    disc: None,
                },
            });
        }
        let inside: Vec<&PathBuf> = audio
            .iter()
            .filter(|path| {
                (extension(path) == "flac" || Codec::of(path).is_some()) && !used.contains(*path)
            })
            .collect();
        for image in inside {
            match sheet_inside(image) {
                Some(Ok(sheet)) if cuts_anything(&sheet) && sheet.files.len() == 1 => {
                    used.insert(image.clone());
                    found.candidates.push(Candidate {
                        folder: folder.clone(),
                        logs: logs_of(image),
                        kind: Kind::Image {
                            from: SheetFrom::Inside(image.clone()),
                            sheet: Box::new(sheet),
                            files: vec![image.clone()],
                            disc: None,
                        },
                    });
                }
                Some(Err(why)) => found.passed.push((
                    image.clone(),
                    format!("the CUE sheet inside it can't be cut by: {why}"),
                )),
                _ => {}
            }
        }
        imaged.extend(used);
        number_discs(&mut found.candidates, folder);
    }
    for folder in logs {
        // A log whose audio has an image is the image's: its tracks are cut from that. A log in
        // the folder above discs that are images is too, which used to be taken for a bad split.
        if folder.files.iter().any(|file| imaged.contains(file)) {
            continue;
        }
        let files: Vec<PathBuf> = folder
            .files
            .iter()
            .filter(|path| is_lossless(path))
            .cloned()
            .collect();
        if files.is_empty() {
            continue;
        }
        let images = joined_by(&folder.logs).any(|rip| image_crc(rip).is_some());
        let tracks = !images && joined_by(&folder.logs).next().is_some();
        for (disc, files) in by_disc(&folder.logs, &files) {
            // A split of an image log's tracks is looked at whatever it's cut on; a log of each
            // track is nearly always beside its own tracks, so only those a frame-copying
            // splitter could have cut are.
            if images || (tracks && cut_on_blocks(&files)) {
                found.candidates.push(Candidate {
                    folder: folder.path.clone(),
                    kind: Kind::Split { files, disc },
                    logs: folder.logs.clone(),
                });
            }
        }
        // After any heal, which comes first in the folder's turn, so that it's the healed tracks
        // a silent one is made beside.
        if riplog::may_have_silence(&folder.logs) {
            found.candidates.push(Candidate {
                folder: folder.path,
                kind: Kind::Silent {
                    files: folder.files,
                },
                logs: folder.logs,
            });
        }
    }
    found.candidates.sort_by(|a, b| a.folder.cmp(&b.folder));
    found
}

/// One track as a report lists it.
#[derive(Debug, Clone)]
pub struct TrackLine {
    pub number: u32,
    pub path: PathBuf,
    pub start: u64,
    pub frames: u64,
    pub rate: u32,
    /// The CRC32 of its audio, once it's cut.
    pub crc: Option<u32>,
}

/// How an album came out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Ending {
    /// A dry run: it would be cut, and every track is proved.
    Proved,
    /// Swapped, with where the old audio went.
    Done(String),
    /// Nothing needs doing.
    Nothing(String),
    /// Left as it is, without failing the run: a read-only file, a name taken, a changed file.
    Left(String),
    Failed(String),
}

/// What CUE Medic made of one album.
#[derive(Debug, Clone)]
pub struct Report {
    pub folder: PathBuf,
    pub what: String,
    /// True if its tracks are silence a log proves, made again: nothing is cut, and nothing goes
    /// out.
    pub silence: bool,
    /// True if it's an image cut into tracks, which take the sheet's tags and some of the image's,
    /// where a split's tracks keep all their own.
    pub image: bool,
    pub tracks: Vec<TrackLine>,
    /// How the tracks were proved.
    pub proof: Vec<String>,
    pub notes: Vec<String>,
    pub ending: Ending,
    /// The heal report an entry went into, or why none could, once something has changed.
    pub heal_report: Option<Result<PathBuf, String>>,
}

/// A track to be made.
#[derive(Debug, Clone)]
struct NewTrack {
    number: u32,
    path: PathBuf,
    comments: Vec<Vec<u8>>,
    pictures: cut::Pictures,
    /// The file it takes its owner, permissions and other attributes from.
    from: PathBuf,
    hidden: bool,
    /// A hidden track named here, `00. Hidden track.flac`, rather than a file of its own that
    /// keeps its name: one too quiet to hear is named and titled `[silence]` once it's cut.
    named_here: bool,
}

/// Everything needed to cut an album.
struct Plan {
    what: String,
    format: Format,
    pieces: Vec<Piece>,
    cuts: Vec<Cut>,
    tracks: Vec<NewTrack>,
    old: Vec<PathBuf>,
    /// The CRC the image has to have, from a log, for a bad split.
    image_crc: Option<u32>,
    /// True if `image_crc` was built from the log's CRC of each track, ripped on its own.
    crc_of_tracks: bool,
    /// How where each track starts was found, when the log has no table of contents to say.
    toc_proof: Vec<String>,
    /// What AccurateRip has for the disc, which every track cut is held to, from this one.
    accuraterip: Option<toc_source::Agreed>,
    accuraterip_from: usize,
    /// Frames of silence before the first file that the log's CRC counts: the pregap before
    /// track 1, which the split left out.
    silence_before: u64,
    notes: Vec<String>,
    record_what: &'static str,
    /// For silent tracks made again, the album's files already there, which the proof needs.
    beside: Vec<(PathBuf, Fingerprint)>,
}

/// For an album being written.
pub struct Writing<'a> {
    pub journal: &'a Journal,
    pub record: &'a RunRecord,
}

fn key_of(entry: &[u8]) -> &[u8] {
    let end = entry
        .iter()
        .position(|&byte| byte == b'=')
        .unwrap_or(entry.len());
    &entry[..end]
}

fn has_key(entries: &[Vec<u8>], key: &str) -> bool {
    entries
        .iter()
        .any(|entry| key_of(entry).eq_ignore_ascii_case(key.as_bytes()))
}

fn is_gain_key(key: &[u8]) -> bool {
    let key = key.to_ascii_uppercase();
    key.starts_with(b"REPLAYGAIN_") || key.starts_with(b"R128_")
}

/// A track's name: `NN. Title.flac`, with control characters as spaces and `/` as `∕`, cut to
/// fit a filesystem's 255 bytes between characters.
fn track_name(disc: Option<u32>, number: u32, title: Option<&str>) -> OsString {
    let title: String = title
        .unwrap_or_default()
        .chars()
        .map(|c| match c {
            '/' => '∕',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let title = title.trim();
    let title = if title.is_empty() {
        format!("Track {number:02}")
    } else {
        title.to_string()
    };
    let mut name = match disc {
        Some(disc) => format!("{disc}-{number:02}. {title}"),
        None => format!("{number:02}. {title}"),
    };
    let limit = 255 - ".flac".len();
    if name.len() > limit {
        let mut end = limit;
        while !name.is_char_boundary(end) {
            end -= 1;
        }
        name.truncate(end);
    }
    OsString::from(format!("{}.flac", name.trim_end()))
}

/// A track's comments from an image's own and its sheet: the image's, but for what's each track's
/// own, then what the sheet adds.
fn image_comments(
    image: &[Vec<u8>],
    sheet: &Sheet,
    track: Option<&SheetTrack>,
    number: u32,
    total: usize,
) -> Vec<Vec<u8>> {
    image_comments_from(image, false, sheet, track, number, total)
}

/// A track's tags, from `tags` and the sheet. `tags` are an image's, of the whole disc, or with
/// `own`, those of a file that holds only this track, which keep its title and ISRC wherever the
/// sheet has none.
fn image_comments_from(
    tags: &[Vec<u8>],
    own: bool,
    sheet: &Sheet,
    track: Option<&SheetTrack>,
    number: u32,
    total: usize,
) -> Vec<Vec<u8>> {
    const IMAGES: [&str; 7] = [
        "TITLE",
        "TRACKNUMBER",
        "TRACKTOTAL",
        "TOTALTRACKS",
        "ISRC",
        "CUESHEET",
        "CUE_TRACK",
    ];
    let dropped: &[&str] = if own { &IMAGES[2..] } else { &IMAGES };
    let mut comments: Vec<Vec<u8>> = tags
        .iter()
        .filter(|entry| {
            let key = key_of(entry);
            !is_gain_key(key)
                && !dropped
                    .iter()
                    .any(|own| key.to_ascii_uppercase().starts_with(own.as_bytes()))
        })
        .cloned()
        .collect();
    let mut set = |key: &str, value: Option<&str>, replace: bool| {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            return;
        };
        if has_key(&comments, key) {
            if !replace {
                return;
            }
            comments.retain(|entry| !key_of(entry).eq_ignore_ascii_case(key.as_bytes()));
        }
        comments.push(format!("{key}={value}").into_bytes());
    };
    set("ALBUM", sheet.title.as_deref(), false);
    set("ALBUMARTIST", sheet.performer.as_deref(), false);
    let performer = track.and_then(|track| track.performer.as_deref());
    set("ARTIST", performer, true);
    set("ARTIST", sheet.performer.as_deref(), false);
    set(
        "TITLE",
        track.and_then(|track| track.title.as_deref()),
        true,
    );
    set("TRACKNUMBER", Some(&number.to_string()), true);
    set("TRACKTOTAL", Some(&total.to_string()), true);
    set("ISRC", track.and_then(|track| track.isrc.as_deref()), true);
    set(
        "COMPOSER",
        track.and_then(|track| track.songwriter.as_deref()),
        true,
    );
    set("COMPOSER", sheet.songwriter.as_deref(), false);
    set("DATE", sheet.rem("DATE"), false);
    set("GENRE", sheet.rem("GENRE"), false);
    set("DISCNUMBER", sheet.rem("DISCNUMBER"), false);
    set("DISCTOTAL", sheet.rem("TOTALDISCS"), false);
    set("BARCODE", sheet.catalog.as_deref(), false);
    comments
}

/// An APEv2 tag's text items as Vorbis comments, named as Picard names them: `Year` is `DATE`,
/// `Album Artist` is `ALBUMARTIST`, and `Track` and `Disc` hold a number and maybe a total after a
/// `/`. A key Vorbis can't have, with `=` or `~` in it, is left out, and each of several values is
/// a comment of its own.
fn ape_comments(items: &[(String, Vec<u8>)]) -> Vec<Vec<u8>> {
    let mut comments = Vec::new();
    for (key, value) in items {
        let upper = key.to_ascii_uppercase();
        let (key, total) = match upper.as_str() {
            "YEAR" => ("DATE", None),
            "ALBUM ARTIST" => ("ALBUMARTIST", None),
            "TRACK" => ("TRACKNUMBER", Some("TRACKTOTAL")),
            "DISC" => ("DISCNUMBER", Some("DISCTOTAL")),
            key => (key, None),
        };
        let fits = |byte: u8| (0x20..=0x7d).contains(&byte) && byte != b'=';
        if key.is_empty() || !key.bytes().all(fits) {
            continue;
        }
        for value in value
            .split(|&byte| byte == 0)
            .filter(|value| !value.is_empty())
        {
            let split = value.iter().position(|&byte| byte == b'/');
            let mut push = |key: &str, value: &[u8]| {
                if !value.is_empty() {
                    comments.push([key.as_bytes(), b"=", value].concat());
                }
            };
            match (total, split) {
                (Some(total), Some(at)) => {
                    push(key, &value[..at]);
                    push(total, &value[at + 1..]);
                }
                _ => push(key, value),
            }
        }
    }
    comments
}

/// A disc's number, as a tag, if it has one and the tags don't say already.
fn with_disc(mut comments: Vec<Vec<u8>>, disc: Option<u32>) -> Vec<Vec<u8>> {
    if let Some(disc) = disc
        && !has_key(&comments, "DISCNUMBER")
    {
        comments.push(format!("DISCNUMBER={disc}").into_bytes());
    }
    comments
}

fn plan_image(
    from: &SheetFrom,
    sheet: &Sheet,
    files: &[PathBuf],
    disc: Option<u32>,
) -> Result<Plan, String> {
    let sources = files
        .iter()
        .map(|path| Source::open(path).map_err(|why| format!("{}: {why}", shown(path))))
        .collect::<Result<Vec<_>, _>>()?;
    let format = sources[0].format;
    if sources.iter().any(|source| source.format != format) {
        return Err("its files aren't all the same kind of audio".to_string());
    }
    // Where each file starts in the disc, which needs the length of every file but the last.
    let mut offsets = vec![0u64];
    for source in &sources[..sources.len() - 1] {
        let frames = source
            .frames
            .ok_or_else(|| format!("{} doesn't say how long it is", shown(&source.path)))?;
        offsets.push(offsets.last().unwrap() + frames);
    }
    let total = sources
        .last()
        .and_then(|source| source.frames)
        .map(|last| offsets.last().unwrap() + last);
    let tracks: Vec<&SheetTrack> = sheet.audio_tracks().collect();
    let mut starts = Vec::new();
    for track in &tracks {
        let spot = track.start().expect("checked by parse");
        let within = spot.samples(format.rate).ok_or_else(|| {
            format!(
                "its audio is at {} Hz, which a CUE sheet's 1/75 s can't count",
                format.rate
            )
        })?;
        let start = offsets[track.file] + within;
        if starts.last().is_some_and(|&before| start <= before) {
            return Err(format!(
                "track {} doesn't start after the one before it",
                track.number
            ));
        }
        if total.is_some_and(|total| start >= total) {
            return Err(format!(
                "track {} starts past the end of the audio",
                track.number
            ));
        }
        starts.push(start);
    }
    // Each track's tags come from the file it starts in: an image's are its disc's, and a file of
    // one track's are that track's own, which no other track takes.
    let mut notes = Vec::new();
    let mut tags = Vec::new();
    for path in files {
        tags.push(if extension(path) == "flac" {
            cut::tags_of(path).map_err(|why| format!("{}: {why}", shown(path)))?
        } else if Codec::of(path).is_some() {
            // Its tag isn't its audio, so one that can't be read only costs the tracks its tags.
            match tags::ape::text_items(path) {
                Ok(items) => {
                    let pictures = match cover::from_ape(path) {
                        Ok((pictures, left)) => {
                            notes.extend(left);
                            cut::Pictures {
                                from: (!pictures.is_empty()).then(|| path.clone()),
                                lens: pictures.iter().map(|body| body.len() as u64).collect(),
                                ape: true,
                            }
                        }
                        Err(why) => {
                            notes.push(format!(
                                "its APEv2 tag's pictures can't be read, so the tracks have \
                                 none: {why}"
                            ));
                            cut::Pictures::default()
                        }
                    };
                    (ape_comments(&items), pictures)
                }
                Err(why) => {
                    notes.push(format!(
                        "its APEv2 tag can't be read, so the tracks have only the sheet's tags: \
                         {why}"
                    ));
                    (Vec::new(), cut::Pictures::default())
                }
            }
        } else {
            (Vec::new(), cut::Pictures::default())
        });
    }
    let mut in_file = vec![0usize; files.len()];
    for track in &tracks {
        in_file[track.file] += 1;
    }
    let own = |file: usize| in_file[file] == 1;
    let folder = files[0].parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut cuts = Vec::new();
    let mut new_tracks = Vec::new();
    if starts[0] > 0 {
        cuts.push(Cut {
            start: 0,
            end: starts[0],
        });
        new_tracks.push(NewTrack {
            number: 0,
            path: folder.join(match disc {
                Some(disc) => format!("{disc}-00. Hidden track.flac"),
                None => "00. Hidden track.flac".to_string(),
            }),
            // Before track 1 in a file of track 1's own, it takes only the album's tags.
            comments: titled(
                if own(0) {
                    image_comments(&album_comments(&tags[0].0), sheet, None, 0, tracks.len())
                } else {
                    image_comments(&tags[0].0, sheet, None, 0, tracks.len())
                },
                HIDDEN_TITLE,
            ),
            pictures: tags[0].1.clone(),
            from: files[0].clone(),
            hidden: true,
            named_here: true,
        });
    }
    for (index, track) in tracks.iter().enumerate() {
        cuts.push(Cut {
            start: starts[index],
            end: starts.get(index + 1).copied().or(total).unwrap_or(u64::MAX),
        });
        // A file of the track's own names it by its title where the sheet doesn't.
        let own_title = own(track.file)
            .then(|| {
                tags[track.file].0.iter().find_map(|entry| {
                    key_of(entry)
                        .eq_ignore_ascii_case(b"TITLE")
                        .then(|| std::str::from_utf8(&entry[6..]).ok())
                        .flatten()
                })
            })
            .flatten();
        new_tracks.push(NewTrack {
            number: track.number,
            path: folder.join(track_name(
                disc,
                track.number,
                track.title.as_deref().or(own_title),
            )),
            comments: with_disc(
                image_comments_from(
                    &tags[track.file].0,
                    own(track.file),
                    sheet,
                    Some(track),
                    track.number,
                    tracks.len(),
                ),
                disc,
            ),
            pictures: tags[track.file].1.clone(),
            from: files[track.file].clone(),
            hidden: false,
            named_here: false,
        });
    }
    let mut old = files.to_vec();
    let image = match sources[0].codec() {
        Some(codec) => format!("a {} image", codec.name()),
        None => "an image".to_string(),
    };
    let what = match from {
        SheetFrom::File(sheet_path) => {
            old.push(sheet_path.clone());
            format!(
                "{image} of {} tracks, cut by its CUE sheet {}",
                tracks.len(),
                shown(Path::new(sheet_path.file_name().unwrap_or_default()))
            )
        }
        SheetFrom::Inside(_) => format!(
            "{image} of {} tracks, cut by the CUE sheet inside it",
            tracks.len()
        ),
    };
    if !format.is_cd() {
        notes.push(format!("its audio is {}, not a CD's", format.describe()));
    }
    Ok(Plan {
        what,
        format,
        pieces: sources
            .into_iter()
            .map(|source| Piece {
                frames: source.frames,
                source,
                skip: 0,
            })
            .collect(),
        cuts,
        tracks: new_tracks,
        old,
        image_crc: None,
        crc_of_tracks: false,
        toc_proof: Vec::new(),
        accuraterip: None,
        accuraterip_from: 0,
        notes,
        silence_before: 0,
        record_what: "image",
        beside: Vec::new(),
    })
}

/// Two CRCs at once: of every sample, and of only those that aren't zero, as EAC can count.
#[derive(Clone, Default)]
struct Crcs {
    all: crc32fast::Hasher,
    nonzero: crc32fast::Hasher,
}

impl Crcs {
    fn add(&mut self, bytes: &[u8]) {
        self.all.update(bytes);
        for sample in bytes.as_chunks::<2>().0 {
            if *sample != [0, 0] {
                self.nonzero.update(sample);
            }
        }
    }

    fn append(&mut self, other: &Crcs) {
        self.all.combine(&other.all);
        self.nonzero.combine(&other.nonzero);
    }

    fn has(&self, crc: u32) -> bool {
        self.all.clone().finalize() == crc || self.nonzero.clone().finalize() == crc
    }
}

/// A file of a possible bad split, read once.
#[derive(Clone)]
struct Surveyed {
    source: Source,
    print: Fingerprint,
    /// Its first and last block's bytes, and the CRCs of the first block and of the rest.
    head: Vec<u8>,
    tail: Vec<u8>,
    head_crcs: Crcs,
    rest_crcs: Crcs,
    /// Frames of digital silence it starts with.
    silent_start: u64,
}

fn survey(path: &Path, tools: &Tools, stop: &AtomicBool) -> Result<Surveyed, String> {
    let source = Source::open(path)?;
    if !source.format.is_cd() {
        return Err(format!("it's {}, not CD audio", source.format.describe()));
    }
    let block = (source.block.unwrap_or(0) * CD.frame_bytes()) as usize;
    let mut pcm = source.read(tools)?;
    let mut counter = riplog::Counter::new();
    let (mut head, mut tail) = (Vec::with_capacity(block), Vec::new());
    let mut rest_crcs = Crcs::default();
    let mut buffer = vec![0u8; 1 << 20];
    let (mut silent_bytes, mut sounded) = (0u64, false);
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".to_string());
        }
        let read = pcm::read_full(&mut pcm, &mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        let chunk = &buffer[..read];
        if !sounded {
            match chunk.iter().position(|&byte| byte != 0) {
                Some(at) => {
                    silent_bytes += at as u64;
                    sounded = true;
                }
                None => silent_bytes += chunk.len() as u64,
            }
        }
        counter.add(chunk);
        let take = (block - head.len()).min(chunk.len());
        head.extend_from_slice(&chunk[..take]);
        rest_crcs.add(&chunk[take..]);
        tail.extend_from_slice(chunk);
        if tail.len() > block {
            tail.drain(..tail.len() - block);
        }
    }
    pcm.finish()?;
    let mut head_crcs = Crcs::default();
    head_crcs.add(&head);
    Ok(Surveyed {
        source,
        print: counter.finish()?,
        head,
        tail,
        head_crcs,
        rest_crcs,
        silent_start: silent_bytes / CD.frame_bytes(),
    })
}

/// The most cuts in silence whose doubling is tried both ways.
const MOST_DOUBTFUL: usize = 16;

/// Which boundaries a doubled block is left out at, so that the files join into the image whose
/// CRC is `crc`: the one way that gives it, or why there's none. Where the end of one file is the
/// start of the next, a block was doubled: 4,096 frames of the same audio can't happen by chance.
/// Only if they're silence could it be a clean cut between two silences, so those are tried both
/// ways, and the log's CRC decides. If the disc has a pregap of `pregap` frames before track 1,
/// a join is also tried after that much silence, which the split may have left out; the second
/// value says if that's how it joined. With `of_tracks`, `crc` was built from the log's CRC of
/// each track.
fn join(
    files: &[Surveyed],
    crc: u32,
    pregap: u64,
    of_tracks: bool,
) -> Result<(Vec<bool>, bool), String> {
    let mut sure = vec![false; files.len().saturating_sub(1)];
    let mut doubtful = Vec::new();
    for at in 0..sure.len() {
        let (before, after) = (&files[at], &files[at + 1]);
        if after.head.is_empty()
            || before.tail.len() != after.head.len()
            || before.tail != after.head
        {
            continue;
        }
        if after.head.iter().any(|&byte| byte != 0) {
            sure[at] = true;
        } else {
            doubtful.push(at);
        }
    }
    if doubtful.len() > MOST_DOUBTFUL {
        return Err(format!(
            "{} of its cuts are in silence, where a doubled block can't be told from a clean cut, \
             too many to try every way",
            doubtful.len()
        ));
    }
    let silence = Crcs {
        all: riplog::silence(pregap),
        nonzero: crc32fast::Hasher::new(),
    };
    let mut ways = Vec::new();
    for mask in 0u32..(1 << doubtful.len()) {
        let mut skips = sure.clone();
        for (bit, &at) in doubtful.iter().enumerate() {
            skips[at] = mask & (1 << bit) != 0;
        }
        let mut joined = Crcs::default();
        for (index, file) in files.iter().enumerate() {
            if index == 0 || !skips[index - 1] {
                joined.append(&file.head_crcs);
            }
            joined.append(&file.rest_crcs);
        }
        if joined.has(crc) {
            ways.push((skips, false));
        } else if pregap > 0 {
            let mut after = silence.clone();
            after.append(&joined);
            if after.has(crc) {
                ways.push((skips, true));
            }
        }
    }
    match ways.len() {
        1 => Ok(ways.pop().unwrap()),
        0 if of_tracks => Err(
            "joined up in the order of their names, with or without the blocks doubled at their \
             cuts, they aren't the tracks the log has CRCs of, end to end"
                .to_string(),
        ),
        0 => Err(format!(
            "joined up in the order of their names, with or without the blocks doubled at their \
             cuts, they aren't the image the log's CRC {crc:08X} is of"
        )),
        n => Err(format!(
            "{n} ways of joining them give the log's CRC, so which is right isn't guessed"
        )),
    }
}

/// An image log's own CRC of its image.
fn image_crc(rip: &Rip) -> Option<u32> {
    rip.image
        .as_ref()
        .and_then(|image| image.copy.or(image.test))
}

/// The CRC a split's tracks are joined by, and whether it was built from the CRCs of each track
/// (`Rip::tracks_crc`) rather than being the log's own CRC of an image.
fn split_crc(rip: &Rip) -> Option<(u32, bool)> {
    image_crc(rip)
        .map(|crc| (crc, false))
        .or_else(|| rip.tracks_crc().map(|crc| (crc, true)))
}

/// The rips a split beside `logs` is joined by: the image logs', or with none, those of each
/// track with a CRC for every one and a table of contents, whose tracks join into the image.
fn joined_by(logs: &[(PathBuf, Vec<Rip>)]) -> impl Iterator<Item = &Rip> + '_ {
    let rips = || logs.iter().flat_map(|(_, rips)| rips);
    let images = rips().any(|rip| image_crc(rip).is_some());
    rips().filter(move |rip| {
        if images {
            image_crc(rip).is_some()
        } else {
            split_crc(rip).is_some()
        }
    })
}

/// The rips a split beside `logs` is joined by, one of each disc: rips with the same table of
/// contents are one disc, as a re-rip is, and with none, which says nothing, those with the same
/// image CRC.
fn one_of_each_disc(logs: &[(PathBuf, Vec<Rip>)]) -> Vec<&Rip> {
    let mut discs: Vec<&Rip> = Vec::new();
    for rip in joined_by(logs) {
        let known = discs.iter().any(|disc| {
            disc.toc == rip.toc && (!rip.toc.is_empty() || image_crc(disc) == image_crc(rip))
        });
        if !known {
            discs.push(rip);
        }
    }
    discs
}

/// True if `files` are FLACs cut on their own blocks, as a frame-copying splitter leaves them:
/// every one but the last a whole number of its blocks long, read from their headers alone. A
/// track ripped on its own is a whole number of sectors long, 588 frames each, which is a whole
/// number of 4,096-frame blocks once in 1,024 tracks, so a folder of good track rips is passed
/// over after a header or two, with no audio read.
fn cut_on_blocks(files: &[PathBuf]) -> bool {
    let mut files = files.to_vec();
    files.sort_by(|a, b| (riplog::number_in_name(a), a).cmp(&(riplog::number_in_name(b), b)));
    files.len() > 1
        && files[..files.len() - 1].iter().all(|path| {
            extension(path) == "flac"
                && Source::open(path).is_ok_and(|source| {
                    matches!(
                        (source.block, source.frames),
                        (Some(block), Some(frames)) if block > 0 && frames % block == 0
                    )
                })
        })
}

fn plan_split(
    candidate: &Candidate,
    files: &[PathBuf],
    options: &Options,
    stop: &AtomicBool,
) -> Result<Result<Plan, String>, String> {
    let tools = &options.tools;
    // The rips whose image CRC a join is proved by.
    let discs = one_of_each_disc(&candidate.logs);
    // Several discs' tracks are told apart by their disc numbers (`find`), and each disc's are
    // then any disc's the CRC says. With none to tell them apart, nothing is guessed, unless no
    // log has a table of contents: those are only ever tried by their CRCs.
    if discs.len() > 1 && !split_disc(candidate) && discs.iter().any(|rip| !rip.toc.is_empty()) {
        return Err("it has image logs of more than one disc".to_string());
    }
    let mut surveyed = Vec::new();
    for path in files {
        let file = survey(path, tools, stop).map_err(|why| format!("{}: {why}", shown(path)))?;
        surveyed.push((path.clone(), file));
    }
    let prints: Vec<_> = surveyed
        .iter()
        .map(|(path, file)| (path.clone(), Ok(file.print.clone())))
        .collect();
    let report = riplog::compare(&candidate.folder, &candidate.logs, &prints);
    let touched = discs_of(&report, files);
    if already_the_rip(&touched) || (touched.is_empty() && every_file_proved(&report, files)) {
        return Ok(Err("its tracks are already the rip".to_string()));
    }
    // An image never cut, kept beside its log with no sheet: there are no tracks to heal, and
    // nothing to cut it by. It used to be called a file too few for the log's tracks.
    if let [disc] = touched[..]
        && let Some(path) = disc.uncut()
    {
        let name = shown(Path::new(path.file_name().unwrap_or_default()));
        let whole = format!("{name} is the whole disc in one file, never cut");
        let no_sheet = "and it has no CUE sheet to cut it by";
        return if disc.whole == Some(true) {
            Ok(Err(format!(
                "{whole}, bit for bit as ripped by its log, {no_sheet}"
            )))
        } else {
            Err(format!("{whole}, but not the rip its log has, {no_sheet}"))
        };
    }
    surveyed.sort_by(|(a, _), (b, _)| {
        (riplog::number_in_name(a), a).cmp(&(riplog::number_in_name(b), b))
    });
    // Asked only now, since tracks another log proves need no cutting by it. With no table of
    // contents nothing says where each track starts, though the join can still show the split.
    // Of several such logs, it's the one whose CRC the join gives.
    let bare: Vec<&Rip> = discs
        .iter()
        .copied()
        .filter(|rip| rip.toc.is_empty())
        .collect();
    let joined = if bare.len() < discs.len() || bare.len() > 1 {
        let files: Vec<Surveyed> = surveyed.iter().map(|(_, file)| file.clone()).collect();
        bare.iter()
            .copied()
            .find(|rip| image_crc(rip).is_some_and(|crc| join(&files, crc, 0, false).is_ok()))
    } else {
        None
    };
    if let Some(rip) = joined.or(bare.first().copied().filter(|_| bare.len() == discs.len())) {
        return without_toc(candidate, rip, surveyed, options, stop).map(Ok);
    }
    // Each disc the files could be: as many tracks, or one fewer with a pregap of its own.
    let fits = |rip: &&Rip| {
        let first = rip.toc.iter().map(|entry| entry.start).min().unwrap_or(0);
        !rip.toc.is_empty()
            && (surveyed.len() == rip.toc.len()
                || (first > 0 && surveyed.len() == rip.toc.len() + 1))
    };
    if let [rip] = discs[..] {
        return split_by(candidate, rip, surveyed, rip).map(Ok);
    }
    let fitting: Vec<&Rip> = discs.iter().copied().filter(fits).collect();
    let mut proved = Vec::new();
    let mut why = String::new();
    for rip in &fitting {
        match split_by(candidate, rip, surveyed.clone(), rip) {
            Ok(plan) => proved.push(plan),
            Err(error) => why = error,
        }
    }
    match (proved.len(), fitting.len()) {
        (1, _) => Ok(Ok(proved.pop().expect("one"))),
        (0, 0) => Err(format!(
            "none of its logs' {} discs has {} tracks",
            discs.len(),
            surveyed.len()
        )),
        (0, 1) => Err(why),
        (0, _) => Err("joined up, they're no disc its image logs are of".to_string()),
        _ => {
            Err("more than one disc its logs have is proved by them, so none is chosen".to_string())
        }
    }
}

/// Which of AccurateRip's checksums of a track is its own, the `index`th of `count`: one in the
/// middle of a disc, the first, the last, or the only one (`Fingerprint::accuraterip`).
fn place(index: usize, count: usize) -> usize {
    if count == 1 {
        3
    } else if index == 0 {
        1
    } else if index + 1 == count {
        2
    } else {
        0
    }
}

/// AccurateRip's v1 and v2 of a track in each of its four places on a disc
/// (`Fingerprint::accuraterip`).
type Sums = [(u32, u32); 4];

/// A layout tried for a split whose log has no table of contents.
struct Tried {
    layout: toc_source::Layout,
    /// The layout's own table of contents, as AccurateRip names its disc by.
    toc: Vec<riplog::Toc>,
    /// Where in the join each track starts, in frames, by the layout.
    starts: Vec<u64>,
    /// Sectors of nothing but silence the join starts with that the layout has as a pregap
    /// before track 1: nothing tells them from the start of track 1, and the log's CRC counts
    /// them, so they're kept there, where the split and the rip have them.
    silence_kept: u32,
    /// True if every track after the first starts inside the block the splitter doubled at its
    /// cut, or right at a cut where it doubled none.
    fits: bool,
    /// What AccurateRip has for it, if it agrees with every track, and the fewest rips that agree
    /// with any.
    agreed: Option<(toc_source::Agreed, u32)>,
    /// What AccurateRip said of it otherwise, when asked.
    accuraterip_said: Option<String>,
}

impl Tried {
    /// The table of contents the tracks are cut by, with any silence kept in track 1.
    fn cut_toc(&self) -> Vec<riplog::Toc> {
        let mut toc = self.toc.clone();
        if self.silence_kept > 0 {
            toc[0].start -= self.silence_kept;
            toc[0].sectors += self.silence_kept;
        }
        toc
    }

    /// Where in the join each track is cut, in frames.
    fn cut_starts(&self) -> Vec<u64> {
        let mut starts = self.starts.clone();
        if self.silence_kept > 0 {
            starts[0] = 0;
        }
        starts
    }

    /// How many of the two ways a layout can pass hold it up.
    fn held(&self) -> usize {
        usize::from(self.fits) + usize::from(self.agreed.is_some())
    }
}

/// `layout` tried on a split's tracks joined, `sectors` long, of `count` files, whose cuts leave
/// each track after the first to start in its window of `windows`, and which start with `silent`
/// frames of digital silence: held to the split, with why it starts a track where the split
/// didn't cut, or why it can't be the join's at all.
fn fit(
    layout: toc_source::Layout,
    sectors: u64,
    count: usize,
    windows: &[(u64, u64)],
    silent: u64,
) -> Result<(Tried, Option<String>), String> {
    let Some((toc, base)) = layout.toc(sectors) else {
        return Err(format!(
            "{} is of a disc of another length than the tracks joined",
            layout.source
        ));
    };
    if toc.len() != count {
        return Err(format!(
            "{} has {} tracks, not {count}",
            layout.source,
            toc.len()
        ));
    }
    let starts: Vec<u64> = toc
        .iter()
        .map(|entry| u64::from(entry.start - base) * riplog::FRAMES_PER_SECTOR)
        .collect();
    let outside = starts[1..]
        .iter()
        .zip(windows)
        .position(|(&start, &(from, to))| start < from || start >= to);
    let why = outside.map(|index| {
        format!(
            "{} starts track {} where the split didn't cut",
            layout.source,
            toc[index + 1].number
        )
    });
    let silence_kept = if starts[0] > 0 && starts[0] <= silent {
        toc[0].start - base
    } else {
        0
    };
    let tried = Tried {
        layout,
        toc,
        starts,
        silence_kept,
        fits: outside.is_none(),
        agreed: None,
        accuraterip_said: None,
    };
    Ok((tried, why))
}

/// A bad split beside an image log with no table of contents, cut where a layout from elsewhere
/// puts each track (`toc_source`): if each track starts inside the block the splitter doubled at
/// its cut, where it can only have been, or if AccurateRip agrees with every track. Either will do.
/// Layouts that would cut in different places and both pass leave the folder alone.
fn without_toc(
    candidate: &Candidate,
    rip: &Rip,
    surveyed: Vec<(PathBuf, Surveyed)>,
    options: &Options,
    stop: &AtomicBool,
) -> Result<Plan, String> {
    let crc = image_crc(rip).expect("an image CRC, since a CRC of each track needs a TOC");
    let (paths, files): (Vec<PathBuf>, Vec<Surveyed>) = surveyed.into_iter().unzip();
    let no_toc = "its log has no table of contents to say where each track starts";
    let (skips, _) = join(&files, crc, 0, false)
        .map_err(|_| format!("{no_toc}, and its tracks don't join into the rip"))?;
    let doubled = skips.iter().filter(|&&skip| skip).count();
    let joined_is = format!(
        "its tracks are the rip, every sample, once the block a frame-copying splitter doubled at \
         {doubled} {} is taken out, but {no_toc}",
        if doubled == 1 { "cut" } else { "cuts" }
    );
    let sources = &options.sources;
    if !sources.any() {
        return Err(if sources.accuraterip {
            format!(
                "{joined_is}, and AccurateRip only checks one found with --musicbrainz or given \
                 with --toc"
            )
        } else {
            format!(
                "{joined_is}, so they can't be cut again without one, found with --musicbrainz or \
                 given with --toc"
            )
        });
    }
    // Where each cut is in the join, and so where the track after it can have started: inside the
    // block the splitter doubled there, or right at the cut if it doubled none.
    let mut windows = Vec::new();
    let mut frames = 0u64;
    for (index, file) in files.iter().enumerate() {
        let skip = index > 0 && skips[index - 1];
        frames += file.print.frames - if skip { file.head.len() as u64 / 4 } else { 0 };
        if let Some(&doubled) = skips.get(index) {
            let block = files[index + 1].head.len() as u64 / 4;
            windows.push(if doubled {
                (frames.saturating_sub(block), frames)
            } else {
                (frames, frames + 1)
            });
        }
    }
    let sectors = frames / riplog::FRAMES_PER_SECTOR;
    if !frames.is_multiple_of(riplog::FRAMES_PER_SECTOR) {
        return Err(format!(
            "{joined_is}, and joined they aren't a whole number of sectors long"
        ));
    }
    let silent = files.first().map_or(0, |file| file.silent_start);
    let toc_source::Found {
        layouts,
        mut trouble,
        tagged,
    } = sources.layouts(&paths);
    let mut tried: Vec<Tried> = Vec::new();
    for layout in layouts {
        match fit(layout, sectors, files.len(), &windows, silent) {
            Ok((each, why)) => {
                trouble.extend(why);
                tried.push(each);
            }
            Err(why) => trouble.push(why),
        }
    }
    // With none of those held up by the split's own cuts, MusicBrainz is asked for discs laid out
    // as the split seems to be, each track starting in the middle of the block doubled at its cut:
    // the tags may name another edition, or none. Each disc it finds is held to the split the same
    // way, and only those of the join's length, with as many tracks, are tried at all.
    let mut known = Vec::new();
    if sources.musicbrainz
        && !tried.iter().any(|each| each.fits)
        && let Ok(length) = u32::try_from(sectors)
    {
        let guess: Vec<u32> = std::iter::once(0)
            .chain(windows.iter().map(|&(from, to)| {
                u32::try_from((from + to) / 2 / riplog::FRAMES_PER_SECTOR).unwrap_or(length)
            }))
            .collect();
        match sources.search(&guess, length) {
            Ok(searched) => {
                let before = tried.len();
                for layout in searched.layouts {
                    let again = tried.iter().any(|each| {
                        each.layout.starts == layout.starts && each.layout.leadout == layout.leadout
                    });
                    if !again
                        && let Ok((each, why)) = fit(layout, sectors, files.len(), &windows, silent)
                    {
                        trouble.extend(why);
                        tried.push(each);
                    }
                }
                if tried.len() == before {
                    trouble.push(
                        "MusicBrainz's search by the tracks' lengths found no other disc as long \
                         as the tracks joined, with as many tracks"
                            .to_string(),
                    );
                }
                known = searched.releases;
            }
            Err(why) => trouble.push(why),
        }
    }
    if sources.accuraterip && !tried.is_empty() {
        let starts: Vec<Vec<u64>> = tried.iter().map(|each| each.starts.clone()).collect();
        let sums = accuraterip_of(&files, &skips, &starts, frames, &options.tools, stop)?;
        for (each, sums) in tried.iter_mut().zip(sums) {
            // A sheet's sectors count from the image's start, taken to be the disc's first.
            let (on_disc, leadout): (Vec<u32>, u32) = if each.layout.on_disc {
                let starts = each.layout.starts.iter().map(|&(_, start)| start).collect();
                (starts, each.layout.leadout.unwrap_or_default())
            } else {
                let starts = each.toc.iter().map(|entry| entry.start).collect();
                (starts, sectors as u32)
            };
            let said = match sources.accuraterip(&on_disc, leadout) {
                Ok(Some(agreed)) => {
                    let count = sums.len();
                    let confidences: Vec<Option<u32>> = sums
                        .iter()
                        .enumerate()
                        .map(|(index, sum)| agreed.confidence(index, sum[place(index, count)]))
                        .collect();
                    match confidences.iter().position(Option::is_none) {
                        Some(index) => Some(format!(
                            "AccurateRip's {} has another track {} than {} gives",
                            agreed.id,
                            index + 1,
                            each.layout.source
                        )),
                        None => {
                            let least = confidences.into_iter().flatten().min().unwrap_or(0);
                            each.agreed = Some((agreed, least));
                            None
                        }
                    }
                }
                Ok(None) => Some(format!(
                    "AccurateRip has no disc laid out as {} has it",
                    each.layout.source
                )),
                Err(why) => Some(why),
            };
            if let Some(said) = said {
                trouble.push(said.clone());
                each.accuraterip_said = Some(said);
            }
        }
    }
    // Layouts that cut the tracks in the same places are one answer, though their discs differ in
    // silence before track 1: the one held up more ways is taken, then one with no silence kept,
    // and the others are named beside it.
    let mut answers: Vec<Vec<&Tried>> = Vec::new();
    for each in tried
        .iter()
        .filter(|each| each.fits || each.agreed.is_some())
    {
        match answers
            .iter_mut()
            .find(|group| group[0].cut_starts() == each.cut_starts())
        {
            Some(group) => group.push(each),
            None => answers.push(vec![each]),
        }
    }
    let group = match &mut answers[..] {
        [group] => {
            group.sort_by_key(|each| (std::cmp::Reverse(each.held()), each.silence_kept));
            group
        }
        [] if trouble.is_empty() => {
            return Err(format!("{joined_is}, and nothing else says where"));
        }
        [] => return Err(format!("{joined_is}, and {}", trouble.join("; "))),
        _ => {
            return Err(format!(
                "{joined_is}, and {} layouts that cut them in different places agree with them, \
                 so none is chosen",
                answers.len()
            ));
        }
    };
    let (chosen, twins) = (group[0], &group[1..]);
    let mut proof = Vec::new();
    if chosen.fits {
        proof.push(format!(
            "each track starts where {} puts it, inside the block the split doubled at its cut",
            chosen.layout.source
        ));
    }
    if let Some((agreed, least)) = &chosen.agreed {
        proof.push(format!(
            "AccurateRip's {} agrees with every track {} gives, each with at least {least} rips",
            agreed.id, chosen.layout.source
        ));
    }
    // What AccurateRip said when it didn't hold the layout up, the silence kept in track 1, the
    // discs that cut alike, and the release the disc is of, when that isn't the one the tags name.
    let mut notes = Vec::new();
    if chosen.agreed.is_none()
        && let Some(said) = &chosen.accuraterip_said
    {
        notes.push(format!(
            "{said}, so the split's own cuts alone say where each track starts"
        ));
    }
    let silence = |each: &Tried| {
        let seconds = f64::from(each.silence_kept) / 75.0;
        format!("the {seconds:.2} s of silence before track 1")
    };
    if chosen.silence_kept > 0 {
        notes.push(format!(
            "{} that {} has as a pregap is nothing but silence, which nothing tells from the start \
             of track 1, so it's kept there, where the split and the rip have it",
            silence(chosen),
            chosen.layout.source
        ));
    }
    for twin in twins {
        notes.push(if twin.silence_kept > chosen.silence_kept {
            format!(
                "{} cuts every track in the same place, but has {} as a pregap",
                twin.layout.source,
                silence(twin)
            )
        } else {
            format!("{} cuts every track in the same place", twin.layout.source)
        });
    }
    let layouts: Vec<&toc_source::Layout> = group.iter().map(|each| &each.layout).collect();
    notes.extend(sources.release_notes(&layouts, &tagged, &known));
    let disc = Rip {
        toc: chosen.cut_toc(),
        tracks: Vec::new(),
        ..rip.clone()
    };
    let surveyed = paths.into_iter().zip(files).collect();
    let mut plan = split_by(candidate, &disc, surveyed, rip)?;
    plan.toc_proof = proof;
    plan.notes.extend(notes);
    plan.accuraterip = chosen.agreed.as_ref().map(|(agreed, _)| agreed.clone());
    // AccurateRip's track 1 starts after the silence kept, so it can't be held to the new one.
    plan.accuraterip_from = usize::from(chosen.silence_kept > 0);
    Ok(plan)
}

/// AccurateRip's v1 and v2 of each track of each layout, in all four places on a disc, from the
/// files joined without the blocks doubled at `skips`: each layout's tracks start at its frames
/// in `starts`, and the last ends where the join does, `frames` long. Read once for every layout.
fn accuraterip_of(
    files: &[Surveyed],
    skips: &[bool],
    starts: &[Vec<u64>],
    frames: u64,
    tools: &Tools,
    stop: &AtomicBool,
) -> Result<Vec<Vec<Sums>>, String> {
    let mut layouts: Vec<(Vec<u64>, Vec<riplog::Counter>)> = starts
        .iter()
        .map(|starts| {
            let mut bounds = starts.clone();
            bounds.push(frames);
            let counters = starts.iter().map(|_| riplog::Counter::new()).collect();
            (bounds, counters)
        })
        .collect();
    let mut at = 0u64;
    let mut buffer = vec![0u8; 1 << 20];
    for (index, file) in files.iter().enumerate() {
        let mut skip = if index > 0 && skips[index - 1] {
            file.head.len()
        } else {
            0
        };
        let mut pcm = file.source.read(tools)?;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err("stopped".to_string());
            }
            let read = pcm::read_full(&mut pcm, &mut buffer).map_err(|error| error.to_string())?;
            if read == 0 {
                break;
            }
            let taken = skip.min(read);
            skip -= taken;
            let bytes = &buffer[taken..read];
            let end = at + bytes.len() as u64 / 4;
            for (bounds, counters) in &mut layouts {
                for (track, counter) in counters.iter_mut().enumerate() {
                    let (from, to) = (bounds[track].max(at), bounds[track + 1].min(end));
                    if from < to {
                        counter.add(&bytes[((from - at) * 4) as usize..((to - at) * 4) as usize]);
                    }
                }
            }
            at = end;
        }
        pcm.finish()?;
    }
    if at != frames {
        return Err(
            "its tracks decoded to another length than when they were surveyed".to_string(),
        );
    }
    layouts
        .into_iter()
        .map(|(_, counters)| {
            counters
                .into_iter()
                .map(|counter| counter.finish().map(|print| print.accuraterip))
                .collect()
        })
        .collect()
}

/// The discs of image logs that `files` are any of, leaving out the others of the logs, whose
/// tracks are in other files.
fn discs_of<'a>(report: &'a riplog::FolderReport, files: &[PathBuf]) -> Vec<&'a riplog::Disc> {
    let ours: HashSet<&Path> = files.iter().map(PathBuf::as_path).collect();
    report
        .discs
        .iter()
        .filter(|disc| {
            disc.image
                && disc
                    .tracks
                    .iter()
                    .any(|track| track.outcome.path().is_some_and(|path| ours.contains(path)))
        })
        .collect()
}

/// True if every track of every disc touched is its rip, by its log.
fn already_the_rip(touched: &[&riplog::Disc]) -> bool {
    !touched.is_empty()
        && touched.iter().all(|disc| {
            disc.whole != Some(false)
                && disc.tracks.iter().all(|track| {
                    // A silent track with no file is made again after, as its own candidate.
                    matches!(
                        track.outcome,
                        Track::Ripped(_) | Track::AccurateRip(_) | Track::Silence { .. }
                    )
                })
        })
}

/// True if every file is bit for bit a track of some log, as when an image log of another rip
/// shares a folder with the log of the tracks there.
fn every_file_proved(report: &riplog::FolderReport, files: &[PathBuf]) -> bool {
    files.iter().all(|file| {
        report.discs.iter().any(|disc| {
            disc.tracks.iter().any(|track| {
                matches!(&track.outcome, Track::Ripped(path) | Track::AccurateRip(path) if path == file)
            })
        })
    })
}

/// True for the tracks of one disc of several in a folder, told apart by their disc numbers.
fn split_disc(candidate: &Candidate) -> bool {
    matches!(candidate.kind, Kind::Split { disc: Some(_), .. })
}

/// Tracks a splitter cut wrongly, joined and cut again by `rip`'s TOC, if its image CRC proves
/// the join. `logged` is the rip as its log has it, to name the log by: `rip` itself, or for a
/// log with no TOC, with one found elsewhere (`without_toc`).
fn split_by(
    candidate: &Candidate,
    rip: &Rip,
    surveyed: Vec<(PathBuf, Surveyed)>,
    logged: &Rip,
) -> Result<Plan, String> {
    let mut toc = rip.toc.clone();
    toc.sort_by_key(|entry| entry.number);
    // The image starts at the disc's first sector, before track 1 if there's a pregap. A split
    // can keep the pregap at the start of track 1, leave it out, or give it a file of its own,
    // which comes first by name.
    let first = u64::from(toc[0].start);
    let sector = riplog::FRAMES_PER_SECTOR;
    let own_file = first > 0 && surveyed.len() == toc.len() + 1;
    if surveyed.len() != toc.len() && !own_file {
        return Err(format!(
            "it has {} {} for the log's {} tracks",
            surveyed.len(),
            if surveyed.len() == 1 { "file" } else { "files" },
            toc.len()
        ));
    }
    let (crc, of_tracks) = split_crc(rip).expect("an image CRC, or one of every track");
    let (paths, files): (Vec<PathBuf>, Vec<Surveyed>) = surveyed.into_iter().unzip();
    // Tracks ripped on their own start at track 1, with no pregap before it to try.
    let pregap = if own_file || of_tracks {
        0
    } else {
        first * sector
    };
    let (skips, after_silence) = join(&files, crc, pregap, of_tracks)?;
    let doubled = skips.iter().filter(|&&skip| skip).count();
    let frames: u64 = files
        .iter()
        .enumerate()
        .map(|(index, file)| {
            let skip = index > 0 && skips[index - 1];
            file.print.frames - if skip { file.head.len() as u64 / 4 } else { 0 }
        })
        .sum();
    // Joined, they start at track 1 if the pregap was left out, or else at the disc's first sector.
    let end = u64::from(toc.last().unwrap().start) + u64::from(toc.last().unwrap().sectors);
    let base = if frames == (end - first) * sector && !own_file {
        first
    } else if frames == end * sector && !after_silence {
        0
    } else {
        return Err(format!(
            "joined, they're {:.2} s long, which isn't the disc its log describes",
            frames as f64 / 44_100.0
        ));
    };
    let names: Vec<&Path> = paths.iter().map(PathBuf::as_path).collect();
    let (cuts, tracks) = cut_by_toc(&toc, base, frames, &names, own_file);
    let log = candidate
        .logs
        .iter()
        .find(|(_, rips)| rips.iter().any(|each| std::ptr::eq(each, logged)))
        .map(|(path, _)| path.as_path())
        .unwrap_or(Path::new(""));
    let log = shown(Path::new(log.file_name().unwrap_or_default()));
    let mut notes = vec![format!(
        "the old tracks join into {}{}",
        if of_tracks {
            format!("the tracks {log} has CRCs of, end to end,")
        } else {
            format!("the image {log} is of")
        },
        match doubled {
            0 => String::new(),
            1 => " once the block doubled at 1 cut is left out".to_string(),
            n => format!(" once the block doubled at each of {n} cuts is left out"),
        }
    )];
    let silence_before = if after_silence { first * sector } else { 0 };
    notes.extend(pregap_note(silence_before, base, first));
    Ok(Plan {
        what: format!(
            "{} tracks cut wrongly, healed by the {} log",
            toc.len(),
            rip.describe()
        ),
        format: CD,
        pieces: files
            .into_iter()
            .enumerate()
            .map(|(index, file)| Piece {
                skip: if index > 0 && skips[index - 1] {
                    file.head.len() as u64 / 4
                } else {
                    0
                },
                // As it decoded when surveyed: a splitter's header can be wrong, and `flac` says
                // nothing of a file longer than its header.
                frames: Some(file.print.frames),
                source: file.source,
            })
            .collect(),
        cuts,
        tracks,
        old: paths.clone(),
        image_crc: Some(crc),
        crc_of_tracks: of_tracks,
        toc_proof: Vec::new(),
        accuraterip: None,
        accuraterip_from: 0,
        silence_before,
        notes,
        record_what: "bad split",
        beside: Vec::new(),
    })
}

/// What's said of a disc's pregap before track 1: left out of the tracks, if the log's CRC counts
/// `silence_before` frames of it that no file has, or that the audio starts at track 1.
fn pregap_note(silence_before: u64, base: u64, first: u64) -> Option<String> {
    if silence_before > 0 {
        Some(format!(
            "the {:.2} s of silence before track 1, which the log's CRC counts, is in no file, and \
             stays out, as a CD player skips it",
            silence_before as f64 / 44_100.0
        ))
    } else if base == first && first > 0 {
        Some("the image starts at track 1".to_string())
    } else {
        None
    }
}

/// A disc's tracks cut by its log's `toc` from audio `frames` long that starts at sector `base`:
/// the disc's first, or track 1's when the pregap isn't in it. Each new track is named and tagged
/// as the old track at its place in `names`, but for its gain tags, which measured other audio.
/// With `own_file`, the first name is the pregap's own file, which keeps its name and tags; a
/// pregap at the start of track 1 is cut off as a hidden track with only its album's tags.
fn cut_by_toc(
    toc: &[riplog::Toc],
    base: u64,
    frames: u64,
    names: &[&Path],
    own_file: bool,
) -> (Vec<Cut>, Vec<NewTrack>) {
    let first = u64::from(toc[0].start);
    let sector = riplog::FRAMES_PER_SECTOR;
    let mut cuts = Vec::new();
    let mut tracks = Vec::new();
    if base == 0 && first > 0 {
        let (comments, pictures) = cut::tags_of(names[0]).unwrap_or_default();
        // Its own file keeps its name and tags; cut from track 1, it gets track 1's but its title.
        let (path, comments) = if own_file {
            let comments = comments
                .into_iter()
                .filter(|entry| !is_gain_key(key_of(entry)))
                .collect();
            (as_flac(names[0]), comments)
        } else {
            // Its album's tags, and none of track 1's own: its recording, lyrics or title.
            let comments = album_comments(&comments)
                .into_iter()
                .chain([b"TRACKNUMBER=0".to_vec()])
                .collect();
            let comments = titled(comments, HIDDEN_TITLE);
            (
                names[0].with_file_name(name_like(names[0], 0, HIDDEN_TITLE)),
                comments,
            )
        };
        cuts.push(Cut {
            start: 0,
            end: first * sector,
        });
        tracks.push(NewTrack {
            number: 0,
            path,
            comments,
            pictures,
            from: names[0].to_path_buf(),
            hidden: true,
            named_here: !own_file,
        });
    }
    let names = &names[usize::from(own_file)..];
    for (index, entry) in toc.iter().enumerate() {
        let start = (u64::from(entry.start) - base) * sector;
        let stop_at = toc
            .get(index + 1)
            .map_or(frames, |next| (u64::from(next.start) - base) * sector);
        cuts.push(Cut {
            start,
            end: stop_at,
        });
        let (comments, pictures) = cut::tags_of(names[index]).unwrap_or_default();
        tracks.push(NewTrack {
            number: entry.number,
            path: as_flac(names[index]),
            comments: comments
                .into_iter()
                .filter(|entry| !is_gain_key(key_of(entry)))
                .collect(),
            pictures,
            from: names[index].to_path_buf(),
            hidden: false,
            named_here: false,
        });
    }
    (cuts, tracks)
}

/// What a run's record calls silent tracks made again.
pub const SILENCE: &str = "silence";

/// What a run's record calls tracks healed from the image they were cut from.
const FROM_IMAGE: &str = "from image";

/// The title MusicBrainz gives a track that's silent on purpose, which `check` takes as meant.
const SILENT_TITLE: &str = "[silence]";

/// What a silent track made again takes from a track of its album: the album's own tags, so that
/// it's grouped and measured with the rest, and nothing that's only the other track's.
const ALBUM_KEYS: [&str; 41] = [
    "ALBUM",
    "ALBUMSORT",
    "ALBUMARTIST",
    "ALBUMARTISTSORT",
    "ALBUMARTISTS",
    "ALBUM ARTIST",
    "DATE",
    "YEAR",
    "ORIGINALDATE",
    "ORIGINALYEAR",
    "RELEASEDATE",
    "GENRE",
    "LABEL",
    "PUBLISHER",
    "ORGANIZATION",
    "CATALOGNUMBER",
    "BARCODE",
    "UPC",
    "ASIN",
    "RELEASECOUNTRY",
    "RELEASESTATUS",
    "RELEASETYPE",
    "MEDIA",
    "SCRIPT",
    "LANGUAGE",
    "DISCNUMBER",
    "DISCTOTAL",
    "TOTALDISCS",
    "TRACKTOTAL",
    "TOTALTRACKS",
    "DISCSUBTITLE",
    "COMPILATION",
    "COPYRIGHT",
    "MUSICBRAINZ_ALBUMID",
    "MUSICBRAINZ_ALBUMARTISTID",
    "MUSICBRAINZ_RELEASEGROUPID",
    "MUSICBRAINZ_DISCID",
    "MUSICBRAINZ_ALBUMTYPE",
    "MUSICBRAINZ_ALBUMSTATUS",
    "MUSICBRAINZ_ALBUMCOMMENT",
    "RELEASECOMMENT",
];

/// A healed track's name: its old track's, but a FLAC's, where the old one was a WAV.
fn as_flac(path: &Path) -> PathBuf {
    if extension(path) == "flac" {
        path.to_path_buf()
    } else {
        path.with_extension("flac")
    }
}

/// A silent track's tags: its album's, from `neighbour`'s, with its own number and the title
/// MusicBrainz gives silence.
fn silent_comments(neighbour: &[Vec<u8>], number: u32) -> Vec<Vec<u8>> {
    let mut comments = album_comments(neighbour);
    comments.push(format!("TITLE={SILENT_TITLE}").into_bytes());
    comments.push(format!("TRACKNUMBER={number}").into_bytes());
    comments
}

/// The tags of `track`'s that are its album's, for a new track of that album: `ALBUM_KEYS`, and
/// the album's artist as its artist, or failing that `track`'s. None of its own: title, ISRC,
/// recording or release-track ID, lyrics, gain.
fn album_comments(neighbour: &[Vec<u8>]) -> Vec<Vec<u8>> {
    let is = |entry: &Vec<u8>, key: &str| key_of(entry).eq_ignore_ascii_case(key.as_bytes());
    let mut comments: Vec<Vec<u8>> = neighbour
        .iter()
        .filter(|entry| ALBUM_KEYS.iter().any(|key| is(entry, key)))
        .cloned()
        .collect();
    let mut artists: Vec<Vec<u8>> = neighbour
        .iter()
        .filter(|entry| is(entry, "ALBUMARTIST"))
        .map(|entry| [b"ARTIST".as_slice(), &entry[key_of(entry).len()..]].concat())
        .collect();
    if artists.is_empty() {
        artists = neighbour
            .iter()
            .filter(|entry| is(entry, "ARTIST"))
            .cloned()
            .collect();
    }
    comments.extend(artists);
    comments
}

/// A name for silent track `number` in the style of its neighbour's: `16. [silence].flac` beside
/// `14. Hollow Wood.flac`, `01-17. [silence].flac` beside `01-15. Too Late Now.flac`.
fn silent_name(neighbour: &Path, number: u32) -> OsString {
    name_like(neighbour, number, SILENT_TITLE)
}

/// The title of the audio before track 1 when it's cut off as a track of its own.
const HIDDEN_TITLE: &str = "Hidden track";

/// `comments` with `title` as their title, in place of any they have.
fn titled(comments: Vec<Vec<u8>>, title: &str) -> Vec<Vec<u8>> {
    comments
        .into_iter()
        .filter(|entry| !key_of(entry).eq_ignore_ascii_case(b"TITLE"))
        .chain([format!("TITLE={title}").into_bytes()])
        .collect()
}

/// A name for track `number`, titled `title`, laid out as `neighbour`'s is: `02-00. Hidden
/// track.flac` beside `02-01. Back on the Road.flac`.
fn name_like(neighbour: &Path, number: u32, title: &str) -> OsString {
    let name = neighbour.file_name().unwrap_or_default().to_string_lossy();
    let digits = |text: &str| text.chars().take_while(char::is_ascii_digit).count();
    let first = digits(&name);
    if first == 0 {
        return track_name(None, number, Some(title));
    }
    // A disc's number and a dash before the track's, as number_in_name reads them.
    let (prefix, width, rest) = match name[first..].strip_prefix('-') {
        Some(after) if first <= 2 && digits(after) > 0 => {
            (&name[..=first], digits(after), &after[digits(after)..])
        }
        _ => ("", first, &name[first..]),
    };
    let between: String = rest
        .chars()
        .take_while(|c| !c.is_alphanumeric() && !matches!(c, '[' | '(' | '\u{fffd}'))
        .filter(|c| !c.is_control())
        .collect();
    let between = if between.trim().is_empty() {
        ". ".to_string()
    } else {
        between
    };
    OsString::from(format!("{prefix}{number:0width$}{between}{title}.flac"))
}

/// The silent tracks the logs have that no file keeps, made again: as much silence as each log
/// says, beside the tracks of its disc, named and tagged like them.
fn plan_silence(
    candidate: &Candidate,
    files: &[PathBuf],
    flac: &str,
) -> Result<Result<Plan, String>, String> {
    let decoders = Decoders {
        flac: Some(flac.to_string()),
        ffmpeg: None,
    };
    let prints: Vec<(PathBuf, Result<Fingerprint, riplog::NotCompared>)> = files
        .iter()
        .map(|path| (path.clone(), riplog::fingerprint(path, &decoders)))
        .collect();
    let report = riplog::compare(&candidate.folder, &candidate.logs, &prints);
    let (mut cuts, mut tracks, mut notes, mut rippers) =
        (Vec::new(), Vec::<NewTrack>::new(), Vec::new(), Vec::new());
    let (mut at, mut discs) = (0, 0);
    for disc in &report.discs {
        let mut given = false;
        for (position, track) in disc.tracks.iter().enumerate() {
            let Track::Silence { frames } = track.outcome else {
                continue;
            };
            let number = track.number;
            let Some(frames) = frames else {
                notes.push(format!(
                    "track {number} was silence, but its log doesn't say how long, so it can't be \
                     made again"
                ));
                continue;
            };
            let before = disc.tracks[..position].iter().rev();
            let after = disc.tracks[position + 1..].iter();
            let Some(neighbour) = before.chain(after).find_map(|other| other.outcome.path()) else {
                notes.push(format!(
                    "track {number} was silence, but no other track of its disc is here to stand \
                     beside"
                ));
                continue;
            };
            if !Source::open(neighbour).is_ok_and(|source| source.format.is_cd()) {
                notes.push(format!(
                    "track {number} was silence, but {} isn't CD audio to stand beside",
                    shown(neighbour)
                ));
                continue;
            }
            let path = neighbour.with_file_name(silent_name(neighbour, number));
            if tracks.iter().any(|other| other.path == path) {
                notes.push(format!(
                    "track {number} was silence, but its name, {}, is another's",
                    shown(&path)
                ));
                continue;
            }
            let (comments, pictures) = cut::tags_of(neighbour).unwrap_or_default();
            cuts.push(Cut {
                start: at,
                end: at + frames,
            });
            at += frames;
            tracks.push(NewTrack {
                number,
                path,
                comments: silent_comments(&comments, number),
                pictures,
                from: neighbour.to_path_buf(),
                hidden: false,
                named_here: false,
            });
            if !rippers.contains(&disc.ripper) {
                rippers.push(disc.ripper.clone());
            }
            given = true;
        }
        discs += usize::from(given);
    }
    if tracks.is_empty() {
        return Ok(Err(notes.pop().unwrap_or_else(|| {
            "every silent track its logs have is here".to_string()
        })));
    }
    let count = if tracks.len() == 1 {
        "1 silent track".to_string()
    } else {
        format!("{} silent tracks", tracks.len())
    };
    let (logs, have) = if discs == 1 {
        ("log", "has")
    } else {
        ("logs", "have")
    };
    Ok(Ok(Plan {
        what: format!(
            "{count} its {} {logs} {have} but no file kept",
            rippers.join(" and ")
        ),
        format: CD,
        pieces: vec![Piece {
            source: Source::silence(at, CD),
            skip: 0,
            frames: Some(at),
        }],
        cuts,
        tracks,
        old: Vec::new(),
        image_crc: None,
        crc_of_tracks: false,
        toc_proof: Vec::new(),
        accuraterip: None,
        accuraterip_from: 0,
        silence_before: 0,
        notes,
        record_what: SILENCE,
        beside: prints
            .into_iter()
            .filter_map(|(path, print)| Some((path, print.ok()?)))
            .collect(),
    }))
}

/// Proves silent tracks made again: with the files already there, each is the track its log has.
fn proved_silent(
    candidate: &Candidate,
    plan: &Plan,
    tracks: &[(PathBuf, Fingerprint)],
) -> Result<String, String> {
    let files: Vec<_> = plan
        .beside
        .iter()
        .chain(tracks)
        .map(|(path, print)| (path.clone(), Ok(print.clone())))
        .collect();
    let report = riplog::compare(&candidate.folder, &candidate.logs, &files);
    let (mut ripped, mut accurate) = (0, 0);
    for (path, _) in tracks {
        let number = plan
            .tracks
            .iter()
            .find(|track| &track.path == path)
            .map(|track| track.number);
        let outcome = report
            .discs
            .iter()
            .flat_map(|disc| &disc.tracks)
            .find(|track| {
                Some(track.number) == number && track.outcome.path() == Some(path.as_path())
            })
            .map(|track| &track.outcome);
        match outcome {
            Some(Track::Ripped(_)) => ripped += 1,
            Some(Track::AccurateRip(_)) => accurate += 1,
            _ => return Err(format!("{} isn't the track its log has", shown(path))),
        }
    }
    let mut ways = Vec::new();
    if ripped > 0 {
        ways.push(format!("{ripped} bit for bit"));
    }
    if accurate > 0 {
        ways.push(format!("{accurate} by AccurateRip"));
    }
    Ok(format!(
        "{} the track its log has: {}",
        if tracks.len() == 1 { "it's" } else { "each is" },
        ways.join(", ")
    ))
}

/// What the logs make of the new tracks: a line on how they're proved, or why they aren't.
fn proved_by_logs(
    candidate: &Candidate,
    tracks: &[(PathBuf, Fingerprint)],
    must: bool,
) -> Result<Option<String>, String> {
    if candidate.logs.is_empty() {
        return Ok(None);
    }
    let files: Vec<_> = tracks
        .iter()
        .map(|(path, print)| (path.clone(), Ok(print.clone())))
        .collect();
    let report = riplog::compare(&candidate.folder, &candidate.logs, &files);
    let ours: HashSet<&Path> = tracks.iter().map(|(path, _)| path.as_path()).collect();
    let disc = report.discs.iter().find(|disc| {
        disc.tracks
            .iter()
            .any(|track| track.outcome.path().is_some_and(|path| ours.contains(path)))
    });
    let Some(disc) = disc else {
        return if must {
            Err("no track matches its log".to_string())
        } else {
            Ok(None)
        };
    };
    let (mut ripped, mut accurate) = (0, 0);
    for track in &disc.tracks {
        match &track.outcome {
            Track::Ripped(_) => ripped += 1,
            Track::AccurateRip(_) => accurate += 1,
            // The join is the image, and only a file where the log's table of contents puts its
            // track is that track, even one with no checksum of its own: passing it as part of
            // the image would prove a sheet that cut away from the log's TOC.
            Track::Differs { .. } | Track::Unproven(_) if disc.cut_elsewhere() => {
                return Err(format!(
                    "track {} isn't cut where its log's table of contents puts it",
                    track.number
                ));
            }
            Track::Differs { .. } | Track::Unproven(_) => {
                return Err(format!("track {} isn't the rip, by its log", track.number));
            }
            Track::Uncut(_) => {
                return Err(format!(
                    "track {} is in a file of the whole disc, not cut",
                    track.number
                ));
            }
            Track::Missing | Track::Silence { .. } => {
                return Err(format!("track {} of its log has no track", track.number));
            }
        }
    }
    if disc.whole == Some(false) {
        return Err("joined, they aren't the image its log's CRC is of".to_string());
    }
    if disc.no_toc {
        return Ok(Some(format!(
            "joined in turn, the tracks are the rip {} has, whose log has no table of contents to \
             hold each to",
            disc.ripper
        )));
    }
    let mut ways = Vec::new();
    if ripped > 0 {
        ways.push(format!("{ripped} bit for bit"));
    }
    if accurate > 0 {
        ways.push(format!("{accurate} by AccurateRip"));
    }
    Ok(Some(format!(
        "every track is the rip {} has: {}",
        disc.ripper,
        ways.join(", ")
    )))
}

fn left_unless_writable(plan: &Plan, hard_links: HardLinks) -> Option<String> {
    for path in &plan.old {
        if attributes::read_only(path) {
            return Some(format!("{} is read-only", shown(path)));
        }
        // Only `split` lets a name have a file of its own: a new track can't be put into every
        // name of the old file, as `keep` would want.
        if hard_links != HardLinks::Split
            && let Some(links) = attributes::links_of(path)
        {
            return Some(format!("{} has {}", shown(path), links.others()));
        }
    }
    if plan.old.is_empty()
        && let Some(folder) = plan.tracks.first().and_then(|track| track.path.parent())
        && attributes::read_only(folder)
    {
        return Some(format!("{} is read-only", shown(folder)));
    }
    let old: HashSet<&PathBuf> = plan.old.iter().collect();
    for track in &plan.tracks {
        if fs::symlink_metadata(&track.path).is_ok() && !old.contains(&track.path) {
            return Some(format!("{} is already there", shown(&track.path)));
        }
    }
    None
}

/// Cuts, proves and, when `writing`, swaps one album.
pub fn treat(
    candidate: &Candidate,
    options: &Options,
    writing: Option<Writing>,
    stop: &AtomicBool,
) -> Report {
    let mut report = Report {
        folder: candidate.audio_folder(),
        what: String::new(),
        silence: false,
        image: matches!(candidate.kind, Kind::Image { .. }),
        tracks: Vec::new(),
        proof: Vec::new(),
        notes: Vec::new(),
        ending: Ending::Nothing(String::new()),
        heal_report: None,
    };
    // Before anything is read: the tags planned from have to be the tags still there at the swap.
    let seen: HashMap<PathBuf, Option<Seen>> = match &candidate.kind {
        Kind::Image { from, files, .. } => match from {
            SheetFrom::File(sheet) => files.iter().chain([sheet]).collect(),
            SheetFrom::Inside(_) => files.iter().collect(),
        },
        Kind::Split { files, .. } | Kind::Silent { files } | Kind::FromImage { files, .. } => {
            files.iter().collect::<Vec<_>>()
        }
    }
    .into_iter()
    .map(|path| (path.clone(), seen(path)))
    .collect();
    let plan = match &candidate.kind {
        Kind::Image {
            from,
            sheet,
            files,
            disc,
        } => {
            report.what = "an image".to_string();
            plan_image(from, sheet, files, *disc)
        }
        Kind::Split { files, disc } => {
            let images = joined_by(&candidate.logs).any(|rip| image_crc(rip).is_some());
            report.what = match (disc, images) {
                (Some(disc), true) => format!("disc {disc}: tracks beside image logs"),
                (None, true) => "tracks beside an image log".to_string(),
                (Some(disc), false) => format!("disc {disc}: tracks beside logs of each track"),
                (None, false) => "tracks beside a log of each track".to_string(),
            };
            match plan_split(candidate, files, options, stop) {
                Ok(Ok(plan)) => Ok(plan),
                Ok(Err(nothing)) => {
                    report.ending = Ending::Nothing(nothing);
                    return report;
                }
                Err(why) => Err(why),
            }
        }
        Kind::FromImage { image, files } => {
            report.what = "tracks to heal from an image".to_string();
            match from_image::plan(candidate, image, files, &options.tools, stop) {
                Ok(Ok(plan)) => Ok(plan),
                Ok(Err(nothing)) => {
                    report.ending = Ending::Nothing(nothing);
                    return report;
                }
                Err(why) => Err(why),
            }
        }
        Kind::Silent { files } => {
            report.what = "silent tracks a log has".to_string();
            report.silence = true;
            match plan_silence(candidate, files, &options.tools.flac) {
                Ok(Ok(plan)) => Ok(plan),
                Ok(Err(nothing)) => {
                    report.ending = Ending::Nothing(nothing);
                    return report;
                }
                Err(why) => Err(why),
            }
        }
    };
    let mut plan = match plan {
        Ok(plan) => plan,
        Err(why) => {
            report.ending = Ending::Left(why);
            return report;
        }
    };
    report.what = match &candidate.kind {
        Kind::Split {
            disc: Some(disc), ..
        } => format!("disc {disc}: {}", plan.what),
        _ => plan.what.clone(),
    };
    report.notes = plan.notes.clone();
    report.tracks = plan
        .tracks
        .iter()
        .zip(&plan.cuts)
        .map(|(track, cut)| TrackLine {
            number: track.number,
            path: track.path.clone(),
            start: cut.start,
            frames: cut.end.saturating_sub(cut.start),
            rate: plan.format.rate,
            crc: None,
        })
        .collect();
    if let Some(why) = left_unless_writable(&plan, options.hard_links) {
        report.ending = Ending::Left(why);
        return report;
    }
    report.ending = match cut_and_swap(
        candidate,
        &mut plan,
        &seen,
        options,
        writing,
        stop,
        &mut report,
    ) {
        Ok(ending) => ending,
        // Ctrl-C, before anything changed: not a failure.
        Err(why) if why == "stopped" => Ending::Left("stopped before anything changed".to_string()),
        Err(why) => Ending::Failed(why),
    };
    report
}

fn remove_temps(journal: &Journal, temps: &[PathBuf]) {
    for temp in temps {
        let _ = fs::remove_file(temp);
        let _ = journal.temp_gone(temp);
    }
}

/// How a file was when it was read: its size and time, and which file it is. Writing its tags
/// changes this, where the MD5 of its audio, which `Identity` goes by, stays the same.
type Seen = (u64, i64, i64, u64, u64);

fn seen(path: &Path) -> Option<Seen> {
    let metadata = fs::metadata(path).ok()?;
    Some((
        metadata.len(),
        metadata.mtime(),
        metadata.mtime_nsec(),
        metadata.dev(),
        metadata.ino(),
    ))
}

fn cut_and_swap(
    candidate: &Candidate,
    plan: &mut Plan,
    seen_before: &HashMap<PathBuf, Option<Seen>>,
    options: &Options,
    writing: Option<Writing>,
    stop: &AtomicBool,
    report: &mut Report,
) -> Result<Ending, String> {
    let stamps: Vec<Option<Identity>> = plan
        .old
        .iter()
        .map(|path| Identity::of(path).ok())
        .collect();
    // Made inside what follows, so that whatever stops it, every copy on record is taken away.
    let mut temps: Vec<PathBuf> = Vec::new();
    let result = (|| -> Result<Ending, String> {
        if let Some(writing) = &writing {
            for track in &plan.tracks {
                temps.push(
                    writing
                        .journal
                        .temp_beside(&track.path)
                        .map_err(|error| format!("the journal can't be written: {error}"))?,
                );
            }
        }
        let encodes = writing
            .as_ref()
            .map(|_| {
                plan.tracks
                    .iter()
                    .zip(&temps)
                    .map(|(track, temp)| {
                        Ok(Encode {
                            flac: options.tools.flac.clone(),
                            compression: options.settings.compression_level,
                            threads: options.threads,
                            to: temp.clone(),
                            room: cut::room_for(&track.comments, &track.pictures.lens)?,
                        })
                    })
                    .collect::<Result<Vec<_>, String>>()
            })
            .transpose()?;
        let cutting = cut::cut(
            &plan.pieces,
            &plan.cuts,
            plan.format,
            &options.tools,
            encodes.as_deref(),
            stop,
        )?;
        // A hidden track of nothing but zeros is left out, as a CD player skips it.
        let mut kept: Vec<usize> = Vec::new();
        let mut dropped = cutting.dropped.as_ref().map(|(_, print)| print.clone());
        for (index, (track, made)) in plan.tracks.iter().zip(&cutting.tracks).enumerate() {
            if track.hidden && made.silent {
                report.notes.push(format!(
                    "{:.2} s of silence before track 1 is left out, as a CD player skips it",
                    made.frames as f64 / f64::from(plan.format.rate)
                ));
                dropped = Some(made.print.clone());
                if let Some(temp) = temps.get(index) {
                    let _ = fs::remove_file(temp);
                }
                continue;
            }
            let cut = plan.cuts[index];
            if cut.end != u64::MAX && made.frames != cut.end - cut.start {
                return Err(format!("track {} came out the wrong length", track.number));
            }
            kept.push(index);
        }
        // A hidden track with something in it, but nothing to hear, is kept, since its samples are
        // the disc's, and named and titled as silence, which is no fault in it.
        for &index in &kept {
            let (track, made) = (&plan.tracks[index], &cutting.tracks[index]);
            if !track.named_here || made.loudest >= f64::from(crate::sound::QUIET) {
                continue;
            }
            let quiet = track
                .path
                .with_file_name(name_like(&track.path, 0, SILENT_TITLE));
            let free = fs::symlink_metadata(&quiet).is_err() || plan.old.contains(&quiet);
            if !free || plan.tracks.iter().any(|other| other.path == quiet) {
                continue;
            }
            report.notes.push(format!(
                "the {:.2} s before track 1 isn't all zeros, so it's kept, but it's too quiet to \
                 hear, so it's named and titled {SILENT_TITLE}",
                made.frames as f64 / f64::from(plan.format.rate)
            ));
            for line in report
                .tracks
                .iter_mut()
                .filter(|line| line.path == track.path)
            {
                line.path = quiet.clone();
            }
            let track = &mut plan.tracks[index];
            track.path = quiet;
            track.comments = titled(std::mem::take(&mut track.comments), SILENT_TITLE);
        }
        report.tracks.retain(|line| {
            kept.iter()
                .any(|&index| plan.tracks[index].path == line.path)
        });
        for (line, &index) in report.tracks.iter_mut().zip(&kept) {
            line.frames = cutting.tracks[index].frames;
            line.crc = Some(cutting.tracks[index].print.crc());
        }
        // Every sample is there, once.
        let mut prints: Vec<&Fingerprint> = dropped.iter().collect();
        prints.extend(kept.iter().map(|&index| &cutting.tracks[index].print));
        let (all, nonzero) = Fingerprint::joined(&prints);
        if all != cutting.image.crc() {
            return Err("the tracks don't add up to the image".to_string());
        }
        let (logged, _) = Fingerprint::joined_after_silence(plan.silence_before, &prints);
        let after = if plan.silence_before > 0 {
            " after the silence before track 1"
        } else {
            ""
        };
        match plan.image_crc {
            _ if plan.record_what == SILENCE => {
                let silent = kept.iter().all(|&index| cutting.tracks[index].silent);
                if !silent {
                    return Err("a silent track came out with sound in it".to_string());
                }
                report.proof.push(format!(
                    "{} nothing but silence, as long as the log says",
                    if kept.len() == 1 { "it's" } else { "each is" }
                ));
            }
            Some(crc) if logged != crc && nonzero != crc => {
                return Err(format!(
                    "joined{after}, they aren't the image the log's CRC {crc:08X} is of"
                ));
            }
            Some(crc) if plan.crc_of_tracks => report.proof.push(format!(
                "joined, the tracks are the image the log's CRC of each track adds up to, \
                 {crc:08X}"
            )),
            Some(crc) => report.proof.push(format!(
                "joined{after}, the tracks are the image the log's CRC {crc:08X} is of"
            )),
            None => report.proof.push(format!(
                "joined, the tracks are the image, whose CRC is {all:08X}"
            )),
        }
        // Every cut is in the right place.
        let tracks: Vec<(PathBuf, Fingerprint)> = kept
            .iter()
            .map(|&index| {
                (
                    plan.tracks[index].path.clone(),
                    cutting.tracks[index].print.clone(),
                )
            })
            .collect();
        let proved = if plan.record_what == SILENCE {
            proved_silent(candidate, plan, &tracks).map(Some)?
        } else {
            proved_by_logs(candidate, &tracks, plan.image_crc.is_some())?
        };
        match proved {
            Some(line) => report.proof.push(line),
            None => report.notes.push(
                "no rip log here is of this disc, so only its CRC proves the tracks".to_string(),
            ),
        }
        report.proof.extend(plan.toc_proof.iter().cloned());
        if let Some(agreed) = &plan.accuraterip {
            let audio: Vec<&Fingerprint> = kept
                .iter()
                .filter(|&&index| !plan.tracks[index].hidden)
                .map(|&index| &cutting.tracks[index].print)
                .collect();
            for (index, print) in audio.iter().enumerate().skip(plan.accuraterip_from) {
                let sum = print.accuraterip[place(index, audio.len())];
                if agreed.confidence(index, sum).is_none() {
                    return Err(format!(
                        "cut, track {} isn't what AccurateRip's {} has",
                        index + 1,
                        agreed.id
                    ));
                }
            }
            report.proof.push(if plan.accuraterip_from > 0 {
                format!(
                    "cut, every track but track 1, which keeps the silence before it, is still \
                     what AccurateRip's {} has",
                    agreed.id
                )
            } else {
                format!(
                    "cut, every track is still what AccurateRip's {} has",
                    agreed.id
                )
            });
        }
        let Some(writing) = &writing else {
            return Ok(Ending::Proved);
        };
        // Every file is whole.
        for &index in &kept {
            let (track, temp) = (&plan.tracks[index], &temps[index]);
            track
                .pictures
                .read()
                .and_then(|pictures| cut::put_tags(temp, &track.comments, &pictures))
                .map_err(|why| format!("{}: {why}", shown(&track.path)))?;
            let original = fs::File::open(&track.from).map_err(|error| error.to_string())?;
            let copy = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(temp)
                .map_err(|error| error.to_string())?;
            attributes::keep(&original, &copy)
                .and_then(|()| attributes::finish(&original, &copy))
                .map_err(|why| {
                    format!(
                        "{} can't be given its attributes: {why}",
                        shown(&track.path)
                    )
                })?;
            let (format, frames, print) = cut::decoded(temp, &options.tools)
                .map_err(|why| format!("{} doesn't decode: {why}", shown(&track.path)))?;
            let made = &cutting.tracks[index];
            if format != plan.format || frames != made.frames || print.crc() != made.print.crc() {
                return Err(format!(
                    "{} doesn't decode to the audio it was given",
                    shown(&track.path)
                ));
            }
        }
        report.proof.push(format!(
            "each of the {} files decodes on its own to exactly what it was given",
            kept.len()
        ));
        // The swap.
        let holds = hold_all(
            writing.journal,
            plan.old
                .iter()
                .chain(kept.iter().map(|&index| &plan.tracks[index].path)),
        )?;
        for (path, stamp) in plan.old.iter().zip(&stamps) {
            let unchanged = seen_before
                .get(path)
                .copied()
                .flatten()
                .is_some_and(|before| seen(path) == Some(before));
            if !unchanged || stamp.as_ref().is_none_or(|stamp| !stamp.matches(path)) {
                return Ok(Ending::Left(format!(
                    "{} has changed since it was read",
                    shown(path)
                )));
            }
        }
        let mut swap = Swap::default();
        let mut record = SwapRecord {
            what: plan.record_what.to_string(),
            out: Vec::new(),
            into: Vec::new(),
        };
        let mut taken = HashSet::new();
        let mut went = HashSet::new();
        for (path, stamp) in plan.old.iter().zip(&stamps) {
            let (aside, why) = aside::aside(
                path,
                options.settings.replaced,
                true,
                || writing.journal.name_beside(path),
                &mut taken,
            )
            .map_err(|why| format!("{} has nowhere to go: {why}", shown(path)))?;
            if let Some(why) = why
                && !report.notes.contains(&why)
            {
                report.notes.push(why);
            }
            went.insert(describe_place(&aside.place));
            let info = aside.info.clone().map(|(path, text)| Info {
                path: RecordedPath(path),
                text,
                written: true,
            });
            swap.add(path, &aside.to, info, aside.folder.as_deref(), Back::Rename)
                .map_err(|error| error.to_string())?;
            if aside.place == Place::Deleted {
                swap.deletes.push(RecordedPath(aside.to.clone()));
            }
            record.out.push(OutFile {
                path: path.as_path().into(),
                place: aside.place,
                identity: stamp.clone().expect("checked"),
            });
        }
        for &index in &kept {
            let (track, temp) = (&plan.tracks[index], &temps[index]);
            swap.add(temp, &track.path, None, None, Back::Delete)
                .map_err(|error| error.to_string())?;
            record.into.push(InFile {
                path: track.path.as_path().into(),
                identity: Identity::of(temp).map_err(|error| error.to_string())?,
            });
        }
        // Each swap's lines in the record are known by its first old file, which no other swap
        // in the run has, even in a folder of two images, or with none, by its first new one.
        let key = plan
            .old
            .first()
            .unwrap_or(&plan.tracks[kept[0]].path)
            .as_path();
        writing
            .record
            .cutting(key, &record)
            .map_err(|error| format!("the run's record can't be written: {error}"))?;
        match swap::apply(writing.journal, &swap) {
            Ok(problems) => {
                report.notes.extend(problems);
                for temp in &temps {
                    let _ = writing.journal.temp_gone(temp);
                }
                let _ = writing.record.cut(key, CutOutcome::Done, None);
                drop(holds);
                // The audio has changed and the record says how: the heal report says it for
                // people, in the tracks' own folder.
                let heading = match plan.record_what {
                    "image" => "Cut",
                    SILENCE => "Made again",
                    _ => "Healed",
                };
                let logs: Vec<&Path> = candidate
                    .logs
                    .iter()
                    .map(|(log, _)| log.as_path())
                    .collect();
                let out: Vec<(&Path, &Place)> = record
                    .out
                    .iter()
                    .map(|file| (file.path.0.as_path(), &file.place))
                    .collect();
                let entry =
                    heal_report::changed(report, heading, &logs, &out, writing.record.path());
                let folder = plan.tracks[kept[0]]
                    .path
                    .parent()
                    .unwrap_or(&report.folder)
                    .to_path_buf();
                report.heal_report = Some(heal_report::add(writing.journal, &folder, &entry));
                let mut went: Vec<String> = went.into_iter().collect();
                went.sort();
                Ok(Ending::Done(went.join(" and ")))
            }
            Err(why) => {
                let _ = writing.record.cut(key, CutOutcome::Failed, Some(&why));
                Err(why)
            }
        }
    })();
    if let Some(writing) = &writing
        && !matches!(result, Ok(Ending::Done(_)))
    {
        remove_temps(writing.journal, &temps);
    }
    result
}

/// Holds every file of `paths` once. A healed track has its old track's name, and a second hold
/// on one file would wait on the first forever: a lock is the open file's, not the process's.
fn hold_all<'a>(
    journal: &Journal,
    paths: impl Iterator<Item = &'a PathBuf>,
) -> Result<Vec<crate::journal::Hold>, String> {
    let mut seen = HashSet::new();
    let mut holds = Vec::new();
    for path in paths {
        let key = match fs::metadata(path) {
            Ok(metadata) => (metadata.dev(), metadata.ino(), PathBuf::new()),
            Err(_) => (0, 0, path.clone()),
        };
        if seen.insert(key) {
            holds.push(
                journal
                    .hold(path)
                    .map_err(|error| format!("{} can't be held: {error}", shown(path)))?,
            );
        }
    }
    Ok(holds)
}

fn describe_place(place: &Place) -> String {
    match place {
        Place::Trash { .. } => "into the trash".to_string(),
        Place::Folder { .. } => format!("into {}", aside::WOUNDED_FOLDER),
        Place::Deleted => "deleted".to_string(),
    }
}

/// True if a swap a run recorded is in place: every file it put in is there, with what it was
/// given. A swap put back, or never made, has none of them, or the old files in their place.
pub fn was_made(past: &PastSwap) -> bool {
    !past.swap.into.is_empty()
        && past
            .swap
            .into
            .iter()
            .all(|file| file.identity.matches(&file.path.0))
}

/// Puts back one album a CUE Medic run swapped, by making the opposite swap: the files it put in
/// go aside, and the files it took out come back. Left alone, with why, if anything has changed.
/// `run` is the name of the run's record, which the heal report gives.
pub fn undo(past: &PastSwap, run: &str, options: &Options, writing: Option<Writing>) -> Report {
    let mut report = Report {
        // A swap is known by its first old file: the album is its folder.
        folder: past.album.parent().unwrap_or(&past.album).to_path_buf(),
        silence: past.swap.what == SILENCE,
        image: past.swap.what == "image",
        what: match past.swap.what.as_str() {
            "undo" => "an undo of CUE Medic".to_string(),
            "bad split" => "tracks healed from a bad split".to_string(),
            FROM_IMAGE => "tracks healed from an image".to_string(),
            SILENCE => "silent tracks made again".to_string(),
            _ => "tracks cut from an image".to_string(),
        },
        tracks: Vec::new(),
        proof: Vec::new(),
        notes: Vec::new(),
        ending: Ending::Nothing(String::new()),
        heal_report: None,
    };
    report.ending = match undo_swap(past, run, options, writing, &mut report) {
        Ok(ending) => ending,
        Err(why) => Ending::Failed(why),
    };
    report
}

fn undo_swap(
    past: &PastSwap,
    run: &str,
    options: &Options,
    writing: Option<Writing>,
    report: &mut Report,
) -> Result<Ending, String> {
    let left = |why: String| Ok(Ending::Left(why));
    let coming_out: HashSet<&Path> = past
        .swap
        .into
        .iter()
        .map(|file| file.path.0.as_path())
        .collect();
    for file in &past.swap.into {
        if !file.identity.matches(&file.path.0) {
            return left(format!(
                "{} isn't the audio the run put there any more",
                shown(&file.path.0)
            ));
        }
        if attributes::read_only(&file.path.0) {
            return left(format!("{} is read-only", shown(&file.path.0)));
        }
    }
    for file in &past.swap.out {
        let Some(now) = file.place.file() else {
            return left(format!(
                "{} was deleted, so it can't come back",
                shown(&file.path.0)
            ));
        };
        if !file.identity.matches(now) {
            return left(format!(
                "{} isn't at {} any more",
                shown(&file.path.0),
                shown(now)
            ));
        }
        if fs::symlink_metadata(&file.path.0).is_ok() && !coming_out.contains(file.path.0.as_path())
        {
            return left(format!("something else is at {}", shown(&file.path.0)));
        }
    }
    report.tracks = past
        .swap
        .out
        .iter()
        .map(|file| TrackLine {
            number: 0,
            path: file.path.0.clone(),
            start: 0,
            frames: 0,
            rate: 0,
            crc: None,
        })
        .collect();
    let Some(writing) = writing else {
        return Ok(Ending::Proved);
    };
    let holds = hold_all(
        writing.journal,
        past.swap
            .into
            .iter()
            .map(|file| &file.path.0)
            .chain(past.swap.out.iter().map(|file| &file.path.0)),
    )?;
    let mut swap = Swap::default();
    let mut record = SwapRecord {
        what: "undo".to_string(),
        out: Vec::new(),
        into: Vec::new(),
    };
    let mut taken = HashSet::new();
    let mut went = HashSet::new();
    for file in &past.swap.into {
        let path = &file.path.0;
        let (aside, why) = aside::aside(
            path,
            options.settings.replaced,
            true,
            || writing.journal.name_beside(path),
            &mut taken,
        )
        .map_err(|why| format!("{} has nowhere to go: {why}", shown(path)))?;
        if let Some(why) = why
            && !report.notes.contains(&why)
        {
            report.notes.push(why);
        }
        went.insert(describe_place(&aside.place));
        let info = aside.info.clone().map(|(path, text)| Info {
            path: RecordedPath(path),
            text,
            written: true,
        });
        swap.add(path, &aside.to, info, aside.folder.as_deref(), Back::Rename)
            .map_err(|error| error.to_string())?;
        if aside.place == Place::Deleted {
            swap.deletes.push(RecordedPath(aside.to.clone()));
        }
        record.out.push(OutFile {
            path: file.path.clone(),
            place: aside.place,
            identity: file.identity.clone(),
        });
    }
    for file in &past.swap.out {
        let now = file.place.file().expect("checked");
        let info = match &file.place {
            Place::Trash { info, .. } => Some(Info {
                path: info.clone(),
                text: fs::read_to_string(&info.0).unwrap_or_default(),
                written: false,
            }),
            _ => None,
        };
        swap.add(now, &file.path.0, info, None, Back::Rename)
            .map_err(|error| error.to_string())?;
        record.into.push(InFile {
            path: file.path.clone(),
            identity: file.identity.clone(),
        });
    }
    // Known by its first file out, or with none, as an undo of an undo of silence made again
    // has, by its first file in.
    let key = record
        .out
        .first()
        .map(|file| &file.path)
        .or(record.into.first().map(|file| &file.path))
        .expect("an undo takes something out or puts something back")
        .0
        .clone();
    writing
        .record
        .cutting(&key, &record)
        .map_err(|error| format!("the run's record can't be written: {error}"))?;
    match swap::apply(writing.journal, &swap) {
        Ok(problems) => {
            report.notes.extend(problems);
            // A Wounded audio folder the old audio came back out of goes too, if it's empty now.
            for file in &past.swap.out {
                if let Place::Folder { file } = &file.place
                    && let Some(folder) = file.0.parent()
                {
                    let _ = fs::remove_dir(folder);
                }
            }
            let _ = writing.record.cut(&key, CutOutcome::Done, None);
            drop(holds);
            let back: Vec<&Path> = past
                .swap
                .out
                .iter()
                .map(|file| file.path.0.as_path())
                .collect();
            let out: Vec<(&Path, &Place)> = record
                .out
                .iter()
                .map(|file| (file.path.0.as_path(), &file.place))
                .collect();
            let entry = heal_report::undone(report, run, &back, &out, writing.record.path());
            report.heal_report = Some(heal_report::add(
                writing.journal,
                &report.folder.clone(),
                &entry,
            ));
            let mut went: Vec<String> = went.into_iter().collect();
            went.sort();
            Ok(Ending::Done(went.join(" and ")))
        }
        Err(why) => {
            let _ = writing.record.cut(&key, CutOutcome::Failed, Some(&why));
            Err(why)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_of_several_discs_are_told_apart_by_their_disc_numbers() {
        let disc = |name: &str| riplog::disc_in_name(Path::new(name));
        assert_eq!(disc("02-03. Subway.flac"), Some(2));
        assert_eq!(disc("1-01 Song.flac"), Some(1));
        assert_eq!(disc("03. Song.flac"), None);
        assert_eq!(disc("2001-01. A Year, Not a Disc.flac"), None);
        assert_eq!(disc("00-01. Song.flac"), None);
        assert_eq!(disc("02-Song.flac"), None);

        let image = |sectors: &[u32]| {
            let mut start = 0;
            let toc = sectors
                .iter()
                .enumerate()
                .map(|(index, &sectors)| {
                    start += sectors;
                    riplog::Toc {
                        number: index as u32 + 1,
                        start: start - sectors,
                        sectors,
                    }
                })
                .collect();
            Rip {
                toc,
                image: Some(riplog::Image {
                    copy: Some(1),
                    ..riplog::Image::default()
                }),
                ..Rip::default()
            }
        };
        let names = |names: &[&str]| -> Vec<PathBuf> { names.iter().map(PathBuf::from).collect() };
        // WAVs, which have no tags, so their names say.
        let files = names(&["01-01. A.wav", "01-02. B.wav", "02-01. C.wav"]);
        let two = [
            (PathBuf::from("CD1.log"), vec![image(&[10, 20])]),
            (PathBuf::from("CD2.log"), vec![image(&[30])]),
        ];
        assert_eq!(
            by_disc(&two, &files),
            [
                (Some(1), names(&["01-01. A.wav", "01-02. B.wav"])),
                (Some(2), names(&["02-01. C.wav"]))
            ]
        );
        // One disc's logs, or a file with no disc number, leave them as one.
        let one = [(
            PathBuf::from("CD1.log"),
            vec![image(&[10, 20]), image(&[10, 20])],
        )];
        assert_eq!(by_disc(&one, &files), [(None, files.clone())]);
        let mut unnumbered = files.clone();
        unnumbered.push(PathBuf::from("Bonus.wav"));
        assert_eq!(by_disc(&two, &unnumbered), [(None, unnumbered.clone())]);

        // Logs with no table of contents are of one disc only if their image CRCs are the same.
        let bare = |crc: u32| Rip {
            image: Some(riplog::Image {
                copy: Some(crc),
                ..riplog::Image::default()
            }),
            ..Rip::default()
        };
        let log = |name: &str, crc: u32| (PathBuf::from(name), vec![bare(crc)]);
        let discs = [log("CD1.log", 1), log("CD2.log", 2)];
        assert_eq!(by_disc(&discs, &files).len(), 2);
        let again = [log("CD1.log", 1), log("CD1 again.log", 1)];
        assert_eq!(by_disc(&again, &files).len(), 1);
    }

    #[test]
    fn a_hidden_track_is_named_like_track_one() {
        let name = |neighbour: &str| name_like(Path::new(neighbour), 0, HIDDEN_TITLE);
        assert_eq!(name("01. Second Wind.flac"), "00. Hidden track.flac");
        assert_eq!(
            name("02-01. Back on the Road.flac"),
            "02-00. Hidden track.flac"
        );
        assert_eq!(name("Second Wind.flac"), "00. Hidden track.flac");
    }

    #[test]
    fn a_silent_track_is_named_like_its_neighbour() {
        let name = |neighbour: &str, number| silent_name(Path::new(neighbour), number);
        assert_eq!(name("14. Hollow Wood.flac", 16), "16. [silence].flac");
        assert_eq!(
            name("01-15. Too Late Now.flac", 17),
            "01-17. [silence].flac"
        );
        assert_eq!(name("9 - Song.flac", 12), "12 - [silence].flac");
        assert_eq!(name("009_Song.flac", 12), "012_[silence].flac");
        assert_eq!(name("Song.flac", 3), "03. [silence].flac");
        assert_eq!(name("10. [silence].flac", 11), "11. [silence].flac");
    }

    #[test]
    fn a_silent_track_takes_its_albums_tags_and_none_of_its_neighbours_own() {
        let neighbour: Vec<Vec<u8>> = [
            "ALBUM=Quiet Places",
            "ALBUMARTIST=Somebody",
            "ARTIST=Somebody feat. Someone",
            "TITLE=Hollow Wood",
            "TRACKNUMBER=14",
            "ISRC=QZABC0500001",
            "MUSICBRAINZ_ALBUMID=1a2b3c4d",
            "MUSICBRAINZ_TRACKID=0000",
            "MUSICBRAINZ_RELEASETRACKID=1111",
            "musicbrainz_albumartistid=5e6f7a8b",
            "LYRICS=words",
            "REPLAYGAIN_TRACK_GAIN=-9.00 dB",
            "DISCNUMBER=1",
            "TOTALTRACKS=14",
        ]
        .iter()
        .map(|entry| entry.as_bytes().to_vec())
        .collect();
        let comments: Vec<String> = silent_comments(&neighbour, 16)
            .into_iter()
            .map(|entry| String::from_utf8(entry).unwrap())
            .collect();
        assert_eq!(
            comments,
            [
                "ALBUM=Quiet Places",
                "ALBUMARTIST=Somebody",
                "MUSICBRAINZ_ALBUMID=1a2b3c4d",
                "musicbrainz_albumartistid=5e6f7a8b",
                "DISCNUMBER=1",
                "TOTALTRACKS=14",
                "ARTIST=Somebody",
                "TITLE=[silence]",
                "TRACKNUMBER=16",
            ]
        );
    }

    #[test]
    fn names_tracks_safely() {
        assert_eq!(
            track_name(None, 1, Some("Night Train")),
            "01. Night Train.flac"
        );
        assert_eq!(track_name(None, 7, None), "07. Track 07.flac");
        assert_eq!(
            track_name(None, 2, Some("AC/DC\nlive")),
            "02. AC∕DC live.flac"
        );
        assert_eq!(track_name(None, 3, Some("  ")), "03. Track 03.flac");
        assert_eq!(track_name(Some(2), 5, Some("Five")), "2-05. Five.flac");
        let long = track_name(None, 4, Some(&"é".repeat(300)));
        assert!(long.len() <= 255);
        assert!(long.to_str().is_some_and(|name| name.ends_with(".flac")));
    }

    #[test]
    fn a_tracks_tags_come_from_the_image_and_its_sheet() {
        let sheet = cue::parse(
            "REM GENRE Rock\nREM DATE 1974\nCATALOG 123\nPERFORMER \"Band\"\nTITLE \"Album\"\n\
             FILE \"x.wav\" WAVE\nTRACK 01 AUDIO\nTITLE \"One\"\nPERFORMER \"Guest\"\n\
             ISRC ABC\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 01:00:00\n",
        )
        .unwrap();
        let image = vec![
            b"ALBUM=Real Album".to_vec(),
            b"TITLE=The Image".to_vec(),
            b"REPLAYGAIN_ALBUM_GAIN=-3 dB".to_vec(),
            b"CUESHEET=...".to_vec(),
            b"GENRE=Hard Rock".to_vec(),
            b"LABEL=\xff".to_vec(),
        ];
        let tags = image_comments(&image, &sheet, Some(&sheet.tracks[0]), 1, 2);
        let text: Vec<String> = tags
            .iter()
            .map(|tag| String::from_utf8_lossy(tag).into_owned())
            .collect();
        assert!(
            text.contains(&"ALBUM=Real Album".to_string()),
            "the image's own wins"
        );
        assert!(text.contains(&"GENRE=Hard Rock".to_string()));
        assert!(text.contains(&"TITLE=One".to_string()));
        assert!(text.contains(&"ARTIST=Guest".to_string()));
        assert!(text.contains(&"ALBUMARTIST=Band".to_string()));
        assert!(text.contains(&"TRACKNUMBER=1".to_string()));
        assert!(text.contains(&"TRACKTOTAL=2".to_string()));
        assert!(text.contains(&"ISRC=ABC".to_string()));
        assert!(text.contains(&"DATE=1974".to_string()));
        assert!(text.contains(&"BARCODE=123".to_string()));
        assert!(
            !text
                .iter()
                .any(|tag| tag.starts_with("REPLAYGAIN") || tag.starts_with("CUESHEET"))
        );
        assert!(
            tags.contains(&b"LABEL=\xff".to_vec()),
            "bytes are kept as they are"
        );
        let two = image_comments(&[], &sheet, Some(&sheet.tracks[1]), 2, 2);
        assert!(two.contains(&b"ARTIST=Band".to_vec()));
        assert!(!two.iter().any(|tag| tag.starts_with(b"TITLE=")));
    }

    #[test]
    fn resolves_a_sheets_file() {
        let audio = vec![
            PathBuf::from("/a/Image.flac"),
            PathBuf::from("/a/other.wav"),
        ];
        assert_eq!(resolve("Image.flac", &audio, true), Some(audio[0].clone()));
        assert_eq!(resolve("image.FLAC", &audio, true), Some(audio[0].clone()));
        assert_eq!(
            resolve("C:\\rips\\Image.wav", &audio, true),
            Some(audio[0].clone())
        );
        assert_eq!(resolve("missing.wav", &audio, true), None);
        assert_eq!(
            resolve("missing.wav", &audio[..1], true),
            Some(audio[0].clone())
        );
        assert_eq!(resolve("missing.wav", &audio[..1], false), None);
    }

    #[test]
    fn knows_a_sheet_with_nothing_to_cut() {
        let split = cue::parse(
            "FILE a.wav WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 00 03:00:00\n\
             FILE b.wav WAVE\nINDEX 01 00:00:00\n",
        )
        .unwrap();
        assert!(!cuts_anything(&split));
        let image = cue::parse(
            "FILE a.wav WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\nINDEX 01 03:00:00\n",
        )
        .unwrap();
        assert!(cuts_anything(&image));
        let hidden =
            cue::parse("FILE a.wav WAVE\nTRACK 01 AUDIO\nINDEX 00 00:00:00\nINDEX 01 00:30:00\n")
                .unwrap();
        assert!(cuts_anything(&hidden));
    }

    #[test]
    fn a_pregap_of_nothing_but_silence_stays_in_track_one() {
        // A disc of 1,000 sectors whose track 1 starts 32 sectors in, and a split cut at 500.
        let layout = toc_source::given(std::ffi::OsStr::new("1 2 1150 182 650")).unwrap();
        let cut = 500 * riplog::FRAMES_PER_SECTOR;
        let windows = [(cut - 576, cut + 576)];
        let silent = |sectors: u64| sectors * riplog::FRAMES_PER_SECTOR;
        let (tried, why) = fit(layout.clone(), 1000, 2, &windows, silent(40)).unwrap();
        assert!(why.is_none() && tried.fits);
        assert_eq!(tried.silence_kept, 32);
        assert_eq!(tried.cut_starts(), [0, cut]);
        assert_eq!(
            tried.toc[0].start, 32,
            "AccurateRip's disc is named by the layout's own"
        );
        let toc = tried.cut_toc();
        assert_eq!((toc[0].start, toc[0].sectors), (0, 500));
        let (tried, _) = fit(layout.clone(), 1000, 2, &windows, silent(31)).unwrap();
        assert_eq!(tried.silence_kept, 0, "with sound before it, it's a pregap");
        assert_eq!(tried.cut_starts()[0], silent(32));
        assert!(
            fit(layout, 999, 2, &windows, silent(40)).is_err(),
            "another length"
        );
    }

    fn surveyed(head: &[u8], rest: &[u8], tail: &[u8]) -> Surveyed {
        let mut head_crcs = Crcs::default();
        head_crcs.add(head);
        let mut rest_crcs = Crcs::default();
        rest_crcs.add(rest);
        Surveyed {
            source: fake_source(),
            print: riplog::Counter::new().finish().unwrap(),
            head: head.to_vec(),
            tail: tail.to_vec(),
            head_crcs,
            rest_crcs,
            silent_start: 0,
        }
    }

    fn fake_source() -> Source {
        // A folder of its own for each call, since tests run at once.
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "draudio-medic-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("x.wav");
        let mut bytes = b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x02\0\x44\xac\0\0\x10\xb1\x02\0\x04\0\x10\0data\0\0\0\0".to_vec();
        let len = bytes.len() as u32 - 8;
        bytes[4..8].copy_from_slice(&len.to_le_bytes());
        fs::write(&path, bytes).unwrap();
        let source = Source::open(&path).unwrap();
        // Only its header is ever read.
        fs::remove_dir_all(&dir).unwrap();
        source
    }

    #[test]
    fn joins_a_split_without_its_doubled_blocks() {
        // Three files of a splitter that put the block at each cut in both files beside it.
        let image: Vec<u8> = (0..4000u32)
            .flat_map(|n| (n.wrapping_mul(2_654_435_761)).to_le_bytes())
            .collect();
        let block = 400;
        let (a, b, c) = (
            &image[..6000],
            &image[6000 - block..11000],
            &image[11000 - block..],
        );
        let file = |bytes: &[u8]| {
            surveyed(
                &bytes[..block],
                &bytes[block..],
                &bytes[bytes.len() - block..],
            )
        };
        let files = vec![file(a), file(b), file(c)];
        let crc = crc32fast::hash(&image);
        assert_eq!(
            join(&files, crc, 0, false).unwrap(),
            (vec![true, true], false)
        );
        // Cut cleanly, nothing is left out.
        let (a, b, c) = (&image[..6000], &image[6000..11000], &image[11000..]);
        let files = vec![file(a), file(b), file(c)];
        assert_eq!(
            join(&files, crc, 0, false).unwrap(),
            (vec![false, false], false)
        );
        assert!(join(&files, crc ^ 1, 0, false).is_err());
        // The same files, of an image that starts with a pregap of silence the split left out.
        let pregap = 300;
        let with = crc32fast::hash(&[vec![0u8; pregap * 4], image.clone()].concat());
        assert_eq!(
            join(&files, with, pregap as u64, false).unwrap(),
            (vec![false, false], true)
        );
        assert!(join(&files, with, 0, false).is_err());
    }

    #[test]
    fn silence_at_a_cut_is_tried_both_ways() {
        // A doubled block of silence, between two stretches of it.
        let mut image: Vec<u8> = (0..3000u32)
            .flat_map(|n| n.wrapping_mul(97).to_le_bytes())
            .collect();
        image.splice(4000..4000, vec![0u8; 2400]);
        let block = 400;
        let (a, b) = (&image[..5000], &image[5000 - block..]);
        let file = |bytes: &[u8]| {
            surveyed(
                &bytes[..block],
                &bytes[block..],
                &bytes[bytes.len() - block..],
            )
        };
        let files = vec![file(a), file(b)];
        assert_eq!(
            join(&files, crc32fast::hash(&image), 0, false).unwrap(),
            (vec![true], false)
        );
        // Cut cleanly in the same silence, the same blocks match, and the CRC says to keep both.
        let (a, b) = (&image[..5000], &image[5000..]);
        let files = vec![file(a), file(b)];
        assert_eq!(
            join(&files, crc32fast::hash(&image), 0, false).unwrap(),
            (vec![false], false)
        );
    }
}
