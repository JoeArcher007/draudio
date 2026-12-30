//! Decoding everything but FLAC. FFmpeg exits 69 if `-max_error_rate` is passed, and nothing else
//! gives that code, so a decoder that isn't installed can't pass for a damaged file.

use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::thread;

use super::Problem;
use crate::medic::pcm;

const DECODE_FAILED: i32 = 69;

#[derive(Clone, Copy)]
pub enum Input<'a> {
    /// Only for what isn't in memory already. Formats that need seeking have to come this way:
    /// through a pipe, an M4A with `moov` at the end exits 0 without decoding anything.
    File(&'a Path),
    /// Audio that's been read already, so the file isn't read twice. This also leaves out whatever
    /// isn't audio, which FFmpeg would count as a failure.
    Piped {
        format: &'static str,
        audio: &'a [u8],
    },
}

/// FFmpeg's status when it has no decoder for the stream, the low byte of
/// `AVERROR_DECODER_NOT_FOUND`.
const NO_DECODER: i32 = 8;
/// FFmpeg's status when a signal stopped it, as Ctrl-C in the terminal does.
const STOPPED: i32 = 255;

pub enum Decoded {
    Clean,
    Failed(Problem),
    /// FFmpeg couldn't try, which says nothing about the file: it has no decoder for it, or it was
    /// stopped.
    Unable,
    /// FFmpeg wouldn't start on the file. That's damage only where its header has been read as
    /// FFmpeg reads it, and FFmpeg has the decoder (`has_decoder`): otherwise it's as `Unable`.
    Refused,
}

/// True if FFmpeg has the decoder named `name`, by its own name for it, like `ape`.
pub fn has_decoder(command: &str, name: &str) -> bool {
    Command::new(command)
        .args(["-hide_banner", "-v", "quiet", "-h"])
        .arg(format!("decoder={name}"))
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .is_ok_and(|output| {
            output
                .stdout
                .starts_with(format!("Decoder {name} ").as_bytes())
        })
}

/// Tells FFmpeg where the audio comes from, and returns what has to be fed to it through a pipe.
fn add_input<'a>(ffmpeg: &mut Command, input: &Input<'a>) -> Option<&'a [u8]> {
    match input {
        Input::File(path) => {
            // Without the prefix, a colon in the path would make it a URL.
            let mut url = OsString::from("file:");
            url.push(path);
            ffmpeg.arg("-i").arg(url);
            None
        }
        Input::Piped { format, audio } => {
            ffmpeg.args(["-f", format, "-i", "pipe:0"]);
            Some(*audio)
        }
    }
}

/// How much a failed checksum counts for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Checksums {
    /// A frame that fails is damaged, but the decoder may say so and still decode it, so it's
    /// left to what the format's own check finds.
    Logged,
    /// A frame that fails stops the decoder. WavPack, Monkey's Audio and TAK need this: without
    /// it, FFmpeg says a WavPack block's CRC is wrong, hands on its samples, and ends well.
    Fatal,
}

fn run(command: &str, input: &Input, checksums: Checksums, options: &[&str]) -> io::Result<Output> {
    let detect = match checksums {
        Checksums::Logged => "crccheck",
        Checksums::Fatal => "crccheck+explode",
    };
    let mut ffmpeg = Command::new(command);
    ffmpeg
        .args(["-nostdin", "-v", "quiet", "-err_detect", detect])
        .args(options);
    let audio = add_input(&mut ffmpeg, input);
    let mut child = ffmpeg
        .args(["-map", "0:a", "-f", "null", "-"])
        .stdin(if audio.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdin = child.stdin.take();
    thread::scope(|scope| {
        if let (Some(mut stdin), Some(audio)) = (stdin, audio) {
            // A decoder that stops early closes the pipe, which is an answer and not an error.
            scope.spawn(move || stdin.write_all(audio));
        }
        child.wait_with_output()
    })
}

/// What's coming out of a decoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Format {
    pub sample_rate: u32,
    pub channels: usize,
}

const WAV_FLOAT: u16 = 3;
/// What FFmpeg writes instead for audio above 48 kHz or with more than two channels, with the real
/// format further on.
const WAV_EXTENSIBLE: u16 = 0xfffe;
const WAV_SUBFORMAT: usize = 24;

/// The format FFmpeg's WAV header states, and how far into `header` the audio starts, or None if
/// more of it is needed. FFmpeg has to be asked for 32-bit floats, so nothing else is accepted.
fn wav_header(header: &[u8]) -> io::Result<Option<(Format, usize)>> {
    let invalid = |why: &str| io::Error::new(io::ErrorKind::InvalidData, why.to_string());
    let Some(start) = header.get(..12) else {
        return Ok(None);
    };
    if &start[..4] != b"RIFF" || &start[8..] != b"WAVE" {
        return Err(invalid("the decoder's output isn't WAV"));
    }
    let mut at = 12;
    let mut format = None;
    while let Some(chunk) = header.get(at..at + 8) {
        let size = u32::from_le_bytes(chunk[4..].try_into().unwrap()) as usize;
        if &chunk[..4] == b"data" {
            return match format {
                Some(format) => Ok(Some((format, at + 8))),
                None => Err(invalid("the decoder's output has no format")),
            };
        }
        let Some(body) = header.get(at + 8..at + 8 + size) else {
            return Ok(None);
        };
        if &chunk[..4] == b"fmt " && size >= 16 {
            let number = |at: usize| {
                let bytes = body.get(at..at + 2).unwrap_or(&[0, 0]);
                u16::from_le_bytes([bytes[0], bytes[1]])
            };
            let code = match number(0) {
                WAV_EXTENSIBLE => number(WAV_SUBFORMAT),
                code => code,
            };
            if code != WAV_FLOAT || number(14) != 32 || number(2) == 0 {
                return Err(invalid("the decoder's output isn't 32-bit floats"));
            }
            format = Some(Format {
                sample_rate: u32::from_le_bytes(body[4..8].try_into().unwrap()),
                channels: usize::from(number(2)),
            });
        }
        at += 8 + size + size % 2;
    }
    Ok(None)
}

/// How much to ask for at a time, which also keeps each block handed on a sensible size.
const BLOCK: usize = 1 << 18;

/// Decodes the first audio stream, handing it on in blocks of whole samples, with every channel's
/// sample side by side. `start` gets the format before the first block, and returns what's
/// listening. A file that can't be decoded all the way is heard as far as it goes, since what's
/// left is what there is to measure. Returns None if no audio came out.
pub fn pcm<T>(
    command: &str,
    input: Input,
    start: impl FnOnce(Format) -> T,
    mut hear: impl FnMut(&mut T, &[f32]),
) -> io::Result<Option<T>> {
    let mut ffmpeg = Command::new(command);
    ffmpeg.args(["-nostdin", "-v", "quiet"]);
    let audio = add_input(&mut ffmpeg, &input);
    let mut child = ffmpeg
        .args(["-map", "0:a:0", "-map_metadata", "-1", "-bitexact"])
        .args(["-c:a", "pcm_f32le", "-f", "wav", "pipe:1"])
        .stdin(if audio.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take().expect("stdout was piped");
    let heard = thread::scope(|scope| {
        if let (Some(mut stdin), Some(audio)) = (stdin, audio) {
            // A decoder that stops early closes the pipe, which is an answer and not an error.
            scope.spawn(move || stdin.write_all(audio));
        }
        let heard = listen_to(&mut stdout, start, &mut hear);
        if heard.is_err() {
            // Nothing's reading now, so the decoder would wait for ever to write its output, and
            // the thread above would wait for ever to feed it.
            let _ = child.kill();
        }
        heard
    });
    drop(stdout);
    child.wait()?;
    heard
}

fn listen_to<T>(
    stdout: &mut impl Read,
    start: impl FnOnce(Format) -> T,
    hear: &mut impl FnMut(&mut T, &[f32]),
) -> io::Result<Option<T>> {
    let mut bytes = vec![0; BLOCK];
    let mut have = 0;
    let mut listening = None;
    let mut start = Some(start);
    let mut samples = Vec::with_capacity(BLOCK / 4);
    loop {
        let read = stdout.read(&mut bytes[have..])?;
        have += read;
        if listening.is_none() {
            let Some((format, audio)) = wav_header(&bytes[..have])? else {
                if read == 0 {
                    return Ok(None);
                }
                continue;
            };
            let start = start.take().expect("the format only comes once");
            listening = Some((start(format), format.channels));
            bytes.copy_within(audio..have, 0);
            have -= audio;
        }
        let (listener, channels) = listening.as_mut().expect("it's just been set");
        let whole = have - have % (4 * *channels);
        samples.clear();
        let (whole_samples, _) = bytes[..whole].as_chunks::<4>();
        samples.extend(
            whole_samples
                .iter()
                .map(|&sample| f32::from_le_bytes(sample)),
        );
        if !samples.is_empty() {
            hear(listener, &samples);
        }
        bytes.copy_within(whole..have, 0);
        have -= whole;
        if read == 0 {
            return Ok(listening.map(|(listener, _)| listener));
        }
    }
}

/// How far `-progress` got. It says `N/A` until the first frame comes out.
fn last_time(progress: &str) -> f64 {
    progress
        .lines()
        .filter_map(|line| line.strip_prefix("out_time_us="))
        .filter_map(|time| time.parse::<f64>().ok())
        .next_back()
        .map_or(0.0, |microseconds| microseconds / 1e6)
}

/// Decodes every audio stream. A failure takes a second run, which stops at the first bad frame
/// to say where it is, and those are rare enough that the normal case shouldn't pay for it.
pub fn decode(command: &str, input: &Input, checksums: Checksums) -> io::Result<Decoded> {
    let output = run(command, input, checksums, &["-max_error_rate", "0"])?;
    match output.status.code() {
        Some(0) => Ok(Decoded::Clean),
        Some(DECODE_FAILED) => {
            let output = run(
                command,
                input,
                checksums,
                &["-xerror", "-progress", "pipe:1"],
            )?;
            let progress = String::from_utf8_lossy(&output.stdout);
            Ok(Decoded::Failed(Problem::Undecodable {
                at: Some(last_time(&progress)),
            }))
        }
        Some(NO_DECODER | STOPPED) | None => Ok(Decoded::Unable),
        Some(_) => Ok(Decoded::Refused),
    }
}

/// Decodes Monkey's Audio, WavPack or TAK in `format` as CUE Medic does (`pcm::ffmpeg_decoding`),
/// and counts the frames that came out: FFmpeg stops partway through a Monkey's Audio file whose
/// seek table is damaged, says nothing and ends well, so only its length against the header's
/// shows it. Anything FFmpeg says fails it too, as in CUE Medic.
pub fn decode_counted(
    command: &str,
    path: &Path,
    format: pcm::Format,
) -> io::Result<(Decoded, u64)> {
    let mut child = pcm::ffmpeg_decoding(command, path, format.bits)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().expect("stdout was piped");
    let mut stderr = child.stderr.take().expect("stderr was piped");
    let messages = thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stderr.read_to_end(&mut text);
        text
    });
    let mut buffer = vec![0u8; 1 << 20];
    let mut bytes = 0u64;
    let read = loop {
        match stdout.read(&mut buffer) {
            Ok(0) => break Ok(()),
            Ok(read) => bytes += read as u64,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => break Err(error),
        }
    };
    if read.is_err() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let said = messages
        .join()
        .unwrap_or_default()
        .iter()
        .any(|byte| !byte.is_ascii_whitespace());
    read?;
    let frames = bytes / format.frame_bytes();
    let at = Some(frames as f64 / f64::from(format.rate));
    let decoded = match status.code() {
        Some(NO_DECODER | STOPPED) | None => Decoded::Unable,
        Some(0) if !said => Decoded::Clean,
        // Nothing came out: FFmpeg wouldn't start on it.
        _ if bytes == 0 => Decoded::Refused,
        // A frame that failed, or a message on a run that otherwise ended well.
        _ => Decoded::Failed(Problem::Undecodable { at }),
    };
    Ok((decoded, frames))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    #[test]
    fn the_last_time_reported_is_where_it_stopped() {
        let progress = "out_time_us=1000000\nprogress=continue\nout_time_us=12376236\n";
        assert_eq!(last_time(progress), 12.376236);
    }

    #[test]
    fn a_failure_before_any_audio_came_out_is_at_the_start() {
        assert_eq!(last_time("out_time_us=N/A\nprogress=end\n"), 0.0);
        assert_eq!(last_time(""), 0.0);
    }

    fn header(format_code: u16, bits: u16) -> Vec<u8> {
        let mut wav = b"RIFF\xff\xff\xff\xffWAVE".to_vec();
        wav.extend(b"LIST\x03\0\0\0abc\0");
        wav.extend(b"fmt \x12\0\0\0");
        wav.extend(format_code.to_le_bytes());
        wav.extend(2u16.to_le_bytes());
        wav.extend(44100u32.to_le_bytes());
        wav.extend(352800u32.to_le_bytes());
        wav.extend(8u16.to_le_bytes());
        wav.extend(bits.to_le_bytes());
        wav.extend([0, 0]);
        wav.extend(b"data\xff\xff\xff\xff");
        wav
    }

    #[test]
    fn the_wav_header_says_what_is_coming_and_where() {
        let wav = header(WAV_FLOAT, 32);
        let format = Format {
            sample_rate: 44100,
            channels: 2,
        };
        assert_eq!(wav_header(&wav).unwrap(), Some((format, wav.len())));
    }

    #[test]
    fn part_of_a_wav_header_asks_for_more() {
        let wav = header(WAV_FLOAT, 32);
        for len in 0..wav.len() {
            assert_eq!(wav_header(&wav[..len]).unwrap(), None, "{len} bytes");
        }
    }

    #[test]
    fn floats_above_48_khz_come_in_the_extensible_header() {
        // FFmpeg's real output for a 96 kHz mono stream, cut off where the audio starts.
        let wav: &[u8] = &[
            0x52, 0x49, 0x46, 0x46, 0xff, 0xff, 0xff, 0xff, 0x57, 0x41, 0x56, 0x45, 0x66, 0x6d,
            0x74, 0x20, 0x28, 0x00, 0x00, 0x00, 0xfe, 0xff, 0x01, 0x00, 0x00, 0x77, 0x01, 0x00,
            0x00, 0xdc, 0x05, 0x00, 0x04, 0x00, 0x20, 0x00, 0x16, 0x00, 0x20, 0x00, 0x04, 0x00,
            0x00, 0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xaa,
            0x00, 0x38, 0x9b, 0x71, 0x64, 0x61, 0x74, 0x61, 0xff, 0xff, 0xff, 0xff,
        ];
        let format = Format {
            sample_rate: 96000,
            channels: 1,
        };
        assert_eq!(wav_header(wav).unwrap(), Some((format, wav.len())));
    }

    #[test]
    fn extensible_integers_are_refused() {
        let mut wav = header(WAV_EXTENSIBLE, 32);
        assert!(wav_header(&wav).is_err());
        wav.truncate(20);
        assert_eq!(wav_header(&wav).unwrap(), None);
    }

    /// A decoder that says something that isn't audio, then never reads its input or exits. It
    /// `exec`s so that, like FFmpeg, it's one process, which is all that killing it reaches.
    fn stubborn_decoder(name: &str) -> PathBuf {
        let path =
            std::env::temp_dir().join(format!("draudio-stubborn-{}-{name}", std::process::id()));
        fs::write(
            &path,
            "#!/bin/sh\nprintf 'this is not a wav header at all'\nexec sleep 60\n",
        )
        .unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[test]
    fn output_that_cant_be_understood_cant_hang_the_run() {
        // It's fed more than a pipe holds, so the thread feeding it would wait for ever too.
        let decoder = stubborn_decoder("feeding");
        let audio = vec![0; 8 << 20];
        let input = Input::Piped {
            format: "flac",
            audio: &audio,
        };
        let began = Instant::now();
        let heard = pcm(decoder.to_str().unwrap(), input, |_| (), |(), _| ());
        fs::remove_file(&decoder).unwrap();
        assert!(heard.is_err());
        assert!(began.elapsed() < Duration::from_secs(20));
    }

    #[test]
    fn a_decoder_that_wont_run_is_an_error_and_not_silence() {
        let input = Input::File(Path::new("/nothing"));
        assert!(pcm("/no/such/decoder", input, |_| (), |(), _| ()).is_err());
    }

    #[test]
    fn audio_that_isnt_floats_is_refused() {
        assert!(wav_header(&header(1, 16)).is_err());
        assert!(wav_header(b"OggS and something else entirely").is_err());
    }
}
