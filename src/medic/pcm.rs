//! Audio as samples, for cutting: an image's or a track's format, read from its header, and its
//! samples, decoded by the reference `flac`, read straight from a WAV, or decoded by FFmpeg from
//! Monkey's Audio, WavPack or TAK, as little-endian signed bytes, which is what `flac` encodes from
//! again.

use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read, Repeat, Seek, SeekFrom, Take};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::thread::{self, JoinHandle};

use super::packed::{self, Codec};

/// The programs that decode: the reference `flac`, and FFmpeg for Monkey's Audio, WavPack and TAK.
#[derive(Debug, Clone)]
pub struct Tools {
    pub flac: String,
    pub ffmpeg: String,
}

/// FLAC metadata block types (RFC 9639 §8).
pub const STREAMINFO: u8 = 0;
pub const PADDING: u8 = 1;
pub const VORBIS_COMMENT: u8 = 4;
pub const CUESHEET: u8 = 5;
pub const PICTURE: u8 = 6;

/// How samples are laid out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub rate: u32,
    pub channels: u32,
    pub bits: u32,
}

impl Format {
    /// Bytes in one frame: a sample for each channel.
    pub fn frame_bytes(self) -> u64 {
        u64::from(self.channels) * u64::from(self.bits.div_ceil(8))
    }

    pub fn is_cd(self) -> bool {
        self == CD
    }

    /// Says why audio in this format can't be cut: a header that gives it no channels or no rate
    /// is damaged, and samples have to be whole bytes.
    pub fn check(self) -> Result<(), String> {
        if self.channels == 0 || self.rate == 0 {
            return Err(format!(
                "its header gives it {} channels at {} Hz, which is no audio",
                self.channels, self.rate
            ));
        }
        if self.bits == 0 || !self.bits.is_multiple_of(8) || self.bits > 32 {
            return Err(format!(
                "its samples are {}-bit, which can't be cut a whole byte at a time",
                self.bits
            ));
        }
        Ok(())
    }

    /// Like "16-bit stereo at 44.1 kHz".
    pub fn describe(self) -> String {
        let channels = match self.channels {
            1 => "mono".to_string(),
            2 => "stereo".to_string(),
            n => format!("{n} channels"),
        };
        format!(
            "{}-bit {channels} at {} kHz",
            self.bits,
            f64::from(self.rate) / 1000.0
        )
    }
}

pub const CD: Format = Format {
    rate: 44_100,
    channels: 2,
    bits: 16,
};

#[derive(Debug, Clone, PartialEq, Eq)]
enum Kind {
    Flac,
    Wav {
        data: u64,
        len: u64,
    },
    /// Silence that no file holds, made as it's read: a track a log proves was nothing else.
    Silence,
    /// Monkey's Audio, WavPack or TAK, which FFmpeg decodes.
    Packed(Codec),
}

/// An audio file whose samples can be read: a FLAC, a WAV, Monkey's Audio, WavPack or TAK.
#[derive(Debug, Clone)]
pub struct Source {
    pub path: PathBuf,
    pub format: Format,
    /// Its length in frames, if its header says.
    pub frames: Option<u64>,
    /// A FLAC's block size, if every block but the last is that long.
    pub block: Option<u64>,
    /// A FLAC's MD5 of its audio, if it has one.
    pub md5: Option<[u8; 16]>,
    kind: Kind,
}

/// The ID3v2 tag some taggers put before a FLAC's `fLaC`, which is skipped.
pub(super) fn after_id3(file: &mut File) -> io::Result<u64> {
    let mut header = [0u8; 10];
    if file.read_exact(&mut header).is_err() || &header[..3] != b"ID3" {
        return Ok(0);
    }
    let size = header[6..10]
        .iter()
        .fold(0u64, |size, &byte| (size << 7) | u64::from(byte & 0x7f));
    let footer = if header[5] & 0x10 != 0 { 10 } else { 0 };
    Ok(10 + size + footer)
}

/// A metadata block's type and length, and its body if it was asked for.
#[derive(Debug, Clone)]
pub struct Block {
    pub kind: u8,
    pub len: u64,
    pub body: Vec<u8>,
}

/// A FLAC's metadata blocks, and where its audio starts. Only the bodies of the kinds `want` asks
/// for are read: a picture can be megabytes, and on a network share every byte counts.
pub fn flac_blocks(path: &Path, want: impl Fn(u8) -> bool) -> Result<(Vec<Block>, u64), String> {
    let error = |error: io::Error| format!("it can't be read: {error}");
    let mut file = File::open(path).map_err(error)?;
    let size = file.metadata().map_err(error)?.len();
    let start = after_id3(&mut file).map_err(error)?;
    file.seek(SeekFrom::Start(start)).map_err(error)?;
    let mut marker = [0u8; 4];
    if file.read_exact(&mut marker).is_err() || &marker != b"fLaC" {
        return Err("it isn't a FLAC file inside".to_string());
    }
    let mut blocks = Vec::new();
    let mut at = start + 4;
    loop {
        let mut header = [0u8; 4];
        file.read_exact(&mut header)
            .map_err(|_| "its metadata is cut short".to_string())?;
        let len = u64::from(u32::from_be_bytes([0, header[1], header[2], header[3]]));
        if at + 4 + len > size {
            return Err("its metadata is cut short".to_string());
        }
        let kind = header[0] & 0x7f;
        let body = if want(kind) {
            let mut body = vec![0u8; len as usize];
            file.read_exact(&mut body).map_err(error)?;
            body
        } else {
            file.seek(SeekFrom::Current(len as i64)).map_err(error)?;
            Vec::new()
        };
        blocks.push(Block { kind, len, body });
        at += 4 + len;
        if header[0] & 0x80 != 0 {
            return Ok((blocks, at));
        }
    }
}

impl Source {
    /// Reads `path`'s header. Says why it can't be cut, if it can't.
    pub fn open(path: &Path) -> Result<Source, String> {
        let extension = path
            .extension()
            .unwrap_or_default()
            .to_ascii_lowercase()
            .to_string_lossy()
            .into_owned();
        if let Some(codec) = Codec::of(path) {
            return Self::packed(path, codec);
        }
        match extension.as_str() {
            "wav" => Self::wav(path),
            _ => Self::flac(path),
        }
    }

    fn packed(path: &Path, codec: Codec) -> Result<Source, String> {
        let header = packed::header(path, codec).map_err(|refused| refused.why)?;
        let source = Source {
            path: path.to_path_buf(),
            format: header.format,
            frames: header.frames,
            block: None,
            md5: None,
            kind: Kind::Packed(codec),
        };
        source.check_bits()?;
        Ok(source)
    }

    /// The format it's in, if it's one FFmpeg decodes.
    pub fn codec(&self) -> Option<Codec> {
        match self.kind {
            Kind::Packed(codec) => Some(codec),
            _ => None,
        }
    }

    fn flac(path: &Path) -> Result<Source, String> {
        let (blocks, _) = flac_blocks(path, |kind| kind == STREAMINFO)?;
        let info = match blocks.first() {
            Some(Block {
                kind: STREAMINFO,
                body,
                ..
            }) if body.len() >= 34 => body,
            _ => return Err("its STREAMINFO is missing".to_string()),
        };
        let min_block = u64::from(u16::from_be_bytes([info[0], info[1]]));
        let max_block = u64::from(u16::from_be_bytes([info[2], info[3]]));
        let packed = u64::from_be_bytes(info[10..18].try_into().expect("8 bytes"));
        let format = Format {
            rate: (packed >> 44) as u32,
            channels: ((packed >> 41) & 0x7) as u32 + 1,
            bits: ((packed >> 36) & 0x1f) as u32 + 1,
        };
        let total = packed & 0xf_ffff_ffff;
        let md5: [u8; 16] = info[18..34].try_into().expect("16 bytes");
        let source = Source {
            path: path.to_path_buf(),
            format,
            frames: (total > 0).then_some(total),
            block: (min_block == max_block).then_some(max_block),
            md5: (md5 != [0; 16]).then_some(md5),
            kind: Kind::Flac,
        };
        source.check_bits()?;
        Ok(source)
    }

    fn wav(path: &Path) -> Result<Source, String> {
        let error = |error: io::Error| format!("it can't be read: {error}");
        let mut file = File::open(path).map_err(error)?;
        let mut riff = [0u8; 12];
        file.read_exact(&mut riff)
            .map_err(|_| "it isn't a WAV file inside".to_string())?;
        if &riff[..4] != b"RIFF" || &riff[8..] != b"WAVE" {
            return Err("it isn't a WAV file inside".to_string());
        }
        let size = file.metadata().map_err(error)?.len();
        let mut format = None;
        let mut at = 12u64;
        loop {
            let mut header = [0u8; 8];
            file.read_exact(&mut header)
                .map_err(|_| "it has no audio in it".to_string())?;
            let len = u64::from(u32::from_le_bytes(header[4..].try_into().expect("4 bytes")));
            at += 8;
            match &header[..4] {
                b"fmt " => {
                    let mut body = vec![0u8; len.min(64) as usize];
                    file.read_exact(&mut body).map_err(error)?;
                    if body.len() < 16 {
                        return Err("its format chunk is too short".to_string());
                    }
                    let tag = u16::from_le_bytes([body[0], body[1]]);
                    if tag != 1 && !(tag == 0xfffe && body.get(24..26) == Some(&[1, 0])) {
                        return Err("it isn't plain PCM".to_string());
                    }
                    format = Some(Format {
                        channels: u32::from(u16::from_le_bytes([body[2], body[3]])),
                        rate: u32::from_le_bytes(body[4..8].try_into().expect("4 bytes")),
                        bits: u32::from(u16::from_le_bytes([body[14], body[15]])),
                    });
                }
                b"data" => {
                    let format =
                        format.ok_or_else(|| "its audio comes before its format".to_string())?;
                    // Before anything is divided by the size of a frame, which a damaged header
                    // can make zero.
                    format.check()?;
                    // A WAV's 8-bit samples are unsigned, unlike every other size.
                    if format.bits == 8 {
                        return Err("its samples are 8-bit".to_string());
                    }
                    // Some writers leave the size at its largest, meaning to the end.
                    let len = len.min(size.saturating_sub(at));
                    let frame = format.frame_bytes();
                    return Ok(Source {
                        path: path.to_path_buf(),
                        format,
                        frames: Some(len / frame),
                        block: None,
                        md5: None,
                        kind: Kind::Wav {
                            data: at,
                            len: len / frame * frame,
                        },
                    });
                }
                _ => {}
            }
            at += len + (len & 1);
            file.seek(SeekFrom::Start(at)).map_err(error)?;
        }
    }

    fn check_bits(&self) -> Result<(), String> {
        self.format.check()
    }

    /// `frames` of silence in `format`, read as if from a file.
    pub fn silence(frames: u64, format: Format) -> Source {
        Source {
            path: PathBuf::from("silence"),
            format,
            frames: Some(frames),
            block: None,
            md5: None,
            kind: Kind::Silence,
        }
    }

    /// Its samples, from the start.
    pub fn read(&self, tools: &Tools) -> Result<Pcm, String> {
        let error = |error: io::Error| format!("it can't be read: {error}");
        match self.kind {
            Kind::Silence => {
                let bytes = self.frames.unwrap_or(0) * self.format.frame_bytes();
                Ok(Pcm::Silence(io::repeat(0).take(bytes)))
            }
            Kind::Wav { data, len } => {
                let mut file = File::open(&self.path).map_err(error)?;
                file.seek(SeekFrom::Start(data)).map_err(error)?;
                Ok(Pcm::Wav(file.take(len)))
            }
            Kind::Packed(_) => Pcm::child(
                ffmpeg_decoding(&tools.ffmpeg, &self.path, self.format.bits),
                &tools.ffmpeg,
                true,
            ),
            Kind::Flac => self.flac_decoding(tools, false),
        }
    }

    /// Its samples, from the start, and past any damage: a FLAC frame that doesn't decode comes
    /// out as silence, where `read` stops. Only ever used to find where its audio is, never to
    /// prove anything, since the silence isn't its audio.
    pub fn read_leniently(&self, tools: &Tools) -> Result<Pcm, String> {
        match self.kind {
            Kind::Flac => self.flac_decoding(tools, true),
            _ => self.read(tools),
        }
    }

    fn flac_decoding(&self, tools: &Tools, lenient: bool) -> Result<Pcm, String> {
        let file = File::open(&self.path).map_err(|error| format!("it can't be read: {error}"))?;
        // From stdin, so that no name can be taken for an option.
        let mut flac = Command::new(&tools.flac);
        flac.args([
            "-d",
            "-c",
            "-s",
            "--force-raw-format",
            "--endian=little",
            "--sign=signed",
        ]);
        if lenient {
            flac.arg("-F");
        }
        flac.arg("-").stdin(file);
        let mut pcm = Pcm::child(flac, &tools.flac, false)?;
        if !lenient && let Pcm::Decoder { whole, .. } = &mut pcm {
            *whole = Some((self.frames.unwrap_or(0), self.format.frame_bytes()));
        }
        Ok(pcm)
    }
}

/// FFmpeg decoding Monkey's Audio, WavPack or TAK at `path` to little-endian signed samples of
/// `bits` on its stdout, saying anything wrong on its stderr: the one way both CUE Medic and
/// `draudio check` decode them. Every frame's checksum is checked, and a frame that fails stops
/// it: without `explode`, FFmpeg says a WavPack block's CRC is wrong and hands on its samples.
pub fn ffmpeg_decoding(ffmpeg: &str, path: &Path, bits: u32) -> Command {
    let (codec, muxer) = match bits {
        8 => ("pcm_s8", "s8"),
        16 => ("pcm_s16le", "s16le"),
        24 => ("pcm_s24le", "s24le"),
        _ => ("pcm_s32le", "s32le"),
    };
    // Without the prefix, a colon in the path would make it a URL.
    let mut url = OsString::from("file:");
    url.push(path);
    let mut command = Command::new(ffmpeg);
    command
        .args(["-nostdin", "-hide_banner", "-v", "error"])
        .args(["-err_detect", "crccheck+explode", "-xerror", "-i"])
        .arg(url)
        .args(["-map", "0:a:0", "-c:a", codec, "-f", muxer, "pipe:1"])
        .stdin(Stdio::null());
    command
}

/// Samples being read.
pub enum Pcm {
    /// From a decoder. A strict one fails if it says anything at all, since FFmpeg can report a
    /// damaged frame and still end well.
    Decoder {
        child: Child,
        stdout: ChildStdout,
        messages: Option<JoinHandle<String>>,
        strict: bool,
        /// Bytes read so far.
        read: u64,
        /// For `flac`, the frames its STREAMINFO counts and the bytes of each: a failure once
        /// every one is out is something after the audio, and not a fault in it.
        whole: Option<(u64, u64)>,
    },
    Wav(Take<File>),
    Silence(Take<Repeat>),
}

impl Read for Pcm {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        match self {
            Pcm::Decoder { stdout, read, .. } => {
                let got = stdout.read(buffer)?;
                *read += got as u64;
                Ok(got)
            }
            Pcm::Wav(file) => file.read(buffer),
            Pcm::Silence(zeros) => zeros.read(buffer),
        }
    }
}

impl Pcm {
    /// Samples from a decoder `command`, such as `ffmpeg_decoding`'s, held strictly: anything it
    /// says fails it.
    pub fn decoding(command: Command, name: &str) -> Result<Pcm, String> {
        Pcm::child(command, name, true)
    }

    fn child(mut command: Command, name: &str, strict: bool) -> Result<Pcm, String> {
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|error| format!("{name} can't be run: {error}"))?;
        let stdout = child.stdout.take().expect("stdout was piped");
        let mut stderr = child.stderr.take().expect("stderr was piped");
        let messages = thread::spawn(move || {
            let mut text = String::new();
            let _ = stderr.read_to_string(&mut text);
            text
        });
        Ok(Pcm::Decoder {
            child,
            stdout,
            messages: Some(messages),
            strict,
            read: 0,
            whole: None,
        })
    }

    /// Says whether every sample came out: a decoder that stopped partway fails.
    pub fn finish(mut self) -> Result<(), String> {
        let Pcm::Decoder {
            child,
            messages,
            strict,
            read,
            whole,
            ..
        } = &mut self
        else {
            return Ok(());
        };
        let status = child
            .wait()
            .map_err(|error| format!("the decoder failed: {error}"))?;
        let messages = messages
            .take()
            .and_then(|messages| messages.join().ok())
            .unwrap_or_default();
        let message = messages
            .lines()
            .map(without_source)
            .find(|line| !line.is_empty());
        let junk_after = whole.is_some_and(|(frames, frame)| {
            frame != 0
                && *read % frame == 0
                && crate::health::only_junk_after(&messages, frames, *read / frame)
        });
        match message {
            _ if !status.success() && !junk_after => Err(format!(
                "it doesn't decode whole: {}",
                message.unwrap_or("the decoder failed")
            )),
            Some(message) if *strict => Err(format!(
                "it decodes, but the decoder said \"{message}\", so it isn't trusted"
            )),
            _ => Ok(()),
        }
    }
}

/// A line of FFmpeg's without the parts it names in brackets, like `[ape @ 0x55a7dd00c940]`,
/// which say nothing to anyone but its developers.
fn without_source(line: &str) -> &str {
    let mut line = line.trim();
    while let Some(rest) = line.strip_prefix('[')
        && let Some(end) = rest.find("] ")
    {
        line = rest[end + 2..].trim_start();
    }
    line
}

impl Drop for Pcm {
    fn drop(&mut self) {
        if let Pcm::Decoder { child, .. } = self
            && child.try_wait().ok().flatten().is_none()
        {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Reads until `buffer` is full or the samples end, since a pipe gives them a piece at a time.
pub fn read_full(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while filled < buffer.len() {
        match reader.read(&mut buffer[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(filled)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav(format: Format, samples: &[u8]) -> Vec<u8> {
        let frame = format.frame_bytes() as u32;
        let mut bytes = b"RIFF".to_vec();
        bytes.extend_from_slice(&(36 + samples.len() as u32).to_le_bytes());
        bytes.extend_from_slice(b"WAVEfmt ");
        bytes.extend_from_slice(&16u32.to_le_bytes());
        bytes.extend_from_slice(&1u16.to_le_bytes());
        bytes.extend_from_slice(&(format.channels as u16).to_le_bytes());
        bytes.extend_from_slice(&format.rate.to_le_bytes());
        bytes.extend_from_slice(&(format.rate * frame).to_le_bytes());
        bytes.extend_from_slice(&(frame as u16).to_le_bytes());
        bytes.extend_from_slice(&(format.bits as u16).to_le_bytes());
        // A chunk of another kind, of odd length, before the audio.
        bytes.extend_from_slice(b"LIST");
        bytes.extend_from_slice(&3u32.to_le_bytes());
        bytes.extend_from_slice(b"abc\0");
        bytes.extend_from_slice(b"data");
        bytes.extend_from_slice(&(samples.len() as u32).to_le_bytes());
        bytes.extend_from_slice(samples);
        bytes
    }

    #[test]
    fn reads_a_wavs_samples() {
        let dir = std::env::temp_dir().join(format!("draudio-pcm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("image.wav");
        let samples: Vec<u8> = (0..4000u32).map(|n| (n * 7) as u8).collect();
        std::fs::write(&path, wav(CD, &samples)).unwrap();
        let source = Source::open(&path).unwrap();
        assert_eq!(source.format, CD);
        assert_eq!(source.frames, Some(1000));
        let mut read = Vec::new();
        let tools = Tools {
            flac: "flac".to_string(),
            ffmpeg: "ffmpeg".to_string(),
        };
        let mut pcm = source.read(&tools).unwrap();
        pcm.read_to_end(&mut read).unwrap();
        pcm.finish().unwrap();
        assert_eq!(read, samples);
        let mono8 = Format {
            rate: 8000,
            channels: 1,
            bits: 8,
        };
        std::fs::write(&path, wav(mono8, &samples)).unwrap();
        assert!(Source::open(&path).is_err(), "8-bit WAV is unsigned");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_wav_whose_header_says_no_channels_or_bits_is_refused_not_a_crash() {
        let dir = std::env::temp_dir().join(format!("draudio-pcm-zero-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("image.wav");
        let samples = vec![1u8; 4000];
        for (channels, bits, says) in [(0, 16, "no audio"), (2, 0, "0-bit"), (2, 12, "12-bit")] {
            let format = Format {
                rate: 44_100,
                channels,
                bits,
            };
            std::fs::write(&path, wav(format, &samples)).unwrap();
            let refused = Source::open(&path).unwrap_err();
            assert!(
                refused.contains(says),
                "{channels} channels, {bits} bits: {refused}"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ffmpegs_messages_lose_the_names_in_brackets() {
        assert_eq!(
            without_source("[wavpack @ 0x55d6d7e20f80] CRC error"),
            "CRC error"
        );
        assert_eq!(
            without_source(
                "[aist#0:0/ape @ 0x55a7dd010380] [dec:ape @ 0x55a7dd00c180] Decoding error: \
                 Invalid data found when processing input"
            ),
            "Decoding error: Invalid data found when processing input"
        );
        assert_eq!(without_source("  flac: ERROR  "), "flac: ERROR");
        assert_eq!(without_source("[unclosed bracket"), "[unclosed bracket");
    }

    #[test]
    fn formats() {
        assert_eq!(CD.frame_bytes(), 4);
        let hires = Format {
            rate: 96_000,
            channels: 2,
            bits: 24,
        };
        assert_eq!(hires.frame_bytes(), 6);
        assert_eq!(hires.describe(), "24-bit stereo at 96 kHz");
    }
}
