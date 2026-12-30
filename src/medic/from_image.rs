//! Tracks healed from the disc image they were cut from (`docs/SPEC.md` §10), with
//! `cue-medic --from IMAGE`: tracks a splitter cut wrongly, or damaged since, where the image is
//! still about. The image is cut by its log's table of contents, as a bad split is, and each new
//! track takes the name, tags and pictures of the old track it replaces. The image is only read.
//!
//! Since an old track's tags go onto audio from somewhere else, the old track has to be found in
//! the image first, where its track is: stretches of its audio are looked for at every frame,
//! which a damaged track still has where it isn't damaged.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::cut::Piece;
use super::pcm::{self, CD, Pcm, Source, Tools};
use super::{
    Candidate, Crcs, FROM_IMAGE, Plan, already_the_rip, cut_by_toc, discs_of, pregap_note,
};
use crate::riplog::{self, Fingerprint, Rip};
use crate::text::shown;

/// A stretch looked for: one CD sector, 588 frames of 16-bit stereo.
const STRETCH_FRAMES: u64 = 588;
const STRETCH_BYTES: usize = 588 * 4;
/// How many places along each old track a stretch is taken from.
const PLACES: u64 = 5;
/// How far on from each place a stretch with sound in it is looked for: 10 s.
const LOOK_ON: u64 = 10 * 44_100;
/// The most places in the image one stretch is noted at. The same audio twice in a disc is rare,
/// and a stretch found more often than this says nothing more.
const MOST_FOUND: usize = 4;

/// A stretch of an old track: where it starts in the track, in frames, and its bytes.
struct Stretch {
    at: u64,
    bytes: Vec<u8>,
}

/// An old track, read for what's in it.
struct Old {
    path: PathBuf,
    /// Its fingerprint, or why it doesn't decode whole.
    print: Result<Fingerprint, String>,
    stretches: Vec<Stretch>,
}

/// Plans `files`, the tracks named, cut again from `image`, or says why not. The image has to be
/// the rip of one of the logs named, by its CRC, and each old track with sound in it has to be
/// found in it where its track is. Tracks that are already the rip need nothing.
pub(super) fn plan(
    candidate: &Candidate,
    image: &Path,
    files: &[PathBuf],
    tools: &Tools,
    stop: &AtomicBool,
) -> Result<Result<Plan, String>, String> {
    let named = |why: String| format!("the image, {}: {why}", shown(image));
    let source = Source::open(image).map_err(named)?;
    if !source.format.is_cd() {
        return Err(named(format!(
            "it's {}, not CD audio",
            source.format.describe()
        )));
    }
    // The rips an image's CRC can prove, one of each disc: rips with the same TOC are one disc.
    let mut discs: Vec<&Rip> = Vec::new();
    for rip in candidate.logs.iter().flat_map(|(_, rips)| rips) {
        let crc = rip
            .image
            .as_ref()
            .and_then(|image| image.copy.or(image.test));
        if crc.is_some() && !rip.toc.is_empty() && !discs.iter().any(|disc| disc.toc == rip.toc) {
            discs.push(rip);
        }
    }
    if discs.is_empty() {
        return Err(
            "no log named has a table of contents and the CRC of a whole disc, which healing \
             from an image needs"
                .to_string(),
        );
    }
    let mut olds = Vec::new();
    for path in files {
        olds.push(look_over(path, tools, stop).map_err(|why| format!("{}: {why}", shown(path)))?);
    }
    if olds.iter().all(|old| old.print.is_ok()) {
        let prints: Vec<_> = olds
            .iter()
            .map(|old| (old.path.clone(), Ok(old.print.clone().expect("whole"))))
            .collect();
        let report = riplog::compare(&candidate.folder, &candidate.logs, &prints);
        if already_the_rip(&discs_of(&report, files)) {
            return Ok(Err("its tracks are already the rip".to_string()));
        }
    }
    // In the order of their numbers, as the tracks they'd be. Where each really is in the disc is
    // checked once the image is read.
    olds.sort_by(|a, b| {
        (riplog::number_in_name(&a.path), &a.path).cmp(&(riplog::number_in_name(&b.path), &b.path))
    });
    let wanted: Vec<&[u8]> = olds
        .iter()
        .flat_map(|old| old.stretches.iter().map(|stretch| stretch.bytes.as_slice()))
        .collect();
    let read = read_image(&source, &wanted, tools, stop).map_err(named)?;
    // Which disc it is: the one whose log's CRC it has, or has after the pregap's silence, which
    // an image that starts at track 1 leaves out.
    let sector = riplog::FRAMES_PER_SECTOR;
    let mut matching = Vec::new();
    for rip in &discs {
        let image = rip.image.as_ref().expect("an image log");
        let crc = image.copy.or(image.test).expect("an image CRC");
        let first = rip.toc.iter().map(|entry| entry.start).min().unwrap_or(0);
        if read.crcs.has(crc) {
            matching.push((*rip, crc, false));
        } else if first > 0 {
            let mut after = Crcs {
                all: riplog::silence(u64::from(first) * sector),
                nonzero: crc32fast::Hasher::new(),
            };
            after.append(&read.crcs);
            if after.has(crc) {
                matching.push((*rip, crc, true));
            }
        }
    }
    let (rip, crc, after_silence) = match matching[..] {
        [one] => one,
        [] => {
            return Err(named(format!(
                "it isn't the rip of any log named: its CRC is {:08X}",
                read.crcs.all.clone().finalize()
            )));
        }
        _ => {
            return Err(named(
                "it's the rip of more than one disc the logs named have, so none is chosen"
                    .to_string(),
            ));
        }
    };
    let mut toc = rip.toc.clone();
    toc.sort_by_key(|entry| entry.number);
    let first = u64::from(toc[0].start);
    let last = toc.last().expect("a TOC");
    let end = u64::from(last.start) + u64::from(last.sectors);
    let base = if read.frames == end * sector && !after_silence {
        0
    } else if read.frames == (end - first) * sector {
        first
    } else {
        return Err(named(format!(
            "it's {:.2} s long, which isn't the disc its log describes",
            read.frames as f64 / 44_100.0
        )));
    };
    // A track for each of the log's, and maybe the pregap's own file first.
    let own_file = first > 0 && olds.len() == toc.len() + 1;
    if olds.len() != toc.len() && !own_file {
        return Err(format!(
            "{} named for the log's {} tracks: name every track of the disc",
            if olds.len() == 1 {
                "1 track was".to_string()
            } else {
                format!("{} tracks were", olds.len())
            },
            toc.len()
        ));
    }
    if own_file && base > 0 {
        return Err(format!(
            "{} would be the audio before track 1, which the image doesn't have, since it starts \
             at track 1",
            shown(&olds[0].path)
        ));
    }
    // Where each old track's own track starts in the image.
    let mut starts: Vec<u64> = Vec::new();
    if own_file {
        starts.push(0);
    }
    starts.extend(
        toc.iter()
            .map(|entry| (u64::from(entry.start) - base) * sector),
    );
    let mut next = 0;
    let found: Vec<Vec<(u64, Vec<u64>)>> = olds
        .iter()
        .map(|old| {
            old.stretches
                .iter()
                .map(|stretch| {
                    next += 1;
                    (stretch.at, read.found[next - 1].clone())
                })
                .collect()
        })
        .collect();
    let track_of = |index: usize| -> String {
        if own_file && index == 0 {
            "the audio before track 1".to_string()
        } else {
            format!("track {}", toc[index - usize::from(own_file)].number)
        }
    };
    // Each track's place in the image, the first from the very start, so that a pregap a split kept
    // at the start of track 1 counts as track 1's.
    let spans: Vec<(u64, u64)> = (0..starts.len())
        .map(|index| {
            let start = if index == 0 { 0 } else { starts[index] };
            (start, starts.get(index + 1).copied().unwrap_or(read.frames))
        })
        .collect();
    if let Some((index, nearest)) = misplaced(&spans, &found) {
        let name = shown(&olds[index].path);
        return Err(match nearest {
            None => format!(
                "{name} isn't in the image: none of its audio is there, so it isn't a track of \
                 this rip"
            ),
            Some(nearest) => format!(
                "{name} is in the image where {} is, not {}, so it isn't the track it would \
                 replace",
                track_of(nearest),
                track_of(index)
            ),
        });
    }
    let names: Vec<&Path> = olds.iter().map(|old| old.path.as_path()).collect();
    let (cuts, tracks) = cut_by_toc(&toc, base, read.frames, &names, own_file);
    let mut notes = vec![format!(
        "cut again from {}, which is only read, and each track keeps its old track's name, tags \
         and pictures",
        shown(image)
    )];
    for old in &olds {
        if let Err(why) = &old.print {
            notes.push(format!(
                "the old {} was found in the image by what's left of its audio, since {why}",
                shown(Path::new(old.path.file_name().unwrap_or_default()))
            ));
        }
    }
    let silence_before = if after_silence { first * sector } else { 0 };
    notes.extend(pregap_note(silence_before, base, first));
    Ok(Ok(Plan {
        what: format!(
            "{} tracks healed from the image {}, by the {} log",
            toc.len(),
            shown(Path::new(image.file_name().unwrap_or_default())),
            rip.describe()
        ),
        format: CD,
        pieces: vec![Piece {
            // As long as it was when it was read here, whatever its header says.
            frames: Some(read.frames),
            source,
            skip: 0,
        }],
        cuts,
        tracks,
        old: olds.into_iter().map(|old| old.path).collect(),
        image_crc: Some(crc),
        crc_of_tracks: false,
        toc_proof: Vec::new(),
        accuraterip: None,
        accuraterip_from: 0,
        silence_before,
        notes,
        record_what: FROM_IMAGE,
        beside: Vec::new(),
    }))
}

/// Reads an old track: whether it decodes whole, and stretches of its audio from along it. One
/// that doesn't is read again past its damage, only to find its audio by.
fn look_over(path: &Path, tools: &Tools, stop: &AtomicBool) -> Result<Old, String> {
    let source = Source::open(path)?;
    if !source.format.is_cd() {
        return Err(format!("it's {}, not CD audio", source.format.describe()));
    }
    let (print, stretches) = read_through(&source, source.read(tools)?, stop)?;
    let stretches = match &print {
        Ok(_) => stretches,
        Err(_) => read_through(&source, source.read_leniently(tools)?, stop)?.1,
    };
    Ok(Old {
        path: path.to_path_buf(),
        print,
        stretches,
    })
}

type ReadThrough = (Result<Fingerprint, String>, Vec<Stretch>);

/// Reads `pcm` to its end, or as far as it goes: its fingerprint, if it decoded whole, and the
/// stretches taken along the way.
fn read_through(source: &Source, mut pcm: Pcm, stop: &AtomicBool) -> Result<ReadThrough, String> {
    let mut taker = Taker::new(source.frames);
    let mut counter = riplog::Counter::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".to_string());
        }
        let read = match pcm::read_full(&mut pcm, &mut buffer) {
            Ok(read) => read,
            Err(error) => return Ok((Err(error.to_string()), taker.taken)),
        };
        if read == 0 {
            break;
        }
        counter.add(&buffer[..read]);
        taker.add(&buffer[..read]);
    }
    let print = pcm.finish().and_then(|()| counter.finish());
    Ok((print, taker.taken))
}

/// True if a stretch has sound enough to be found only where it is: at least half its samples
/// aren't zero, and nor are its first two frames, which it's looked up by.
fn has_sound(bytes: &[u8]) -> bool {
    let samples = bytes.as_chunks::<2>().0;
    let sounding = samples.iter().filter(|sample| **sample != [0, 0]).count();
    bytes[..8].iter().any(|&byte| byte != 0) && sounding * 2 >= samples.len()
}

/// Takes a stretch with sound in it from each of `PLACES` places spread along audio as it goes
/// by: the first at or after each place, looked for a sector at a time for `LOOK_ON`.
struct Taker {
    places: Vec<u64>,
    next: usize,
    /// Frames gone by.
    at: u64,
    window: Vec<u8>,
    window_at: u64,
    taken: Vec<Stretch>,
}

impl Taker {
    /// Spread along `frames`, if the header says how long it is, or else every 30 s from 5 s in.
    fn new(frames: Option<u64>) -> Taker {
        let places = match frames {
            Some(frames) if frames > 0 => (0..PLACES)
                .map(|index| frames * (2 * index + 1) / (2 * PLACES))
                .collect(),
            _ => (0..PLACES).map(|index| (5 + 30 * index) * 44_100).collect(),
        };
        Taker {
            places,
            next: 0,
            at: 0,
            window: Vec::with_capacity(STRETCH_BYTES),
            window_at: 0,
            taken: Vec::new(),
        }
    }

    fn add(&mut self, chunk: &[u8]) {
        let frames = (chunk.len() / 4) as u64;
        let mut offset = 0u64;
        while self.next < self.places.len() && offset < frames {
            if self.window.is_empty() {
                let place = self.places[self.next];
                if place >= self.at + frames {
                    break;
                }
                offset = offset.max(place.saturating_sub(self.at));
                self.window_at = self.at + offset;
            }
            let from = (offset * 4) as usize;
            let take = (STRETCH_BYTES - self.window.len()).min(frames as usize * 4 - from);
            self.window.extend_from_slice(&chunk[from..from + take]);
            offset += (take / 4) as u64;
            if self.window.len() < STRETCH_BYTES {
                continue;
            }
            let window = std::mem::replace(&mut self.window, Vec::with_capacity(STRETCH_BYTES));
            if has_sound(&window) {
                self.taken.push(Stretch {
                    at: self.window_at,
                    bytes: window,
                });
                self.next += 1;
            } else if self.window_at + STRETCH_FRAMES > self.places[self.next] + LOOK_ON {
                self.next += 1;
            } else {
                self.places[self.next] = self.window_at + STRETCH_FRAMES;
            }
        }
        self.at += frames;
    }
}

/// The image, read once: how long it is, its CRCs, and the frames each stretch wanted was found
/// at.
struct ImageRead {
    frames: u64,
    crcs: Crcs,
    found: Vec<Vec<u64>>,
}

/// Reads the whole image, which has to decode whole and be as long as its header says.
fn read_image(
    source: &Source,
    wanted: &[&[u8]],
    tools: &Tools,
    stop: &AtomicBool,
) -> Result<ImageRead, String> {
    let mut pcm = source.read(tools)?;
    let mut crcs = Crcs::default();
    let mut finder = Finder::new(wanted);
    let mut bytes = 0u64;
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err("stopped".to_string());
        }
        let read = pcm::read_full(&mut pcm, &mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        crcs.add(&buffer[..read]);
        finder.add(&buffer[..read]);
        bytes += read as u64;
    }
    pcm.finish()?;
    if !bytes.is_multiple_of(4) {
        return Err("its audio ends partway through a frame".to_string());
    }
    let frames = bytes / 4;
    if let Some(header) = source.frames
        && header != frames
    {
        return Err(format!(
            "it holds {frames} frames, where its header says {header}"
        ));
    }
    Ok(ImageRead {
        frames,
        crcs,
        found: finder.found,
    })
}

/// Looks for stretches in audio as it goes by, at every frame: by their first 8 bytes, through a
/// filter of 65,536 bits that turns almost every frame away, and then in full.
struct Finder<'a> {
    wanted: &'a [&'a [u8]],
    by_key: HashMap<u64, Vec<usize>>,
    filter: Vec<u64>,
    /// Bytes not yet looked at, which a stretch could start in.
    carry: Vec<u8>,
    /// The frame `carry` starts at.
    carry_at: u64,
    found: Vec<Vec<u64>>,
}

fn key_at(bytes: &[u8]) -> u64 {
    u64::from_le_bytes(bytes[..8].try_into().expect("8 bytes"))
}

fn filter_bit(key: u64) -> usize {
    (key.wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 48) as usize
}

impl<'a> Finder<'a> {
    fn new(wanted: &'a [&'a [u8]]) -> Finder<'a> {
        let mut by_key: HashMap<u64, Vec<usize>> = HashMap::new();
        let mut filter = vec![0u64; 1 << 10];
        for (index, bytes) in wanted.iter().enumerate() {
            let key = key_at(bytes);
            by_key.entry(key).or_default().push(index);
            let bit = filter_bit(key);
            filter[bit / 64] |= 1 << (bit % 64);
        }
        Finder {
            wanted,
            by_key,
            filter,
            carry: Vec::new(),
            carry_at: 0,
            found: vec![Vec::new(); wanted.len()],
        }
    }

    fn add(&mut self, chunk: &[u8]) {
        if self.wanted.is_empty() {
            return;
        }
        self.carry.extend_from_slice(chunk);
        let Finder {
            wanted,
            by_key,
            filter,
            carry,
            carry_at,
            found,
        } = self;
        let mut position = 0;
        while position + STRETCH_BYTES <= carry.len() {
            let key = key_at(&carry[position..]);
            let bit = filter_bit(key);
            if filter[bit / 64] & (1 << (bit % 64)) != 0
                && let Some(indexes) = by_key.get(&key)
            {
                for &index in indexes {
                    if found[index].len() < MOST_FOUND
                        && carry[position..position + STRETCH_BYTES] == *wanted[index]
                    {
                        found[index].push(*carry_at + (position / 4) as u64);
                    }
                }
            }
            position += 4;
        }
        carry.drain(..position);
        *carry_at += (position / 4) as u64;
    }
}

/// The first old track that isn't where its own track is in the image, if any: with the track
/// it's in instead, or none if none of its stretches were found. `spans` are each old track's own
/// track's place in the image, and `found` gives, for each old track, where each of its stretches
/// is in it and the frames it was found at. An old track is the track most of its stretches are
/// found in, so that one cut a little early or late is still its own, even beside a short track.
/// Found as often in two, it's the one whose start is nearest where its stretches say it starts.
/// A track with no stretch to look for, all silence, is left to its place among the others.
fn misplaced(
    spans: &[(u64, u64)],
    found: &[Vec<(u64, Vec<u64>)>],
) -> Option<(usize, Option<usize>)> {
    for (index, stretches) in found.iter().enumerate() {
        if stretches.is_empty() {
            continue;
        }
        let mut counts = vec![0usize; spans.len()];
        let mut starts = Vec::new();
        for (at, places) in stretches {
            let mut tracks: Vec<usize> = places
                .iter()
                .filter_map(|place| {
                    spans
                        .iter()
                        .position(|(start, end)| (start..end).contains(&place))
                })
                .collect();
            tracks.sort_unstable();
            tracks.dedup();
            for track in tracks {
                counts[track] += 1;
            }
            starts.extend(places.iter().filter_map(|place| place.checked_sub(*at)));
        }
        let most = counts.iter().copied().max().unwrap_or(0);
        if most == 0 {
            return Some((index, None));
        }
        let owner = (0..spans.len())
            .filter(|&track| counts[track] == most)
            .min_by_key(|&track| {
                starts
                    .iter()
                    .map(|start| start.abs_diff(spans[track].0))
                    .min()
                    .unwrap_or(u64::MAX)
            })
            .expect("a track found most");
        if owner != index {
            return Some((index, Some(owner)));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Audio nobody could mistake for silence, the same every time.
    fn noise(frames: usize, seed: u32) -> Vec<u8> {
        let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
        (0..frames * 4)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                (state >> 24) as u8
            })
            .collect()
    }

    fn take(audio: &[u8], chunk: usize, frames: Option<u64>) -> Vec<Stretch> {
        let mut taker = Taker::new(frames);
        for piece in audio.chunks(chunk) {
            taker.add(piece);
        }
        taker.taken
    }

    #[test]
    fn stretches_are_taken_along_a_track_wherever_its_reads_end() {
        let audio = noise(44_100 * 6, 1);
        let frames = Some(44_100 * 6);
        let whole = take(&audio, audio.len(), frames);
        let places: Vec<u64> = whole.iter().map(|stretch| stretch.at).collect();
        assert_eq!(places, [26_460, 79_380, 132_300, 185_220, 238_140]);
        for stretch in &whole {
            let at = stretch.at as usize * 4;
            assert_eq!(stretch.bytes, audio[at..at + STRETCH_BYTES]);
        }
        // Read in pieces that don't line up with anything, the same stretches.
        for chunk in [4, 1000, 2352, 9_996] {
            let pieces = take(&audio, chunk, frames);
            assert_eq!(pieces.len(), whole.len(), "reads of {chunk}");
            for (a, b) in pieces.iter().zip(&whole) {
                assert_eq!((a.at, &a.bytes), (b.at, &b.bytes), "reads of {chunk}");
            }
        }
    }

    #[test]
    fn silence_is_passed_over_for_the_sound_after_it() {
        // Silence for the first 2 s, where the first place is, then sound.
        let mut audio = vec![0u8; 44_100 * 2 * 4];
        audio.extend(noise(44_100 * 4, 2));
        let taken = take(&audio, 65_536, Some(44_100 * 6));
        assert_eq!(taken[0].at, 88_200, "the first sector with sound");
        assert!(taken.iter().all(|stretch| has_sound(&stretch.bytes)));
        // A track that's silence all through has nothing to look for.
        assert!(take(&vec![0u8; 44_100 * 30 * 4], 65_536, None).is_empty());
        // Nor does one too quiet to tell from other places: one sample in four.
        let mut sparse = vec![0u8; STRETCH_BYTES];
        for sample in sparse.chunks_mut(8) {
            sample[0] = 1;
        }
        assert!(!has_sound(&sparse));
    }

    #[test]
    fn stretches_are_found_at_any_frame_wherever_reads_end() {
        let image = noise(44_100 * 20, 3);
        let at = [12_345usize, 300_001, 700_000];
        let wanted: Vec<&[u8]> = at
            .iter()
            .map(|&frame| &image[frame * 4..frame * 4 + STRETCH_BYTES])
            .collect();
        let elsewhere = noise(STRETCH_FRAMES as usize, 99);
        let mut all = wanted.clone();
        all.push(&elsewhere);
        for chunk in [4, 2352, 4096, 1 << 20] {
            let mut finder = Finder::new(&all);
            for piece in image.chunks(chunk) {
                finder.add(piece);
            }
            let found: Vec<Vec<u64>> = finder.found;
            assert_eq!(
                found,
                [vec![12_345], vec![300_001], vec![700_000], vec![]],
                "reads of {chunk}"
            );
        }
    }

    #[test]
    fn a_stretch_found_again_and_again_is_noted_only_so_often() {
        let stretch = noise(STRETCH_FRAMES as usize, 4);
        let image: Vec<u8> = std::iter::repeat_n(stretch.clone(), 10).flatten().collect();
        let wanted = [stretch.as_slice()];
        let mut finder = Finder::new(&wanted);
        finder.add(&image);
        assert_eq!(finder.found[0], [0, 588, 1176, 1764]);
    }

    #[test]
    fn each_old_track_has_to_be_where_its_own_track_is() {
        let spans = [
            (0, 10_000),
            (10_000, 20_000),
            (20_000, 30_000),
            (30_000, 40_000),
        ];
        let at = |start: u64, offsets: &[u64]| -> Vec<(u64, Vec<u64>)> {
            offsets
                .iter()
                .map(|&offset| (offset, vec![start + offset]))
                .collect()
        };
        // Each where it should be, one 2,000 frames early, as a split at the gap before it cuts,
        // so that its first stretch is in the track before.
        let fine = vec![
            at(0, &[100, 5_000]),
            at(8_000, &[500, 4_000, 8_000]),
            at(20_000, &[9_000]),
            vec![],
        ];
        assert_eq!(misplaced(&spans, &fine), None);
        // A stretch found nowhere, beside one found in place, is damage, not a stranger.
        let mut damaged = fine.clone();
        damaged[1].push((9_500, vec![]));
        assert_eq!(misplaced(&spans, &damaged), None);
        // None found at all: not this rip's.
        let mut stranger = fine.clone();
        stranger[2] = vec![(100, vec![]), (200, vec![])];
        assert_eq!(misplaced(&spans, &stranger), Some((2, None)));
        // Two tracks named the other way round.
        let swapped = vec![
            at(0, &[100]),
            at(20_000, &[50, 900]),
            at(10_000, &[50]),
            vec![],
        ];
        assert_eq!(misplaced(&spans, &swapped), Some((1, Some(2))));
        // Found twice in the disc, once where it should be: that's the one.
        let twice = vec![vec![(100, vec![25_100, 100])], vec![], vec![], vec![]];
        assert_eq!(misplaced(&spans, &twice), None);
        // A short track beside one cut early: the start alone would put track 1 nearer track 0's,
        // but most of it is track 1's.
        let short = [(0, 1_000), (1_000, 20_000)];
        let early = vec![vec![], at(100, &[500, 5_000, 10_000])];
        assert_eq!(misplaced(&short, &early), None);
        // As much in two tracks: the one it starts nearest.
        let even = vec![vec![], vec![(500, vec![600]), (5_000, vec![5_100])]];
        assert_eq!(misplaced(&short, &even), Some((1, Some(0))));
    }
}
