//! How high a recording's frequencies reach. A lossy encoder throws away everything above a set
//! frequency in every frame, which leaves a cliff in the spectrum that real recordings don't have.
//! It shows best in the loudest moments, when a real recording has the most up there, so what's
//! compared is a high percentile of each band over the loud frames. The very top would let in the
//! few frames a decoder clipped, which splatter past any cliff. Encoders that keep the top of the
//! spectrum leave a different mark, which `Dropouts` looks for (`docs/SPEC.md` §9).

use std::ops::Range;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};

use super::LOSSY_BELOW_HZ;

/// At most this many hertz per FFT bin, whatever the sample rate.
const BIN_HZ: f64 = 10.0;
/// FFT bins summed into each band.
const BINS_PER_BAND: usize = 8;
/// A frame is taken every this many frame lengths, which is plenty and saves most of the work.
const HOP_FRAMES: usize = 2;
/// Frames quieter than this say nothing about the top of the spectrum.
const LOUD_ENOUGH: f32 = 1e-4; // -40 dBFS, as power
/// Fewer loud frames than this aren't enough to go on.
const MIN_FRAMES: usize = 16;
/// Which frame counts as a band's level, as a share of the way up from the quietest.
const PERCENTILE: f64 = 0.95;
/// The lowest cliff looked for. Encoders don't go this low, and below it a band can be empty for
/// musical reasons: a sparse song from a clean rip falls 21 dB at 10 kHz.
const LOWEST_HZ: f64 = 11_000.0;
/// Bands averaged either side of a cliff.
const SIDE_BANDS: usize = 6;
/// Bands a filter gets to fall in, which comes to a couple of hundred hertz: encoders cut hard.
const FALL_BANDS: usize = 4;
/// How far a band above the cliff may rise over the level just past it. Anything more means the
/// audio comes back, so this isn't the top of it.
const STAYS_DOWN_DB: f32 = 8.0;
/// A fall this deep and this sudden doesn't happen in a natural roll-off. The deepest of 32 clean
/// tracks fell 9.5 dB, and most encoders fall 20 dB or more.
const CLIFF_DB: f64 = 15.0;
/// Above CD's range the cliff to look for is a resampler's, which takes a kilohertz or two to fall
/// where an encoder takes a fraction of that.
const CD_EDGE_HZ: Range<f64> = 18_000.0..26_000.0;
const RESAMPLER_FALL_HZ: f64 = 1_000.0;
/// A resampler leaves faint images of the old audio's bass at each multiple of the old rate: at
/// 44.1 and 88.2 kHz in a CD made 192 kHz, some 40 to 60 dB under the music, but far over the
/// almost-nothing between them. They take up a sliver of the spectrum, where audio that really
/// comes back takes up most of it.
const RESAMPLER_IMAGES: f64 = 0.02;
/// The highest sample rate that holds CD's range and no more.
const CD_RATE: u32 = 48_000;

/// Where the audio stops, and how far it falls there.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cutoff {
    pub hz: f64,
    pub drop_db: f64,
}

/// The FFT and window for one sample rate, which `graph` shares.
pub struct Transform {
    fft: Arc<dyn Fft<f32>>,
    window: Vec<f32>,
    scale: f32,
    buffer: Vec<Complex<f32>>,
    scratch: Vec<Complex<f32>>,
}

impl Transform {
    pub fn new(size: usize) -> Transform {
        let fft = FftPlanner::new().plan_fft_forward(size);
        let window: Vec<f32> = (0..size)
            .map(|at| {
                let turn = at as f32 / size as f32 * std::f32::consts::TAU;
                0.5 - 0.5 * turn.cos()
            })
            .collect();
        let sum: f32 = window.iter().sum();
        let scratch = vec![Complex::default(); fft.get_inplace_scratch_len()];
        Transform {
            fft,
            scale: (2.0 / sum).powi(2),
            buffer: vec![Complex::default(); size],
            scratch,
            window,
        }
    }

    /// The power in each of the first half of the bins, where a full-scale sine would be 1. Each
    /// sample is passed through `sample`, so the caller can keep its audio in any shape.
    pub fn powers(&mut self, sample: impl Fn(usize) -> f32, mut each: impl FnMut(usize, f32)) {
        for (at, (slot, weight)) in self.buffer.iter_mut().zip(&self.window).enumerate() {
            *slot = Complex::new(sample(at) * weight, 0.0);
        }
        self.fft
            .process_with_scratch(&mut self.buffer, &mut self.scratch);
        for (bin, value) in self.buffer[..self.window.len() / 2].iter().enumerate() {
            each(bin, value.norm_sqr() * self.scale);
        }
    }
}

/// The FFT size that gives about `BIN_HZ` per bin.
fn fft_size(sample_rate: u32) -> usize {
    ((f64::from(sample_rate) / BIN_HZ) as usize).next_power_of_two()
}

fn decibels(power: f32) -> f32 {
    10.0 * power.max(1e-20).log10()
}

/// Short frames, to catch a band going out for a moment and coming back. This is their length at
/// CD's rates, where the thresholds were found.
const SHORT_SIZE: usize = 1024;

/// The short frame for a sample rate, as long in time and with bands as narrow as at CD's rates.
/// At 192 kHz a frame of `SHORT_SIZE` would leave no band inside `DROPOUT_BANDS_HZ` at all, and at
/// 96 kHz an encoder's dropout would last longer than a frame, so its neighbours would hide it.
fn short_size(sample_rate: u32) -> usize {
    SHORT_SIZE * sample_rate.div_ceil(CD_RATE).next_power_of_two() as usize
}
const SHORT_BINS_PER_BAND: usize = 16;
/// Where encoders run short of bits first, and where nothing else makes a band vanish.
const DROPOUT_BANDS_HZ: Range<f64> = 16_000.0..20_000.0;
/// How far a band has to fall below the frames either side of it.
const DIP_DB: f32 = 15.0;
/// A band this low has nothing in it but the rounding noise of the samples.
const EMPTY_DB: f32 = -100.0;
/// Short frames stay on one channel for this many, since neighbours are what's compared.
const FRAMES_PER_CHANNEL: usize = 64;
/// Fewer band measurements than this aren't enough to go on: a few seconds of loud audio.
const MIN_CELLS: u64 = 2_000;

/// Counts the moments a high band goes out and comes straight back. An encoder short of bits gives
/// up on a band for a frame or two, leaving nothing there at all. In a real recording there's
/// always something there, so that doesn't happen, even in a filter's shadow.
struct Dropouts {
    transform: Transform,
    frame: Vec<f32>,
    at: usize,
    frames: usize,
    bands: Range<usize>,
    band_power: Vec<f32>,
    /// The band levels of the last two frames, and whether each was loud enough to count.
    earlier: [Vec<f32>; 2],
    loud: [bool; 2],
    dips: u64,
    cells: u64,
}

impl Dropouts {
    fn new(sample_rate: u32) -> Dropouts {
        let size = short_size(sample_rate);
        let band_hz = f64::from(sample_rate) / size as f64 * SHORT_BINS_PER_BAND as f64;
        let count = size / 2 / SHORT_BINS_PER_BAND;
        let first = (DROPOUT_BANDS_HZ.start / band_hz).ceil() as usize;
        let last = (DROPOUT_BANDS_HZ.end / band_hz).floor() as usize;
        Dropouts {
            transform: Transform::new(size),
            frame: vec![0.0; size],
            at: 0,
            frames: 0,
            bands: first.min(count)..last.min(count),
            band_power: vec![0.0; count],
            earlier: [vec![0.0; count], vec![0.0; count]],
            loud: [false; 2],
            dips: 0,
            cells: 0,
        }
    }

    fn hear(&mut self, channels: &[f32]) {
        self.frame[self.at] = channels[(self.frames / FRAMES_PER_CHANNEL) % channels.len()];
        self.at += 1;
        if self.at == self.frame.len() {
            self.at = 0;
            self.frames += 1;
            self.measure();
        }
    }

    fn measure(&mut self) {
        let energy = self.frame.iter().map(|x| x * x).sum::<f32>() / self.frame.len() as f32;
        let loud = energy >= LOUD_ENOUGH;
        let frame = &self.frame;
        let power = &mut self.band_power;
        power.fill(0.0);
        self.transform.powers(
            |at| frame[at],
            |bin, value| {
                if let Some(band) = power.get_mut(bin / SHORT_BINS_PER_BAND) {
                    *band += value / SHORT_BINS_PER_BAND as f32;
                }
            },
        );
        if loud && self.loud == [true, true] {
            for band in self.bands.clone() {
                let [before, middle] = [self.earlier[0][band], self.earlier[1][band]];
                let lift = (decibels(power[band]) - middle).min(before - middle);
                self.cells += 1;
                self.dips += u64::from(middle < EMPTY_DB && lift >= DIP_DB);
            }
        }
        self.earlier.swap(0, 1);
        for (level, &value) in self.earlier[1].iter_mut().zip(power.iter()) {
            *level = decibels(value);
        }
        self.loud = [self.loud[1], loud];
    }

    /// How many in a thousand band measurements were dropouts.
    fn per_thousand(&self) -> Option<f64> {
        (self.cells >= MIN_CELLS).then(|| self.dips as f64 * 1000.0 / self.cells as f64)
    }
}

/// Collects each band's level, frame by frame, as the audio goes past.
pub struct Spectra {
    dropouts: Dropouts,
    sample_rate: u32,
    transform: Transform,
    size: usize,
    bands: usize,
    band_hz: f64,
    frame: Vec<f32>,
    at: usize,
    channel: usize,
    levels: Vec<f32>,
    band_power: Vec<f32>,
}

impl Spectra {
    pub fn new(sample_rate: u32) -> Spectra {
        let size = fft_size(sample_rate);
        let bands = size / 2 / BINS_PER_BAND;
        Spectra {
            dropouts: Dropouts::new(sample_rate),
            sample_rate,
            transform: Transform::new(size),
            size,
            bands,
            band_hz: f64::from(sample_rate) / size as f64 * BINS_PER_BAND as f64,
            frame: vec![0.0; size],
            at: 0,
            channel: 0,
            levels: Vec::new(),
            band_power: vec![0.0; bands],
        }
    }

    /// Takes one sample from each channel. Frames take turns between channels, so that a channel
    /// that's silent or out of phase with another can't hide anything.
    pub fn hear(&mut self, channels: &[f32]) {
        self.dropouts.hear(channels);
        if self.at < self.size {
            self.frame[self.at] = channels[self.channel % channels.len()];
        }
        self.at += 1;
        if self.at == self.size {
            self.measure();
        }
        if self.at == self.size * HOP_FRAMES {
            self.at = 0;
            self.channel = self.channel.wrapping_add(1);
        }
    }

    fn measure(&mut self) {
        let energy = self.frame.iter().map(|x| x * x).sum::<f32>() / self.size as f32;
        if energy < LOUD_ENOUGH {
            return;
        }
        let frame = &self.frame;
        let power = &mut self.band_power;
        power.fill(0.0);
        self.transform.powers(
            |at| frame[at],
            |bin, value| {
                if let Some(band) = power.get_mut(bin / BINS_PER_BAND) {
                    *band += value / BINS_PER_BAND as f32;
                }
            },
        );
        self.levels.extend(power.iter().map(|&p| decibels(p)));
    }

    /// Dropouts in a thousand, if there was enough audio to tell.
    pub fn dropouts(&self) -> Option<f64> {
        self.dropouts.per_thousand()
    }

    /// Where the audio stops, if it stops anywhere short of the top.
    pub fn cutoff(self) -> Option<Cutoff> {
        if self.levels.len() / self.bands < MIN_FRAMES {
            return None;
        }
        let high = high_levels(&self.levels, self.bands);
        top_of(&high, self.band_hz, self.sample_rate)
    }
}

/// Where the audio in `high` stops, for a file at `sample_rate`.
fn top_of(high: &[f32], band_hz: f64, sample_rate: u32) -> Option<Cutoff> {
    let cliff = find_cliff(high, band_hz, Look::ENCODER);
    if sample_rate <= CD_RATE {
        return cliff;
    }
    // Where a CD's audio ends, a resampler can leave a deeper cliff than the one an encoder left
    // lower down, and would hide it. So an encoder's is looked for first, only as high as one goes.
    let encoder = Look {
        hz: LOWEST_HZ..LOSSY_BELOW_HZ,
        comes_back: RESAMPLER_IMAGES,
        ..Look::ENCODER
    };
    if let Some(cliff) = find_cliff(high, band_hz, encoder).filter(|c| c.hz < LOSSY_BELOW_HZ) {
        return Some(cliff);
    }
    // Above CD's rates, what matters is whether the audio stops where a CD's would. A cliff further
    // up is the file's own filter, which every converter has, so it can't hide one lower down.
    if let Some(cliff) = cliff.filter(|cliff| cliff.hz < CD_EDGE_HZ.end) {
        return Some(cliff);
    }
    let wide = ((RESAMPLER_FALL_HZ / band_hz) as usize).max(1);
    let look = Look {
        hz: CD_EDGE_HZ,
        side: wide,
        fall: wide,
        comes_back: RESAMPLER_IMAGES,
    };
    find_cliff(high, band_hz, look).or(cliff)
}

/// Where to look for a cliff, and how sudden it has to be, in bands.
struct Look {
    hz: Range<f64>,
    side: usize,
    fall: usize,
    /// The share of the bands above a cliff that may rise out of it without the audio counting as
    /// coming back.
    comes_back: f64,
}

impl Look {
    const ENCODER: Look = Look {
        hz: LOWEST_HZ..f64::MAX,
        side: SIDE_BANDS,
        fall: FALL_BANDS,
        comes_back: 0.0,
    };
}

/// How high each band gets, from `levels` with every frame's bands side by side.
fn high_levels(levels: &[f32], bands: usize) -> Vec<f32> {
    let frames = levels.len() / bands;
    let rank = ((frames - 1) as f64 * PERCENTILE) as usize;
    (0..bands)
        .map(|band| {
            let mut column: Vec<f32> = levels.iter().skip(band).step_by(bands).copied().collect();
            *column.select_nth_unstable_by(rank, f32::total_cmp).1
        })
        .collect()
}

fn mean(levels: &[f32]) -> f32 {
    levels.iter().sum::<f32>() / levels.len() as f32
}

/// The biggest sudden fall in a spectrum that the audio doesn't come back from. `high` holds each
/// band's level, lowest first, with `band_hz` between them.
fn find_cliff(high: &[f32], band_hz: f64, look: Look) -> Option<Cutoff> {
    let Look {
        hz,
        side,
        fall,
        comes_back,
    } = look;
    let first = ((hz.start / band_hz) as usize).max(side);
    let top = (hz.end / band_hz).min(high.len() as f64) as usize;
    let last = top.min(high.len().checked_sub(fall + side)?);
    let mut best: Option<(usize, f32)> = None;
    for edge in first..last {
        let below = mean(&high[edge - side..edge]);
        let past = edge + fall;
        let above = mean(&high[past..past + side]);
        let depth = below - above;
        let rising = high[past..]
            .iter()
            .filter(|&&l| l > above + STAYS_DOWN_DB)
            .count();
        let stays_down = rising as f64 <= comes_back * (high.len() - past) as f64;
        if stays_down && best.is_none_or(|(_, deepest)| depth > deepest) {
            best = Some((edge, depth));
        }
    }
    let (edge, depth) = best?;
    // The fall's middle is the frequency a filter's makers would give it.
    let below = mean(&high[edge - side..edge]);
    let middle = below - depth / 2.0;
    let band = (edge - side..=edge + fall)
        .find(|&band| high[band] < middle)
        .unwrap_or(edge);
    (f64::from(depth) >= CLIFF_DB).then_some(Cutoff {
        hz: (band as f64 + 0.5) * band_hz,
        drop_db: f64::from(depth),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44100;
    const BAND_HZ: f64 = 86.1;

    /// A noise generator small enough to keep the tests free of dependencies.
    struct Noise(u32);

    impl Noise {
        fn next(&mut self) -> f32 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 17;
            self.0 ^= self.0 << 5;
            (self.0 as f32 / u32::MAX as f32 - 0.5) * 0.5
        }
    }

    fn low_tone(seconds: usize) -> Vec<f32> {
        (0..seconds * RATE as usize)
            .map(|at| 0.3 * (at as f32 * 0.03).sin())
            .collect()
    }

    /// Noise through a filter with `poles` poles at `hz`, each pole twice over for a steeper fall.
    fn filtered_noise(seconds: usize, hz: f64, poles: usize) -> Vec<f32> {
        let mut noise = Noise(0x1234_5678);
        let a = (-std::f64::consts::TAU * hz / f64::from(RATE)).exp() as f32;
        let mut state = vec![0.0f32; poles];
        (0..seconds * RATE as usize)
            .map(|_| {
                let mut x = noise.next();
                for pole in &mut state {
                    *pole = *pole * a + x * (1.0 - a);
                    x = *pole;
                }
                x
            })
            .collect()
    }

    fn cutoff_of(samples: &[f32]) -> Option<Cutoff> {
        let mut spectra = Spectra::new(RATE);
        for &sample in samples {
            spectra.hear(&[sample]);
        }
        spectra.cutoff()
    }

    /// A spectrum falling gently from `from` dB, with whatever else the test wants changed.
    fn sloping(from: f32, per_khz: f32) -> Vec<f32> {
        (0..256)
            .map(|band| from - per_khz * (band as f32 * BAND_HZ as f32 / 1000.0))
            .collect()
    }

    fn with_cliff(mut high: Vec<f32>, hz: f64, floor: f32) -> Vec<f32> {
        let edge = (hz / BAND_HZ) as usize;
        high[edge..].fill(floor);
        high
    }

    #[test]
    fn the_transform_reads_a_full_scale_sine_as_one() {
        let size = 4096;
        let mut transform = Transform::new(size);
        let bin = 100;
        let turn = std::f32::consts::TAU * bin as f32 / size as f32;
        let mut peak = 0.0f32;
        let mut loudest = 0;
        transform.powers(
            |at| (turn * at as f32).sin(),
            |at, power| {
                if power > peak {
                    (peak, loudest) = (power, at);
                }
            },
        );
        assert_eq!(loudest, bin);
        assert!((peak - 1.0).abs() < 0.01, "{peak}");
    }

    #[test]
    fn a_sharp_fall_is_found_where_it_is() {
        let high = with_cliff(sloping(-50.0, 2.0), 16_000.0, -120.0);
        let cutoff = find_cliff(&high, BAND_HZ, Look::ENCODER).unwrap();
        assert!((cutoff.hz - 16_000.0).abs() < 300.0, "{cutoff:?}");
        assert!(cutoff.drop_db > 30.0, "{cutoff:?}");
    }

    #[test]
    fn a_gentle_roll_off_has_no_cliff() {
        assert_eq!(
            find_cliff(&sloping(-50.0, 3.0), BAND_HZ, Look::ENCODER),
            None
        );
    }

    #[test]
    fn audio_that_comes_back_higher_up_has_no_cliff() {
        let mut high = sloping(-50.0, 1.0);
        let notch = (16_000.0 / BAND_HZ) as usize;
        high[notch..notch + 20].fill(-120.0);
        assert_eq!(find_cliff(&high, BAND_HZ, Look::ENCODER), None);
    }

    #[test]
    fn a_short_fall_is_not_enough() {
        let high = with_cliff(sloping(-50.0, 2.0), 16_000.0, -90.0);
        assert!(find_cliff(&high, BAND_HZ, Look::ENCODER).is_none());
    }

    #[test]
    fn a_few_clipped_frames_cant_hide_a_cliff() {
        // Two loud frames in 60, full across the spectrum, like a decoder clipping.
        let clean = with_cliff(sloping(-50.0, 2.0), 16_000.0, -120.0);
        let clipped = vec![-40.0; clean.len()];
        let mut levels = Vec::new();
        for frame in 0..60 {
            levels.extend_from_slice(if frame % 30 == 7 { &clipped } else { &clean });
        }
        let high = high_levels(&levels, clean.len());
        assert_eq!(high, clean);
        assert!(find_cliff(&high, BAND_HZ, Look::ENCODER).is_some());
    }

    #[test]
    fn full_band_noise_has_no_cliff() {
        assert_eq!(cutoff_of(&filtered_noise(20, 22_000.0, 1)), None);
    }

    /// What a resampler leaves: a fall from `from` dB to `floor`, a few kilohertz wide, at `hz`.
    fn slow_fall(high: &mut [f32], band_hz: f64, hz: f64, floor: f32) {
        let from = high[(hz / band_hz) as usize - 1];
        let width = (2_000.0 / band_hz) as usize;
        for (band, level) in high.iter_mut().enumerate() {
            let past = band as f64 - hz / band_hz;
            *level = match past {
                past if past < 0.0 => *level,
                past if past >= width as f64 => floor,
                past => from + (floor - from) * (past / width as f64) as f32,
            };
        }
    }

    #[test]
    fn a_resamplers_deeper_cliff_cant_hide_an_encoders() {
        let band_hz = 46.9;
        let mut high: Vec<f32> = vec![-80.0; 2048];
        high[(16_700.0 / band_hz) as usize..].fill(-100.0);
        // A few bands still get through past an encoder's cliff.
        high[(18_000.0 / band_hz) as usize] = -88.0;
        high[(21_400.0 / band_hz) as usize..].fill(-150.0);
        let cutoff = top_of(&high, band_hz, 192_000).unwrap();
        assert!((cutoff.hz - 16_700.0).abs() < 300.0, "{cutoff:?}");
        // With no encoder's cliff, it's the resampler's that's found.
        high[..(21_400.0 / band_hz) as usize].fill(-80.0);
        let cutoff = top_of(&high, band_hz, 192_000).unwrap();
        assert!((cutoff.hz - 21_400.0).abs() < 300.0, "{cutoff:?}");
    }

    #[test]
    fn a_high_rate_file_is_searched_for_a_resamplers_slower_fall() {
        let band_hz = 46.9;
        let mut high: Vec<f32> = vec![-90.0; 1024];
        slow_fall(&mut high, band_hz, 23_000.0, -140.0);
        assert_eq!(find_cliff(&high, band_hz, Look::ENCODER), None);
        let wide = (RESAMPLER_FALL_HZ / band_hz) as usize;
        let look = Look {
            hz: CD_EDGE_HZ,
            side: wide,
            fall: wide,
            comes_back: 0.0,
        };
        let cutoff = find_cliff(&high, band_hz, look).unwrap();
        assert!((cutoff.hz - 24_000.0).abs() < 1_000.0, "{cutoff:?}");
    }

    /// Bands 46.9 Hz wide, as `Spectra` has them at 192 kHz.
    const HIGH_BAND_HZ: f64 = 46.875;

    /// A CD made 192 kHz: music to 22.5 kHz, a resampler's slow fall to almost nothing, and, if
    /// `images`, faint images of the bass at 44.1 and 88.2 kHz, as FFmpeg's resampler leaves.
    fn upsampled_cd(images: bool) -> Vec<f32> {
        let mut high = vec![-90.0f32; 2048];
        slow_fall(&mut high, HIGH_BAND_HZ, 22_500.0, -180.0);
        if images {
            for hz in [44_100.0, 88_200.0] {
                let band = (hz / HIGH_BAND_HZ) as usize;
                high[band - 6..band + 6].fill(-150.0);
            }
        }
        high
    }

    #[test]
    fn a_resamplers_images_cant_hide_where_the_audio_stops() {
        for images in [false, true] {
            let high = upsampled_cd(images);
            let cutoff = top_of(&high, HIGH_BAND_HZ, 192_000).unwrap();
            assert!(
                (22_500.0..25_000.0).contains(&cutoff.hz),
                "{images}: {cutoff:?}"
            );
        }
        // Without allowing for them, the only cliff left is just past the last image, which is
        // where the old search ended up, so the file wasn't called upsampled.
        let encoder = find_cliff(&upsampled_cd(true), HIGH_BAND_HZ, Look::ENCODER).unwrap();
        assert!(encoder.hz > 88_000.0, "{encoder:?}");
    }

    #[test]
    fn a_cliff_at_the_top_of_a_high_rate_file_is_its_own_filter() {
        // Audio to 90 kHz, as a real 192 kHz recording has, then its converter's filter.
        let mut high = vec![-100.0f32; 2048];
        let filter = (90_000.0 / HIGH_BAND_HZ) as usize;
        high[filter..].fill(-170.0);
        let cutoff = top_of(&high, HIGH_BAND_HZ, 192_000).unwrap();
        assert!(cutoff.hz > 89_000.0, "{cutoff:?}");
    }

    #[test]
    fn high_rate_audio_that_comes_back_past_a_notch_hasnt_stopped() {
        // A notch near 23 kHz, with the music back above it all the way up: much more than a
        // resampler's images.
        let mut high: Vec<f32> = (0..2048)
            .map(|band| -60.0 - 0.5 * (band as f32 * HIGH_BAND_HZ as f32 / 1000.0))
            .collect();
        let notch = (22_500.0 / HIGH_BAND_HZ) as usize;
        high[notch..notch + 40].fill(-150.0);
        assert_eq!(top_of(&high, HIGH_BAND_HZ, 192_000), None);
    }

    #[test]
    fn at_cd_rates_nothing_may_rise_past_a_cliff() {
        // The allowance is for resamplers alone: below 48 kHz the search is as it was found.
        let mut high = with_cliff(sloping(-50.0, 2.0), 16_000.0, -120.0);
        high[240] = -60.0;
        assert_eq!(top_of(&high, BAND_HZ, 44_100), None);
    }

    #[test]
    fn a_low_fall_is_not_the_top_of_the_audio() {
        let high = with_cliff(sloping(-50.0, 2.0), 9_000.0, -120.0);
        assert_eq!(find_cliff(&high, BAND_HZ, Look::ENCODER), None);
    }

    /// Loud low audio with quiet tones across the top of the spectrum, which can go out for one
    /// short frame every so often, the way an encoder would drop them.
    fn top_band_tones(seconds: usize, frames_out_every: Option<usize>) -> Vec<f32> {
        top_band_tones_at(RATE, seconds, frames_out_every)
    }

    fn top_band_tones_at(rate: u32, seconds: usize, frames_out_every: Option<usize>) -> Vec<f32> {
        let tones: Vec<f64> = (0..20).map(|n| 16_100.0 + 190.0 * f64::from(n)).collect();
        let frame_size = short_size(rate);
        (0..seconds * rate as usize)
            .map(|at| {
                let frame = at / frame_size;
                let out = frames_out_every.is_some_and(|every| frame % every == every - 1);
                let time = at as f64 / f64::from(rate);
                let top: f64 = tones
                    .iter()
                    .map(|hz| (std::f64::consts::TAU * hz * time).sin())
                    .sum();
                let low = (std::f64::consts::TAU * 220.0 * time).sin();
                (0.3 * low + if out { 0.0 } else { 0.002 * top }) as f32
            })
            .collect()
    }

    fn dropouts_of(samples: &[f32]) -> Option<f64> {
        dropouts_at(RATE, samples)
    }

    fn dropouts_at(rate: u32, samples: &[f32]) -> Option<f64> {
        let mut spectra = Spectra::new(rate);
        for &sample in samples {
            spectra.hear(&[sample]);
        }
        spectra.dropouts()
    }

    const COMMON_RATES: [u32; 7] = [44_100, 48_000, 88_200, 96_000, 176_400, 192_000, 384_000];

    #[test]
    fn every_common_sample_rate_has_the_same_bands_to_listen_to() {
        // At 192 kHz a 1,024-sample frame left none, so dropouts were never heard there.
        for rate in COMMON_RATES {
            let dropouts = Dropouts::new(rate);
            let frame_ms = dropouts.frame.len() as f64 * 1000.0 / f64::from(rate);
            assert!(dropouts.bands.len() >= 4, "{rate}: {:?}", dropouts.bands);
            assert!((21.0..33.0).contains(&frame_ms), "{rate}: {frame_ms} ms");
        }
        assert_eq!(short_size(44_100), SHORT_SIZE);
        assert_eq!(short_size(48_000), SHORT_SIZE);
        // 32 kHz stops at 16 kHz, below the bands, so there it has nothing to say.
        assert!(Dropouts::new(32_000).bands.is_empty());
    }

    #[test]
    fn dropouts_are_heard_at_every_common_sample_rate() {
        for rate in COMMON_RATES {
            let clean = dropouts_at(rate, &top_band_tones_at(rate, 12, None));
            assert_eq!(clean, Some(0.0), "{rate}");
            let lossy = dropouts_at(rate, &top_band_tones_at(rate, 12, Some(6))).unwrap();
            assert!(lossy > 3.0, "{rate}: {lossy}");
        }
    }

    #[test]
    fn a_band_that_stays_on_has_no_dropouts() {
        assert_eq!(dropouts_of(&top_band_tones(12, None)), Some(0.0));
    }

    #[test]
    fn a_band_that_goes_out_for_a_frame_or_two_is_counted() {
        let found = dropouts_of(&top_band_tones(12, Some(6))).unwrap();
        assert!(found > 3.0, "{found}");
    }

    #[test]
    fn too_little_audio_says_nothing_about_dropouts() {
        assert_eq!(dropouts_of(&top_band_tones(1, Some(6))), None);
    }

    #[test]
    fn a_band_nothing_ever_reaches_has_no_dropouts() {
        assert_eq!(dropouts_of(&low_tone(12)), Some(0.0));
    }

    #[test]
    fn too_little_loud_audio_gives_no_answer() {
        assert_eq!(cutoff_of(&vec![0.0; RATE as usize * 20]), None);
        assert_eq!(cutoff_of(&low_tone(1)), None);
    }
}
