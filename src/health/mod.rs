//! Is the audio in a file whole? Everything here only reads: what's lost can't be put back, so
//! the most that can be done is to say which files need replacing (`docs/SPEC.md` §9).

mod ffmpeg;
mod flac;
pub(crate) use flac::only_junk_after;
mod held;
mod mp3;
mod mp4;
pub use mp4::Alac;
mod ogg;
mod riff;
mod wavpack;

use std::fmt;
use std::io;
use std::path::Path;

use ffmpeg::{Checksums, Decoded, Input};

use crate::medic::packed::{self, Codec, Refusal};

use crate::sound::graph::{self, Audio, Drawing, Keeper, Picture, Plot, Size};
use crate::sound::{Finding, Listener, Sound, Span};

#[derive(Debug, Clone, PartialEq)]
pub enum Problem {
    /// Nothing in the file reads as audio.
    NoAudio,
    /// A stretch inside the song that isn't audio, `at` seconds in.
    Hole { at: f64, seconds: f64 },
    /// The audio stops before the file's own header says it should.
    EndsEarly { seconds: f64 },
    /// Frames that are there but aren't what was written, the first of them `at` seconds in.
    Damaged { frames: u64, at: f64 },
    /// The audio stops `at` seconds in, with nothing to say how much more there should be.
    CutOff { at: f64 },
    /// The decoder couldn't get through it. `at` is how far it got, if it said.
    Undecodable { at: Option<f64> },
    /// It decodes, but not to the audio that `proof` says was encoded.
    WrongAudio { proof: &'static str },
}

fn time(seconds: f64) -> String {
    let whole = seconds as u64;
    format!("{}:{:02}", whole / 60, whole % 60)
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Problem::NoAudio => f.write_str("no audio found"),
            Problem::Hole { at, seconds } => {
                write!(f, "{seconds:.1} seconds missing at {}", time(*at))
            }
            Problem::EndsEarly { seconds } => write!(f, "ends {seconds:.1} seconds early"),
            Problem::Damaged { frames: 1, at } => write!(f, "a damaged frame at {}", time(*at)),
            Problem::Damaged { frames, at } => {
                write!(f, "{frames} damaged frames, the first at {}", time(*at))
            }
            Problem::CutOff { at } => write!(f, "stops at {} before its proper end", time(*at)),
            Problem::Undecodable { at: Some(at) } => write!(f, "won't decode at {}", time(*at)),
            Problem::Undecodable { at: None } => f.write_str("won't decode"),
            Problem::WrongAudio { proof } => write!(f, "the audio doesn't match its {proof}"),
        }
    }
}

/// How far a check got, which is what a clean result is worth. The strongest comes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Depth {
    /// Decoded, and every sample matches the file's MD5.
    Md5,
    /// Decoded, and checksums covering all of its audio match.
    Checksums,
    /// Decoded, and it matches its encoder's checksum once a volume edit is undone. So apart from
    /// that it's exactly what was encoded, though that edit is in the audio itself.
    VolumeEdited,
    /// Decoded without an error, with nothing in the file to compare the audio with.
    Decoded,
    /// Its structure and any checksums were checked, without decoding.
    Structure,
}

/// What a check found, and how far it got.
pub type Health = (Vec<Problem>, Depth);

/// What's worse in `after` than in `before`, if anything. A file that was damaged already can
/// only get worse by a problem it didn't have.
pub fn got_worse(before: &Health, after: &Health) -> Option<String> {
    let known: Vec<String> = before.0.iter().map(ToString::to_string).collect();
    let new_problem = after
        .0
        .iter()
        .map(ToString::to_string)
        .find(|problem| !known.contains(problem));
    new_problem.or_else(|| {
        (after.1 > before.1).then(|| "its audio can't be proved as it could before".to_string())
    })
}

/// The commands to decode with. Files with no decoder only get their structure checked.
#[derive(Debug, Clone, Default)]
pub struct Decoders {
    pub flac: Option<String>,
    pub ffmpeg: Option<String>,
}

/// Decodes `input` if no problems have turned up, because a file known to be damaged needs no
/// more proof. `clean` is what a pass is worth, and a decoder that couldn't try is no pass at all.
/// `every_kind` names FFmpeg's decoder when it takes every kind of the format, so that FFmpeg
/// having it and still not starting is damage; otherwise it may simply not take this kind.
fn decode(
    problems: Vec<Problem>,
    decoder: Option<&str>,
    input: Input,
    clean: Depth,
    checksums: Checksums,
    every_kind: Option<&str>,
) -> io::Result<Health> {
    let Some(command) = decoder.filter(|_| problems.is_empty()) else {
        return Ok((problems, Depth::Structure));
    };
    Ok(match ffmpeg::decode(command, &input, checksums)? {
        Decoded::Clean => (problems, clean),
        Decoded::Failed(problem) => (vec![problem], clean),
        Decoded::Refused if every_kind.is_some_and(|name| ffmpeg::has_decoder(command, name)) => {
            (vec![Problem::Undecodable { at: Some(0.0) }], clean)
        }
        Decoded::Unable | Decoded::Refused => (problems, Depth::Structure),
    })
}

/// Monkey's Audio, WavPack or TAK whose header is of a kind CUE Medic cuts, decoded as CUE Medic
/// decodes it, and held to the header's length.
fn packed_health(
    command: &str,
    path: &Path,
    codec: Codec,
    header: packed::Header,
) -> io::Result<Health> {
    let format = header.format;
    let (decoded, frames) = ffmpeg::decode_counted(command, path, format)?;
    let seconds = |frames: u64| frames as f64 / f64::from(format.rate);
    Ok(match decoded {
        Decoded::Clean => match header.frames {
            Some(expected) if frames < expected => (
                vec![Problem::EndsEarly {
                    seconds: seconds(expected - frames),
                }],
                Depth::Checksums,
            ),
            Some(expected) if frames > expected => (
                vec![Problem::WrongAudio {
                    proof: "header's length",
                }],
                Depth::Checksums,
            ),
            _ => (Vec::new(), Depth::Checksums),
        },
        Decoded::Failed(problem) => (vec![problem], Depth::Checksums),
        // Nothing but its header has been read, and it's of a kind FFmpeg decodes. So if FFmpeg
        // has the decoder and still won't start, the rest of the file is damaged, where it used to
        // pass as checked without decoding.
        Decoded::Refused if ffmpeg::has_decoder(command, codec.decoder()) => (
            vec![Problem::Undecodable { at: Some(0.0) }],
            Depth::Checksums,
        ),
        Decoded::Refused | Decoded::Unable => (Vec::new(), Depth::Structure),
    })
}

/// The problems with a file's audio, how far the check got, or None if this format isn't covered
/// yet. M4A goes to the decoder by path because its own check doesn't read the audio, so each file
/// is only read once however it's checked.
pub fn check(path: &Path, decoders: &Decoders) -> io::Result<Option<Health>> {
    check_as(path, path, decoders)
}

/// As `check`, for a file whose own name doesn't say what it is, so that `named` has to.
pub fn check_as(path: &Path, named: &Path, decoders: &Decoders) -> io::Result<Option<Health>> {
    Ok(check_then(path, named, decoders, |_, _| ())?.map(|(health, ())| health))
}

/// What a file's check found, and what it sounds like.
pub struct Examined {
    pub health: Health,
    /// None if there's no decoder, or no audio came out of it.
    pub sound: Option<Sound>,
    /// The decoded audio, as much of it as the drawing asked for reads.
    pub audio: Audio,
    /// True if the format keeps everything, so that a lossy encoder's marks would mean something.
    pub lossless: bool,
}

impl Examined {
    /// What stands out about how the file sounds.
    pub fn findings(&self, path: &Path) -> Vec<Finding> {
        self.sound
            .as_ref()
            .map_or(Vec::new(), |sound| sound.findings(path, self.lossless))
    }

    /// A spectrogram of the file, which needs its audio to have been kept.
    pub fn graph(&self, path: &Path, size: Size) -> Picture {
        self.plotted(path, size, graph::draw)
    }

    /// What a graph of the file shows, handed to `draw`: its audio, what's missing from it, where
    /// its frequencies stop if that's a finding, and anything to say across it. A graph is drawn
    /// from this, and so is the TUI's plot in blocks, so the two can't disagree.
    pub fn plotted<R>(&self, path: &Path, size: Size, draw: impl FnOnce(&Plot) -> R) -> R {
        let findings = self.findings(path);
        let (rate, channels, decoded) = self.sound.as_ref().map_or((44100, 2, 0.0), |sound| {
            (sound.sample_rate, sound.channels, sound.seconds)
        });
        let is_flagged = |finding: &Finding| {
            matches!(
                finding,
                Finding::Lossy {
                    cutoff_hz: Some(_),
                    ..
                } | Finding::Upsampled { .. }
            )
        };
        let cutoff_hz = self
            .sound
            .as_ref()
            .and_then(|sound| sound.cutoff)
            .filter(|_| findings.iter().any(is_flagged))
            .map(|cutoff| cutoff.hz);
        let note = if self.sound.is_none() || decoded == 0.0 {
            Some("NO AUDIO")
        } else if findings
            .iter()
            .any(|f| *f == Finding::Silent || *f == Finding::TitledSilent)
        {
            Some("SILENT: EVERY SAMPLE IS ZERO")
        } else {
            None
        };
        let title = crate::text::shown(Path::new(path.file_name().unwrap_or_default()));
        let spans = missing(&self.health.0, decoded);
        draw(&Plot {
            title: &title,
            size,
            audio: &self.audio,
            sample_rate: rate,
            channels,
            missing: &spans,
            cutoff_hz,
            note,
        })
    }
}

/// What's missing from a recording, in the recording's own time, given how much of it decoded.
/// What's missing never reached the decoder, so a stretch cut from the end starts after all of the
/// decoded audio and every hole before it.
pub fn missing(problems: &[Problem], decoded_seconds: f64) -> Vec<Span> {
    let mut spans: Vec<Span> = problems
        .iter()
        .filter_map(|problem| match *problem {
            Problem::Hole { at, seconds } => Some(Span { start: at, seconds }),
            _ => None,
        })
        .collect();
    spans.sort_by(|a, b| a.start.total_cmp(&b.start));
    let holes: f64 = spans.iter().map(|span| span.seconds).sum();
    let ends_early = problems.iter().find_map(|problem| match *problem {
        Problem::EndsEarly { seconds } => Some(seconds),
        _ => None,
    });
    if let Some(seconds) = ends_early {
        spans.push(Span {
            start: decoded_seconds + holes,
            seconds,
        });
    }
    spans
}

/// The sample rate, channels and bits of an M4A's first audio track if it's ALAC, or None if it
/// isn't, as `draudio compare` reads it, and its length in frames, where its tables say plainly.
pub fn alac_format(path: &Path) -> io::Result<Option<Alac>> {
    mp4::alac_format(path)
}

/// How much memory there's room for, as `check` shares it out: what the system has available,
/// or less under a control group's limit.
pub fn memory_room() -> Option<u64> {
    held::room()
}

/// True if the format can't have lost anything of its own accord.
fn is_lossless(path: &Path) -> bool {
    let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
    match extension.to_str() {
        Some("flac" | "wav" | "aif" | "aiff" | "aifc" | "wv" | "ape" | "tak") => true,
        Some("m4a" | "mp4") => mp4::is_lossless(path).unwrap_or(false),
        _ => false,
    }
}

/// As `check`, and listens to the audio as well. That takes a decoder of its own, because `flac`
/// won't both test a file and hand over its audio, but it's fed from the same read of the file.
/// A damaged file is still listened to, as far as it goes. With `drawing`, the audio is kept for
/// it: only what it reads, where the file's exact length is known before it's decoded, which a
/// healthy FLAC's header says, or else all of it.
pub fn examine(
    path: &Path,
    decoders: &Decoders,
    drawing: Option<Drawing>,
) -> io::Result<Option<Examined>> {
    let listen = |input: Input, frames: Option<u64>| -> io::Result<(Option<Sound>, Audio)> {
        let Some(command) = decoders.ffmpeg.as_deref() else {
            return Ok((None, Audio::default()));
        };
        let heard = ffmpeg::pcm(
            command,
            input,
            |format| {
                let listener = Listener::new(format.sample_rate, format.channels);
                let keeper = match (drawing, frames) {
                    (None, _) => None,
                    (Some(drawing), Some(frames)) => Some(Keeper::for_drawing(
                        drawing,
                        frames,
                        format.sample_rate,
                        format.channels,
                    )),
                    (Some(_), None) => Some(Keeper::all()),
                };
                (listener, keeper, format)
            },
            |(listener, keeper, _), samples| {
                listener.hear(samples);
                if let Some(keeper) = keeper {
                    keeper.add(samples);
                }
            },
        )?;
        let Some((listener, keeper, format)) = heard else {
            return Ok((None, Audio::default()));
        };
        let wanted = frames.map(|frames| frames * format.channels.max(1) as u64);
        let audio = match keeper.map(|keeper| keeper.finish(wanted)) {
            None => Audio::default(),
            Some(Some(audio)) => audio,
            // It came out another length than its header said, so what was kept isn't what the
            // drawing reads: it's decoded again, and all of it kept.
            Some(None) => ffmpeg::pcm(
                command,
                input,
                |_| Keeper::all(),
                |keeper, samples| {
                    keeper.add(samples);
                },
            )?
            .and_then(|keeper| keeper.finish(None))
            .unwrap_or_default(),
        };
        Ok((Some(listener.finish()), audio))
    };
    let Some((health, heard)) = check_then(path, path, decoders, listen)? else {
        return Ok(None);
    };
    let (sound, audio) = heard?;
    Ok(Some(Examined {
        health,
        sound,
        audio,
        lossless: is_lossless(path),
    }))
}

/// Checks a file, then hands `then` the file's audio, so that it isn't read twice, and how many
/// frames it decodes to, if that's known for certain before it's decoded: a FLAC that passed its
/// check, whose header says.
fn check_then<T>(
    path: &Path,
    named: &Path,
    decoders: &Decoders,
    then: impl FnOnce(Input, Option<u64>) -> T,
) -> io::Result<Option<(Health, T)>> {
    let ffmpeg = decoders.ffmpeg.as_deref();
    let piped = |format, audio| Input::Piped { format, audio };
    let extension = named.extension().unwrap_or_default().to_ascii_lowercase();
    let checked = match extension.to_str() {
        Some("mp3" | "mp2") => {
            let data = held::read(path)?;
            let (problems, audio, clean) = mp3::check(&data);
            let input = piped("mp3", &data[audio]);
            let health = decode(problems, ffmpeg, input, clean, Checksums::Logged, None)?;
            (health, then(input, None))
        }
        Some("flac") => {
            let data = held::read(path)?;
            let health = flac::check_file(path, &data, decoders.flac.as_deref())?;
            let frames = health
                .0
                .is_empty()
                .then(|| flac::total_samples(&data))
                .flatten();
            (health, then(piped("flac", &data), frames))
        }
        Some("m4a" | "mp4") => {
            let input = Input::File(path);
            let problems = mp4::check(path)?;
            (
                decode(
                    problems,
                    ffmpeg,
                    input,
                    Depth::Decoded,
                    Checksums::Logged,
                    None,
                )?,
                then(input, None),
            )
        }
        Some("wav" | "aif" | "aiff" | "aifc") => (
            (riff::check(path)?, Depth::Structure),
            then(Input::File(path), None),
        ),
        Some("ogg" | "oga" | "opus" | "spx") => {
            let data = held::read(path)?;
            let input = piped("ogg", &data);
            let problems = ogg::check(&data);
            let health = decode(
                problems,
                ffmpeg,
                input,
                Depth::Checksums,
                Checksums::Logged,
                None,
            )?;
            (health, then(input, None))
        }
        Some("wv") => {
            let data = held::read(path)?;
            let input = piped("wv", &data);
            let problems = wavpack::check(&data);
            // The kinds CUE Medic cuts are decoded as it decodes them, and held to their length:
            // FFmpeg can decode a WavPack whose first block's header is damaged to the wrong
            // number of samples, or at the wrong rate, and end well. Lossy hybrid, floating point
            // and DSD, which FFmpeg decodes but nothing cuts, are decoded as other formats are.
            let health = match (packed::header(path, Codec::WavPack), ffmpeg) {
                (Ok(header), Some(command)) if problems.is_empty() => {
                    packed_health(command, path, Codec::WavPack, header)?
                }
                // FFmpeg decodes every kind of WavPack.
                _ => decode(
                    problems,
                    ffmpeg,
                    input,
                    Depth::Checksums,
                    Checksums::Fatal,
                    Some(Codec::WavPack.decoder()),
                )?,
            };
            (health, then(input, None))
        }
        // Read by path: FFmpeg seeks through Monkey's Audio by its table of frames. Every frame of
        // both has a checksum, of the samples in Monkey's Audio and of the coded frame in TAK.
        Some("ape" | "tak") => {
            let input = Input::File(path);
            let codec = Codec::of(named).expect("named by its extension");
            // A kind FFmpeg can't decode isn't covered, rather than damaged.
            let health = match packed::header(path, codec) {
                Err(refused) => match refused.kind {
                    Refusal::Unsupported => return Ok(None),
                    Refusal::Unreadable => return Err(io::Error::other(refused.why)),
                    Refusal::Damaged => (vec![Problem::NoAudio], Depth::Structure),
                },
                Ok(header) => match ffmpeg {
                    None => (Vec::new(), Depth::Structure),
                    Some(command) => packed_health(command, path, codec, header)?,
                },
            };
            (health, then(input, None))
        }
        _ => return Ok(None),
    };
    Ok(Some(checked))
}

/// How far into the file an ID3v2 tag runs, or 0 if it doesn't start with one.
fn after_id3v2(data: &[u8]) -> usize {
    match data {
        [b'I', b'D', b'3', _, _, flags, a, b, c, d, ..] => {
            let size = [a, b, c, d]
                .iter()
                .fold(0, |size, &&byte| (size << 7) | usize::from(byte & 0x7f));
            10 + size + if flags & 0x10 != 0 { 10 } else { 0 }
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOLE: Problem = Problem::Hole {
        at: 56.0,
        seconds: 9.7,
    };

    #[test]
    fn a_cut_off_file_is_missing_everything_after_the_audio() {
        let problems = [
            Problem::Damaged {
                frames: 1,
                at: 75.0,
            },
            Problem::EndsEarly { seconds: 409.0 },
        ];
        let spans = missing(&problems, 76.0);
        assert_eq!(
            spans,
            [Span {
                start: 76.0,
                seconds: 409.0
            }]
        );
    }

    #[test]
    fn holes_come_first_and_push_the_cut_off_end_back() {
        let problems = [
            Problem::EndsEarly { seconds: 1.5 },
            Problem::Hole {
                at: 3.0,
                seconds: 1.0,
            },
            Problem::Hole {
                at: 1.0,
                seconds: 1.0,
            },
        ];
        let spans = missing(&problems, 10.0);
        assert_eq!(spans[0].start, 1.0);
        assert_eq!(spans[1].start, 3.0);
        assert_eq!(
            spans[2],
            Span {
                start: 12.0,
                seconds: 1.5
            }
        );
    }

    #[test]
    fn a_whole_file_is_missing_nothing() {
        assert_eq!(missing(&[], 200.0), []);
    }

    #[test]
    fn lossless_formats_are_known_by_their_extension() {
        assert!(is_lossless(Path::new("a.FLAC")));
        assert!(is_lossless(Path::new("a.wv")));
        assert!(!is_lossless(Path::new("a.mp3")));
        assert!(!is_lossless(Path::new("a.opus")));
        assert!(!is_lossless(Path::new("/no/such/file.m4a")));
    }

    #[test]
    fn a_file_as_healthy_as_before_has_not_got_worse() {
        let same = (Vec::new(), Depth::Md5);
        assert_eq!(got_worse(&same, &same), None);
        let damaged = (vec![HOLE], Depth::Structure);
        assert_eq!(got_worse(&damaged, &damaged), None);
    }

    #[test]
    fn a_new_problem_is_worse() {
        let before = (Vec::new(), Depth::Decoded);
        let after = (vec![HOLE], Depth::Decoded);
        assert_eq!(got_worse(&before, &after), Some(HOLE.to_string()));
    }

    #[test]
    fn a_new_problem_on_a_damaged_file_is_worse_too() {
        let before = (vec![HOLE], Depth::Structure);
        let after = (vec![HOLE, Problem::NoAudio], Depth::Structure);
        assert_eq!(
            got_worse(&before, &after),
            Some("no audio found".to_string())
        );
    }

    #[test]
    fn losing_proof_is_worse() {
        let before = (Vec::new(), Depth::Md5);
        for weaker in [Depth::Checksums, Depth::Decoded, Depth::Structure] {
            assert!(got_worse(&before, &(Vec::new(), weaker)).is_some());
        }
    }

    #[test]
    fn gaining_proof_is_not_worse() {
        let before = (Vec::new(), Depth::Decoded);
        assert_eq!(got_worse(&before, &(Vec::new(), Depth::Checksums)), None);
    }
}
