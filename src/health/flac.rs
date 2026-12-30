//! FLAC. Every frame ends in a CRC-16 of itself (RFC 9639 §9.3), so damage shows without decoding
//! anything, and frames are numbered, so a missing one shows too.

use std::fs::File;
use std::io::{self, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use super::{Depth, Problem, after_id3v2};
use crate::tags::trailer;

const STREAMINFO: u8 = 0;
const LAST_BLOCK: u8 = 0x80;
/// How far to look for the next frame if `STREAMINFO` doesn't give the largest frame size.
const ASSUMED_MAX_FRAME: usize = 1 << 20;

struct StreamInfo {
    audio_start: usize,
    max_frame: usize,
    sample_rate: u32,
    /// Zero if the encoder didn't know.
    total_samples: u64,
    has_md5: bool,
}

impl StreamInfo {
    fn read(data: &[u8]) -> Option<StreamInfo> {
        let start = after_id3v2(data);
        if data.get(start..start + 4)? != b"fLaC" {
            return None;
        }
        let mut at = start + 4;
        let mut info = None;
        loop {
            let header = data.get(at..at + 4)?;
            let len = u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize;
            let body = data.get(at + 4..at + 4 + len)?;
            if header[0] & !LAST_BLOCK == STREAMINFO && len >= 18 {
                let packed = u64::from_be_bytes(body[10..18].try_into().ok()?);
                let max_frame = u32::from_be_bytes([0, body[7], body[8], body[9]]) as usize;
                info = Some(StreamInfo {
                    audio_start: 0,
                    max_frame: if max_frame == 0 {
                        ASSUMED_MAX_FRAME
                    } else {
                        max_frame
                    },
                    sample_rate: (packed >> 44) as u32,
                    total_samples: packed & ((1 << 36) - 1),
                    has_md5: body[18..34].iter().any(|&byte| byte != 0),
                });
            }
            at += 4 + len;
            if header[0] & LAST_BLOCK != 0 {
                let mut info = info?;
                info.audio_start = at;
                return (info.sample_rate > 0).then_some(info);
            }
        }
    }

    fn seconds(&self, samples: u64) -> f64 {
        samples as f64 / f64::from(self.sample_rate)
    }
}

struct Frame {
    variable: bool,
    /// The frame's number, or its first sample's if `variable`.
    number: u64,
    block_size: u64,
    format: u8, // the sample rate and sample size codes, which don't change
}

impl Frame {
    fn expected_next(&self) -> u64 {
        self.number + if self.variable { self.block_size } else { 1 }
    }

    /// How many samples lie between this frame's end and the frame numbered `number`.
    fn samples_before(&self, number: u64) -> u64 {
        let gap = number.saturating_sub(self.expected_next());
        if self.variable {
            gap
        } else {
            gap * self.block_size
        }
    }
}

const fn crc_table(polynomial: u16, width: u32) -> [u16; 256] {
    let top = 1 << (width - 1);
    let mask = if width == 16 { 0xffff } else { 0xff };
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = (byte as u16) << (width - 8);
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & top != 0 {
                (crc << 1) ^ polynomial
            } else {
                crc << 1
            } & mask;
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
}

static CRC8: [u16; 256] = crc_table(0x07, 8);
static CRC16: [u16; 256] = crc_table(0x8005, 16);

fn crc8(bytes: &[u8]) -> u8 {
    bytes
        .iter()
        .fold(0, |crc, &byte| CRC8[usize::from(crc ^ byte)] as u8)
}

fn crc16_step(crc: u16, byte: u8) -> u16 {
    (crc << 8) ^ CRC16[usize::from((crc >> 8) as u8 ^ byte)]
}

/// The frame number, which is coded the way UTF-8 codes a character, and its length.
fn coded_number(bytes: &[u8]) -> Option<(u64, usize)> {
    let first = *bytes.first()?;
    let (len, value) = match first.leading_ones() {
        0 => (1, u64::from(first)),
        ones @ 2..=7 => (ones as usize, u64::from(first) & (0x7f >> ones)),
        _ => return None,
    };
    let rest = bytes.get(1..len)?;
    let value = rest.iter().try_fold(value, |value, &byte| {
        (byte & 0xc0 == 0x80).then(|| (value << 6) | u64::from(byte & 0x3f))
    })?;
    Some((value, len))
}

/// The frame header at `at`, if there's a real one: that takes a CRC-8 that matches.
fn header(data: &[u8], at: usize) -> Option<Frame> {
    let bytes = data.get(at..)?;
    let [0xff, second, third, fourth, ..] = *bytes else {
        return None;
    };
    if second & 0xfe != 0xf8 || fourth & 1 != 0 {
        return None;
    }
    let (block_code, rate_code) = (third >> 4, third & 0xf);
    let (channels, size_code) = (fourth >> 4, (fourth >> 1) & 7);
    if block_code == 0 || rate_code == 15 || channels > 10 || size_code == 3 {
        return None;
    }
    let (number, number_len) = coded_number(&bytes[4..])?;
    let mut len = 4 + number_len;
    let word = |at: usize, width: usize| -> Option<u64> {
        let field = bytes.get(at..at + width)?;
        Some(
            field
                .iter()
                .fold(0, |value, &b| (value << 8) | u64::from(b)),
        )
    };
    let block_size = match block_code {
        1 => 192,
        2..=5 => 144 << block_code,
        6 => {
            len += 1;
            word(len - 1, 1)? + 1
        }
        7 => {
            len += 2;
            word(len - 2, 2)? + 1
        }
        _ => 1 << block_code,
    };
    len += match rate_code {
        12 => 1,
        13 | 14 => 2,
        _ => 0,
    };
    (crc8(bytes.get(..len)?) == *bytes.get(len)?).then_some(Frame {
        variable: second & 1 != 0,
        number,
        block_size,
        format: (rate_code << 3) | size_code,
    })
}

fn is_sync(data: &[u8], at: usize) -> bool {
    data[at] == 0xff && data.get(at + 1).is_some_and(|byte| byte & 0xfe == 0xf8)
}

/// The next header in the stream from `from` on, up to `end`, that `wanted` accepts.
fn find_header(
    data: &[u8],
    from: usize,
    end: usize,
    wanted: impl Fn(&Frame, usize) -> bool,
) -> Option<(usize, Frame)> {
    let mut at = from;
    while at < end {
        at += data[at..end].iter().position(|&byte| byte == 0xff)?;
        if is_sync(data, at)
            && let Some(frame) = header(data, at)
            && wanted(&frame, at)
        {
            return Some((at, frame));
        }
        at += 1;
    }
    None
}

/// True if the bytes from `start` up to `end` are followed by their own CRC-16.
fn crc_matches(data: &[u8], start: usize, end: usize) -> bool {
    let crc = data[start..end - 2]
        .iter()
        .fold(0, |crc, &b| crc16_step(crc, b));
    data[end - 2..end] == crc.to_be_bytes()
}

/// True if the last frame's CRC-16 turns up anywhere from `start` on, since tags can follow it.
fn last_frame_is_whole(data: &[u8], start: usize) -> bool {
    let mut crc = 0u16;
    for at in start..data.len().saturating_sub(1) {
        if data[at..at + 2] == crc.to_be_bytes() && at > start {
            return true;
        }
        crc = crc16_step(crc, data[at]);
    }
    false
}

/// Runs the reference decoder over `audio`. A failure once every sample is out is only junk after
/// the audio, and not a problem with it.
fn decode(command: &str, audio: &[u8], info: &StreamInfo) -> io::Result<Option<Problem>> {
    let mut child = Command::new(command)
        .args(["--test", "--silent", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin was piped");
    let output = thread::scope(|scope| {
        // A decoder that stops early closes the pipe, which is an answer and not an error.
        scope.spawn(move || stdin.write_all(audio));
        child.wait_with_output()
    })?;
    if output.status.success() {
        return Ok(None);
    }
    let messages = String::from_utf8_lossy(&output.stderr);
    if messages.contains("MD5 signature mismatch") {
        return Ok(Some(Problem::WrongAudio { proof: "MD5" }));
    }
    let decoded = samples_decoded(&messages);
    if decoded.is_some_and(|decoded| only_junk_after(&messages, info.total_samples, decoded)) {
        return Ok(None);
    }
    Ok(Some(Problem::Undecodable {
        at: decoded.map(|samples| info.seconds(samples)),
    }))
}

/// Whether `flac` failing, saying `messages`, once `decoded` samples were out is only something
/// after the audio, like an ID3v1 tag or zeros, and not a fault in it: every one of the `total`
/// samples its STREAMINFO counts came out, by its own word as well as the count, and it wasn't the
/// MD5 that failed. `flac` fails such a file though it decoded everything, and every decoder of
/// FLAC in draudio holds to this one rule, so they can't disagree about a file.
pub(crate) fn only_junk_after(messages: &str, total: u64, decoded: u64) -> bool {
    total != 0
        && decoded == total
        && !messages.contains("MD5 signature mismatch")
        && samples_decoded(messages) == Some(total)
}

/// How far the decoder got, from `... after processing 3899392 samples`.
fn samples_decoded(messages: &str) -> Option<u64> {
    let (_, rest) = messages.split_once("after processing ")?;
    rest.split_whitespace().next()?.parse().ok()
}

/// The structural check, and if that's clean and there's a decoder, the decode.
pub fn check_file(
    path: &Path,
    data: &[u8],
    decoder: Option<&str>,
) -> io::Result<(Vec<Problem>, Depth)> {
    let problems = check(data);
    let Some(info) = StreamInfo::read(data) else {
        return Ok((problems, Depth::Structure));
    };
    let Some(command) = decoder.filter(|_| problems.is_empty()) else {
        return Ok((problems, Depth::Structure));
    };
    let file = File::open(path)?;
    let old_tags = trailer::find(&file, data.len() as u64, info.audio_start as u64)?;
    let audio = data.len() - old_tags.map_or(0, |tags| tags.len as usize);
    match decode(command, &data[..audio], &info)? {
        Some(problem) => Ok((vec![problem], Depth::Decoded)),
        None if info.has_md5 => Ok((Vec::new(), Depth::Md5)),
        None => Ok((Vec::new(), Depth::Checksums)),
    }
}

/// How many frames a FLAC's header says it holds, if it says.
pub fn total_samples(data: &[u8]) -> Option<u64> {
    StreamInfo::read(data)
        .map(|info| info.total_samples)
        .filter(|&samples| samples > 0)
}

pub fn check(data: &[u8]) -> Vec<Problem> {
    let Some(info) = StreamInfo::read(data) else {
        return vec![Problem::NoAudio];
    };
    let Some((mut at, mut frame)) = find_header(data, info.audio_start, data.len(), |_, _| true)
    else {
        return vec![Problem::NoAudio];
    };

    let mut problems = Vec::new();
    let (mut samples, mut damaged, mut first_damaged) = (0u64, 0u64, 0.0);
    loop {
        let expected = frame.expected_next();
        let next = if info.total_samples != 0 && samples + frame.block_size >= info.total_samples {
            None // that was the last frame
        } else {
            let end = data
                .len()
                .min(at.saturating_add(info.max_frame).saturating_add(1));
            find_header(data, at + 1, end, |next, _| {
                next.number == expected
                    && next.variable == frame.variable
                    && next.format == frame.format
            })
        };
        match next {
            Some((next_at, next)) => {
                if !crc_matches(data, at, next_at) {
                    damaged += 1;
                    if damaged == 1 {
                        first_damaged = info.seconds(samples);
                    }
                }
                samples += frame.block_size;
                (at, frame) = (next_at, next);
            }
            None => {
                // No sign of the next frame. Either this was the last one, or some are missing,
                // and then a header further on is only believed if another follows it.
                let followed = |next: &Frame, next_at: usize| {
                    let after = next.expected_next();
                    next.number > expected
                        && next.variable == frame.variable
                        && next.format == frame.format
                        && find_header(data, next_at + 1, data.len(), |frame, _| {
                            frame.number == after
                        })
                        .is_some()
                };
                let last =
                    info.total_samples != 0 && samples + frame.block_size >= info.total_samples;
                let resume = if last {
                    None
                } else {
                    find_header(data, at + 1, data.len(), followed)
                };
                let Some((next_at, next)) = resume else {
                    samples += frame.block_size;
                    if !last_frame_is_whole(data, at) {
                        damaged += 1;
                        if damaged == 1 {
                            first_damaged = info.seconds(samples - frame.block_size);
                        }
                    }
                    break;
                };
                samples += frame.block_size;
                let missing = frame.samples_before(next.number);
                problems.push(Problem::Hole {
                    at: info.seconds(samples),
                    seconds: info.seconds(missing),
                });
                samples += missing;
                (at, frame) = (next_at, next);
            }
        }
    }

    if damaged > 0 {
        problems.push(Problem::Damaged {
            frames: damaged,
            at: first_damaged,
        });
    }
    if samples < info.total_samples {
        problems.push(Problem::EndsEarly {
            seconds: info.seconds(info.total_samples - samples),
        });
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: u64 = 4096;
    const RATE: u64 = 44100;

    /// A frame with a fixed block size, 16-bit stereo at 44.1 kHz, and noise for subframes.
    fn frame_bytes(number: u8) -> Vec<u8> {
        let mut bytes = vec![0xff, 0xf8, 0xc9, 0x18, number];
        bytes.push(crc8(&bytes));
        let mut noise = u32::from(number).wrapping_mul(2654435761) + 1;
        for _ in 0..3000 {
            noise = noise.wrapping_mul(1664525).wrapping_add(1013904223);
            bytes.push((noise >> 24) as u8);
        }
        let crc = bytes.iter().fold(0, |crc, &b| crc16_step(crc, b));
        bytes.extend_from_slice(&crc.to_be_bytes());
        bytes
    }

    fn stream_info(total: u64) -> Vec<u8> {
        let mut block = vec![STREAMINFO | LAST_BLOCK, 0, 0, 34];
        block.extend_from_slice(&[0x10, 0, 0x10, 0, 0, 0, 0, 0, 0, 0]);
        let packed = (RATE << 44) | (1 << 41) | (15 << 36) | total;
        block.extend_from_slice(&packed.to_be_bytes());
        block.extend_from_slice(&[0; 16]);
        block
    }

    fn flac(frames: u8, total: u64) -> Vec<u8> {
        let mut data = b"fLaC".to_vec();
        data.extend_from_slice(&stream_info(total));
        for number in 0..frames {
            data.extend_from_slice(&frame_bytes(number));
        }
        data
    }

    fn whole(frames: u8) -> Vec<u8> {
        flac(frames, u64::from(frames) * BLOCK)
    }

    const AUDIO_START: usize = 42;
    const FRAME_LEN: usize = 3008;
    const FRAME_SECONDS: f64 = BLOCK as f64 / RATE as f64;

    #[test]
    fn crcs_match_the_values_in_the_rfc() {
        // RFC 9639 appendix D.1's first frame header and its CRC-8.
        assert_eq!(crc8(&[0xff, 0xf8, 0x69, 0x18, 0x00, 0x00]), 0xbf);
        // The whole of that example frame, ending in its CRC-16.
        let frame = [
            0xff, 0xf8, 0x69, 0x18, 0x00, 0x00, 0xbf, 0x03, 0x58, 0xfd, 0x03, 0x12, 0x8b,
        ];
        let crc = frame.iter().fold(0, |crc, &b| crc16_step(crc, b));
        assert_eq!(crc, 0xaa9a);
    }

    #[test]
    fn whole_audio_has_no_problems() {
        assert_eq!(check(&whole(20)), []);
    }

    #[test]
    fn a_stream_with_an_unknown_length_is_checked_too() {
        assert_eq!(check(&flac(20, 0)), []);
    }

    #[test]
    fn tags_around_the_audio_are_fine() {
        let mut tag = b"ID3\x04\0\0\0\0\x01\0".to_vec();
        tag.resize(10 + 128, 0);
        let data = [tag, whole(20), b"TAG".to_vec(), vec![0x20; 125]].concat();
        assert_eq!(check(&data), []);
    }

    #[test]
    fn one_changed_byte_is_a_damaged_frame() {
        let mut data = whole(20);
        data[AUDIO_START + FRAME_LEN * 5 + 100] ^= 0x10;
        let [Problem::Damaged { frames: 1, at }] = check(&data)[..] else {
            panic!("{:?}", check(&data));
        };
        assert!((at - 5.0 * FRAME_SECONDS).abs() < 0.001);
    }

    #[test]
    fn a_changed_byte_in_the_last_frame_is_found() {
        let mut data = whole(20);
        let at = data.len() - 100;
        data[at] ^= 0x10;
        assert!(matches!(
            check(&data)[..],
            [Problem::Damaged { frames: 1, .. }]
        ));
    }

    #[test]
    fn several_damaged_frames_are_counted() {
        let mut data = whole(20);
        for frame in [3, 7, 11] {
            data[AUDIO_START + FRAME_LEN * frame + 100] ^= 0x10;
        }
        assert!(matches!(
            check(&data)[..],
            [Problem::Damaged { frames: 3, .. }]
        ));
    }

    #[test]
    fn missing_frames_are_a_hole() {
        let mut data = whole(20);
        let start = AUDIO_START + FRAME_LEN * 5;
        data.drain(start..start + FRAME_LEN * 3);
        let [Problem::Hole { at, seconds }] = check(&data)[..] else {
            panic!("{:?}", check(&data));
        };
        assert!((at - 5.0 * FRAME_SECONDS).abs() < 0.001);
        assert!((seconds - 3.0 * FRAME_SECONDS).abs() < 0.001);
    }

    #[test]
    fn frames_overwritten_with_junk_are_a_hole() {
        let mut data = whole(20);
        let start = AUDIO_START + FRAME_LEN * 5;
        data[start..start + FRAME_LEN * 3].fill(0x20);
        let problems = check(&data);
        assert!(
            matches!(problems[..], [Problem::Hole { .. }]),
            "{problems:?}"
        );
    }

    #[test]
    fn a_damaged_frame_header_is_a_hole_of_one_frame() {
        let mut data = whole(20);
        data[AUDIO_START + FRAME_LEN * 5 + 2] ^= 0x10;
        let problems = check(&data);
        assert!(
            matches!(problems[..], [Problem::Hole { .. }]),
            "{problems:?}"
        );
    }

    #[test]
    fn a_cut_off_file_ends_early() {
        let mut data = whole(20);
        data.truncate(AUDIO_START + FRAME_LEN * 10);
        let problems = check(&data);
        let Some(Problem::EndsEarly { seconds }) = problems.last() else {
            panic!("{problems:?}");
        };
        assert!((seconds - 10.0 * FRAME_SECONDS).abs() < 0.001);
    }

    #[test]
    fn a_cut_through_a_frame_is_found_too() {
        let mut data = whole(20);
        data.truncate(AUDIO_START + FRAME_LEN * 10 + 500);
        let problems = check(&data);
        assert!(
            matches!(problems.last(), Some(Problem::EndsEarly { .. })),
            "{problems:?}"
        );
    }

    #[test]
    fn a_cut_with_an_unknown_length_shows_as_a_damaged_last_frame() {
        let mut data = flac(20, 0);
        data.truncate(AUDIO_START + FRAME_LEN * 10 + 500);
        assert!(matches!(
            check(&data)[..],
            [Problem::Damaged { frames: 1, .. }]
        ));
    }

    #[test]
    fn something_that_isnt_flac_has_no_audio() {
        assert_eq!(check(b"not flac"), [Problem::NoAudio]);
        assert_eq!(check(b""), [Problem::NoAudio]);
        let mut no_frames = whole(1);
        no_frames.truncate(AUDIO_START);
        assert_eq!(check(&no_frames), [Problem::NoAudio]);
    }

    #[test]
    fn only_a_failure_after_every_sample_is_junk_after_the_audio() {
        let lost = |samples: u64| {
            format!(
                "-: *** Got error code 0:FLAC__STREAM_DECODER_ERROR_STATUS_LOST_SYNC after \
                 processing {samples} samples\n-: ERROR during decoding\n"
            )
        };
        assert!(only_junk_after(&lost(132_300), 132_300, 132_300));
        // Cut short, by flac's word or by the count.
        assert!(!only_junk_after(&lost(122_880), 132_300, 122_880));
        assert!(!only_junk_after(&lost(132_300), 132_300, 122_880));
        assert!(!only_junk_after(&lost(122_880), 132_300, 132_300));
        // A header that doesn't count its samples can't say all came out.
        assert!(!only_junk_after(&lost(132_300), 0, 132_300));
        // Every sample, but not the audio its MD5 is of.
        assert!(!only_junk_after(
            "-: ERROR, MD5 signature mismatch\n",
            132_300,
            132_300
        ));
        assert!(!only_junk_after(
            "-: ERROR while decoding data",
            132_300,
            132_300
        ));
    }

    #[test]
    fn the_decoders_words_give_how_far_it_got() {
        let messages = "x: *** Got error code 0:LOST_SYNC after processing 3899392 samples\n";
        assert_eq!(samples_decoded(messages), Some(3899392));
        assert_eq!(samples_decoded("-: ERROR while decoding data"), None);
    }

    #[test]
    fn coded_numbers_follow_the_rfc() {
        assert_eq!(coded_number(&[0x7f]), Some((127, 1)));
        assert_eq!(coded_number(&[0xc2, 0x80]), Some((128, 2)));
        assert_eq!(coded_number(&[0xe0, 0xa0, 0x80]), Some((2048, 3)));
        assert_eq!(coded_number(&[0x80]), None, "a stray continuation byte");
        assert_eq!(coded_number(&[0xc2, 0x41]), None, "a bad continuation byte");
        assert_eq!(coded_number(&[0xff]), None);
    }
}
