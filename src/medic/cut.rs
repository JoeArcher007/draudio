//! Cutting: an image's samples, read once from start to end, each range of them going to its own
//! track. Every track's CRC and AccurateRip checksums, and the whole image's CRC, are worked out
//! as the samples go by, and each track is encoded by `flac` as they arrive, so nothing is held in
//! memory and nothing is read twice.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use super::pcm::{self, Format, PADDING, PICTURE, Source, Tools, VORBIS_COMMENT};
use crate::riplog::{Counter, Fingerprint};
use crate::settings::Compression;

/// One file's samples, as a part of the image.
#[derive(Debug, Clone)]
pub struct Piece {
    pub source: Source,
    /// Frames to leave out at its start, because they're already the end of the piece before: a
    /// frame a splitter put in two tracks.
    pub skip: u64,
    /// The frames the plan counted on it giving, if it knew: an image's header, or what a split's
    /// track gave when it was surveyed. Whatever its decoder says, it has to give exactly that.
    pub frames: Option<u64>,
}

/// A track's place in the image, in frames, end excluded. The last track's end is `u64::MAX`
/// when the image's length isn't known until it's read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cut {
    pub start: u64,
    pub end: u64,
}

/// What `flac` makes a track with.
#[derive(Debug, Clone)]
pub struct Encode {
    pub flac: String,
    pub compression: Compression,
    /// Threads `flac` may encode one track with, from 1.5 on: 1 for none of its own.
    pub threads: usize,
    /// Where to write it.
    pub to: PathBuf,
    /// Room to leave for its tags and pictures, which go in after.
    pub room: usize,
}

impl Encode {
    /// `flac` makes a seek table only if it knows how much audio is coming, which a pipe doesn't
    /// say, so it's told.
    fn size(bytes: Option<u64>) -> Option<String> {
        bytes.map(|bytes| format!("--input-size={bytes}"))
    }
}

/// What came of each track, and of the image as a whole.
pub struct Cutting {
    pub tracks: Vec<Track>,
    /// The CRCs of every sample, in order, after any doubled frames were left out.
    pub image: Fingerprint,
    /// Frames before the first track, all zeros, that no track has.
    pub dropped: Option<(u64, Fingerprint)>,
}

pub struct Track {
    pub frames: u64,
    pub print: Fingerprint,
    /// True if every sample is zero.
    pub silent: bool,
    /// Its loudest sample, as a share of full scale.
    pub loudest: f64,
}

/// A track being encoded.
struct Encoder {
    child: Child,
    stdin: Option<ChildStdin>,
    messages: Option<JoinHandle<String>>,
}

impl Encoder {
    fn start(encode: &Encode, format: Format, bytes: Option<u64>) -> Result<Encoder, String> {
        let mut child = Command::new(&encode.flac)
            .arg("-s")
            .args(encode.compression.flags())
            .args((encode.threads > 1).then(|| format!("-j{}", encode.threads)))
            .args([
                "--verify",
                "--force-raw-format",
                "--endian=little",
                "--sign=signed",
            ])
            .arg(format!("--channels={}", format.channels))
            .arg(format!("--bps={}", format.bits))
            .arg(format!("--sample-rate={}", format.rate))
            .arg(format!("--padding={}", encode.room))
            .args(Encode::size(bytes))
            .arg("-o")
            .arg(&encode.to)
            .arg("-")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("{} can't be run: {error}", encode.flac))?;
        let stdin = child.stdin.take();
        let mut stderr = child.stderr.take().expect("stderr was piped");
        let messages = thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Ok(Encoder {
            child,
            stdin,
            messages: Some(messages),
        })
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        let stdin = self.stdin.as_mut().expect("still being written");
        stdin
            .write_all(bytes)
            .map_err(|error| format!("the encoder stopped taking audio: {error}"))
    }

    /// Ends its audio and waits for it, which `--verify` makes prove what it wrote.
    fn finish(mut self) -> Result<(), String> {
        drop(self.stdin.take());
        let status = self
            .child
            .wait()
            .map_err(|error| format!("the encoder failed: {error}"))?;
        let messages = self
            .messages
            .take()
            .and_then(|messages| messages.join().ok())
            .unwrap_or_default();
        if status.success() {
            return Ok(());
        }
        let message = messages
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .unwrap_or("it failed");
        Err(format!("flac couldn't encode it: {message}"))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        drop(self.stdin.take());
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

/// The track being filled.
struct Filling {
    counter: Counter,
    silent: bool,
    /// The loudest sample so far, and the bytes of one the last lot of audio ended partway through.
    loudest: u32,
    partial: Vec<u8>,
    encoder: Option<Encoder>,
}

/// Reads `pieces` in turn as one image and cuts it at `cuts`, which are in order and don't
/// overlap. Frames before the first cut have to be zeros, and are left out. Each track is encoded
/// by `encodes`, one for each cut, or none at all for a dry run.
pub fn cut(
    pieces: &[Piece],
    cuts: &[Cut],
    format: Format,
    tools: &Tools,
    encodes: Option<&[Encode]>,
    stop: &AtomicBool,
) -> Result<Cutting, String> {
    assert!(encodes.is_none_or(|encodes| encodes.len() == cuts.len()));
    let frame = format.frame_bytes();
    let mut image = Counter::new();
    let mut dropped: Option<(u64, Counter)> = None;
    let mut done: Vec<Track> = Vec::new();
    let mut filling: Option<Filling> = None;
    // Where the image is, in bytes.
    let mut at = 0u64;
    let mut buffer = vec![0u8; (1 << 20) / frame as usize * frame as usize];
    for piece in pieces {
        let shown = crate::text::shown(&piece.source.path);
        let mut pcm = piece.source.read(tools)?;
        let mut skip = piece.skip * frame;
        // All this piece gave, to hold it to the length its header says.
        let mut given = 0u64;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err("stopped".to_string());
            }
            let read = pcm::read_full(&mut pcm, &mut buffer)
                .map_err(|error| format!("{shown} can't be read: {error}"))?;
            if read == 0 {
                break;
            }
            given += read as u64;
            let mut data = &buffer[..read];
            if skip > 0 {
                let leave = (skip as usize).min(data.len());
                data = &data[leave..];
                skip -= leave as u64;
            }
            image.add(data);
            while !data.is_empty() {
                let next = done.len();
                let Some(&Cut { start, end }) = cuts.get(next) else {
                    return Err(format!(
                        "the audio runs on past the end of the last track, in {shown}"
                    ));
                };
                let (start, end) = (start * frame, end.saturating_mul(frame));
                if at < start {
                    // Before the first track: has to be silence, which no track gets.
                    let take = (start - at).min(data.len() as u64) as usize;
                    if data[..take].iter().any(|&byte| byte != 0) {
                        return Err(
                            "there's audio before the first track that no track has".to_string()
                        );
                    }
                    let (bytes, counter) = dropped.get_or_insert_with(|| (0, Counter::new()));
                    *bytes += take as u64;
                    counter.add(&data[..take]);
                    at += take as u64;
                    data = &data[take..];
                    continue;
                }
                let track = match filling.as_mut() {
                    Some(track) => track,
                    None => {
                        let encoder = match encodes {
                            Some(encodes) => {
                                let bytes = (end != u64::MAX).then(|| end - start);
                                Some(Encoder::start(&encodes[next], format, bytes)?)
                            }
                            None => None,
                        };
                        filling.insert(Filling {
                            counter: Counter::new(),
                            silent: true,
                            loudest: 0,
                            partial: Vec::new(),
                            encoder,
                        })
                    }
                };
                let take = (end - at).min(data.len() as u64) as usize;
                let bytes = &data[..take];
                track.counter.add(bytes);
                track.silent &= bytes.iter().all(|&byte| byte == 0);
                let width = format.bits.div_ceil(8) as usize;
                track.loudest = track.loudest.max(loudest(&mut track.partial, bytes, width));
                if let Some(encoder) = track.encoder.as_mut() {
                    encoder.write(bytes)?;
                }
                at += take as u64;
                data = &data[take..];
                if at == end {
                    let track = filling.take().expect("filling");
                    done.push(finish(track, start, end, format)?);
                }
            }
        }
        if skip > 0 {
            return Err(format!(
                "{shown} is shorter than the frames to leave out of it"
            ));
        }
        pcm.finish().map_err(|why| format!("{shown}: {why}"))?;
        // Where every file after this one starts in the image was worked out from this length,
        // so a decoder that gave more or less, however it ended, cuts nothing.
        if let Some(frames) = piece.frames
            && given != frames * frame
        {
            return Err(format!(
                "{shown} decodes to {} frames, not the {frames} it was planned by",
                given as f64 / frame as f64
            ));
        }
    }
    if !at.is_multiple_of(frame) {
        return Err("the audio ends partway through a frame".to_string());
    }
    // The last track runs to the end when its end wasn't known.
    if let Some(track) = filling.take() {
        let start = cuts[done.len()].start * frame;
        if cuts[done.len()].end != u64::MAX {
            return Err(format!(
                "the audio ends {:.2} s before the last track does",
                (cuts[done.len()].end * frame - at) as f64 / frame as f64 / f64::from(format.rate)
            ));
        }
        done.push(finish(track, start, at, format)?);
    }
    if done.len() != cuts.len() {
        return Err(format!(
            "the audio ends before track {} of {} starts",
            done.len() + 1,
            cuts.len()
        ));
    }
    Ok(Cutting {
        tracks: done,
        image: image.finish()?,
        dropped: match dropped {
            Some((bytes, counter)) => Some((bytes / frame, counter.finish()?)),
            None => None,
        },
    })
}

fn finish(track: Filling, start: u64, end: u64, format: Format) -> Result<Track, String> {
    if let Some(encoder) = track.encoder {
        encoder.finish()?;
    }
    Ok(Track {
        frames: (end - start) / format.frame_bytes(),
        print: track.counter.finish()?,
        silent: track.silent,
        loudest: f64::from(track.loudest) / 2f64.powi(format.bits.max(1) as i32 - 1),
    })
}

/// The loudest of `bytes`' samples, `width` bytes each, signed and little-endian, after finishing
/// the one `partial` holds the start of. Any sample `bytes` end partway through is left in
/// `partial`.
fn loudest(partial: &mut Vec<u8>, mut bytes: &[u8], width: usize) -> u32 {
    let size = |sample: &[u8]| -> u32 {
        let bits = 8 * sample.len() as u32;
        let raw = sample
            .iter()
            .rev()
            .fold(0i64, |value, &byte| (value << 8) | i64::from(byte));
        let value = if (raw >> (bits - 1)) & 1 == 1 {
            raw - (1i64 << bits)
        } else {
            raw
        };
        u32::try_from(value.unsigned_abs()).unwrap_or(u32::MAX)
    };
    let mut loudest = 0;
    if !partial.is_empty() {
        let take = (width - partial.len()).min(bytes.len());
        partial.extend_from_slice(&bytes[..take]);
        bytes = &bytes[take..];
        if partial.len() < width {
            return 0;
        }
        loudest = size(partial);
        partial.clear();
    }
    let mut samples = bytes.chunks_exact(width);
    for sample in &mut samples {
        loudest = loudest.max(size(sample));
    }
    partial.extend_from_slice(samples.remainder());
    loudest
}

/// A Vorbis comment block's body: the vendor string, then each `KEY=value`.
pub fn comment_block(vendor: &[u8], entries: &[Vec<u8>]) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend_from_slice(&(vendor.len() as u32).to_le_bytes());
    body.extend_from_slice(vendor);
    body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for entry in entries {
        body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
        body.extend_from_slice(entry);
    }
    body
}

/// What the padding after a track's tags is left at, as `force_tidy` would leave it.
pub const ROOM_AFTER_TAGS: usize = 4096;

/// The largest block FLAC can hold.
pub(super) const LARGEST_BLOCK: usize = (1 << 24) - 1;

/// How much padding to ask `flac` for, so that `comments` and pictures `pictures` long fit where
/// it put its own comments and padding, with `ROOM_AFTER_TAGS` left. One padding block holds at
/// most `LARGEST_BLOCK`, and pictures past that are made room for by `put_tags`, since FLAC gives
/// each picture a block of its own.
pub fn room_for(comments: &[Vec<u8>], pictures: &[u64]) -> Result<usize, String> {
    let comments_len = comment_block(&[0; 64], comments).len();
    if comments_len > LARGEST_BLOCK || pictures.iter().any(|&len| len > LARGEST_BLOCK as u64) {
        return Err("its tags or a picture are too large for a FLAC".to_string());
    }
    let needed: usize = comments_len
        + 4
        + pictures.iter().map(|&len| len as usize + 4).sum::<usize>()
        + ROOM_AFTER_TAGS;
    Ok(needed.min(LARGEST_PADDING_ASKED))
}

/// The most padding `flac` is asked for. Its block can hold up to `LARGEST_BLOCK`, but flac 1.5.0
/// refuses more than 16,777,212 bytes, so this stays well under it.
const LARGEST_PADDING_ASKED: usize = 15 << 20;

/// Puts `comments` and `pictures` into a FLAC `flac` just wrote, where its own comments and the
/// padding asked for are, keeping its vendor string. Nothing before them moves, and the audio
/// doesn't either. The padding goes right after the comments, before the pictures, as `force_tidy`
/// lays a file out (`tags::flac`), so the first gain tags written take from it without moving a
/// picture along, and a scan with `force_tidy` has nothing to tidy.
pub fn put_tags(path: &Path, comments: &[Vec<u8>], pictures: &[Vec<u8>]) -> Result<(), String> {
    let (blocks, audio) = pcm::flac_blocks(path, |kind| kind == VORBIS_COMMENT)?;
    // flac writes STREAMINFO, a SEEKTABLE, its comments, then the padding.
    let first = blocks
        .iter()
        .position(|block| block.kind == VORBIS_COMMENT)
        .ok_or_else(|| "flac wrote no comment block".to_string())?;
    if blocks[first..]
        .iter()
        .any(|block| block.kind != VORBIS_COMMENT && block.kind != PADDING)
    {
        return Err("flac's blocks aren't in the order expected".to_string());
    }
    let (vendor, _) =
        vorbis(&blocks[first].body).ok_or_else(|| "flac's comment block is damaged".to_string())?;
    let before: u64 = blocks[..first].iter().map(|block| 4 + block.len).sum();
    let region_start = audio
        - blocks[first..]
            .iter()
            .map(|block| 4 + block.len)
            .sum::<u64>();
    debug_assert!(region_start >= before);
    let mut room = (audio - region_start) as usize;
    let comment = comment_block(&vendor, comments);
    // Every block but the padding, each with its 4-byte header.
    let tags_len = 4 + comment.len() + pictures.iter().map(|p| 4 + p.len()).sum::<usize>();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|error| format!("it can't be written: {error}"))?;
    // Pictures past what one padding block holds: the audio moves along to make room. The file is
    // a new track no one has yet, which is decoded again on its own before it's used.
    let short = (tags_len + 4 + ROOM_AFTER_TAGS).saturating_sub(room);
    if short > 0 && room < tags_len + 4 {
        make_room(&file, audio, short as u64)
            .map_err(|error| format!("it can't be written: {error}"))?;
        room += short;
    }
    let padding = room
        .checked_sub(tags_len + 4)
        .ok_or_else(|| "its tags didn't fit the room left for them".to_string())?;
    if padding > LARGEST_BLOCK {
        return Err("too much room was left for its tags".to_string());
    }
    let mut region = Vec::with_capacity(room);
    let block = |kind: u8, last: bool, body: &[u8], region: &mut Vec<u8>| {
        region.push(if last { kind | 0x80 } else { kind });
        region.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        region.extend_from_slice(body);
    };
    block(VORBIS_COMMENT, false, &comment, &mut region);
    block(PADDING, pictures.is_empty(), &vec![0; padding], &mut region);
    for (n, picture) in pictures.iter().enumerate() {
        block(PICTURE, n + 1 == pictures.len(), picture, &mut region);
    }
    debug_assert_eq!(region.len(), room);
    file.write_all_at(&region, region_start)
        .and_then(|()| file.sync_all())
        .map_err(|error| format!("it can't be written: {error}"))
}

/// Moves everything from `audio` to the end of `file` along by `by` bytes, from the end back.
fn make_room(file: &std::fs::File, audio: u64, by: u64) -> std::io::Result<()> {
    let len = file.metadata()?.len();
    file.set_len(len + by)?;
    let mut buffer = vec![0u8; 1 << 20];
    let mut end = len;
    while end > audio {
        let size = (end - audio).min(buffer.len() as u64) as usize;
        let at = end - size as u64;
        file.read_exact_at(&mut buffer[..size], at)?;
        file.write_all_at(&buffer[..size], at + by)?;
        end = at;
    }
    Ok(())
}

/// Decodes a new track on its own and works out its fingerprint, to compare with what went in.
pub fn decoded(path: &Path, tools: &Tools) -> Result<(Format, u64, Fingerprint), String> {
    let source = Source::open(path)?;
    let mut pcm = source.read(tools)?;
    let mut counter = Counter::new();
    let mut buffer = vec![0u8; 1 << 20];
    let mut bytes = 0u64;
    loop {
        let read = pcm::read_full(&mut pcm, &mut buffer).map_err(|error| error.to_string())?;
        if read == 0 {
            break;
        }
        bytes += read as u64;
        counter.add(&buffer[..read]);
    }
    pcm.finish()?;
    let frames = bytes / source.format.frame_bytes();
    Ok((source.format, frames, counter.finish()?))
}

/// Where a new track's pictures come from: every picture block of `from`, byte for byte, or with
/// `ape`, every picture in its APEv2 tag made into one (`cover`), which were `lens` long when the
/// cut was planned. A picture can be megabytes, so they're read only as the track's tags are
/// written, one track at a time, and a dry run reads none of a FLAC's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pictures {
    pub from: Option<PathBuf>,
    pub lens: Vec<u64>,
    pub ape: bool,
}

impl Pictures {
    /// The pictures, read now. They have to be as long as when the cut was planned, or the file
    /// changed since, and the room made for them may not hold them.
    pub fn read(&self) -> Result<Vec<Vec<u8>>, String> {
        let Some(from) = &self.from else {
            return Ok(Vec::new());
        };
        let pictures: Vec<Vec<u8>> = if self.ape {
            super::cover::from_ape(from)?.0
        } else {
            let (blocks, _) = pcm::flac_blocks(from, |kind| kind == PICTURE)?;
            blocks
                .into_iter()
                .filter(|block| block.kind == PICTURE)
                .map(|block| block.body)
                .collect()
        };
        if pictures
            .iter()
            .map(|picture| picture.len() as u64)
            .ne(self.lens.iter().copied())
        {
            return Err(format!(
                "the pictures of {} changed after the cut was planned",
                crate::text::shown(from)
            ));
        }
        Ok(pictures)
    }
}

/// A FLAC's comments, as raw `KEY=value` entries, and its pictures, which aren't read yet.
pub type Tags = (Vec<Vec<u8>>, Pictures);

/// A FLAC's comments, as raw `KEY=value` entries, and where its pictures are.
pub fn tags_of(path: &Path) -> Result<Tags, String> {
    let (blocks, _) = pcm::flac_blocks(path, |kind| kind == VORBIS_COMMENT)?;
    let mut comments = Vec::new();
    let mut lens = Vec::new();
    for block in blocks {
        match block.kind {
            VORBIS_COMMENT => {
                (_, comments) = vorbis(&block.body)
                    .ok_or_else(|| "its comment block is damaged".to_string())?;
            }
            PICTURE => lens.push(block.len),
            _ => {}
        }
    }
    let from = (!lens.is_empty()).then(|| path.to_path_buf());
    Ok((
        comments,
        Pictures {
            from,
            lens,
            ape: false,
        },
    ))
}

/// A Vorbis comment block's vendor string and raw `KEY=value` entries, never decoded, so that
/// whatever bytes they hold are copied as they are.
pub fn vorbis(body: &[u8]) -> Option<(Vec<u8>, Vec<Vec<u8>>)> {
    let mut at = 0usize;
    let mut next = |len: usize| -> Option<&[u8]> {
        let bytes = body.get(at..at.checked_add(len)?)?;
        at += len;
        Some(bytes)
    };
    let length = |bytes: &[u8]| u32::from_le_bytes(bytes.try_into().expect("4 bytes")) as usize;
    let vendor_len = length(next(4)?);
    let vendor = next(vendor_len)?.to_vec();
    let count = length(next(4)?);
    let mut entries = Vec::new();
    for _ in 0..count {
        let len = length(next(4)?);
        entries.push(next(len)?.to_vec());
    }
    Some((vendor, entries))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_comment_block_is_vorbis_shaped() {
        let body = comment_block(b"v", &[b"A=1".to_vec(), b"B=22".to_vec()]);
        assert_eq!(
            body,
            [
                &1u32.to_le_bytes()[..],
                b"v",
                &2u32.to_le_bytes(),
                &3u32.to_le_bytes(),
                b"A=1",
                &4u32.to_le_bytes(),
                b"B=22"
            ]
            .concat()
        );
        assert_eq!(
            vorbis(&body),
            Some((b"v".to_vec(), vec![b"A=1".to_vec(), b"B=22".to_vec()]))
        );
        assert_eq!(vorbis(&body[..body.len() - 1]), None);
    }

    #[test]
    fn room_counts_every_block() {
        let room = room_for(&[b"TITLE=x".to_vec()], &[1000]).unwrap();
        assert!(room >= 1000 + 4 + ROOM_AFTER_TAGS + 4 + 7);
        assert!(room_for(&[], &[LARGEST_BLOCK as u64 + 1]).is_err());
        assert_eq!(
            room_for(&[], &[9 << 20, 9 << 20]),
            Ok(LARGEST_PADDING_ASKED)
        );
    }

    /// A FLAC as `flac` writes one asked for `padding`: STREAMINFO, its comments, the padding, and
    /// then the audio, which here is only bytes to keep.
    fn as_flac_writes(path: &Path, padding: usize, audio: &[u8]) {
        let mut bytes = b"fLaC".to_vec();
        bytes.extend([0, 0, 0, 34]);
        bytes.extend([0; 34]);
        let comments = comment_block(b"reference libFLAC", &[]);
        bytes.push(VORBIS_COMMENT);
        bytes.extend(&(comments.len() as u32).to_be_bytes()[1..]);
        bytes.extend(&comments);
        bytes.push(PADDING | 0x80);
        bytes.extend(&(padding as u32).to_be_bytes()[1..]);
        bytes.extend(vec![0; padding]);
        bytes.extend(audio);
        std::fs::write(path, bytes).unwrap();
    }

    #[test]
    fn the_loudest_sample_is_found_across_lots_of_audio() {
        let mut partial = Vec::new();
        // 16-bit: 1, -2, then -32768 split across two lots.
        assert_eq!(loudest(&mut partial, &[1, 0, 0xfe, 0xff, 0x00], 2), 2);
        assert_eq!(partial, [0x00]);
        assert_eq!(loudest(&mut partial, &[0x80, 3, 0], 2), 32768);
        assert!(partial.is_empty());
        // Lots shorter than what a sample begun still needs: 24-bit 0xff0001, which is -65,535.
        let mut partial = vec![0x01];
        assert_eq!(loudest(&mut partial, &[], 3), 0);
        assert_eq!(loudest(&mut partial, &[0x00], 3), 0);
        assert_eq!(loudest(&mut partial, &[0xff], 3), 65_535);
        assert!(partial.is_empty());
        // 24-bit: -1 and 8,388,607.
        let mut partial = Vec::new();
        assert_eq!(
            loudest(&mut partial, &[0xff, 0xff, 0xff, 0xff, 0xff, 0x7f], 3),
            0x7f_ff_ff
        );
    }

    #[test]
    fn padding_comes_right_after_the_comments() {
        let path =
            std::env::temp_dir().join(format!("draudio-padding-{}.flac", std::process::id()));
        let audio: Vec<u8> = (0..10_000u32).map(|n| (n % 251) as u8).collect();
        let comments = [b"TITLE=Small".to_vec()];
        for pictures in [
            vec![],
            vec![vec![1; 1000]],
            vec![vec![1; 1000], vec![2; 500]],
        ] {
            as_flac_writes(
                &path,
                room_for(&comments, &lens_of(&pictures)).unwrap(),
                &audio,
            );
            put_tags(&path, &comments, &pictures).unwrap();
            let (found, kept) = tags_of(&path).unwrap();
            assert_eq!(found, comments.to_vec());
            assert_eq!(kept.lens, lens_of(&pictures));
            assert_eq!(kept.read().unwrap(), pictures);
            let (blocks, at) = pcm::flac_blocks(&path, |_| false).unwrap();
            let laid_out: Vec<_> = blocks.iter().map(|b| b.kind).collect();
            let wanted: Vec<_> = [0, VORBIS_COMMENT, PADDING]
                .into_iter()
                .chain(pictures.iter().map(|_| PICTURE))
                .collect();
            assert_eq!(laid_out, wanted, "{} pictures", pictures.len());
            assert!(blocks[2].len >= ROOM_AFTER_TAGS as u64);
            assert_eq!(
                &std::fs::read(&path).unwrap()[at as usize..],
                audio.as_slice()
            );
        }
        std::fs::remove_file(&path).unwrap();
    }

    fn lens_of(pictures: &[Vec<u8>]) -> Vec<u64> {
        pictures
            .iter()
            .map(|picture| picture.len() as u64)
            .collect()
    }

    #[test]
    fn pictures_are_read_only_when_wanted_and_held_to_their_planned_lengths() {
        let path =
            std::env::temp_dir().join(format!("draudio-pictures-{}.flac", std::process::id()));
        let audio: Vec<u8> = (0..10_000u32).map(|n| (n % 251) as u8).collect();
        let comments = [b"TITLE=Small".to_vec()];
        let pictures = vec![vec![1; 1000], vec![2; 500]];
        as_flac_writes(
            &path,
            room_for(&comments, &lens_of(&pictures)).unwrap(),
            &audio,
        );
        put_tags(&path, &comments, &pictures).unwrap();
        let (_, planned) = tags_of(&path).unwrap();
        assert_eq!(planned.from.as_deref(), Some(path.as_path()));
        assert_eq!(planned.lens, [1000, 500]);
        // Changed after the plan: refused, rather than written into room made for others.
        let other = vec![vec![3; 2000]];
        as_flac_writes(
            &path,
            room_for(&comments, &lens_of(&other)).unwrap(),
            &audio,
        );
        put_tags(&path, &comments, &other).unwrap();
        assert!(
            planned
                .read()
                .unwrap_err()
                .contains("changed after the cut was planned")
        );
        // A file with none has nothing to read.
        as_flac_writes(&path, room_for(&comments, &[]).unwrap(), &audio);
        put_tags(&path, &comments, &[]).unwrap();
        assert_eq!(tags_of(&path).unwrap().1, Pictures::default());
        assert_eq!(Pictures::default().read().unwrap(), Vec::<Vec<u8>>::new());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn pictures_past_one_padding_block_still_go_in() {
        let path =
            std::env::temp_dir().join(format!("draudio-put-tags-{}.flac", std::process::id()));
        let audio: Vec<u8> = (0..3_000_000u32).map(|n| (n % 251) as u8).collect();
        let comments = [b"TITLE=Large".to_vec()];
        let pictures = [vec![1; 9 << 20], vec![2; 9 << 20]];
        as_flac_writes(
            &path,
            room_for(&comments, &lens_of(&pictures)).unwrap(),
            &audio,
        );
        put_tags(&path, &comments, &pictures).unwrap();
        let (tags, found) = tags_of(&path).unwrap();
        assert_eq!(tags, comments);
        assert_eq!(found.read().unwrap(), pictures);
        let (blocks, at) = pcm::flac_blocks(&path, |_| false).unwrap();
        let laid_out: Vec<_> = blocks.iter().map(|b| b.kind).collect();
        assert_eq!(laid_out, [0, VORBIS_COMMENT, PADDING, PICTURE, PICTURE]);
        assert_eq!(blocks[2].len, ROOM_AFTER_TAGS as u64);
        let bytes = std::fs::read(&path).unwrap();
        assert_eq!(
            &bytes[at as usize..],
            audio.as_slice(),
            "the audio is whole"
        );
        std::fs::remove_file(&path).unwrap();
    }
}
