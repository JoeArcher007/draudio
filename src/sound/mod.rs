//! What a file sounds like, measured from its decoded audio. A file's checksums only say it's what
//! was encoded, and what was encoded might be silence, or a lossy file passed off as lossless, so
//! this listens to the audio itself (`docs/SPEC.md` §9). Everything here only reads.

mod font;
pub mod graph;
mod spectrum;

use std::fmt;
use std::path::Path;

pub use spectrum::Cutoff;
use spectrum::Spectra;

/// Anything under this is too quiet to hear: -60 dBFS.
pub(crate) const QUIET: f32 = 0.001;
/// Quiet stretches shorter than this are just the gaps in music.
const QUIET_SECONDS: f64 = 2.0;
/// How often to look at the level.
const BLOCK_SECONDS: f64 = 0.1;
/// Encoders' cliffs stop here: 320 kbps MP3 at about 20.2 kHz, Opus at 20.1. Real CDs mostly have
/// a cliff of their own from the converter or the mastering, but from about 20.4 kHz up, so a cliff
/// says nothing above this. Of 578 tracks AccurateRip proved, 2 had one between 20 kHz and here.
const LOSSY_BELOW_HZ: f64 = 20_200.0;
/// Dropouts in a thousand. 32 clean tracks had 0.7 at most, and most lossy files have 7 to 20.
const LOSSY_DROPOUTS: f64 = 3.0;
/// The most audio at 48 kHz or less reaches once it's been made a higher rate, filter and all.
/// FFmpeg's own resampler, the slowest of those tried, falls from a CD's 22 kHz with its middle
/// at 24.6 to 25.0 kHz, and from 48 kHz audio's 24 kHz at 26.7.
const CD_TOP_HZ: f64 = 27_000.0;
const CD_RATE: u32 = 48_000;
/// The title MusicBrainz gives a track that's silent on purpose.
const TITLED_SILENT: &str = "[silence]";

/// A stretch of a recording.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Span {
    pub start: f64,
    pub seconds: f64,
}

/// What was heard. Levels are linear, where a full-scale sample is 1.
#[derive(Debug, Clone, PartialEq)]
pub struct Sound {
    pub sample_rate: u32,
    pub channels: usize,
    /// How much audio came out of the decoder, which a damaged file can make shorter than it says.
    pub seconds: f64,
    pub peak: f64,
    pub rms: f64,
    pub channel_peaks: Vec<f64>,
    /// Stretches too quiet to hear, of `QUIET_SECONDS` or more.
    pub quiet: Vec<Span>,
    pub cutoff: Option<Cutoff>,
    /// How many in a thousand measurements of the top frequencies found them gone for a moment.
    pub dropouts: Option<f64>,
}

/// Takes audio in as it's decoded, so that nothing has to hold a whole file.
pub struct Listener {
    sample_rate: u32,
    channels: usize,
    frames: u64,
    peaks: Vec<f32>,
    energy: f64,
    block: u64,
    block_peak: f32,
    quiet_since: Option<u64>,
    quiet: Vec<Span>,
    spectra: Spectra,
}

impl Listener {
    pub fn new(sample_rate: u32, channels: usize) -> Listener {
        Listener {
            sample_rate,
            channels,
            frames: 0,
            peaks: vec![0.0; channels],
            energy: 0.0,
            block: (f64::from(sample_rate) * BLOCK_SECONDS) as u64,
            block_peak: 0.0,
            quiet_since: None,
            quiet: Vec::new(),
            spectra: Spectra::new(sample_rate),
        }
    }

    /// Takes samples with every channel's side by side.
    pub fn hear(&mut self, samples: &[f32]) {
        for frame in samples.chunks_exact(self.channels) {
            for (peak, sample) in self.peaks.iter_mut().zip(frame) {
                let level = sample.abs();
                *peak = peak.max(level);
                self.block_peak = self.block_peak.max(level);
                self.energy += f64::from(sample * sample);
            }
            self.spectra.hear(frame);
            self.frames += 1;
            if self.frames.is_multiple_of(self.block) {
                self.end_block();
            }
        }
    }

    /// Notes where a quiet stretch begins and ends, a block at a time.
    fn end_block(&mut self) {
        let start_of_block = self.frames - self.block;
        if self.block_peak < QUIET {
            self.quiet_since.get_or_insert(start_of_block);
        } else if let Some(since) = self.quiet_since.take() {
            self.add_quiet(since, start_of_block);
        }
        self.block_peak = 0.0;
    }

    fn add_quiet(&mut self, since: u64, until: u64) {
        let rate = f64::from(self.sample_rate);
        let seconds = (until - since) as f64 / rate;
        if seconds >= QUIET_SECONDS {
            self.quiet.push(Span {
                start: since as f64 / rate,
                seconds,
            });
        }
    }

    pub fn finish(mut self) -> Sound {
        if let Some(since) = self.quiet_since.take() {
            self.add_quiet(since, self.frames);
        }
        let channel_peaks: Vec<f64> = self.peaks.iter().map(|&p| f64::from(p)).collect();
        let samples = self.frames * self.channels as u64;
        Sound {
            sample_rate: self.sample_rate,
            channels: self.channels,
            seconds: self.frames as f64 / f64::from(self.sample_rate),
            peak: channel_peaks.iter().copied().fold(0.0, f64::max),
            rms: (self.energy / samples.max(1) as f64).sqrt(),
            channel_peaks,
            quiet: self.quiet,
            dropouts: self.spectra.dropouts(),
            cutoff: self.spectra.cutoff(),
        }
    }
}

/// Something about a file that its checksums can't show.
#[derive(Debug, Clone, PartialEq)]
pub enum Finding {
    /// Every sample is zero.
    Silent,
    /// There's something there, but it never gets loud enough to hear.
    Inaudible { peak_db: f64 },
    /// It's silent, and its title says it should be.
    TitledSilent,
    /// A lossless file with the marks of a lossy encoder, in the audio or the master it came from.
    Lossy {
        cutoff_hz: Option<f64>,
        dropouts: Option<f64>,
    },
    /// A file at a higher sample rate than its audio ever had.
    Upsampled { hz: f64, sample_rate: u32 },
}

impl Finding {
    /// True if this file has a problem, rather than something to be aware of.
    pub fn is_problem(&self) -> bool {
        matches!(self, Finding::Silent | Finding::Inaudible { .. })
    }

    /// What a report calls it, or None if it isn't worth a line.
    pub fn label(&self) -> Option<&'static str> {
        match self {
            Finding::Silent | Finding::Inaudible { .. } => Some("silent"),
            Finding::TitledSilent => None,
            Finding::Lossy { .. } => Some("lossy"),
            Finding::Upsampled { .. } => Some("upsampled"),
        }
    }
}

impl fmt::Display for Finding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const MARK: &str = "the mark of a lossy encoder";
        let khz = |hz: f64| hz / 1000.0;
        match self {
            Finding::Silent => f.write_str("every sample is zero"),
            Finding::Inaudible { peak_db } => {
                write!(f, "too quiet to hear: it never gets above {peak_db:.0} dB")
            }
            Finding::TitledSilent => f.write_str("silent, as its title says"),
            Finding::Lossy {
                cutoff_hz: Some(hz),
                dropouts: Some(dropouts),
            } => write!(
                f,
                "stops dead at {:.1} kHz, and the top drops out {dropouts:.1} times in 1,000, \
                 both {MARK}",
                khz(*hz)
            ),
            Finding::Lossy {
                cutoff_hz: Some(hz),
                dropouts: None,
            } => write!(f, "stops dead at {:.1} kHz, {MARK}", khz(*hz)),
            Finding::Lossy { dropouts, .. } => write!(
                f,
                "the top drops out {:.1} times in 1,000, {MARK}",
                dropouts.unwrap_or_default()
            ),
            Finding::Upsampled { hz, sample_rate } => write!(
                f,
                "a {:.1} kHz file with nothing above {:.1} kHz, so it was made from lower-rate audio",
                f64::from(*sample_rate) / 1000.0,
                khz(*hz)
            ),
        }
    }
}

impl Sound {
    /// What stands out about this audio. Lossy marks only mean something in a lossless file, and
    /// only `path`'s name can say that a silent track is meant to be.
    pub fn findings(&self, path: &Path, lossless: bool) -> Vec<Finding> {
        if self.seconds == 0.0 {
            return Vec::new();
        }
        if self.peak < f64::from(QUIET) {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            return vec![if name.to_lowercase().contains(TITLED_SILENT) {
                Finding::TitledSilent
            } else if self.peak == 0.0 {
                Finding::Silent
            } else {
                Finding::Inaudible {
                    peak_db: decibels(self.peak),
                }
            }];
        }
        if !lossless {
            return Vec::new();
        }
        let mut findings = Vec::new();
        let cutoff_hz = self
            .cutoff
            .map(|cutoff| cutoff.hz)
            .filter(|&hz| hz < LOSSY_BELOW_HZ);
        let dropouts = self.dropouts.filter(|&share| share >= LOSSY_DROPOUTS);
        if cutoff_hz.is_some() || dropouts.is_some() {
            findings.push(Finding::Lossy {
                cutoff_hz,
                dropouts,
            });
        }
        if let Some(cutoff) = self.cutoff
            && self.sample_rate > CD_RATE
            && cutoff.hz < CD_TOP_HZ
        {
            findings.push(Finding::Upsampled {
                hz: cutoff.hz,
                sample_rate: self.sample_rate,
            });
        }
        findings
    }
}

/// A linear level in decibels. Silence comes out as negative infinity.
pub fn decibels(level: f64) -> f64 {
    20.0 * level.log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44100;

    fn heard(samples: &[f32], channels: usize) -> Sound {
        let mut listener = Listener::new(RATE, channels);
        // Blocks of an awkward size, as a pipe would hand them over.
        for block in samples.chunks(channels * 777) {
            listener.hear(block);
        }
        listener.finish()
    }

    fn tone(seconds: f64, level: f32) -> Vec<f32> {
        (0..(seconds * f64::from(RATE)) as usize)
            .map(|at| level * (at as f32 / 10.0).sin())
            .collect()
    }

    #[test]
    fn a_silent_recording_has_no_peak_and_every_second_is_quiet() {
        let sound = heard(&vec![0.0; RATE as usize * 10], 1);
        assert_eq!(sound.peak, 0.0);
        assert_eq!(sound.rms, 0.0);
        assert_eq!(sound.seconds, 10.0);
        assert_eq!(
            sound.quiet,
            vec![Span {
                start: 0.0,
                seconds: 10.0
            }]
        );
    }

    #[test]
    fn levels_are_measured_and_the_channels_kept_apart() {
        let mut samples = Vec::new();
        for sample in tone(1.0, 0.5) {
            samples.extend([sample, sample / 10.0]);
        }
        let sound = heard(&samples, 2);
        assert_eq!(sound.channels, 2);
        assert!((sound.peak - 0.5).abs() < 0.001, "{}", sound.peak);
        assert!((sound.channel_peaks[1] - 0.05).abs() < 0.001);
    }

    #[test]
    fn a_silence_inside_a_song_is_found_where_it_is() {
        let mut samples = tone(3.0, 0.5);
        samples.extend(vec![0.0; RATE as usize * 5]);
        samples.extend(tone(3.0, 0.5));
        let quiet = heard(&samples, 1).quiet;
        assert_eq!(quiet.len(), 1);
        assert!((quiet[0].start - 3.0).abs() <= 0.2, "{quiet:?}");
        assert!((quiet[0].seconds - 5.0).abs() <= 0.2, "{quiet:?}");
    }

    #[test]
    fn a_short_gap_is_just_music() {
        let mut samples = tone(3.0, 0.5);
        samples.extend(vec![0.0; RATE as usize]);
        samples.extend(tone(3.0, 0.5));
        assert!(heard(&samples, 1).quiet.is_empty());
    }

    #[test]
    fn silence_at_the_end_is_found_too() {
        let mut samples = tone(3.0, 0.5);
        samples.extend(vec![0.0; RATE as usize * 3]);
        let quiet = heard(&samples, 1).quiet;
        assert_eq!(quiet.len(), 1);
        assert!((quiet[0].seconds - 3.0).abs() <= 0.2, "{quiet:?}");
    }

    #[test]
    fn decibels_are_relative_to_full_scale() {
        assert_eq!(decibels(1.0), 0.0);
        assert!((decibels(0.001) + 60.0).abs() < 1e-9);
        assert_eq!(decibels(0.0), f64::NEG_INFINITY);
    }

    #[test]
    fn nothing_heard_is_not_a_panic() {
        let sound = Listener::new(RATE, 2).finish();
        assert_eq!(sound.seconds, 0.0);
        assert_eq!(sound.peak, 0.0);
    }

    fn sound() -> Sound {
        Sound {
            sample_rate: RATE,
            channels: 2,
            seconds: 200.0,
            peak: 0.9,
            rms: 0.2,
            channel_peaks: vec![0.9, 0.9],
            quiet: Vec::new(),
            cutoff: None,
            dropouts: Some(0.0),
        }
    }

    fn findings(sound: &Sound) -> Vec<Finding> {
        sound.findings(Path::new("/music/03. Song.flac"), true)
    }

    fn cliff(hz: f64) -> Option<Cutoff> {
        Some(Cutoff { hz, drop_db: 30.0 })
    }

    #[test]
    fn healthy_audio_has_nothing_to_report() {
        assert_eq!(findings(&sound()), []);
    }

    #[test]
    fn silence_is_a_problem_unless_the_title_says_so() {
        let silent = Sound {
            peak: 0.0,
            ..sound()
        };
        assert_eq!(findings(&silent), [Finding::Silent]);
        assert!(Finding::Silent.is_problem());
        let titled = silent.findings(Path::new("/music/12. [Silence].flac"), true);
        assert_eq!(titled, [Finding::TitledSilent]);
        assert!(!titled[0].is_problem());
    }

    #[test]
    fn a_silent_lossy_file_is_still_silent() {
        let silent = Sound {
            peak: 0.0,
            ..sound()
        };
        let found = silent.findings(Path::new("/music/song.mp3"), false);
        assert_eq!(found, [Finding::Silent]);
    }

    #[test]
    fn audio_too_quiet_to_hear_is_a_problem_too() {
        let quiet = Sound {
            peak: 0.0001,
            ..sound()
        };
        assert_eq!(findings(&quiet), [Finding::Inaudible { peak_db: -80.0 }]);
    }

    #[test]
    fn no_audio_at_all_is_for_the_health_check_to_report() {
        let empty = Sound {
            seconds: 0.0,
            peak: 0.0,
            ..sound()
        };
        assert_eq!(findings(&empty), []);
    }

    #[test]
    fn a_cliff_where_encoders_put_one_is_a_lossy_mark() {
        let lossy = Sound {
            cutoff: cliff(16_700.0),
            ..sound()
        };
        assert_eq!(
            findings(&lossy),
            [Finding::Lossy {
                cutoff_hz: Some(16_700.0),
                dropouts: None
            }]
        );
    }

    #[test]
    fn a_cliff_where_cds_put_one_is_not() {
        let cd = Sound {
            cutoff: cliff(20_400.0),
            ..sound()
        };
        assert_eq!(findings(&cd), []);
    }

    #[test]
    fn dropouts_are_a_lossy_mark_on_their_own() {
        let lossy = Sound {
            dropouts: Some(12.7),
            ..sound()
        };
        assert_eq!(
            findings(&lossy),
            [Finding::Lossy {
                cutoff_hz: None,
                dropouts: Some(12.7)
            }]
        );
    }

    #[test]
    fn a_few_dropouts_are_not() {
        let clean = Sound {
            dropouts: Some(0.7),
            ..sound()
        };
        assert_eq!(findings(&clean), []);
    }

    #[test]
    fn a_lossy_file_is_not_news_when_it_says_so_itself() {
        let mp3 = Sound {
            cutoff: cliff(16_000.0),
            dropouts: Some(10.0),
            ..sound()
        };
        assert_eq!(mp3.findings(Path::new("/music/song.mp3"), false), []);
    }

    #[test]
    fn a_high_rate_file_that_stops_at_cd_range_was_upsampled() {
        let upsampled = Sound {
            sample_rate: 96_000,
            cutoff: cliff(22_500.0),
            ..sound()
        };
        assert_eq!(
            findings(&upsampled),
            [Finding::Upsampled {
                hz: 22_500.0,
                sample_rate: 96_000
            }]
        );
    }

    #[test]
    fn audio_made_from_48_khz_by_a_slow_resampler_was_upsampled() {
        // FFmpeg's resampler puts the middle of its fall at 26.7 kHz from 48 kHz audio.
        let upsampled = Sound {
            sample_rate: 192_000,
            cutoff: cliff(26_700.0),
            ..sound()
        };
        assert_eq!(
            findings(&upsampled),
            [Finding::Upsampled {
                hz: 26_700.0,
                sample_rate: 192_000
            }]
        );
    }

    #[test]
    fn a_high_rate_file_can_be_lossy_and_upsampled_at_once() {
        let both = Sound {
            sample_rate: 96_000,
            cutoff: cliff(19_300.0),
            dropouts: Some(15.3),
            ..sound()
        };
        assert_eq!(findings(&both).len(), 2);
    }

    #[test]
    fn a_high_rate_file_that_really_uses_its_range_is_fine() {
        let real = Sound {
            sample_rate: 96_000,
            cutoff: cliff(45_000.0),
            ..sound()
        };
        assert_eq!(findings(&real), []);
    }

    #[test]
    fn findings_read_as_sentences() {
        let both = Finding::Lossy {
            cutoff_hz: Some(16_700.0),
            dropouts: Some(12.7),
        };
        assert_eq!(
            both.to_string(),
            "stops dead at 16.7 kHz, and the top drops out 12.7 times in 1,000, both the mark of \
             a lossy encoder"
        );
    }
}
