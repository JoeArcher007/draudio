//! WAV and AIFF. PCM has no checksum, so all that can be told is whether the audio chunk holds as
//! much as it says it does.

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use super::Problem;
use crate::tags::riff::{Chunk, Order, chunks, order_of};

/// A size that means "I didn't know", from a writer that couldn't seek back.
const UNKNOWN: u64 = 0xffff_ffff;

fn body(file: &File, chunk: &Chunk, len: usize) -> io::Result<Vec<u8>> {
    let mut data = vec![0; len];
    file.read_exact_at(&mut data, chunk.start + 8)?;
    Ok(data)
}

/// An AIFF sample rate, which is an 80-bit float.
fn extended(bytes: &[u8]) -> f64 {
    let exponent = i32::from(u16::from_be_bytes([bytes[0], bytes[1]]) & 0x7fff);
    let mantissa = u64::from_be_bytes(bytes[2..10].try_into().unwrap());
    mantissa as f64 * 2f64.powi(exponent - 16383 - 63)
}

fn bytes_per_second(file: &File, found: &[Chunk], order: Order) -> io::Result<Option<f64>> {
    let chunk = |kind: &[u8; 4]| found.iter().find(|chunk| &chunk.kind == kind);
    match order {
        Order::Little => match chunk(b"fmt ") {
            Some(format) if format.len >= 12 => {
                let data = body(file, format, 12)?;
                let rate = order.read(data[8..12].try_into().unwrap());
                Ok(Some(f64::from(rate)))
            }
            _ => Ok(None),
        },
        Order::Big => match chunk(b"COMM") {
            Some(common) if common.len >= 18 => {
                let data = body(file, common, 18)?;
                let channels = f64::from(u16::from_be_bytes([data[0], data[1]]));
                let bits = f64::from(u16::from_be_bytes([data[6], data[7]]));
                Ok(Some(
                    channels * (bits / 8.0).ceil() * extended(&data[8..18]),
                ))
            }
            _ => Ok(None),
        },
    }
}

pub fn check(path: &Path) -> io::Result<Vec<Problem>> {
    let file = File::open(path)?;
    let file_len = file.metadata()?.len();
    let mut header = [0; 12];
    if file.read_exact_at(&mut header, 0).is_err() {
        return Ok(vec![Problem::NoAudio]);
    }
    let Some(order) = order_of(&header) else {
        return Ok(vec![Problem::NoAudio]);
    };
    let found = chunks(&file, order, file_len)?;
    let audio = found
        .iter()
        .find(|chunk| &chunk.kind == b"data" || &chunk.kind == b"SSND");
    let Some(audio) = audio else {
        return Ok(vec![Problem::NoAudio]);
    };
    let end = audio.start + 8 + audio.len;
    if audio.len == UNKNOWN || end <= file_len {
        return Ok(Vec::new());
    }
    let rate = bytes_per_second(&file, &found, order)?.unwrap_or(0.0);
    let seconds = if rate > 0.0 {
        (end - file_len) as f64 / rate
    } else {
        0.0
    };
    Ok(vec![Problem::EndsEarly { seconds }])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn checked(data: &[u8], name: &str) -> Vec<Problem> {
        let path =
            std::env::temp_dir().join(format!("draudio-riff-health-{}-{name}", std::process::id()));
        fs::write(&path, data).unwrap();
        let problems = check(&path).unwrap();
        fs::remove_file(path).unwrap();
        problems
    }

    fn wav(audio: u32, actual: usize) -> Vec<u8> {
        let mut data = b"RIFF\0\0\0\0WAVEfmt ".to_vec();
        data.extend_from_slice(&16u32.to_le_bytes());
        data.extend_from_slice(&[1, 0, 2, 0]);
        data.extend_from_slice(&44100u32.to_le_bytes());
        data.extend_from_slice(&176_400u32.to_le_bytes()); // bytes per second
        data.extend_from_slice(&[4, 0, 16, 0]);
        data.extend_from_slice(b"data");
        data.extend_from_slice(&audio.to_le_bytes());
        data.resize(data.len() + actual, 0x11);
        data
    }

    fn aiff(audio: u32, actual: usize) -> Vec<u8> {
        let mut data = b"FORM\0\0\0\0AIFFCOMM".to_vec();
        data.extend_from_slice(&18u32.to_be_bytes());
        data.extend_from_slice(&[0, 2, 0, 0, 0, 0, 0, 16]);
        // 44100 as an 80-bit float.
        data.extend_from_slice(&[0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]);
        data.extend_from_slice(b"SSND");
        data.extend_from_slice(&audio.to_be_bytes());
        data.resize(data.len() + actual, 0x11);
        data
    }

    #[test]
    fn whole_audio_has_no_problems() {
        assert_eq!(checked(&wav(1000, 1000), "whole.wav"), []);
        assert_eq!(checked(&aiff(1000, 1000), "whole.aif"), []);
    }

    #[test]
    fn a_file_shorter_than_its_chunk_ends_early() {
        let [Problem::EndsEarly { seconds }] = checked(&wav(352_800, 176_400), "cut.wav")[..]
        else {
            panic!();
        };
        assert!((seconds - 1.0).abs() < 0.001, "{seconds}");
        let [Problem::EndsEarly { seconds }] = checked(&aiff(352_800, 176_400), "cut.aif")[..]
        else {
            panic!();
        };
        assert!((seconds - 1.0).abs() < 0.001, "{seconds}");
    }

    #[test]
    fn a_size_a_writer_never_knew_isnt_damage() {
        assert_eq!(checked(&wav(u32::MAX, 1000), "unknown.wav"), []);
    }

    #[test]
    fn something_that_isnt_wav_has_no_audio() {
        assert_eq!(checked(b"not a wave", "junk.wav"), [Problem::NoAudio]);
        assert_eq!(
            checked(b"RIFF\0\0\0\0WAVE", "empty.wav"),
            [Problem::NoAudio]
        );
    }
}
