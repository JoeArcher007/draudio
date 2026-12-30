//! M4A and MP4. AAC and ALAC have no checksum, so all that can be told is whether every sample
//! the file's tables list is really there. That only takes `moov`, so the audio isn't read.

use std::fs::File;
use std::io;
use std::iter::repeat_n;
use std::path::Path;

use super::Problem;
use crate::tags::mp4::{Atom, children, read_moov};

/// What it takes to find a track's samples.
struct Track {
    timescale: u32,
    /// Every sample's size, or one size for all of them.
    fixed_size: u32,
    sizes: Vec<u32>,
    sample_count: u32,
    chunks: Vec<u64>,
    /// (first chunk, samples per chunk), from `stsc`.
    runs: Vec<(u32, u32)>,
    /// (samples, ticks each), from `stts`.
    durations: Vec<(u32, u32)>,
}

fn u32_at(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn u64_at(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}

fn find(atoms: &[Atom], kind: &[u8; 4]) -> Option<Atom> {
    atoms.iter().find(|atom| &atom.kind == kind).copied()
}

fn inside(moov: &[u8], atom: Atom) -> Option<Vec<Atom>> {
    children(moov, atom.body, atom.end)
}

/// `count` entries of `width` bytes each, starting at `first`, read with `read`.
fn table<T>(
    count: u32,
    first: usize,
    width: usize,
    read: impl Fn(usize) -> Option<T>,
) -> Option<Vec<T>> {
    (0..count as usize)
        .map(|index| read(first + index * width))
        .collect()
}

/// The track in `trak`, or None if it isn't audio or its tables don't add up.
fn audio_track(moov: &[u8], trak: Atom) -> Option<Track> {
    let mdia = find(&inside(moov, trak)?, b"mdia")?;
    let mdia_atoms = inside(moov, mdia)?;
    let hdlr = find(&mdia_atoms, b"hdlr")?;
    if moov.get(hdlr.body + 8..hdlr.body + 12)? != b"soun" {
        return None;
    }
    let mdhd = find(&mdia_atoms, b"mdhd")?;
    let timescale_at = mdhd.body + if moov.get(mdhd.body)? == &1 { 20 } else { 12 };

    let minf = find(&mdia_atoms, b"minf")?;
    let stbl = find(&inside(moov, minf)?, b"stbl")?;
    let tables = inside(moov, stbl)?;

    let stsz = find(&tables, b"stsz")?;
    let fixed_size = u32_at(moov, stsz.body + 4)?;
    let sample_count = u32_at(moov, stsz.body + 8)?;
    let sizes = if fixed_size == 0 {
        table(sample_count, stsz.body + 12, 4, |at| u32_at(moov, at))?
    } else {
        Vec::new()
    };

    let chunks = if let Some(stco) = find(&tables, b"stco") {
        let count = u32_at(moov, stco.body + 4)?;
        table(count, stco.body + 8, 4, |at| {
            u32_at(moov, at).map(u64::from)
        })?
    } else {
        let co64 = find(&tables, b"co64")?;
        let count = u32_at(moov, co64.body + 4)?;
        table(count, co64.body + 8, 8, |at| u64_at(moov, at))?
    };

    let stsc = find(&tables, b"stsc")?;
    let count = u32_at(moov, stsc.body + 4)?;
    let runs = table(count, stsc.body + 8, 12, |at| {
        Some((u32_at(moov, at)?, u32_at(moov, at + 4)?))
    })?;

    let stts = find(&tables, b"stts")?;
    let count = u32_at(moov, stts.body + 4)?;
    let durations = table(count, stts.body + 8, 8, |at| {
        Some((u32_at(moov, at)?, u32_at(moov, at + 4)?))
    })?;

    Some(Track {
        timescale: u32_at(moov, timescale_at)?,
        fixed_size,
        sizes,
        sample_count,
        chunks,
        runs,
        durations,
    })
}

/// How much of a track lies past the end of the file, in seconds.
fn seconds_missing(track: &Track, file_len: u64) -> f64 {
    let mut ticks = track
        .durations
        .iter()
        .flat_map(|&(samples, ticks)| repeat_n(ticks, samples as usize));
    let mut sample = 0usize;
    let mut missing = 0u64;
    for (index, &chunk) in track.chunks.iter().enumerate() {
        let number = index as u32 + 1;
        let per_chunk = track
            .runs
            .iter()
            .rev()
            .find(|run| run.0 <= number)
            .map_or(0, |run| run.1);
        let mut end = chunk;
        for _ in 0..per_chunk {
            if sample >= track.sample_count as usize {
                break;
            }
            let size = track.sizes.get(sample).copied().unwrap_or(track.fixed_size);
            end += u64::from(size);
            let duration = ticks.next().unwrap_or(0);
            if end > file_len {
                missing += u64::from(duration);
            }
            sample += 1;
        }
    }
    missing as f64 / f64::from(track.timescale.max(1))
}

pub fn check(path: &Path) -> io::Result<Vec<Problem>> {
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let Some((moov, _)) = read_moov(&mut file)? else {
        return Ok(vec![Problem::NoAudio]);
    };
    let tracks: Vec<Track> = children(&moov, 0, moov.len())
        .and_then(|top| inside(&moov, *top.first()?))
        .unwrap_or_default()
        .into_iter()
        .filter(|atom| &atom.kind == b"trak")
        .filter_map(|trak| audio_track(&moov, trak))
        .collect();
    if tracks.is_empty() {
        return Ok(vec![Problem::NoAudio]);
    }
    let worst = tracks
        .iter()
        .map(|track| seconds_missing(track, file_len))
        .fold(0.0, f64::max);
    Ok(if worst > 0.0 {
        vec![Problem::EndsEarly { seconds: worst }]
    } else {
        Vec::new()
    })
}

/// What codec a track in `trak` uses, if it's audio.
fn audio_codec(moov: &[u8], trak: Atom) -> Option<[u8; 4]> {
    let entry = audio_entry(moov, trak)?;
    entry.get(4..8)?.try_into().ok()
}

/// The first sample entry of a track in `trak`, if it's audio: its size, its format, and what it
/// says of the audio.
fn audio_entry(moov: &[u8], trak: Atom) -> Option<&[u8]> {
    let mdia = find(&inside(moov, trak)?, b"mdia")?;
    let mdia_atoms = inside(moov, mdia)?;
    let hdlr = find(&mdia_atoms, b"hdlr")?;
    if moov.get(hdlr.body + 8..hdlr.body + 12)? != b"soun" {
        return None;
    }
    let minf = find(&mdia_atoms, b"minf")?;
    let stbl = find(&inside(moov, minf)?, b"stbl")?;
    let stsd = find(&inside(moov, stbl)?, b"stsd")?;
    // Version and flags, and the entry count, before the first entry.
    let start = stsd.body + 8;
    let len = u32_at(moov, start)? as usize;
    moov.get(start..start + len.max(8))
}

/// The sample rate, channels and bits of a file's first audio track, if it's ALAC, or None if it
/// isn't, and how many frames it holds, if its tables say so plainly. The format is read from its
/// magic cookie, the `alac` box in its sample entry, which holds the true rate where the entry's
/// own 16-bit field can't hold 96 kHz, and the true bits where the entry may say 16 of a 24-bit
/// file.
pub fn alac_format(path: &Path) -> io::Result<Option<Alac>> {
    let mut file = File::open(path)?;
    let Some((moov, _)) = read_moov(&mut file)? else {
        return Ok(None);
    };
    let trak = children(&moov, 0, moov.len())
        .and_then(|top| inside(&moov, *top.first()?))
        .unwrap_or_default()
        .into_iter()
        .filter(|atom| &atom.kind == b"trak")
        .find(|&trak| audio_entry(&moov, trak).is_some());
    let Some(trak) = trak else {
        return Ok(None);
    };
    let Some(format) = audio_entry(&moov, trak).and_then(cookie_format) else {
        return Ok(None);
    };
    let (rate, channels, bits) = format;
    Ok(Some(Alac {
        rate,
        channels,
        bits,
        frames: frames_of(&moov, trak, rate),
    }))
}

/// What an ALAC file's first audio track is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Alac {
    pub rate: u32,
    pub channels: u32,
    pub bits: u32,
    /// Its length in frames, where its tables say plainly.
    pub frames: Option<u64>,
}

/// How many frames at `rate` an audio track in `trak` holds: every sample's duration in `stts`,
/// which a decoder gives whole. An edit list (`elst`) can play a track from elsewhere, or less of
/// it, so with one the length is only said when it plays the whole track from its start, as
/// FFmpeg's own does; and a timescale that isn't the rate has to give a whole number of frames.
/// A fragmented file, which has an `mvex`, lists samples in each fragment (`moof`) that `stts`
/// doesn't count, often all of them, so its length isn't said.
fn frames_of(moov: &[u8], trak: Atom, rate: u32) -> Option<u64> {
    {
        let top = *children(moov, 0, moov.len())?.first()?;
        if find(&inside(moov, top)?, b"mvex").is_some() {
            return None;
        }
        let track = audio_track(moov, trak)?;
        let ticks: u64 = track
            .durations
            .iter()
            .map(|&(count, each)| u64::from(count) * u64::from(each))
            .sum();
        let timescale = u64::from(track.timescale);
        if ticks == 0 || timescale == 0 || !(ticks * u64::from(rate)).is_multiple_of(timescale) {
            return None;
        }
        if let Some(edits) = edits(moov, trak) {
            let movie = movie_timescale(moov)?;
            let [(duration, start, speed)] = edits[..] else {
                return None;
            };
            // The edit's length is in the movie's timescale, rounded, so it covers the whole track
            // if it's within a tick of it.
            let covered = (u128::from(duration) + 1) * u128::from(timescale)
                >= u128::from(ticks) * u128::from(movie);
            if start != 0 || speed != 0x0001_0000 || !covered {
                return None;
            }
        }
        Some(ticks * u64::from(rate) / timescale)
    }
}

/// A track's edit list, as (duration, media time, rate), or None if it has none.
fn edits(moov: &[u8], trak: Atom) -> Option<Vec<(u64, i64, u32)>> {
    let edts = find(&inside(moov, trak)?, b"edts")?;
    let elst = find(&inside(moov, edts)?, b"elst")?;
    let long = *moov.get(elst.body)? == 1;
    let count = u32_at(moov, elst.body + 4)?;
    let width = if long { 20 } else { 12 };
    // A list that can't be read is one that can't be trusted to play the whole track.
    table(count, elst.body + 8, width, |at| {
        Some(if long {
            (
                u64_at(moov, at)?,
                u64_at(moov, at + 8)? as i64,
                u32_at(moov, at + 16)?,
            )
        } else {
            (
                u64::from(u32_at(moov, at)?),
                i64::from(u32_at(moov, at + 4)? as i32),
                u32_at(moov, at + 8)?,
            )
        })
    })
    .or(Some(vec![(0, -1, 0)]))
}

/// The movie's timescale, from `mvhd`.
fn movie_timescale(moov: &[u8]) -> Option<u64> {
    let top = children(moov, 0, moov.len())?;
    let mvhd = find(&inside(moov, *top.first()?)?, b"mvhd")?;
    let at = mvhd.body + if moov.get(mvhd.body)? == &1 { 20 } else { 12 };
    u32_at(moov, at).map(u64::from).filter(|&scale| scale != 0)
}

/// What an ALAC sample entry's cookie says: the box is 36 bytes, `alac`, its version and flags,
/// then ALACSpecificConfig, whose bits are its 6th byte, channels its 10th and rate its last 4.
fn cookie_format(entry: &[u8]) -> Option<(u32, u32, u32)> {
    if entry.get(4..8)? != b"alac" {
        return None;
    }
    // After the entry's own fields, which run 28 bytes past its header in every version.
    let cookie = (36..entry.len().saturating_sub(35))
        .find(|&at| u32_at(entry, at) == Some(36) && &entry[at + 4..at + 8] == b"alac")?;
    let config = &entry[cookie + 12..cookie + 36];
    let bits = u32::from(config[5]);
    let channels = u32::from(config[9]);
    let rate = u32_at(config, 20)?;
    Some((rate, channels, bits))
}

/// True if the first audio track is ALAC, as most lossless M4As are. The extension can't
/// say, and a file this can't read just isn't judged as lossless.
pub fn is_lossless(path: &Path) -> io::Result<bool> {
    let mut file = File::open(path)?;
    let Some((moov, _)) = read_moov(&mut file)? else {
        return Ok(false);
    };
    let codec = children(&moov, 0, moov.len())
        .and_then(|top| inside(&moov, *top.first()?))
        .unwrap_or_default()
        .into_iter()
        .filter(|atom| &atom.kind == b"trak")
        .find_map(|trak| audio_codec(&moov, trak));
    Ok(codec == Some(*b"alac"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    const SAMPLE_LEN: u32 = 100;
    const SAMPLES: u32 = 50;
    const RATE: u32 = 44100;
    const TICKS: u32 = 4096;

    fn atom(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
        let len = 8 + parts.iter().map(|part| part.len()).sum::<usize>();
        let mut out = (len as u32).to_be_bytes().to_vec();
        out.extend_from_slice(kind);
        for part in parts {
            out.extend_from_slice(part);
        }
        out
    }

    fn words(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_be_bytes())
            .collect()
    }

    fn track_with_codec(handler: &[u8; 4], codec: &[u8; 4]) -> Vec<u8> {
        let hdlr = atom(b"hdlr", &[&[0; 8], handler, &[0; 13]]);
        let stsd = atom(b"stsd", &[&words(&[0, 1, 36]), codec, &[0; 28]]);
        let stbl = atom(b"stbl", &[&stsd]);
        let minf = atom(b"minf", &[&stbl]);
        let mdia = atom(b"mdia", &[&hdlr, &minf]);
        atom(b"trak", &[&mdia])
    }

    fn is_lossless_with(tracks: &[&[u8]], name: &str) -> bool {
        let moov = atom(b"moov", tracks);
        let data = [atom(b"ftyp", &[b"M4A "]), moov].concat();
        let path =
            std::env::temp_dir().join(format!("draudio-codec-{}-{name}.m4a", std::process::id()));
        fs::write(&path, data).unwrap();
        let lossless = is_lossless(&path).unwrap();
        fs::remove_file(path).unwrap();
        lossless
    }

    #[test]
    fn alac_is_lossless_and_aac_is_not() {
        let alac = track_with_codec(b"soun", b"alac");
        let aac = track_with_codec(b"soun", b"mp4a");
        assert!(is_lossless_with(&[&alac], "alac"));
        assert!(!is_lossless_with(&[&aac], "aac"));
    }

    #[test]
    fn a_video_track_comes_second_to_the_audio() {
        let video = track_with_codec(b"vide", b"alac");
        let aac = track_with_codec(b"soun", b"mp4a");
        assert!(!is_lossless_with(&[&video, &aac], "video"));
    }

    /// An ALAC sample entry with its cookie, as FFmpeg and Apple write it.
    fn alac_entry(rate: u32, channels: u8, bits: u8) -> Vec<u8> {
        let mut config = vec![0u8; 24];
        config[..4].copy_from_slice(&4096u32.to_be_bytes());
        config[5] = bits;
        config[9] = channels;
        config[20..].copy_from_slice(&rate.to_be_bytes());
        let cookie = atom(b"alac", &[&[0; 4], &config]);
        // The entry's own fields: its 16-bit rate can't hold 96 kHz, and some say 16 bits of all.
        let mut fields = vec![0u8; 28];
        fields[7] = 1;
        fields[17] = channels;
        fields[19] = 16;
        fields[24..26].copy_from_slice(&((rate.min(65535)) as u16).to_be_bytes());
        atom(b"alac", &[&fields, &cookie])
    }

    fn alac_track(entry: &[u8]) -> Vec<u8> {
        let hdlr = atom(b"hdlr", &[&[0; 8], b"soun", &[0; 13]]);
        let stsd = atom(b"stsd", &[&words(&[0, 1]), entry]);
        let stbl = atom(b"stbl", &[&stsd]);
        let minf = atom(b"minf", &[&stbl]);
        let mdia = atom(b"mdia", &[&hdlr, &minf]);
        atom(b"trak", &[&mdia])
    }

    fn alac_of(tracks: &[&[u8]], name: &str) -> Option<Alac> {
        let moov = atom(b"moov", tracks);
        let data = [atom(b"ftyp", &[b"M4A "]), moov].concat();
        let path =
            std::env::temp_dir().join(format!("draudio-alac-{}-{name}.m4a", std::process::id()));
        fs::write(&path, data).unwrap();
        let alac = alac_format(&path).unwrap();
        fs::remove_file(path).unwrap();
        alac
    }

    fn format_of(tracks: &[&[u8]], name: &str) -> Option<(u32, u32, u32)> {
        alac_of(tracks, name).map(|alac| (alac.rate, alac.channels, alac.bits))
    }

    /// An ALAC track at `rate` whose media timescale is `timescale`, with `stts` runs, and an edit
    /// list if `edit` is given, in a movie whose timescale is `movie`.
    fn timed_alac(
        rate: u32,
        timescale: u32,
        runs: &[(u32, u32)],
        movie: u32,
        edit: Option<(u32, i32, u32)>,
    ) -> Vec<u8> {
        let mvhd = atom(b"mvhd", &[&words(&[0, 0, 0, movie, 0])]);
        let mdhd = atom(b"mdhd", &[&words(&[0, 0, 0, timescale, 0, 0])]);
        let hdlr = atom(b"hdlr", &[&[0; 8], b"soun", &[0; 13]]);
        let stsd = atom(b"stsd", &[&words(&[0, 1]), &alac_entry(rate, 2, 16)]);
        let flat: Vec<u32> = runs
            .iter()
            .flat_map(|&(count, each)| [count, each])
            .collect();
        let stts = atom(b"stts", &[&words(&[0, runs.len() as u32]), &words(&flat)]);
        // Every sample a byte, all in one chunk: only `stts` says how long it is.
        let samples = runs.iter().map(|&(count, _)| count).sum();
        let stsz = atom(b"stsz", &[&words(&[0, 1, samples])]);
        let stco = atom(b"stco", &[&words(&[0, 1, 0])]);
        let stsc = atom(b"stsc", &[&words(&[0, 1, 1, samples, 1])]);
        let stbl = atom(b"stbl", &[&stsd, &stsz, &stco, &stsc, &stts]);
        let minf = atom(b"minf", &[&stbl]);
        let mdia = atom(b"mdia", &[&mdhd, &hdlr, &minf]);
        let trak = match edit {
            Some((duration, start, speed)) => {
                let elst = atom(b"elst", &[&words(&[0, 1, duration, start as u32, speed])]);
                atom(b"trak", &[&atom(b"edts", &[&elst]), &mdia])
            }
            None => atom(b"trak", &[&mdia]),
        };
        [mvhd, trak].concat()
    }

    #[test]
    fn an_alac_files_length_comes_from_its_sample_table() {
        let frames = |name, rate, timescale, movie, edit| {
            let moov = timed_alac(rate, timescale, &[(35, 4096), (1, 1516)], movie, edit);
            alac_of(&[&moov], name).unwrap().frames
        };
        let whole = 35 * 4096 + 1516;
        assert_eq!(frames("plain", 44_100, 44_100, 44_100, None), Some(whole));
        // FFmpeg's own: one edit, the whole track from its start.
        let all = Some((whole as u32, 0, 0x0001_0000));
        assert_eq!(frames("ffmpeg", 44_100, 44_100, 44_100, all), Some(whole));
        // An edit in milliseconds, rounded down, still covers the whole track.
        let ms = Some(((whole * 1000 / 44_100) as u32, 0, 0x0001_0000));
        assert_eq!(frames("rounded", 44_100, 44_100, 1000, ms), Some(whole));
        // A timescale twice the rate gives half as many frames.
        assert_eq!(
            frames("double", 22_050, 44_100, 44_100, None),
            Some(whole / 2)
        );
        // One that leaves part of a frame, an edit from elsewhere, a shorter one, or at another
        // speed, says nothing.
        let odd = timed_alac(44_100, 48_000, &[(1, 1000)], 48_000, None);
        assert_eq!(alac_of(&[&odd], "odd").unwrap().frames, None);
        let later = Some((whole as u32, 2112, 0x0001_0000));
        assert_eq!(frames("later", 44_100, 44_100, 44_100, later), None);
        let shorter = Some((whole as u32 - 4096, 0, 0x0001_0000));
        assert_eq!(frames("shorter", 44_100, 44_100, 44_100, shorter), None);
        let faster = Some((whole as u32, 0, 0x0002_0000));
        assert_eq!(frames("faster", 44_100, 44_100, 44_100, faster), None);
        // A fragmented file's samples are in its fragments, all of them or the rest of them.
        let empty = timed_alac(44_100, 44_100, &[], 44_100, None);
        assert_eq!(alac_of(&[&empty], "empty").unwrap().frames, None);
        let first = timed_alac(44_100, 44_100, &[(35, 4096)], 44_100, None);
        let mvex = atom(b"mvex", &[]);
        assert_eq!(alac_of(&[&first, &mvex], "first").unwrap().frames, None);
    }

    #[test]
    fn an_alac_files_format_comes_from_its_cookie() {
        let hi_res = alac_track(&alac_entry(96_000, 2, 24));
        assert_eq!(format_of(&[&hi_res], "hi-res"), Some((96_000, 2, 24)));
        let cd = alac_track(&alac_entry(44_100, 2, 16));
        assert_eq!(format_of(&[&cd], "cd"), Some((44_100, 2, 16)));
        let aac = track_with_codec(b"soun", b"mp4a");
        assert_eq!(format_of(&[&aac], "aac"), None);
        // An ALAC entry with no cookie says nothing to be trusted.
        assert_eq!(
            format_of(&[&track_with_codec(b"soun", b"alac")], "bare"),
            None
        );
    }

    #[test]
    fn a_file_with_no_tracks_is_not_judged() {
        assert!(!is_lossless_with(&[], "empty"));
    }

    fn sound_track(handler: &[u8; 4], audio_at: u32) -> Vec<u8> {
        let mdhd = atom(b"mdhd", &[&words(&[0, 0, 0, RATE, 0, 0])]);
        let hdlr = atom(b"hdlr", &[&[0; 8], handler, &[0; 13]]);
        let sizes = vec![SAMPLE_LEN; SAMPLES as usize];
        let stsz = atom(b"stsz", &[&words(&[0, 0, SAMPLES]), &words(&sizes)]);
        // Ten samples in each of five chunks, one after the other.
        let stco = atom(
            b"stco",
            &[
                &words(&[0, 5]),
                &words(&(0..5).map(|i| audio_at + i * 1000).collect::<Vec<_>>()),
            ],
        );
        let stsc = atom(b"stsc", &[&words(&[0, 1, 1, 10, 1])]);
        let stts = atom(b"stts", &[&words(&[0, 1, SAMPLES, TICKS])]);
        let stbl = atom(b"stbl", &[&stsz, &stco, &stsc, &stts]);
        let minf = atom(b"minf", &[&stbl]);
        let mdia = atom(b"mdia", &[&mdhd, &hdlr, &minf]);
        atom(b"trak", &[&mdia])
    }

    fn file(handler: &[u8; 4]) -> Vec<u8> {
        let ftyp = atom(b"ftyp", &[b"M4A "]);
        let len = atom(b"moov", &[&sound_track(handler, 0)]).len();
        let audio_at = (ftyp.len() + len + 8) as u32;
        let moov = atom(b"moov", &[&sound_track(handler, audio_at)]);
        [ftyp, moov, atom(b"mdat", &[&vec![7; 5000]])].concat()
    }

    fn checked(data: &[u8], name: &str) -> Vec<Problem> {
        let path =
            std::env::temp_dir().join(format!("draudio-health-{}-{name}.m4a", std::process::id()));
        fs::write(&path, data).unwrap();
        let problems = check(&path).unwrap();
        fs::remove_file(path).unwrap();
        problems
    }

    #[test]
    fn whole_audio_has_no_problems() {
        assert_eq!(checked(&file(b"soun"), "whole"), []);
    }

    #[test]
    fn a_file_cut_short_ends_early() {
        let mut data = file(b"soun");
        data.truncate(data.len() - 2500);
        let [Problem::EndsEarly { seconds }] = checked(&data, "cut")[..] else {
            panic!();
        };
        // The last chunk and a half... the third of five is whole up to byte 2500 of the audio.
        let expected = 25.0 * f64::from(TICKS) / f64::from(RATE);
        assert!((seconds - expected).abs() < 0.2, "{seconds}");
    }

    #[test]
    fn a_few_bytes_gone_is_one_sample() {
        let mut data = file(b"soun");
        // Audio runs past the last sample, so cut right into that sample.
        let end = data.len() - 5000 + 4000 + 1000;
        data.truncate(end - 1100);
        assert!(matches!(
            checked(&data, "few")[..],
            [Problem::EndsEarly { .. }]
        ));
    }

    #[test]
    fn no_sound_track_means_no_audio() {
        assert_eq!(checked(&file(b"vide"), "video"), [Problem::NoAudio]);
    }

    #[test]
    fn something_that_isnt_mp4_has_no_audio() {
        assert_eq!(
            checked(b"not an mp4 file at all", "junk"),
            [Problem::NoAudio]
        );
        assert_eq!(checked(b"", "empty"), [Problem::NoAudio]);
    }
}
