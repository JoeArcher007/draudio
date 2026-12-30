//! A file's audio as rippers count it: the CRC-32 of its samples, and its AccurateRip checksums.
//!
//! Both are over CD audio, 16-bit stereo at 44.1 kHz, as little-endian bytes: a frame is 4 bytes,
//! the left sample then the right. EAC can leave samples of zero out of its CRC ("Null samples
//! used in CRC calculations: No"), so that variant is kept too.
//!
//! AccurateRip multiplies each frame, read as a 32-bit number, by its position in the track,
//! counting from 1, and adds them up: v1 keeps the low 32 bits of each product, v2 adds the high
//! 32 bits as well. It leaves out the first 5 sectors but one frame of a disc's first track, and
//! the last 5 sectors of its last, which drives can't all read. A file can't say where on its disc
//! it was, so all four cases are worked out, and a log's checksum can match any of them.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use super::{AccurateRip, FRAMES_PER_SECTOR};
use crate::health::{self, Decoders};

/// Frames AccurateRip leaves out at the start of a disc, plus one, and at its end.
const SKIPPED_FIRST: u64 = 5 * FRAMES_PER_SECTOR - 1;
const SKIPPED_LAST: usize = 5 * FRAMES_PER_SECTOR as usize;

/// What a file's audio comes to.
#[derive(Clone)]
pub struct Fingerprint {
    /// Frames: one sample for each channel.
    pub frames: u64,
    /// Over every sample, and over only those that aren't zero.
    all: crc32fast::Hasher,
    nonzero: crc32fast::Hasher,
    /// AccurateRip's v1 and v2 for a track in the middle of a disc, the first, the last, and the
    /// only one.
    pub accuraterip: [(u32, u32); 4],
}

impl Fingerprint {
    pub fn crc(&self) -> u32 {
        self.all.clone().finalize()
    }

    pub fn crc_skip_zero(&self) -> u32 {
        self.nonzero.clone().finalize()
    }

    /// True if a log's CRC is this audio's, counted either way.
    pub fn has_crc(&self, crc: u32) -> bool {
        self.crc() == crc || self.crc_skip_zero() == crc
    }

    /// True if a log's AccurateRip checksum is this audio's, wherever on its disc it was.
    pub fn has_accuraterip(&self, claim: &AccurateRip) -> bool {
        self.accuraterip.iter().any(|&(v1, v2)| {
            claim.v1.is_some_and(|crc| crc == v1) || claim.v2.is_some_and(|crc| crc == v2)
        })
    }

    /// The CRCs of these files played one after another, both ways, as a disc image's.
    pub fn joined(files: &[&Fingerprint]) -> (u32, u32) {
        Fingerprint::joined_after_silence(0, files)
    }

    /// The same, after `frames` of silence that no file holds: the pregap before track 1, which
    /// an image starts with and its CRC counts, but which a split can leave out.
    pub fn joined_after_silence(frames: u64, files: &[&Fingerprint]) -> (u32, u32) {
        let mut stretches = vec![Stretch::Silence(frames)];
        stretches.extend(files.iter().map(|&file| Stretch::Audio(file)));
        Fingerprint::played(&stretches)
    }

    /// The CRCs of `stretches` played one after another, both ways, as a disc image's.
    pub fn played(stretches: &[Stretch]) -> (u32, u32) {
        let mut all = crc32fast::Hasher::new();
        let mut nonzero = crc32fast::Hasher::new();
        for stretch in stretches {
            match stretch {
                Stretch::Audio(file) => {
                    all.combine(&file.all);
                    nonzero.combine(&file.nonzero);
                }
                Stretch::Silence(frames) => all.combine(&silence(*frames)),
            }
        }
        (all.finalize(), nonzero.finalize())
    }
}

/// A stretch of a disc as its image plays it: a file's audio, or silence no file holds, like a
/// pregap a split left out or a silent track nobody kept.
#[derive(Clone, Copy)]
pub enum Stretch<'a> {
    Audio(&'a Fingerprint),
    Silence(u64),
}

/// The CRC of `frames` of silence, every sample counted.
pub fn silence_crc(frames: u64) -> u32 {
    silence(frames).finalize()
}

/// The CRC of `frames` of silence, left open to go on with. It's put together by doubling, as
/// zeros twice as long are the same zeros twice over, which a CRC combines without reading them:
/// a few dozen steps for any length, where reading them would take a track's worth of bytes.
pub(crate) fn silence(frames: u64) -> crc32fast::Hasher {
    let mut hasher = crc32fast::Hasher::new();
    let mut zeros = crc32fast::Hasher::new();
    zeros.update(&[0; 4]);
    let mut left = frames;
    while left > 0 {
        if left & 1 == 1 {
            hasher.combine(&zeros);
        }
        let twice = zeros.clone();
        zeros.combine(&twice);
        left >>= 1;
    }
    hasher
}

/// Adds up a stream of samples, a piece at a time.
pub(crate) struct Counter {
    frames: u64,
    all: crc32fast::Hasher,
    nonzero: crc32fast::Hasher,
    sums: (u32, u32),
    head: (u32, u32),
    /// What the last frames added, to take off for a last track.
    tail: Vec<(u32, u32)>,
    /// Bytes of a frame cut off by the end of a read.
    pending: Vec<u8>,
    kept: Vec<u8>,
}

impl Counter {
    pub(crate) fn new() -> Counter {
        Counter {
            frames: 0,
            all: crc32fast::Hasher::new(),
            nonzero: crc32fast::Hasher::new(),
            sums: (0, 0),
            head: (0, 0),
            tail: vec![(0, 0); SKIPPED_LAST],
            pending: Vec::new(),
            kept: Vec::new(),
        }
    }

    pub(crate) fn add(&mut self, bytes: &[u8]) {
        let mut bytes = bytes;
        let joined;
        if !self.pending.is_empty() {
            let need = 4 - self.pending.len();
            if bytes.len() < need {
                self.pending.extend_from_slice(bytes);
                return;
            }
            self.pending.extend_from_slice(&bytes[..need]);
            joined = std::mem::take(&mut self.pending);
            self.frames_of(&joined);
            bytes = &bytes[need..];
        }
        let whole = bytes.len() / 4 * 4;
        self.frames_of(&bytes[..whole]);
        self.pending.extend_from_slice(&bytes[whole..]);
    }

    fn frames_of(&mut self, bytes: &[u8]) {
        self.all.update(bytes);
        self.kept.clear();
        for sample in bytes.as_chunks::<2>().0 {
            if *sample != [0, 0] {
                self.kept.extend_from_slice(sample);
            }
        }
        self.nonzero.update(&self.kept);
        for frame in bytes.as_chunks::<4>().0 {
            self.frames += 1;
            let value = u32::from_le_bytes(*frame);
            let product = u64::from(value) * self.frames;
            let low = product as u32;
            let added = (low, low.wrapping_add((product >> 32) as u32));
            self.sums = plus(self.sums, added);
            if self.frames < SKIPPED_FIRST + 1 {
                self.head = plus(self.head, added);
            }
            self.tail[(self.frames % SKIPPED_LAST as u64) as usize] = added;
        }
    }

    pub(crate) fn finish(self) -> Result<Fingerprint, String> {
        if !self.pending.is_empty() {
            return Err("its audio ends partway through a frame".to_string());
        }
        let tail = self
            .tail
            .iter()
            .fold((0, 0), |sum, &added| plus(sum, added));
        let middle = self.sums;
        let first = minus(middle, self.head);
        let last = minus(middle, tail);
        Ok(Fingerprint {
            frames: self.frames,
            all: self.all,
            nonzero: self.nonzero,
            accuraterip: [middle, first, last, minus(first, tail)],
        })
    }
}

fn plus(a: (u32, u32), b: (u32, u32)) -> (u32, u32) {
    (a.0.wrapping_add(b.0), a.1.wrapping_add(b.1))
}

fn minus(a: (u32, u32), b: (u32, u32)) -> (u32, u32) {
    (a.0.wrapping_sub(b.0), a.1.wrapping_sub(b.1))
}

/// Why a file has no fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotCompared {
    pub why: String,
    /// True if it couldn't be read or decoded whole, rather than being a kind of file a rip can't
    /// be, like a lossy copy.
    pub broken: bool,
}

impl NotCompared {
    fn kind(why: impl Into<String>) -> NotCompared {
        NotCompared {
            why: why.into(),
            broken: false,
        }
    }

    fn broken(why: impl Into<String>) -> NotCompared {
        NotCompared {
            why: why.into(),
            broken: true,
        }
    }
}

/// A file's fingerprint, or why it can't have one: it isn't CD audio, or isn't lossless, or its
/// format isn't one rips come in, or it's damaged. FLAC goes through the reference decoder, WAV
/// is read as it is, and ALAC, AIFF, WavPack, Monkey's Audio and TAK go through FFmpeg.
pub fn fingerprint(path: &Path, decoders: &Decoders) -> Result<Fingerprint, NotCompared> {
    let extension = path
        .extension()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .to_string_lossy()
        .into_owned();
    match extension.as_str() {
        "flac" => {
            let Some(flac) = &decoders.flac else {
                return Err(NotCompared::kind(
                    "flac can't be run, so it can't be decoded",
                ));
            };
            flac_file(path, flac)
        }
        "wav" => wav_file(path),
        "m4a" | "mp4" => match crate::health::alac_format(path) {
            Ok(Some(_)) => decoded(path, decoders),
            Ok(None) => Err(lossy()),
            Err(error) => Err(NotCompared::broken(format!("it can't be read: {error}"))),
        },
        "aif" | "aiff" | "aifc" | "wv" | "ape" | "tak" => decoded(path, decoders),
        "mp3" | "mp2" | "ogg" | "oga" | "opus" | "spx" | "mpc" | "wma" => Err(lossy()),
        _ => Err(NotCompared::kind("its format can't be compared yet")),
    }
}

/// True if `path` is a kind of file only FFmpeg decodes here: ALAC, AIFF, WavPack, Monkey's
/// Audio or TAK.
pub fn needs_ffmpeg(path: &Path) -> bool {
    let extension = path
        .extension()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .to_string_lossy()
        .into_owned();
    match extension.as_str() {
        "aif" | "aiff" | "aifc" | "wv" | "ape" | "tak" => true,
        "m4a" | "mp4" => matches!(crate::health::alac_format(path), Ok(Some(_))),
        _ => false,
    }
}

fn lossy() -> NotCompared {
    NotCompared::kind("it's lossy, so it can't be the audio that was ripped")
}

/// ALAC, AIFF, WavPack, Monkey's Audio and TAK, decoded strictly, as `draudio compare` and CUE
/// Medic decode them, and held to the length the header gives, where it gives one.
fn decoded(path: &Path, decoders: &Decoders) -> Result<Fingerprint, NotCompared> {
    let audio = crate::compare::decode::open(path).map_err(|why| {
        if why.contains("lossy") {
            NotCompared::kind(why)
        } else {
            NotCompared::broken(why)
        }
    })?;
    let format = audio.format;
    cd_audio(format.rate, format.channels, format.bits)?;
    let mut samples = audio.samples(decoders).map_err(|why| {
        if why.contains("can't be run") {
            NotCompared::kind(why)
        } else {
            NotCompared::broken(why)
        }
    })?;
    let mut counter = Counter::new();
    let (mut block, mut bytes) = (Vec::new(), Vec::new());
    loop {
        samples
            .next_block(&mut block)
            .map_err(NotCompared::broken)?;
        if block.is_empty() {
            break;
        }
        // Each sample comes with its 16 bits at the top of 32.
        bytes.clear();
        bytes.extend(
            block
                .iter()
                .flat_map(|&sample| ((sample >> 16) as i16).to_le_bytes()),
        );
        counter.add(&bytes);
    }
    samples
        .finish()
        .map_err(|why| NotCompared::broken(format!("it doesn't decode whole: {why}")))?;
    counter.finish().map_err(NotCompared::broken)
}

/// Skips an ID3v2 tag, which some taggers put before a FLAC's `fLaC`.
fn after_id3(file: &mut File) -> io::Result<u64> {
    let mut header = [0u8; 10];
    file.read_exact(&mut header)?;
    if &header[..3] != b"ID3" {
        return Ok(0);
    }
    let size = header[6..10]
        .iter()
        .fold(0u64, |size, &byte| (size << 7) | u64::from(byte & 0x7f));
    let footer = if header[5] & 0x10 != 0 { 10 } else { 0 };
    Ok(10 + size + footer)
}

/// Sample rate, channels, bits and frames from a FLAC's STREAMINFO, which comes first. The frames
/// are 0 if it doesn't say.
fn flac_format(path: &Path) -> io::Result<Option<(u32, u32, u32, u64)>> {
    let mut file = File::open(path)?;
    let start = after_id3(&mut file)?;
    file.seek(SeekFrom::Start(start))?;
    let mut head = [0u8; 8 + 18];
    file.read_exact(&mut head)?;
    if &head[..4] != b"fLaC" || head[4] & 0x7f != 0 {
        return Ok(None);
    }
    let packed = u64::from_be_bytes(head[18..26].try_into().expect("8 bytes"));
    let rate = (packed >> 44) as u32;
    let channels = ((packed >> 41) & 0x7) as u32 + 1;
    let bits = ((packed >> 36) & 0x1f) as u32 + 1;
    Ok(Some((rate, channels, bits, packed & 0xf_ffff_ffff)))
}

fn cd_audio(rate: u32, channels: u32, bits: u32) -> Result<(), NotCompared> {
    if (rate, channels, bits) == (44_100, 2, 16) {
        Ok(())
    } else {
        Err(NotCompared::kind(format!(
            "it's {bits}-bit audio at {} kHz in {channels} channels, not a CD's",
            f64::from(rate) / 1000.0
        )))
    }
}

fn flac_file(path: &Path, flac: &str) -> Result<Fingerprint, NotCompared> {
    let error = |error: io::Error| NotCompared::broken(format!("it can't be read: {error}"));
    let (rate, channels, bits, total) = flac_format(path)
        .map_err(error)?
        .ok_or_else(|| NotCompared::broken("it isn't a FLAC file inside"))?;
    cd_audio(rate, channels, bits)?;
    // From stdin, so that no name can be taken for an option.
    let mut child = Command::new(flac)
        .args([
            "-d",
            "-c",
            "-s",
            "--force-raw-format",
            "--endian=little",
            "--sign=signed",
            "-",
        ])
        .stdin(File::open(path).map_err(error)?)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(error)?;
    let mut stdout = child.stdout.take().expect("stdout was piped");
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let (counter, messages) = thread::scope(|scope| {
        let messages = scope.spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        let counter = count(&mut stdout);
        (counter, messages.join().unwrap_or_default())
    });
    let status = child.wait().map_err(error)?;
    let counter = counter.map_err(error)?;
    // flac fails a file with something after its audio, like an ID3v1 tag or zeros, once it has
    // decoded every sample: that's no fault in the audio, as `draudio check` and CUE Medic hold.
    if !status.success() && !health::only_junk_after(&messages, total, counter.frames) {
        let message = messages
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("the decoder failed");
        return Err(NotCompared::broken(format!(
            "it doesn't decode whole: {message}"
        )));
    }
    counter.finish().map_err(NotCompared::broken)
}

fn count(reader: &mut impl Read) -> io::Result<Counter> {
    let mut counter = Counter::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) => return Ok(counter),
            Ok(read) => counter.add(&buffer[..read]),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

/// A WAV file's samples, straight from its `data` chunk.
fn wav_file(path: &Path) -> Result<Fingerprint, NotCompared> {
    let error = |error: io::Error| NotCompared::broken(format!("it can't be read: {error}"));
    let mut file = File::open(path).map_err(error)?;
    let mut riff = [0u8; 12];
    file.read_exact(&mut riff).map_err(error)?;
    if &riff[..4] != b"RIFF" || &riff[8..] != b"WAVE" {
        return Err(NotCompared::broken("it isn't a WAV file inside"));
    }
    let mut format = None;
    loop {
        let mut header = [0u8; 8];
        file.read_exact(&mut header)
            .map_err(|_| NotCompared::broken("it has no audio in it"))?;
        let size = u64::from(u32::from_le_bytes(header[4..].try_into().expect("4 bytes")));
        match &header[..4] {
            b"fmt " => {
                let mut body = vec![0u8; size.min(64) as usize];
                file.read_exact(&mut body).map_err(error)?;
                if body.len() < 16 {
                    return Err(NotCompared::broken("its format chunk is too short"));
                }
                let tag = u16::from_le_bytes([body[0], body[1]]);
                let pcm = tag == 1 || (tag == 0xfffe && body.get(24..26) == Some(&[1, 0]));
                if !pcm {
                    return Err(NotCompared::kind("it isn't plain PCM"));
                }
                let channels = u32::from(u16::from_le_bytes([body[2], body[3]]));
                let rate = u32::from_le_bytes(body[4..8].try_into().expect("4 bytes"));
                let bits = u32::from(u16::from_le_bytes([body[14], body[15]]));
                format = Some((rate, channels, bits));
                file.seek(SeekFrom::Current(
                    (size + (size & 1)) as i64 - body.len() as i64,
                ))
                .map_err(error)?;
            }
            b"data" => {
                let (rate, channels, bits) = format
                    .ok_or_else(|| NotCompared::broken("its audio comes before its format"))?;
                cd_audio(rate, channels, bits)?;
                // Some writers leave the size at its largest, meaning to the end.
                let mut audio = (&mut file).take(size);
                return count(&mut audio)
                    .map_err(error)?
                    .finish()
                    .map_err(NotCompared::broken);
            }
            _ => {
                file.seek(SeekFrom::Current((size + (size & 1)) as i64))
                    .map_err(error)?;
            }
        }
    }
}

#[cfg(test)]
pub(super) fn of_samples(bytes: &[u8]) -> Fingerprint {
    let mut counter = Counter::new();
    // In uneven pieces, as a pipe gives them.
    for piece in bytes.chunks(4093) {
        counter.add(piece);
    }
    counter.finish().unwrap()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AccurateRip as its reference code reads, a frame at a time.
    fn reference(bytes: &[u8], first: bool, last: bool) -> (u32, u32) {
        let frames: Vec<u32> = bytes
            .as_chunks::<4>()
            .0
            .iter()
            .map(|frame| u32::from_le_bytes(*frame))
            .collect();
        let from = if first { 2940 } else { 1 };
        let to = if last {
            frames.len() as u64 - 2940
        } else {
            frames.len() as u64
        };
        let (mut v1, mut v2) = (0u32, 0u32);
        for (index, &frame) in frames.iter().enumerate() {
            let position = index as u64 + 1;
            if position >= from && position <= to {
                let product = u64::from(frame) * position;
                v1 = v1.wrapping_add(product as u32);
                v2 = v2
                    .wrapping_add(product as u32)
                    .wrapping_add((product >> 32) as u32);
            }
        }
        (v1, v2)
    }

    fn noise(frames: usize, seed: u64) -> Vec<u8> {
        let mut state = seed;
        (0..frames * 4)
            .map(|index| {
                state = state
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                // Some silence, to tell the two CRCs apart.
                if index % 4000 < 900 {
                    0
                } else {
                    (state >> 56) as u8
                }
            })
            .collect()
    }

    #[test]
    fn works_out_accuraterip_for_every_place_on_a_disc() {
        let bytes = noise(20_000, 7);
        let print = of_samples(&bytes);
        assert_eq!(print.frames, 20_000);
        assert_eq!(print.accuraterip[0], reference(&bytes, false, false));
        assert_eq!(print.accuraterip[1], reference(&bytes, true, false));
        assert_eq!(print.accuraterip[2], reference(&bytes, false, true));
        assert_eq!(print.accuraterip[3], reference(&bytes, true, true));
    }

    #[test]
    fn counts_crcs_both_ways_and_joins_them() {
        let bytes = noise(10_000, 3);
        let print = of_samples(&bytes);
        assert_eq!(print.crc(), crc32fast::hash(&bytes));
        let nonzero: Vec<u8> = bytes
            .as_chunks::<2>()
            .0
            .iter()
            .filter(|sample| **sample != [0, 0])
            .flatten()
            .copied()
            .collect();
        assert_ne!(nonzero.len(), bytes.len());
        assert_eq!(print.crc_skip_zero(), crc32fast::hash(&nonzero));
        assert!(print.has_crc(crc32fast::hash(&bytes)));
        assert!(print.has_crc(crc32fast::hash(&nonzero)));

        let (one, two) = bytes.split_at(4 * 3_000);
        let joined = Fingerprint::joined(&[&of_samples(one), &of_samples(two)]);
        assert_eq!(joined, (print.crc(), print.crc_skip_zero()));
    }

    #[test]
    fn a_claim_matches_by_either_version() {
        let print = of_samples(&noise(9_000, 11));
        let (v1, v2) = print.accuraterip[2];
        let claim = |v1, v2| AccurateRip {
            v1,
            v2,
            ..AccurateRip::default()
        };
        assert!(print.has_accuraterip(&claim(Some(v1), None)));
        assert!(print.has_accuraterip(&claim(None, Some(v2))));
        assert!(!print.has_accuraterip(&claim(Some(v2 ^ 1), Some(v1 ^ 1))));
    }
}
