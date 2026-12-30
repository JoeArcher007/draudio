//! `draudio compare` (`docs/SPEC.md` §9): whether two copies of lossless audio hold the same
//! samples, and how they differ if they don't. Each side is read once, end to end, and cut into
//! stretches where its music says (`chunks`), which `runs` lines up by their hashes. Only the files
//! around the edges of what lines up are read again, to take each edge to the exact sample.

mod chunks;
pub mod decode;
pub mod packets;
mod runs;

use std::cmp::Ordering;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::thread;

use crate::health::{self, Decoders};
use crate::library;
use crate::medic::pcm::Format;
use chunks::{Chunk, Chunker, Hash128};
pub use decode::{Audio, Kind};
use runs::{Lined, Reread, Wanted, merged};
pub use runs::{Run, Stretch};

/// One side of a comparison: the files named, in the order they play.
#[derive(Debug, Clone)]
pub struct Side {
    pub path: PathBuf,
    pub files: Vec<Audio>,
    /// Files that can't be compared, and why.
    pub left_out: Vec<(PathBuf, String)>,
    /// The lossy files among them, whose packets can be compared with another side's if neither
    /// side has lossless audio.
    pub lossy: Vec<PathBuf>,
    /// Hidden folders that weren't looked in.
    pub hidden: Vec<PathBuf>,
}

impl Side {
    /// True if its lossy files are what it has to compare: it has no lossless audio, and some
    /// lossy.
    pub fn only_lossy(&self) -> bool {
        self.files.is_empty() && !self.lossy.is_empty()
    }
}

/// The files of a side: `path` itself, or every audio file under it, numbers in their names taken
/// by their value. Files at another rate, or with other channels, than the first can't play in one
/// stream with it, and are left out.
pub fn side(path: &Path) -> Result<Side, String> {
    let found = library::audio_files(&[path.to_path_buf()]).map_err(|error| error.to_string())?;
    let special = found
        .special
        .into_iter()
        .map(|special| (special, "it's a pipe, socket or device".to_string()))
        .collect();
    let mut side = side_of(path, found.files, special);
    side.hidden = found.hidden;
    Ok(side)
}

/// A side of these files, as an album the TUI has found, named by `path`, the folder they're
/// under: in the order they play, numbers in their names taken by their value.
pub fn side_of_files(path: &Path, files: Vec<PathBuf>) -> Side {
    side_of(path, files, Vec::new())
}

fn side_of(path: &Path, mut paths: Vec<PathBuf>, special: Vec<(PathBuf, String)>) -> Side {
    paths.sort_by(|x, y| natural(x, y));
    let mut left_out: Vec<(PathBuf, String)> = special;
    let mut files: Vec<Audio> = Vec::new();
    let mut lossy = Vec::new();
    for path in paths {
        if decode::is_lossy(&path) {
            lossy.push(path.clone());
        }
        match decode::open(&path) {
            Ok(audio) => match files.first() {
                Some(first)
                    if (first.format.rate, first.format.channels)
                        != (audio.format.rate, audio.format.channels) =>
                {
                    let why = format!(
                        "it's {}, where the first file is {}",
                        audio.format.describe(),
                        first.format.describe()
                    );
                    left_out.push((path, why));
                }
                _ => files.push(audio),
            },
            Err(why) => left_out.push((path, why)),
        }
    }
    Side {
        path: path.to_path_buf(),
        files,
        left_out,
        lossy,
        hidden: Vec::new(),
    }
}

/// Paths in the order a person reads them, a folder at a time: a run of digits by its value, so
/// `2 Song.flac` comes before `10 Song.flac`.
pub fn natural(x: &Path, y: &Path) -> Ordering {
    let names = |path: &Path| -> Vec<Vec<u8>> {
        path.components()
            .map(|component| match component {
                Component::Normal(name) => name.as_bytes().to_vec(),
                other => other.as_os_str().as_bytes().to_vec(),
            })
            .collect()
    };
    let (x_names, y_names) = (names(x), names(y));
    for (x_name, y_name) in x_names.iter().zip(&y_names) {
        match natural_name(x_name, y_name) {
            Ordering::Equal => {}
            other => return other,
        }
    }
    x_names.len().cmp(&y_names.len()).then_with(|| x.cmp(y))
}

fn natural_name(x: &[u8], y: &[u8]) -> Ordering {
    let (mut i, mut j) = (0, 0);
    while i < x.len() && j < y.len() {
        if x[i].is_ascii_digit() && y[j].is_ascii_digit() {
            let (from_i, from_j) = (i, j);
            while i < x.len() && x[i].is_ascii_digit() {
                i += 1;
            }
            while j < y.len() && y[j].is_ascii_digit() {
                j += 1;
            }
            let value = |digits: &[u8]| -> Vec<u8> {
                let start = digits
                    .iter()
                    .position(|&d| d != b'0')
                    .unwrap_or(digits.len());
                digits[start..].to_vec()
            };
            let (a, b) = (value(&x[from_i..i]), value(&y[from_j..j]));
            match a.len().cmp(&b.len()).then_with(|| a.cmp(&b)) {
                Ordering::Equal => continue,
                other => return other,
            }
        }
        match x[i].cmp(&y[j]) {
            Ordering::Equal => {
                i += 1;
                j += 1;
            }
            other => return other,
        }
    }
    (x.len() - i).cmp(&(y.len() - j))
}

/// A file of a side as it was read: where its audio starts in the side's, how long it is, and its
/// level.
#[derive(Debug, Clone)]
pub struct Placed {
    pub audio: Audio,
    pub start: u64,
    pub frames: u64,
    /// The largest sample, of 2³¹.
    pub peak: u32,
    /// The sum of every sample squared.
    pub squares: f64,
    /// How many of its frames aren't silence.
    pub sounding: u64,
    /// A 128-bit hash of all its samples, which another file has only if it's the same audio.
    pub hash: u128,
}

impl Placed {
    pub fn end(&self) -> u64 {
        self.start + self.frames
    }

    /// Its peak, in dB below full scale.
    pub fn peak_db(&self) -> f64 {
        20.0 * (f64::from(self.peak) / f64::from(1u32 << 31)).log10()
    }

    /// Its average level, root mean square, in dB below full scale.
    pub fn rms_db(&self) -> f64 {
        let samples = self.frames as f64 * f64::from(self.audio.format.channels);
        10.0 * (self.squares / samples / (1u64 << 62) as f64).log10()
    }
}

/// A side as it was read.
#[derive(Debug, Clone)]
pub struct Summary {
    pub path: PathBuf,
    pub files: Vec<Placed>,
    pub left_out: Vec<(PathBuf, String)>,
    pub hidden: Vec<PathBuf>,
    pub frames: u64,
}

impl Summary {
    /// The format its audio plays at, from its first file.
    pub fn format(&self) -> Option<Format> {
        self.files.first().map(|file| file.audio.format)
    }

    /// The kinds of file it has, in the order they first come.
    pub fn kinds(&self) -> Vec<Kind> {
        let mut kinds: Vec<Kind> = Vec::new();
        for file in &self.files {
            if !kinds.contains(&file.audio.kind) {
                kinds.push(file.audio.kind);
            }
        }
        kinds
    }

    /// The bits of its files, smallest first.
    pub fn bits(&self) -> Vec<u32> {
        let mut bits: Vec<u32> = self.files.iter().map(|f| f.audio.format.bits).collect();
        bits.sort_unstable();
        bits.dedup();
        bits
    }

    /// How many frames of its audio aren't silence.
    pub fn sounding(&self) -> u64 {
        self.files.iter().map(|file| file.sounding).sum()
    }

    /// The file a frame of its audio is in.
    pub fn file_at(&self, frame: u64) -> Option<usize> {
        let index = self.files.partition_point(|file| file.start <= frame);
        index
            .checked_sub(1)
            .filter(|&at| frame < self.files[at].end())
    }
}

struct Read {
    summary: Summary,
    chunks: Vec<Chunk>,
}

/// Reads every file of a side, one after another as they play, into stretches. A file that
/// doesn't decode whole is taken out again, and left out.
fn read(side: &Side, decoders: &Decoders) -> Read {
    let rate = side.files.first().map_or(44_100, |file| file.format.rate);
    let mut chunker = Chunker::new(chunks::modulus(rate));
    let mut placed = Vec::new();
    let mut left_out = side.left_out.clone();
    let (mut block, mut bytes) = (Vec::new(), Vec::new());
    for audio in &side.files {
        let mark = chunker.mark();
        let start = chunker.position();
        let channels = audio.format.channels as usize;
        let mut whole = || -> Result<Placed, String> {
            let mut samples = audio.samples(decoders)?;
            let (mut peak, mut squares, mut sounding) = (0u32, 0f64, 0u64);
            let mut hash = Hash128::new();
            loop {
                samples.next_block(&mut block)?;
                if block.is_empty() {
                    break;
                }
                bytes.clear();
                bytes.extend(block.iter().flat_map(|sample| sample.to_le_bytes()));
                hash.write(&bytes);
                for frame in block.chunks_exact(channels) {
                    let mut heard = false;
                    for &sample in frame {
                        peak = peak.max(sample.unsigned_abs());
                        squares += f64::from(sample) * f64::from(sample);
                        heard |= sample != 0;
                    }
                    sounding += u64::from(heard);
                }
                chunker.add(&block, channels);
            }
            Ok(Placed {
                audio: audio.clone(),
                start,
                frames: samples.finish()?,
                peak,
                squares,
                sounding,
                hash: hash.finish(),
            })
        };
        match whole() {
            Ok(file) => placed.push(file),
            Err(why) => {
                chunker.restore(mark);
                left_out.push((audio.path.clone(), why));
            }
        }
    }
    Read {
        summary: Summary {
            path: side.path.clone(),
            frames: chunker.position(),
            files: placed,
            left_out,
            hidden: side.hidden.clone(),
        },
        chunks: chunker.finish(),
    }
}

/// Reads again what's wanted of a side: only the files it falls in, and each only as far as it's
/// needed.
fn reread(summary: &Summary, wanted: &Wanted, decoders: &Decoders) -> Result<Reread, String> {
    let channels = summary
        .format()
        .map_or(2, |format| format.channels as usize);
    let keep = merged(wanted.keep.clone());
    let mut kept: Vec<(u64, Vec<i32>)> =
        keep.iter().map(|&(start, _)| (start, Vec::new())).collect();
    let mut counted: Vec<((u64, u64), u64)> =
        wanted.count.iter().map(|&range| (range, 0)).collect();
    let mut block = Vec::new();
    for file in &summary.files {
        let (start, end) = (file.start, file.end());
        let Some(needed) = keep
            .iter()
            .chain(&wanted.count)
            .filter(|&&(from, to)| from < end && to > start)
            .map(|&(_, to)| to.min(end))
            .max()
        else {
            continue;
        };
        let again = |why: String| {
            format!(
                "{} read differently the second time: {why}",
                crate::text::shown(&file.audio.path)
            )
        };
        let mut samples = file.audio.samples(decoders).map_err(again)?;
        let mut at = start;
        while at < needed {
            samples.next_block(&mut block).map_err(again)?;
            if block.is_empty() {
                return Err(again("it ended sooner".to_string()));
            }
            let (from, to) = (at, at + (block.len() / channels) as u64);
            let part = |lo: u64, hi: u64| {
                &block[(lo - from) as usize * channels..(hi - from) as usize * channels]
            };
            for (&(keep_from, keep_to), (_, samples)) in keep.iter().zip(kept.iter_mut()) {
                let (lo, hi) = (keep_from.max(from), keep_to.min(to));
                if lo < hi {
                    samples.extend_from_slice(part(lo, hi));
                }
            }
            for ((count_from, count_to), sounding) in &mut counted {
                let (lo, hi) = ((*count_from).max(from), (*count_to).min(to));
                if lo < hi {
                    *sounding += part(lo, hi)
                        .chunks_exact(channels)
                        .filter(|frame| frame.iter().any(|&sample| sample != 0))
                        .count() as u64;
                }
            }
            at = to;
        }
    }
    Ok(Reread {
        channels,
        kept,
        counted,
    })
}

/// What one of A's files is in B.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Place {
    /// It's B's file at this index, sample for sample.
    BitForBit(usize),
    /// All its audio is in B, mostly in B's file at `file`, which starts `starts` frames later in
    /// the music than it does and ends `ends` later: negative for earlier.
    Moved {
        file: usize,
        starts: i64,
        ends: i64,
    },
    /// Only this many of its frames are.
    Partly(u64),
    Nowhere,
}

/// What came of a comparison, best first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// Every file of A is a file of B, sample for sample, and B has no more.
    BitForBit,
    /// Every sample of each is in the other, laid out differently, or with silence that differs.
    Same,
    /// All of A's audio is in B, which has more.
    AInB,
    /// All of B's audio is in A, which has more.
    BInA,
    /// Some audio is in both.
    Partly,
    /// No stretch of A is in B, or so little of each side's sound is in the other, under
    /// `LITTLE` of it, that they're other copies with some samples alike by chance, as a quiet
    /// copy keeps the faintest of the samples it was made from.
    NotSame,
    /// A side has no audio to compare.
    Nothing,
}

/// Under this share of each side's sound in the other, they aren't the same.
pub const LITTLE: f64 = 0.01;

/// One of A's files paired with one of B's as long, both mostly not in the other: B's level
/// against A's, at their peaks and on average, in dB.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Paired {
    pub a: usize,
    pub b: usize,
    pub peak: f64,
    pub average: f64,
}

/// Files of the same length to within this many seconds are paired.
pub const PAIRED_WITHIN: f64 = 0.5;

#[derive(Debug, Clone)]
pub struct Report {
    pub a: Summary,
    pub b: Summary,
    pub verdict: Verdict,
    /// What lines up, in A's order.
    pub runs: Vec<Run>,
    pub a_only: Vec<Stretch>,
    pub b_only: Vec<Stretch>,
    /// What each side has of the other's audio more often than the other: stretches of A that
    /// are audio of B's another stretch of A already is, and whole files of B that are one of
    /// A's again.
    pub a_again: Vec<Stretch>,
    pub b_again: Vec<Stretch>,
    /// Where each of A's files is in B.
    pub places: Vec<Place>,
    /// For sides not the same, or partly, the files mostly not in the other, paired by length.
    pub paired: Vec<Paired>,
    /// False if the sides' rates or channels differ, so no sample could be the same.
    pub comparable: bool,
    /// So much differs that the edges were followed at most this many frames, to keep within
    /// memory, and some had further to go: what's said to differ there may begin the same.
    pub followed: Option<u64>,
}

/// The most bytes of samples a side keeps for its second reading: this, or a quarter of the
/// memory there's room for if that's less. Only very many stretches that differ come near it.
const KEPT: u64 = 128 << 20;

/// The most frames of a side kept for its second reading.
fn kept_most(channels: usize) -> u64 {
    let bytes = health::memory_room().map_or(KEPT, |room| (room / 4).min(KEPT));
    bytes / (4 * channels.max(1) as u64)
}

/// Compares two sides, each read once, at the same time, and the edges again.
pub fn compare(a: &Side, b: &Side, decoders: &Decoders) -> Result<Report, String> {
    let (read_a, read_b) = thread::scope(|scope| {
        let other = scope.spawn(|| read(b, decoders));
        let first = read(a, decoders);
        (first, other.join().expect("a side was read"))
    });
    let comparable = match (read_a.summary.format(), read_b.summary.format()) {
        (Some(x), Some(y)) => (x.rate, x.channels) == (y.rate, y.channels),
        _ => false,
    };
    let (a_len, b_len) = (read_a.summary.frames, read_b.summary.frames);
    let found = if comparable {
        runs::matching(&read_a.chunks, &read_b.chunks)
    } else {
        Vec::new()
    };
    let silent = |summary: &Summary| summary.frames > 0 && summary.sounding() == 0;
    let mut followed = None;
    let lined =
        if found.is_empty() && comparable && silent(&read_a.summary) && silent(&read_b.summary) {
            // Silence starts no run, since it's the same wherever it is, so sides of nothing but
            // silence are lined up from their starts.
            let len = a_len.min(b_len);
            let rest = |side: u64| {
                (side > len)
                    .then_some(Stretch {
                        start: len,
                        len: side - len,
                        sounding: 0,
                    })
                    .into_iter()
                    .collect()
            };
            Lined {
                runs: vec![Run { a: 0, b: 0, len }],
                a_only: rest(a_len),
                b_only: rest(b_len),
                cut_short: 0,
            }
        } else if found.is_empty() {
            let whole = |len: u64, chunks: &[Chunk]| {
                (len > 0)
                    .then(|| Stretch {
                        start: 0,
                        len,
                        sounding: len - chunks.iter().map(|chunk| chunk.zeros).sum::<u64>(),
                    })
                    .into_iter()
                    .collect()
            };
            Lined {
                runs: Vec::new(),
                a_only: whole(a_len, &read_a.chunks),
                b_only: whole(b_len, &read_b.chunks),
                cut_short: 0,
            }
        } else {
            let channels = read_a.summary.format().map_or(2, |f| f.channels as usize);
            let (want_a, want_b, most_each) =
                runs::to_reread(&found, (a_len, b_len), kept_most(channels));
            let (again_a, again_b) = thread::scope(|scope| {
                let other = scope.spawn(|| reread(&read_b.summary, &want_b, decoders));
                let first = reread(&read_a.summary, &want_a, decoders);
                (first, other.join().expect("a side was read again"))
            });
            let lined = runs::line_up(found, (a_len, b_len), (&again_a?, &again_b?));
            // Past `NEAR` is only ever silence that goes on; short of it, the budget stopped an end.
            if most_each < runs::NEAR && lined.cut_short > 0 {
                followed = Some(most_each);
            }
            lined
        };
    // What A has of B's audio more often than B does is read a third time, rarely, for its
    // sound: it's lined up, so none of it was read again.
    let again = runs::again(&lined.runs);
    let a_again = if again.is_empty() {
        Vec::new()
    } else {
        let wanted = Wanted {
            keep: Vec::new(),
            count: again,
        };
        reread(&read_a.summary, &wanted, decoders)?
            .counted
            .into_iter()
            .map(|((start, end), sounding)| Stretch {
                start,
                len: end - start,
                sounding,
            })
            .collect()
    };
    let mut report = report(read_a.summary, read_b.summary, lined, a_again, comparable);
    report.followed = followed;
    Ok(report)
}

/// Takes out of what only B has its whole files that are one of A's again, with what's left of
/// each stretch around them, where what's left can be counted. What's left of a stretch is
/// counted from its whole files, and at most one piece of it holds part of a file, which is the
/// rest of the stretch's sound.
fn b_again(a: &Summary, b: &Summary, b_only: Vec<Stretch>) -> (Vec<Stretch>, Vec<Stretch>) {
    let in_a = |file: &Placed| {
        a.files
            .iter()
            .any(|other| (other.frames, other.hash) == (file.frames, file.hash))
    };
    let whole_files = |from: u64, to: u64| -> Option<u64> {
        let inside = b
            .files
            .iter()
            .filter(|file| file.start >= from && file.end() <= to);
        let (frames, sounding) = inside.fold((0, 0), |(frames, sounding), file| {
            (frames + file.frames, sounding + file.sounding)
        });
        (frames == to - from).then_some(sounding)
    };
    let (mut only, mut again): (Vec<Stretch>, Vec<Stretch>) = (Vec::new(), Vec::new());
    for stretch in b_only {
        let end = stretch.start + stretch.len;
        let copies: Vec<&Placed> = b
            .files
            .iter()
            .filter(|file| {
                file.frames > 0 && file.start >= stretch.start && file.end() <= end && in_a(file)
            })
            .collect();
        let mut pieces = Vec::new();
        let mut at = stretch.start;
        for copy in &copies {
            if copy.start > at {
                pieces.push((at, copy.start));
            }
            at = copy.end();
        }
        if at < end {
            pieces.push((at, end));
        }
        let counted: Vec<Option<u64>> = pieces
            .iter()
            .map(|&(from, to)| whole_files(from, to))
            .collect();
        if copies.is_empty() || counted.iter().filter(|count| count.is_none()).count() > 1 {
            only.push(stretch);
            continue;
        }
        let known = copies.iter().map(|copy| copy.sounding).sum::<u64>()
            + counted.iter().flatten().sum::<u64>();
        let rest = stretch.sounding.saturating_sub(known);
        for (&(from, to), count) in pieces.iter().zip(&counted) {
            only.push(Stretch {
                start: from,
                len: to - from,
                sounding: count.unwrap_or(rest),
            });
        }
        for copy in copies {
            // Copies one after another are one stretch, as A's are.
            match again.last_mut() {
                Some(last) if last.start + last.len == copy.start => {
                    last.len += copy.frames;
                    last.sounding += copy.sounding;
                }
                _ => again.push(Stretch {
                    start: copy.start,
                    len: copy.frames,
                    sounding: copy.sounding,
                }),
            }
        }
    }
    only.sort_by_key(|stretch| stretch.start);
    (only, again)
}

fn report(a: Summary, b: Summary, lined: Lined, a_again: Vec<Stretch>, comparable: bool) -> Report {
    let places: Vec<Place> = a.files.iter().map(|file| place(file, &b, &lined)).collect();
    let (b_only, b_again) = b_again(&a, &b, lined.b_only.clone());
    let sounds = |stretches: &[Stretch]| stretches.iter().any(|stretch| !stretch.silent());
    // A side has more than the other if it has audio the other hasn't, or has it more often.
    let a_sounds = sounds(&lined.a_only) || sounds(&a_again);
    let b_sounds = sounds(&b_only) || sounds(&b_again);
    let unmatched = |stretches: &[Stretch]| stretches.iter().map(|s| s.sounding).sum::<u64>();
    let little = |summary: &Summary, stretches: &[Stretch]| {
        let sound = summary.sounding();
        let matched = sound.saturating_sub(unmatched(stretches));
        (matched as f64) < sound as f64 * LITTLE
    };
    let verdict = if a.files.is_empty() || b.files.is_empty() {
        Verdict::Nothing
    } else if lined.runs.is_empty() || (little(&a, &lined.a_only) && little(&b, &b_only)) {
        Verdict::NotSame
    } else {
        match (a_sounds, b_sounds) {
            (false, false) => {
                let mut matched: Vec<usize> = places
                    .iter()
                    .filter_map(|place| match place {
                        Place::BitForBit(file) => Some(*file),
                        _ => None,
                    })
                    .collect();
                matched.sort_unstable();
                matched.dedup();
                let every = matched.len() == a.files.len() && matched.len() == b.files.len();
                let nothing_more = [&lined.a_only, &b_only, &a_again, &b_again]
                    .iter()
                    .all(|stretches| stretches.is_empty());
                if every && nothing_more {
                    Verdict::BitForBit
                } else {
                    Verdict::Same
                }
            }
            (false, true) => Verdict::AInB,
            (true, false) => Verdict::BInA,
            (true, true) => Verdict::Partly,
        }
    };
    let paired = if matches!(verdict, Verdict::NotSame | Verdict::Partly) {
        // Only files mostly not in the other: one that is says all there is to say of itself.
        let mostly_not = |summary: &Summary, covered: Vec<u64>| -> Vec<usize> {
            (0..summary.files.len())
                .filter(|&index| covered[index] * 2 < summary.files[index].frames)
                .collect()
        };
        let a_left = mostly_not(&a, coverage(&a, &lined.runs, |run| (run.a, run.a_end())));
        let b_left = mostly_not(&b, coverage(&b, &lined.runs, |run| (run.b, run.b_end())));
        paired(&a, &a_left, &b, &b_left)
    } else {
        Vec::new()
    };
    Report {
        a,
        b,
        verdict,
        runs: lined.runs,
        a_only: lined.a_only,
        b_only,
        a_again,
        b_again,
        places,
        paired,
        comparable,
        followed: None,
    }
}

impl Report {
    /// How much of each side's sound is in the other.
    pub fn matched(&self) -> (u64, u64) {
        let unmatched = |stretches: &[Stretch]| stretches.iter().map(|s| s.sounding).sum::<u64>();
        (
            self.a.sounding().saturating_sub(unmatched(&self.a_only)),
            self.b.sounding().saturating_sub(unmatched(&self.b_only)),
        )
    }
}

/// How much of each file of a side the runs cover, on that side.
fn coverage(summary: &Summary, runs: &[Run], side: impl Fn(&Run) -> (u64, u64)) -> Vec<u64> {
    summary
        .files
        .iter()
        .map(|file| {
            runs.iter()
                .map(|run| {
                    let (from, to) = side(run);
                    to.min(file.end()).saturating_sub(from.max(file.start))
                })
                .sum()
        })
        .collect()
}

/// Where a file of A is in B.
fn place(file: &Placed, b: &Summary, lined: &Lined) -> Place {
    let (start, end) = (file.start, file.end());
    let pieces: Vec<(u64, u64, i64)> = lined
        .runs
        .iter()
        .filter(|run| run.a < end && run.a_end() > start)
        .map(|run| (run.a.max(start), run.a_end().min(end), run.shift()))
        .collect();
    let covered: u64 = pieces.iter().map(|(from, to, _)| to - from).sum();
    if covered == 0 {
        return Place::Nowhere;
    }
    let silence: u64 = lined
        .a_only
        .iter()
        .filter(|stretch| stretch.silent())
        .map(|stretch| {
            let (from, to) = (
                stretch.start.max(start),
                (stretch.start + stretch.len).min(end),
            );
            to.saturating_sub(from)
        })
        .sum();
    if covered + silence < end - start {
        return Place::Partly(covered);
    }
    let at = |frame: u64, shift: i64| (frame as i64 + shift) as u64;
    let (first, last) = (pieces[0], pieces[pieces.len() - 1]);
    // The B file most of it is in.
    let mut overlaps: Vec<(usize, u64)> = Vec::new();
    for &(from, to, shift) in &pieces {
        let (b_from, b_to) = (at(from, shift), at(to, shift));
        for (index, other) in b.files.iter().enumerate() {
            let overlap = b_to
                .min(other.end())
                .saturating_sub(b_from.max(other.start));
            if overlap > 0 {
                match overlaps.iter_mut().find(|(at, _)| *at == index) {
                    Some((_, total)) => *total += overlap,
                    None => overlaps.push((index, overlap)),
                }
            }
        }
    }
    let Some(&(index, _)) = overlaps
        .iter()
        .max_by_key(|(index, overlap)| (*overlap, usize::MAX - index))
    else {
        return Place::Partly(covered);
    };
    let other = &b.files[index];
    let starts = other.start as i64 - at(start, first.2) as i64;
    let ends = other.end() as i64 - at(end, last.2) as i64;
    if pieces.len() == 1 && first.0 == start && first.1 == end && starts == 0 && ends == 0 {
        Place::BitForBit(index)
    } else {
        Place::Moved {
            file: index,
            starts,
            ends,
        }
    }
}

/// Some of A's files paired with some of B's as long, in order.
fn paired(a: &Summary, a_files: &[usize], b: &Summary, b_files: &[usize]) -> Vec<Paired> {
    let seconds = |file: &Placed| file.frames as f64 / f64::from(file.audio.format.rate);
    let mut pairs = Vec::new();
    let mut next = 0;
    for &a_index in a_files {
        let a_file = &a.files[a_index];
        let found = (next..b_files.len())
            .find(|&at| (seconds(a_file) - seconds(&b.files[b_files[at]])).abs() <= PAIRED_WITHIN);
        let Some(at) = found else {
            continue;
        };
        let b_index = b_files[at];
        next = at + 1;
        let b_file = &b.files[b_index];
        if a_file.peak == 0 || b_file.peak == 0 {
            continue;
        }
        pairs.push(Paired {
            a: a_index,
            b: b_index,
            peak: b_file.peak_db() - a_file.peak_db(),
            average: b_file.rms_db() - a_file.rms_db(),
        });
    }
    pairs
}

#[cfg(test)]
mod tests {
    use super::chunks::tests::noise;
    use super::*;

    /// A folder of its own in the system's temporary folder, taken away after.
    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let path =
                std::env::temp_dir().join(format!("draudio-compare-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Temp(path)
        }

        fn folder(&self, name: &str) -> PathBuf {
            let path = self.0.join(name);
            std::fs::create_dir_all(&path).unwrap();
            path
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// A 16-bit stereo WAV at 44.1 kHz of samples whose own 16 bits are at the top.
    fn wav(path: &Path, samples: &[i32]) {
        let data: Vec<u8> = samples
            .iter()
            .flat_map(|sample| ((sample >> 16) as i16).to_le_bytes())
            .collect();
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(36 + data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&2u16.to_le_bytes());
        bytes.extend_from_slice(&44_100u32.to_le_bytes());
        bytes.extend_from_slice(&(44_100u32 * 4).to_le_bytes());
        bytes.extend_from_slice(&4u16.to_le_bytes());
        bytes.extend_from_slice(&16u16.to_le_bytes());
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(data.len() as u32).to_le_bytes());
        bytes.extend_from_slice(&data);
        std::fs::write(path, bytes).unwrap();
    }

    fn compared(a: &Path, b: &Path) -> Report {
        let none = Decoders {
            flac: None,
            ffmpeg: None,
        };
        compare(&side(a).unwrap(), &side(b).unwrap(), &none).unwrap()
    }

    /// Three tracks of noise, a little over a second each.
    fn tracks() -> Vec<Vec<i32>> {
        (0..3).map(|seed| noise(100 + seed, 50_000, 2)).collect()
    }

    #[test]
    fn copies_alike_are_bit_for_bit_and_laid_out_otherwise_the_same() {
        let temp = Temp::new("alike");
        let (a, b, c) = (temp.folder("a"), temp.folder("b"), temp.folder("c"));
        let tracks = tracks();
        for (index, track) in tracks.iter().enumerate() {
            wav(&a.join(format!("{}.wav", index + 1)), track);
            wav(&b.join(format!("Track {}.wav", index + 1)), track);
        }
        let report = compared(&a, &b);
        assert_eq!(report.verdict, Verdict::BitForBit);
        assert_eq!(
            report.places,
            [
                Place::BitForBit(0),
                Place::BitForBit(1),
                Place::BitForBit(2)
            ]
        );
        // The same, joined into one file after 1,234 frames of silence.
        let mut joined = vec![0; 2 * 1234];
        joined.extend(tracks.concat());
        wav(&c.join("image.wav"), &joined);
        let report = compared(&a, &c);
        assert_eq!(report.verdict, Verdict::Same);
        assert_eq!(report.runs.len(), 1);
        assert_eq!(report.runs[0].shift(), 1234);
        assert_eq!(
            report.b_only,
            [Stretch {
                start: 0,
                len: 1234,
                sounding: 0
            }]
        );
        assert_eq!(
            report.places[1],
            Place::Moved {
                file: 0,
                starts: -(50_000 + 1234),
                ends: 50_000
            }
        );
    }

    #[test]
    fn what_only_one_side_has_decides_which_is_in_which() {
        let temp = Temp::new("in");
        let (a, b) = (temp.folder("a"), temp.folder("b"));
        let tracks = tracks();
        for (index, track) in tracks.iter().enumerate() {
            wav(&a.join(format!("{}.wav", index + 1)), track);
            if index < 2 {
                wav(&b.join(format!("{}.wav", index + 1)), track);
            }
        }
        assert_eq!(compared(&a, &b).verdict, Verdict::BInA);
        assert_eq!(compared(&b, &a).verdict, Verdict::AInB);
        // A sample changed in B's second track.
        let mut changed = tracks[1].clone();
        changed[2 * 20_000] ^= 1 << 16;
        wav(&b.join("2.wav"), &changed);
        let report = compared(&a, &b);
        assert_eq!(report.verdict, Verdict::Partly);
        let one = Stretch {
            start: 50_000 + 20_000,
            len: 1,
            sounding: 1,
        };
        assert_eq!(report.b_only, [one]);
        assert_eq!(report.matched(), (100_000 - 1, 100_000 - 1));
        assert_eq!(report.places[1], Place::Partly(50_000 - 1));
    }

    #[test]
    fn a_copy_at_another_level_is_not_the_same_though_its_faintest_samples_are() {
        let temp = Temp::new("level");
        let (a, b) = (temp.folder("a"), temp.folder("b"));
        for (index, track) in tracks().iter().enumerate() {
            // A faint stretch, of ±1, then the noise.
            let faint: Vec<i32> = noise(200, 20_000, 2)
                .iter()
                .map(|sample| if *sample < 0 { -1 << 16 } else { 1 << 16 })
                .collect();
            let louder = [faint.clone(), track.clone()].concat();
            let quieter: Vec<i32> = [faint, track.iter().map(|sample| sample / 2).collect()]
                .concat()
                .iter()
                .map(|sample| sample & !0xffff)
                .collect();
            wav(&a.join(format!("{}.wav", index + 1)), &louder);
            wav(&b.join(format!("{}.wav", index + 1)), &quieter);
        }
        let report = compared(&a, &b);
        assert!(!report.runs.is_empty(), "the faint stretches are alike");
        assert_eq!(report.verdict, Verdict::Partly, "a third of each is alike");
        // The same faint stretch, under 1% of a longer track: not enough to call it the same.
        for folder in [&a, &b] {
            std::fs::remove_dir_all(folder).unwrap();
            std::fs::create_dir(folder).unwrap();
        }
        let faint: Vec<i32> = noise(200, 20_000, 2)
            .iter()
            .map(|sample| if *sample < 0 { -1 << 16 } else { 1 << 16 })
            .collect();
        let long = noise(300, 2_500_000, 2);
        wav(&a.join("1.wav"), &[faint.clone(), long.clone()].concat());
        let half: Vec<i32> = long.iter().map(|sample| (sample / 2) & !0xffff).collect();
        wav(&b.join("1.wav"), &[faint, half].concat());
        let report = compared(&a, &b);
        assert!(!report.runs.is_empty(), "the faint stretch is alike");
        assert_eq!(report.verdict, Verdict::NotSame);
        assert_eq!(report.matched(), (20_000, 20_000));
        assert_eq!(report.paired.len(), 1);
        for pair in &report.paired {
            assert!((pair.peak + 6.02).abs() < 0.01, "{pair:?}");
        }
    }

    #[test]
    fn numbers_in_names_go_by_their_value() {
        let mut paths: Vec<PathBuf> = [
            "a/10 Ten.flac",
            "a/2 Two.flac",
            "a/1 One.flac",
            "b/Disc 2/1.flac",
            "b/Disc 10/1.flac",
            "b/Disc 1/02.flac",
            "b/Disc 1/1.flac",
        ]
        .iter()
        .map(PathBuf::from)
        .collect();
        paths.sort_by(|x, y| natural(x, y));
        let names: Vec<_> = paths.iter().map(|p| p.to_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "a/1 One.flac",
                "a/2 Two.flac",
                "a/10 Ten.flac",
                "b/Disc 1/1.flac",
                "b/Disc 1/02.flac",
                "b/Disc 2/1.flac",
                "b/Disc 10/1.flac",
            ]
        );
    }
}
