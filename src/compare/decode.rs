//! A lossless file's samples as numbers, the same way whatever its format: signed 32-bit, with the
//! file's own bits at the top, so a 16-bit file and a 24-bit one compare as the music they hold.
//! FLAC goes through the reference decoder, a WAV is read as it is, and ALAC, AIFF, WavPack,
//! Monkey's Audio and TAK go through FFmpeg, strictly, as CUE Medic decodes them.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::health::{self, Decoders};
use crate::medic::packed::Codec;
use crate::medic::pcm::{self, Format, Pcm, Source, Tools};

/// What a file's audio is kept in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Flac,
    Wav,
    Alac,
    Aiff,
    Packed(Codec),
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Flac => "FLAC",
            Kind::Wav => "WAV",
            Kind::Alac => "ALAC",
            Kind::Aiff => "AIFF",
            Kind::Packed(codec) => codec.name(),
        }
    }
}

/// A file whose samples can be compared.
#[derive(Debug, Clone)]
pub struct Audio {
    pub path: PathBuf,
    pub kind: Kind,
    pub format: Format,
    /// Its length in frames, if its header says, which its audio is held to.
    pub frames: Option<u64>,
    /// How it's read, for the kinds CUE Medic reads.
    source: Option<Source>,
}

const LOSSY: [&str; 8] = ["mp3", "mp2", "ogg", "oga", "opus", "spx", "mpc", "wma"];

/// True if `path` is lossy: an MP3, Ogg, Opus or the like by its name, or an M4A whose first
/// audio track isn't ALAC.
pub fn is_lossy(path: &Path) -> bool {
    let extension = path
        .extension()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .to_string_lossy()
        .into_owned();
    match extension.as_str() {
        "m4a" | "mp4" => matches!(health::alac_format(path), Ok(None)),
        lossy => LOSSY.contains(&lossy),
    }
}

/// Reads `path`'s header, or says why its samples can't be compared.
pub fn open(path: &Path) -> Result<Audio, String> {
    let extension = path
        .extension()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .to_string_lossy()
        .into_owned();
    let from_source = |kind: Kind| {
        let source = Source::open(path)?;
        Ok(Audio {
            path: path.to_path_buf(),
            kind,
            format: source.format,
            frames: source.frames,
            source: Some(source),
        })
    };
    match extension.as_str() {
        "flac" => from_source(Kind::Flac),
        "wav" => from_source(Kind::Wav),
        "wv" | "ape" | "tak" => from_source(Kind::Packed(Codec::of(path).expect("by extension"))),
        "m4a" | "mp4" => match health::alac_format(path) {
            Ok(Some(alac)) => {
                let format = Format {
                    rate: alac.rate,
                    channels: alac.channels,
                    bits: alac.bits,
                };
                format.check()?;
                Ok(Audio {
                    path: path.to_path_buf(),
                    kind: Kind::Alac,
                    format,
                    frames: alac.frames,
                    source: None,
                })
            }
            Ok(None) => Err("it isn't ALAC, so it's lossy, or has no audio".to_string()),
            Err(error) => Err(format!("it can't be read: {error}")),
        },
        "aif" | "aiff" | "aifc" => {
            let (format, frames) = aiff_format(path)?;
            format.check()?;
            Ok(Audio {
                path: path.to_path_buf(),
                kind: Kind::Aiff,
                format,
                frames: Some(frames),
                source: None,
            })
        }
        lossy if LOSSY.contains(&lossy) => Err("it's lossy".to_string()),
        _ => Err("its format isn't one that's compared".to_string()),
    }
}

/// An AIFF's format and length, from its `COMM` chunk. AIFF-C is read only uncompressed, in
/// either byte order.
fn aiff_format(path: &Path) -> Result<(Format, u64), String> {
    let error = |error: io::Error| format!("it can't be read: {error}");
    let not_aiff = || "it isn't an AIFF file inside".to_string();
    let mut file = File::open(path).map_err(error)?;
    let size = file.metadata().map_err(error)?.len();
    let mut header = [0u8; 12];
    file.read_exact(&mut header).map_err(|_| not_aiff())?;
    let compressed = match (&header[..4], &header[8..]) {
        (b"FORM", b"AIFF") => false,
        (b"FORM", b"AIFC") => true,
        _ => return Err(not_aiff()),
    };
    let mut at = 12u64;
    while at + 8 <= size {
        let mut chunk = [0u8; 8];
        file.seek(SeekFrom::Start(at)).map_err(error)?;
        file.read_exact(&mut chunk).map_err(error)?;
        let len = u64::from(u32::from_be_bytes(chunk[4..].try_into().expect("4 bytes")));
        if &chunk[..4] == b"COMM" {
            let mut body = [0u8; 22];
            let want = if compressed { 22 } else { 18 };
            file.read_exact(&mut body[..want])
                .map_err(|_| "its COMM chunk is too short".to_string())?;
            if compressed && !matches!(&body[18..22], b"NONE" | b"sowt" | b"twos") {
                return Err(format!(
                    "its audio is kept as {}, not plain samples",
                    String::from_utf8_lossy(&body[18..22]).trim()
                ));
            }
            let format = Format {
                channels: u32::from(u16::from_be_bytes([body[0], body[1]])),
                bits: u32::from(u16::from_be_bytes([body[6], body[7]])),
                rate: extended_rate(body[8..18].try_into().expect("10 bytes"))
                    .ok_or_else(|| "its sample rate isn't a whole number of Hz".to_string())?,
            };
            let frames = u64::from(u32::from_be_bytes(body[2..6].try_into().expect("4 bytes")));
            return Ok((format, frames));
        }
        at += 8 + len + (len & 1);
    }
    Err("it has no COMM chunk to say what its audio is".to_string())
}

/// An 80-bit IEEE 754 extended number, as AIFF keeps its sample rate, if it's a whole number.
fn extended_rate(bytes: [u8; 10]) -> Option<u32> {
    let exponent = i32::from(u16::from_be_bytes([bytes[0], bytes[1]]) & 0x7fff);
    let mantissa = u64::from_be_bytes(bytes[2..].try_into().expect("8 bytes"));
    if bytes[0] & 0x80 != 0 || mantissa == 0 {
        return None;
    }
    // The value is the mantissa, with its point after the first bit, times 2 to the exponent.
    let shift = 16383 + 63 - exponent;
    if !(0..64).contains(&shift) || mantissa.trailing_zeros() < shift as u32 {
        return None;
    }
    u32::try_from(mantissa >> shift).ok()
}

impl Audio {
    /// Its samples, from the start.
    pub fn samples(&self, decoders: &Decoders) -> Result<Samples, String> {
        let tools = Tools {
            flac: decoders.flac.clone().unwrap_or_default(),
            ffmpeg: decoders.ffmpeg.clone().unwrap_or_default(),
        };
        let needs = match self.kind {
            Kind::Wav => None,
            Kind::Flac => Some(("flac", &decoders.flac)),
            _ => Some(("FFmpeg", &decoders.ffmpeg)),
        };
        if let Some((name, None)) = needs {
            return Err(format!("{name} can't be run, so it can't be decoded"));
        }
        let (pcm, width) = match &self.source {
            Some(source) => (source.read(&tools)?, self.format.bits.div_ceil(8) as usize),
            // FFmpeg gives 32 bits a sample with the file's own at the top, as they're compared.
            None => (
                Pcm::decoding(
                    pcm::ffmpeg_decoding(&tools.ffmpeg, &self.path, 32),
                    &tools.ffmpeg,
                )?,
                4,
            ),
        };
        Ok(Samples {
            pcm,
            width,
            channels: self.format.channels as usize,
            bytes: Vec::new(),
            frames: 0,
            expected: self.frames,
        })
    }
}

/// Frames read at a time.
const BLOCK_FRAMES: usize = 1 << 15;

/// A file's samples being read.
pub struct Samples {
    pcm: Pcm,
    /// Bytes a sample as they come.
    width: usize,
    channels: usize,
    bytes: Vec<u8>,
    frames: u64,
    expected: Option<u64>,
}

impl Samples {
    /// The next block of whole frames into `out`, which is cleared first, every channel's sample
    /// side by side. Empty at the end.
    pub fn next_block(&mut self, out: &mut Vec<i32>) -> Result<(), String> {
        out.clear();
        let frame = self.width * self.channels;
        self.bytes.resize(BLOCK_FRAMES * frame, 0);
        let read = pcm::read_full(&mut self.pcm, &mut self.bytes)
            .map_err(|error| format!("it can't be read: {error}"))?;
        if read % frame != 0 {
            return Err("its audio ends partway through a frame".to_string());
        }
        out.extend(self.bytes[..read].chunks_exact(self.width).map(|sample| {
            let mut value = [0u8; 4];
            value[4 - self.width..].copy_from_slice(sample);
            i32::from_le_bytes(value)
        }));
        self.frames += (read / frame) as u64;
        Ok(())
    }

    /// Says whether every sample came out, and as many as its header says: its length in frames.
    pub fn finish(self) -> Result<u64, String> {
        let frames = self.frames;
        self.pcm.finish()?;
        match self.expected {
            Some(expected) if expected != frames => Err(format!(
                "it decodes to {frames} frames, where its header says {expected}"
            )),
            _ => Ok(frames),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aiff_rates_are_read_from_their_extended_numbers() {
        let rate = |hex: [u8; 10]| extended_rate(hex);
        assert_eq!(
            rate([0x40, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]),
            Some(44_100)
        );
        assert_eq!(
            rate([0x40, 0x0f, 0xbb, 0x80, 0, 0, 0, 0, 0, 0]),
            Some(96_000)
        );
        assert_eq!(
            rate([0x40, 0x0e, 0xbb, 0x80, 0, 0, 0, 0, 0, 0]),
            Some(48_000)
        );
        // 44,100.5 Hz isn't a whole number, and a negative rate isn't a rate.
        assert_eq!(rate([0x40, 0x0e, 0xac, 0x44, 0x80, 0, 0, 0, 0, 0]), None);
        assert_eq!(rate([0xc0, 0x0e, 0xac, 0x44, 0, 0, 0, 0, 0, 0]), None);
    }

    #[test]
    fn lossy_files_and_others_are_refused_with_the_reason() {
        assert_eq!(open(Path::new("a.mp3")).unwrap_err(), "it's lossy");
        assert_eq!(open(Path::new("a.opus")).unwrap_err(), "it's lossy");
        assert_eq!(
            open(Path::new("a.dsf")).unwrap_err(),
            "its format isn't one that's compared"
        );
    }
}
