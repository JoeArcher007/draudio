//! Spectrograms: time across, frequency up, and colour for how much is there. FFmpeg can draw one,
//! but it only sees what decodes, so a broken track just looks like a shorter song. This one runs
//! the whole length the file claims and marks what's missing (`docs/SPEC.md` §9).

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{self, BufWriter, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::Span;
use super::font;
use super::spectrum::Transform;
use crate::journal::fnv;

const LEFT: usize = 76;
const RIGHT: usize = 104;
const TOP: usize = 44;
const BOTTOM: usize = 44;
/// Room for the labels, which would run into each other in anything smaller.
pub const SMALLEST: Size = Size {
    width: 640,
    height: 240,
};
/// Past this it's more likely a typo than a plan, and plenty of viewers won't open it.
const LARGEST_SIDE: usize = 16384;

/// The longest name most disks take. It's in bytes, so a name in Japanese reaches it at about 80
/// characters.
const LONGEST_NAME: usize = 255;
/// What `replace` adds to a name until a graph is whole.
const PART: &str = ".part";

const SHORTEST_FFT: usize = 2048;
/// FFTs averaged into each column, so a long track isn't judged by a few moments.
const FFTS_PER_COLUMN: usize = 4;
/// The levels the colours run between. A full-scale sine is 0 dB, and 16-bit silence is about -120.
const TOP_DB: f32 = -25.0;
const BOTTOM_DB: f32 = -125.0;
/// The steps of the colour map, about 0.4 dB each. With the five other colours that's 246 of the
/// 256 a palette can hold.
const COLOUR_STEPS: f32 = 240.0;

pub type Colour = [u8; 3];

const BACKGROUND: Colour = [18, 18, 24];
const INK: Colour = [226, 226, 232];
const FAINT: Colour = [120, 120, 132];
const STRIPE: Colour = [88, 88, 100];
const BETWEEN_STRIPES: Colour = [34, 34, 42];
/// The inferno colour map, which stays readable in greyscale and for colour-blind eyes.
const COLOURS: [Colour; 9] = [
    [0, 0, 4],
    [31, 12, 72],
    [85, 15, 109],
    [136, 34, 106],
    [186, 54, 85],
    [227, 89, 51],
    [249, 140, 10],
    [249, 201, 50],
    [252, 255, 164],
];

fn colour_of(level: f32) -> Colour {
    let share = ((level - BOTTOM_DB) / (TOP_DB - BOTTOM_DB)).clamp(0.0, 1.0);
    let share = (share * COLOUR_STEPS).round() / COLOUR_STEPS;
    let place = share * (COLOURS.len() - 1) as f32;
    let low = (place as usize).min(COLOURS.len() - 2);
    let part = place - low as f32;
    let (a, b) = (COLOURS[low], COLOURS[low + 1]);
    [0, 1, 2].map(|i| (f32::from(a[i]) + (f32::from(b[i]) - f32::from(a[i])) * part) as u8)
}

/// How big a picture is in pixels, margins included. The margins never change, so whatever's added
/// goes to the plot: wider shows shorter moments, and taller shows closer frequencies.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Size {
    pub width: usize,
    pub height: usize,
}

impl Default for Size {
    fn default() -> Self {
        Size {
            width: 1920,
            height: 1080,
        }
    }
}

impl Size {
    fn plot_width(self) -> usize {
        self.width - LEFT - RIGHT
    }

    fn plot_height(self) -> usize {
        self.height - TOP - BOTTOM
    }

    /// Refuses a picture too small to hold its labels, or too large to be meant.
    pub fn validate(self) -> Result<(), String> {
        let side = |name, value, smallest| {
            if (smallest..=LARGEST_SIDE).contains(&value) {
                Ok(())
            } else {
                Err(format!(
                    "graphs.{name} must be from {smallest} to {LARGEST_SIDE}, not {value}"
                ))
            }
        };
        side("width", self.width, SMALLEST.width)?;
        side("height", self.height, SMALLEST.height)
    }
}

/// The FFT that has a bin for every one of `rows`, or a row with none would look like missing
/// audio. Spreading fewer bins over more rows wouldn't show any more anyway.
fn fft_size(rows: usize) -> usize {
    (rows * 2).next_power_of_two().max(SHORTEST_FFT)
}

/// What will be drawn of a file: a plot `columns` across, with an FFT for `rows`, as `draw` or
/// `draw_plot` draws one. Known before the file is decoded, it lets only what it reads be kept.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Drawing {
    pub columns: usize,
    pub rows: usize,
}

impl Size {
    /// What a graph of this size draws.
    pub fn drawing(self) -> Drawing {
        Drawing {
            columns: self.plot_width(),
            rows: self.plot_height(),
        }
    }
}

/// A file's decoded audio as a plot reads it, every channel's samples side by side: all of it, or
/// only the stretches one drawing reads. A long recording at a high rate is gigabytes as samples,
/// and a graph only ever reads a few FFTs' worth for each column.
#[derive(Debug, Clone, Default)]
pub struct Audio {
    /// How many samples were decoded, kept or not.
    samples: u64,
    /// What's kept: stretches in order and apart, each with the sample it starts at.
    kept: Vec<(u64, Vec<f32>)>,
    /// The drawing that only stretches were kept for, if not all of it.
    only_for: Option<Drawing>,
}

impl Audio {
    /// All of `samples`, as a plot of any size reads them.
    pub fn all(samples: Vec<f32>) -> Audio {
        Audio {
            samples: samples.len() as u64,
            kept: vec![(0, samples)],
            only_for: None,
        }
    }

    /// Sample `at`, or silence where nothing was decoded.
    fn sample(&self, at: u64) -> f32 {
        let after = self.kept.partition_point(|(start, _)| *start <= at);
        let Some((start, samples)) = after.checked_sub(1).map(|index| &self.kept[index]) else {
            return 0.0;
        };
        usize::try_from(at - start)
            .ok()
            .and_then(|offset| samples.get(offset))
            .copied()
            .unwrap_or(0.0)
    }

    /// True if what's kept is all a plot drawn this way reads.
    pub fn serves(&self, drawing: Drawing) -> bool {
        self.only_for.is_none_or(|only| only == drawing)
    }
}

/// Keeps decoded audio as it comes: all of it, or only the stretches a drawing of audio of a
/// known length reads.
pub struct Keeper {
    audio: Audio,
    /// The stretches to keep, as samples from and to, in order and apart. None keeps everything.
    wanted: Option<Vec<(u64, u64)>>,
    next: usize,
}

impl Keeper {
    /// Keeps every sample.
    pub fn all() -> Keeper {
        Keeper {
            audio: Audio::default(),
            wanted: None,
            next: 0,
        }
    }

    /// Keeps only what `drawing` reads of audio that will be exactly `frames` long, with nothing
    /// missing. If it turns out any other length, what's kept isn't what a drawing would read, and
    /// `finish` says so.
    pub fn for_drawing(drawing: Drawing, frames: u64, sample_rate: u32, channels: usize) -> Keeper {
        let channels = channels.max(1);
        let length = seconds_of(frames * channels as u64, channels, sample_rate);
        let fft = fft_size(drawing.rows);
        let mut wanted: Vec<(u64, u64)> = Vec::new();
        for x in 0..drawing.columns {
            for part in 0..FFTS_PER_COLUMN {
                let Some(first) =
                    fft_start(length, &[], sample_rate, drawing.columns, x, part, fft)
                else {
                    continue;
                };
                let (from, to) = (
                    first as u64 * channels as u64,
                    (first + fft) as u64 * channels as u64,
                );
                match wanted.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => wanted.push((from, to)),
                }
            }
        }
        Keeper {
            audio: Audio {
                only_for: Some(drawing),
                ..Audio::default()
            },
            wanted: Some(wanted),
            next: 0,
        }
    }

    pub fn add(&mut self, samples: &[f32]) {
        let start = self.audio.samples;
        let end = start + samples.len() as u64;
        self.audio.samples = end;
        let Some(wanted) = &self.wanted else {
            match self.audio.kept.last_mut() {
                Some((_, kept)) => kept.extend_from_slice(samples),
                None => self.audio.kept.push((0, samples.to_vec())),
            }
            return;
        };
        while let Some(&(from, to)) = wanted.get(self.next) {
            if from >= end {
                return;
            }
            let (take_from, take_to) = (from.max(start), to.min(end));
            if take_from < take_to {
                let piece = &samples[(take_from - start) as usize..(take_to - start) as usize];
                match self.audio.kept.last_mut() {
                    Some((kept_at, kept)) if *kept_at + kept.len() as u64 == take_from => {
                        kept.extend_from_slice(piece);
                    }
                    _ => self.audio.kept.push((take_from, piece.to_vec())),
                }
            }
            if to > end {
                return;
            }
            self.next += 1;
        }
    }

    /// What was kept, or None if only a drawing's stretches were, and the audio didn't come out
    /// `samples` long, so that they aren't what that drawing would read.
    pub fn finish(self, samples: Option<u64>) -> Option<Audio> {
        match (self.wanted, samples) {
            (Some(_), Some(samples)) if samples != self.audio.samples => None,
            (Some(_), None) => None,
            _ => Some(self.audio),
        }
    }
}

/// How long `samples` of `channels` at `sample_rate` last.
fn seconds_of(samples: u64, channels: usize, sample_rate: u32) -> f64 {
    let frames = samples / channels.max(1) as u64;
    frames as f64 / f64::from(sample_rate.max(1))
}

/// Where `time` falls in the decoded audio, or None if it's in something missing. What's missing
/// never reached the decoder, so everything after it comes that much sooner.
fn decoded_time(missing: &[Span], time: f64) -> Option<f64> {
    let mut before = 0.0;
    for gap in missing {
        if time >= gap.start + gap.seconds {
            before += gap.seconds;
        } else if time >= gap.start {
            return None;
        }
    }
    Some(time - before)
}

/// The frame FFT `part` of column `x` of a plot `columns` across starts at, for audio `length`
/// seconds long with `missing`, or None if it falls in what's missing. Drawing and keeping both
/// use this, so that a drawing reads only what was kept for it.
fn fft_start(
    length: f64,
    missing: &[Span],
    sample_rate: u32,
    columns: usize,
    x: usize,
    part: usize,
    fft: usize,
) -> Option<usize> {
    let share = (part as f64 + 0.5) / FFTS_PER_COLUMN as f64;
    let time = (x as f64 + share) / columns as f64 * length;
    let time = decoded_time(missing, time)?;
    Some(((time * f64::from(sample_rate)) as usize).saturating_sub(fft / 2))
}

/// What to draw.
pub struct Plot<'a> {
    pub title: &'a str,
    pub size: Size,
    /// Every channel's samples side by side.
    pub audio: &'a Audio,
    pub sample_rate: u32,
    pub channels: usize,
    /// What the file should have but doesn't, in the file's own time.
    pub missing: &'a [Span],
    /// Where the audio stops, to mark on the graph.
    pub cutoff_hz: Option<f64>,
    /// Something to say across the middle, like that every sample is zero.
    pub note: Option<&'a str>,
}

impl Plot<'_> {
    fn decoded_seconds(&self) -> f64 {
        seconds_of(self.audio.samples, self.channels, self.sample_rate)
    }

    /// How long the file says it is: what decoded, and what's missing.
    pub fn length(&self) -> f64 {
        self.decoded_seconds() + self.missing.iter().map(|gap| gap.seconds).sum::<f64>()
    }
}

pub struct Picture {
    size: Size,
    pixels: Vec<u8>,
}

impl Picture {
    fn new(size: Size) -> Picture {
        Picture {
            size,
            pixels: BACKGROUND.repeat(size.width * size.height),
        }
    }

    pub fn size(&self) -> Size {
        self.size
    }

    fn set(&mut self, x: usize, y: usize, colour: Colour) {
        if x < self.size.width && y < self.size.height {
            let at = (y * self.size.width + x) * 3;
            self.pixels[at..at + 3].copy_from_slice(&colour);
        }
    }

    #[cfg(test)]
    fn get(&self, x: usize, y: usize) -> Colour {
        let at = (y * self.size.width + x) * 3;
        [self.pixels[at], self.pixels[at + 1], self.pixels[at + 2]]
    }

    fn fill(&mut self, x: usize, y: usize, width: usize, height: usize, colour: Colour) {
        for row in y..y + height {
            for column in x..x + width {
                self.set(column, row, colour);
            }
        }
    }

    /// Text with its top left corner at `x`, `y`, cut short if it would run off the right.
    fn text(&mut self, x: usize, y: usize, scale: usize, text: &str, colour: Colour) {
        let advance = (font::WIDTH + 1) * scale;
        let fits = (self.size.width.saturating_sub(x + 8)) / advance;
        for (at, c) in text.chars().take(fits).enumerate() {
            let rows = font::glyph(c);
            for (row, bits) in rows.iter().enumerate() {
                for column in 0..font::WIDTH {
                    if bits & (1 << (font::WIDTH - 1 - column)) != 0 {
                        let left = x + at * advance + column * scale;
                        self.fill(left, y + row * scale, scale, scale, colour);
                    }
                }
            }
        }
    }

    fn text_width(text: &str, scale: usize) -> usize {
        text.chars().count() * (font::WIDTH + 1) * scale
    }

    fn stamp(&mut self, x: usize, y: usize, glyph: &font::Glyph, colour: Colour) {
        for row in 0..16 {
            for column in 0..glyph.width() {
                if glyph.is_set(column, row) {
                    self.set(x + column, y + row, colour);
                }
            }
        }
    }

    /// A name, in any script, with its top left corner at `x`, `y`. It's cut short if it would run
    /// off the right.
    fn title(&mut self, x: usize, y: usize, title: &str, colour: Colour) {
        let mut left = x;
        for place in font::laid_out(title) {
            let mut last_width = 0;
            for glyph in font::drawing(place.letter) {
                if left + glyph.width() + 8 > self.size.width {
                    return;
                }
                self.stamp(left, y, glyph, colour);
                left += glyph.width();
                last_width = glyph.width();
            }
            for c in place.marks {
                if let Some((mark, back)) = font::mark(c, last_width) {
                    self.stamp(left.saturating_sub(back), y, mark, colour);
                }
            }
        }
    }

    /// Text on a dark plate, so that it can be read on top of the graph.
    fn label(&mut self, x: usize, y: usize, scale: usize, text: &str) {
        let (width, height) = (Picture::text_width(text, scale), font::HEIGHT * scale);
        self.fill(x - 6, y - 5, width + 10, height + 10, BACKGROUND);
        self.text(x, y, scale, text, INK);
    }

    /// Each pixel as its place in a palette, and the palette, three bytes a colour. A spectrogram
    /// is too noisy to compress much, so one byte a pixel instead of three is most of what keeps a
    /// PNG small. There are never more than 256 colours: 240 for levels and a few for the rest.
    pub fn indexed(&self) -> (Vec<u8>, Vec<u8>) {
        let mut places = HashMap::new();
        let mut palette = Vec::new();
        let mut indexed = Vec::with_capacity(self.size.width * self.size.height);
        for pixel in self.pixels.as_chunks::<3>().0 {
            indexed.push(*places.entry(pixel).or_insert_with(|| {
                palette.extend_from_slice(pixel);
                (palette.len() / 3 - 1) as u8
            }));
        }
        (indexed, palette)
    }

    fn write(&self, output: impl Write) -> io::Result<()> {
        let (indexed, palette) = self.indexed();
        let mut output = BufWriter::new(output);
        let (width, height) = (self.size.width as u32, self.size.height as u32);
        let mut encoder = png::Encoder::new(&mut output, width, height);
        encoder.set_color(png::ColorType::Indexed);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_palette(palette);
        // Filters help smooth photographs, not places in a palette.
        encoder.set_filter(png::Filter::NoFilter);
        let mut writer = encoder.write_header().map_err(io::Error::other)?;
        writer
            .write_image_data(&indexed)
            .map_err(io::Error::other)?;
        writer.finish().map_err(io::Error::other)?;
        output.flush()
    }

    /// The picture as a PNG, in memory.
    pub fn png(&self) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        self.write(&mut bytes)?;
        Ok(bytes)
    }

    /// Writes a PNG. The file must not exist: a graph never takes the place of anything.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        self.write(File::create_new(path)?)
    }

    /// Writes a PNG over the graph already at `path`, if there is one. The picture only takes that
    /// name once it's whole, so that stopping partway can't leave half of one.
    pub fn replace(&self, path: &Path) -> io::Result<()> {
        let part = path.with_added_extension(&PART[1..]);
        let written = File::create(&part)
            .and_then(|file| self.write(file))
            .and_then(|()| fs::rename(&part, path));
        if written.is_err() {
            let _ = fs::remove_file(&part);
        }
        written
    }
}

/// `stem` and `ending` as a name a disk will take. A stem that's too long is cut short, between
/// characters, and a hash of it keeps two that start the same from sharing a graph.
fn fitted(stem: &OsStr, ending: &str) -> OsString {
    let room = LONGEST_NAME - PART.len() - ending.len();
    let bytes = stem.as_bytes();
    let mut name = if bytes.len() <= room {
        bytes.to_vec()
    } else {
        let hash = format!("~{:08x}", fnv(bytes) as u32);
        let mut keep = room - hash.len();
        while keep > 0 && bytes[keep] & 0xc0 == 0x80 {
            keep -= 1;
        }
        [&bytes[..keep], hash.as_bytes()].concat()
    };
    name.extend_from_slice(ending.as_bytes());
    OsString::from_vec(name)
}

/// Where the graph of `audio_file` goes when it's kept next to it.
pub fn beside(audio_file: &Path) -> PathBuf {
    let stem = audio_file.file_stem().unwrap_or_default();
    audio_file.with_file_name(fitted(stem, "-spectrograph.png"))
}

/// A free name in `folder` for a graph of `audio_file`, so that tracks of the same name on
/// different albums can't collide.
pub fn free_name(folder: &Path, audio_file: &Path) -> PathBuf {
    let stem = audio_file.file_stem().unwrap_or_default();
    let mut path = folder.join(fitted(stem, ".png"));
    let mut number = 1;
    while fs::symlink_metadata(&path).is_ok() {
        number += 1;
        path = folder.join(fitted(stem, &format!(" ({number}).png")));
    }
    path
}

/// Works out column `x` of a plot `columns` across and `rows` tall, and gives `set` each row's
/// colour, counting from the top. `top` is how far down the picture the plot starts, so that the
/// stripes of what's missing run on from the margin above.
fn draw_column(
    plot: &Plot,
    transform: &mut Transform,
    (columns, height): (usize, usize),
    (x, top): (usize, usize),
    mut set: impl FnMut(usize, Colour),
) {
    let length = plot.length();
    let channels = plot.channels.max(1);
    let fft = fft_size(height);
    let bins = fft / 2;
    let mut rows = vec![0.0f32; height];
    let mut counts = vec![0u32; height];
    for part in 0..FFTS_PER_COLUMN {
        let Some(first) = fft_start(
            length,
            plot.missing,
            plot.sample_rate,
            columns,
            x,
            part,
            fft,
        ) else {
            continue;
        };
        let channel = (x + part) % channels;
        transform.powers(
            |at| {
                let sample = (first + at) * channels + channel;
                plot.audio.sample(sample as u64)
            },
            |bin, power| {
                let row = bin * height / bins;
                rows[row] += power;
                counts[row] += 1;
            },
        );
    }
    for row in 0..height {
        let y = height - 1 - row;
        let colour = if counts[row] == 0 {
            // Stripes, so that this can't be taken for silence, in colour or in greyscale.
            let stripe = (x + top + y) % 16 < 4;
            if stripe { STRIPE } else { BETWEEN_STRIPES }
        } else {
            let power = rows[row] / counts[row] as f32;
            colour_of(10.0 * power.max(1e-20).log10())
        };
        set(y, colour);
    }
}

/// The plot alone, `columns` across and `rows` tall, with no margins or labels, a row at a time
/// from the top: for a screen that labels it itself, like the TUI's when it can only draw blocks.
/// Where the audio stops is dashed, as on a graph, and the FFT is the size a graph of this many
/// rows would use, so what's drawn is the same.
pub fn draw_plot(plot: &Plot, columns: usize, rows: usize) -> Vec<Colour> {
    // What was kept for one drawing would draw another wrong, so it never does.
    assert!(plot.audio.serves(Drawing { columns, rows }));
    let mut colours = vec![COLOURS[0]; columns * rows];
    if plot.length() > 0.0 && columns > 0 && rows > 0 {
        let mut transform = Transform::new(fft_size(rows));
        for x in 0..columns {
            draw_column(
                plot,
                &mut transform,
                (columns, rows),
                (x, 0),
                |y, colour| {
                    colours[y * columns + x] = colour;
                },
            );
        }
        if let Some(hz) = plot.cutoff_hz {
            let share = hz / (f64::from(plot.sample_rate) / 2.0);
            let y = rows - 1 - ((share * rows as f64) as usize).min(rows - 1);
            for x in (0..columns).filter(|x| x % 16 < 8) {
                colours[y * columns + x] = INK;
            }
        }
    }
    colours
}

fn clock(seconds: f64) -> String {
    let whole = seconds as u64;
    format!("{}:{:02}", whole / 60, whole % 60)
}

/// The tick spacing that keeps ticks at least 100 pixels apart across `columns`.
fn time_step(length: f64, columns: usize) -> f64 {
    const STEPS: [f64; 11] = [
        1.0, 2.0, 5.0, 10.0, 15.0, 30.0, 60.0, 120.0, 300.0, 600.0, 1800.0,
    ];
    STEPS
        .into_iter()
        .find(|step| length / step <= (columns / 100) as f64)
        .unwrap_or(3600.0)
}

/// The tick spacing that keeps ticks at least 80 pixels apart, so that a taller graph can be read
/// more closely.
fn khz_step(top_hz: f64, rows: usize) -> u32 {
    const STEPS: [u32; 6] = [1, 2, 5, 10, 20, 50];
    let pixels_per_khz = rows as f64 / (top_hz / 1000.0);
    STEPS
        .into_iter()
        .find(|&step| f64::from(step) * pixels_per_khz >= 80.0)
        .unwrap_or(100)
}

fn draw_axes(plot: &Plot, picture: &mut Picture) {
    let (columns, rows) = (plot.size.plot_width(), plot.size.plot_height());
    let bottom = TOP + rows;
    let top_hz = f64::from(plot.sample_rate) / 2.0;
    let length = plot.length();
    let step = khz_step(top_hz, rows);
    let mut khz = 0;
    while f64::from(khz) * 1000.0 <= top_hz {
        let y = bottom - 1 - (f64::from(khz) * 1000.0 / top_hz * rows as f64) as usize;
        picture.fill(LEFT - 6, y, 6, 1, FAINT);
        let label = khz.to_string();
        let width = Picture::text_width(&label, 2);
        picture.text(LEFT - 12 - width, y.saturating_sub(7), 2, &label, INK);
        khz += step;
    }
    picture.text(10, TOP - 22, 2, "KHZ", FAINT);

    if length > 0.0 {
        let step = time_step(length, columns);
        let mut time = 0.0;
        while time <= length {
            let x = LEFT + (time / length * columns as f64) as usize;
            picture.fill(x, bottom, 1, 6, FAINT);
            picture.text(x.saturating_sub(12), bottom + 12, 2, &clock(time), INK);
            time += step;
        }
    }

    for row in 0..rows {
        let share = 1.0 - row as f32 / (rows - 1) as f32;
        let level = BOTTOM_DB + share * (TOP_DB - BOTTOM_DB);
        picture.fill(LEFT + columns + 14, TOP + row, 16, 1, colour_of(level));
    }
    let x = LEFT + columns + 36;
    picture.text(x, TOP, 2, &format!("{TOP_DB:.0}"), INK);
    picture.text(x, bottom - 14, 2, &format!("{BOTTOM_DB:.0}"), INK);
    picture.text(x, TOP + 24, 2, "DB", FAINT);
}

/// Picks the widest missing stretch to label, if one's wide enough for the word.
fn label_missing(plot: &Plot, picture: &mut Picture) {
    const WORD: &str = "MISSING";
    let length = plot.length();
    if length <= 0.0 {
        return;
    }
    let widest = plot
        .missing
        .iter()
        .max_by(|a, b| a.seconds.total_cmp(&b.seconds));
    if let Some(gap) = widest {
        let columns = plot.size.plot_width();
        let pixels = |seconds: f64| (seconds / length * columns as f64) as usize;
        let width = Picture::text_width(WORD, 3);
        if pixels(gap.seconds) > width + 16 {
            let x = LEFT + pixels(gap.start) + (pixels(gap.seconds) - width) / 2;
            picture.label(x, TOP + plot.size.plot_height() / 2 - 10, 3, WORD);
        }
    }
}

fn mark_cutoff(plot: &Plot, picture: &mut Picture, hz: f64) {
    let (columns, rows) = (plot.size.plot_width(), plot.size.plot_height());
    let share = hz / (f64::from(plot.sample_rate) / 2.0);
    let y = TOP + rows - 1 - (share * rows as f64) as usize;
    for x in (LEFT..LEFT + columns).step_by(16) {
        picture.fill(x, y, 8, 2, INK);
    }
    let text = format!("STOPS AT {:.1} KHZ", hz / 1000.0);
    let x = LEFT + columns - Picture::text_width(&text, 2) - 12;
    picture.label(x, y + 10, 2, &text);
}

pub fn draw(plot: &Plot) -> Picture {
    // What was kept for one drawing would draw another wrong, so it never does.
    assert!(plot.audio.serves(plot.size.drawing()));
    let (columns, rows) = (plot.size.plot_width(), plot.size.plot_height());
    let mut picture = Picture::new(plot.size);
    if plot.length() > 0.0 {
        let mut transform = Transform::new(fft_size(rows));
        for x in 0..columns {
            draw_column(
                plot,
                &mut transform,
                (columns, rows),
                (x, TOP),
                |y, colour| {
                    picture.set(LEFT + x, TOP + y, colour);
                },
            );
        }
    } else {
        picture.fill(LEFT, TOP, columns, rows, COLOURS[0]);
    }
    draw_axes(plot, &mut picture);
    picture.title(LEFT, 14, plot.title, INK);
    label_missing(plot, &mut picture);
    if let Some(hz) = plot.cutoff_hz {
        mark_cutoff(plot, &mut picture, hz);
    }
    if let Some(note) = plot.note {
        let x = LEFT + (columns - Picture::text_width(note, 3).min(columns)) / 2;
        picture.label(x, TOP + rows / 2 - 10, 3, note);
    }
    picture
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44100;
    const PLOT_HEIGHT: usize = 400;
    /// A plot 1200 across and `PLOT_HEIGHT` tall, which the positions in these tests are worked
    /// out for.
    const SIZE: Size = Size {
        width: 1380,
        height: 488,
    };

    /// A plot of all of `audio`, which lives as long as the test does.
    fn plot<'a>(audio: &[f32], missing: &'a [Span]) -> Plot<'a> {
        Plot {
            title: "Test",
            size: SIZE,
            audio: Box::leak(Box::new(Audio::all(audio.to_vec()))),
            sample_rate: RATE,
            channels: 1,
            missing,
            cutoff_hz: None,
            note: None,
        }
    }

    fn tone(seconds: usize, hz: f32) -> Vec<f32> {
        let step = std::f64::consts::TAU * f64::from(hz) / f64::from(RATE);
        (0..seconds * RATE as usize)
            .map(|at| 0.5 * (step * at as f64).sin() as f32)
            .collect()
    }

    /// How bright the pixel is at `x`, `y` within the plot.
    fn brightness(picture: &Picture, x: usize, y: usize) -> u32 {
        picture
            .get(LEFT + x, TOP + y)
            .iter()
            .map(|&c| u32::from(c))
            .sum()
    }

    fn row_of(hz: f64) -> usize {
        PLOT_HEIGHT - 1 - (hz / 22050.0 * PLOT_HEIGHT as f64) as usize
    }

    #[test]
    fn the_plot_alone_is_the_graph_without_its_margins() {
        let audio = tone(4, 5_000.0);
        // Half a second missing, too narrow to be labelled, so nothing is drawn over the plot.
        let missing = [Span {
            start: 1.0,
            seconds: 0.5,
        }];
        let plot = plot(&audio, &missing);
        let picture = draw(&plot);
        let (columns, rows) = (SIZE.plot_width(), SIZE.plot_height());
        let alone = draw_plot(&plot, columns, rows);
        let striped = |colour: Colour| colour == STRIPE || colour == BETWEEN_STRIPES;
        for y in 0..rows {
            for x in 0..columns {
                let (graph, plotted) = (picture.get(LEFT + x, TOP + y), alone[y * columns + x]);
                // The stripes run on from the margin in a graph, so only where they are matches.
                if striped(graph) {
                    assert!(striped(plotted), "{x} across, {y} down");
                } else {
                    assert_eq!(graph, plotted, "{x} across, {y} down");
                }
            }
        }
        let cut = Plot {
            cutoff_hz: Some(16_000.0),
            ..plot
        };
        let alone = draw_plot(&cut, columns, rows);
        let y = row_of(16_000.0);
        assert_eq!(alone[y * columns + 3], INK);
        assert_ne!(alone[y * columns + 12], INK, "it's dashed");
    }

    #[test]
    fn a_tone_lights_up_its_own_frequency_and_nothing_else() {
        let audio = tone(4, 5_000.0);
        let picture = draw(&plot(&audio, &[]));
        assert!(brightness(&picture, 600, row_of(5_000.0)) > 400);
        assert!(brightness(&picture, 600, row_of(15_000.0)) < 100);
    }

    #[test]
    fn missing_time_is_striped_where_the_file_says_it_is() {
        let audio = tone(6, 5_000.0);
        let missing = [Span {
            start: 2.0,
            seconds: 6.0,
        }];
        let picture = draw(&plot(&audio, &missing));
        // 12 seconds in all, so the gap runs from 200 to 800 across.
        let colour = |x| picture.get(LEFT + x, TOP + row_of(15_000.0));
        let striped = (500..516).map(colour);
        assert!(striped.into_iter().any(|c| c == STRIPE));
        assert!((100..116).map(colour).all(|c| c != STRIPE));
        assert!((900..916).map(colour).all(|c| c != STRIPE));
    }

    #[test]
    fn audio_after_a_gap_is_drawn_after_it() {
        let mut audio = tone(2, 5_000.0);
        audio.extend(tone(2, 15_000.0));
        let missing = [Span {
            start: 2.0,
            seconds: 4.0,
        }];
        let picture = draw(&plot(&audio, &missing));
        // 8 seconds in all: the second tone comes back after 6.
        assert!(brightness(&picture, 1050, row_of(15_000.0)) > 400);
        assert!(brightness(&picture, 150, row_of(15_000.0)) < 100);
    }

    /// `audio`, kept as it comes in pieces of `piece` samples.
    fn kept(mut keeper: Keeper, audio: &[f32], piece: usize) -> Keeper {
        for samples in audio.chunks(piece) {
            keeper.add(samples);
        }
        keeper
    }

    #[test]
    fn what_a_drawing_keeps_draws_as_all_of_it_does() {
        // A minute of stereo, a different tone in each channel, so a column that read the wrong
        // channel would show it.
        let (left, right) = (tone(60, 3_000.0), tone(60, 11_000.0));
        let audio: Vec<f32> = left
            .iter()
            .zip(&right)
            .flat_map(|(l, r)| [*l, *r])
            .collect();
        let frames = left.len() as u64;
        let all = Audio::all(audio.clone());
        let held = |audio: &Audio| audio.kept.iter().map(|(_, s)| s.len()).sum::<usize>();
        let stereo = |audio: &Audio, size: Size| Plot {
            channels: 2,
            size,
            audio: Box::leak(Box::new(audio.clone())),
            ..plot(&[], &[])
        };
        // A picture, as saved beside a file, and kept as the file's audio comes in any pieces. A
        // minute is short enough that its FFTs overlap at these sizes, so all of it is kept.
        for size in [SIZE, SMALLEST] {
            let whole = draw(&stereo(&all, size));
            for piece in [1, 997, 4096, audio.len()] {
                let keeper = Keeper::for_drawing(size.drawing(), frames, RATE, 2);
                let only = kept(keeper, &audio, piece)
                    .finish(Some(audio.len() as u64))
                    .unwrap();
                assert!(only.serves(size.drawing()));
                assert!(
                    draw(&stereo(&only, size)).pixels == whole.pixels,
                    "{piece} at a time"
                );
            }
        }
        // The blocks a terminal draws, two rows to a cell.
        let blocks = Drawing {
            columns: 80,
            rows: 48,
        };
        let only = kept(Keeper::for_drawing(blocks, frames, RATE, 2), &audio, 4096)
            .finish(Some(audio.len() as u64))
            .unwrap();
        assert!(held(&only) < audio.len() / 2, "{} kept", held(&only));
        assert!(!only.serves(SIZE.drawing()));
        assert!(draw_plot(&stereo(&only, SIZE), 80, 48) == draw_plot(&stereo(&all, SIZE), 80, 48));
    }

    #[test]
    #[should_panic(expected = "serves")]
    fn what_was_kept_for_one_drawing_never_draws_another() {
        let audio = tone(60, 5_000.0);
        let blocks = Drawing {
            columns: 80,
            rows: 48,
        };
        let only = kept(
            Keeper::for_drawing(blocks, audio.len() as u64, RATE, 1),
            &audio,
            4096,
        )
        .finish(Some(audio.len() as u64))
        .unwrap();
        draw(&Plot {
            audio: Box::leak(Box::new(only)),
            ..plot(&[], &[])
        });
    }

    #[test]
    fn audio_of_another_length_than_was_said_isnt_kept_for_a_drawing() {
        let audio = tone(10, 5_000.0);
        let frames = audio.len() as u64;
        let keeper = |frames| Keeper::for_drawing(SIZE.drawing(), frames, RATE, 1);
        let shorter = &audio[..audio.len() - 1];
        assert!(
            kept(keeper(frames), shorter, 4096)
                .finish(Some(frames))
                .is_none()
        );
        assert!(
            kept(keeper(frames - 1), &audio, 4096)
                .finish(Some(frames - 1))
                .is_none()
        );
        assert!(kept(keeper(frames), &audio, 4096).finish(None).is_none());
        assert!(
            kept(keeper(frames), &audio, 4096)
                .finish(Some(frames))
                .is_some()
        );
        // Everything kept is any length at all.
        let all = kept(Keeper::all(), shorter, 333).finish(None).unwrap();
        assert!(all.serves(SIZE.drawing()) && all.serves(Size::default().drawing()));
        assert_eq!(all.kept, [(0, shorter.to_vec())]);
    }

    #[test]
    fn missing_time_at_the_end_is_found_from_the_audio_before_it() {
        let audio = tone(2, 5_000.0);
        let plotted = plot(&audio, &[]);
        assert_eq!(decoded_time(plotted.missing, 1.0), Some(1.0));
        let gap = [Span {
            start: 2.0,
            seconds: 8.0,
        }];
        let plotted = plot(&audio, &gap);
        assert_eq!(plotted.length(), 10.0);
        assert_eq!(decoded_time(plotted.missing, 1.0), Some(1.0));
        assert_eq!(decoded_time(plotted.missing, 5.0), None);
    }

    #[test]
    fn silence_stays_dark() {
        let audio = vec![0.0; RATE as usize * 3];
        let picture = draw(&plot(&audio, &[]));
        assert_eq!(picture.get(LEFT + 600, TOP + 200), COLOURS[0]);
    }

    #[test]
    fn a_file_with_no_audio_at_all_still_draws() {
        let picture = draw(&Plot {
            note: Some("NO AUDIO"),
            ..plot(&[], &[])
        });
        assert_eq!(picture.pixels.len(), 1380 * 488 * 3);
    }

    #[test]
    fn a_long_title_stops_at_the_edge() {
        let title = "x".repeat(1000);
        draw(&Plot {
            title: &title,
            ..plot(&[], &[])
        });
    }

    #[test]
    fn the_time_ticks_stay_readable() {
        assert_eq!(time_step(10.0, 1200), 1.0);
        assert_eq!(time_step(300.0, 1200), 30.0);
        assert_eq!(time_step(2630.0, 1200), 300.0);
        assert_eq!(time_step(300.0, 3660), 10.0);
        assert_eq!(time_step(300.0, 460), 120.0);
    }

    #[test]
    fn khz_ticks_stay_apart_at_every_common_sample_rate() {
        for (rate, step) in [
            (32_000.0, 5),
            (44_100.0, 5),
            (48_000.0, 5),
            (88_200.0, 10),
            (96_000.0, 10),
            (176_400.0, 20),
            (192_000.0, 20),
        ] {
            assert_eq!(khz_step(rate / 2.0, PLOT_HEIGHT), step, "{rate}");
        }
    }

    #[test]
    fn a_taller_graph_gets_closer_khz_ticks() {
        assert_eq!(khz_step(22_050.0, 992), 2);
        assert_eq!(khz_step(22_050.0, 2072), 1);
        assert_eq!(khz_step(96_000.0, 2072), 5);
    }

    #[test]
    fn the_default_is_1080p_and_needs_no_longer_fft() {
        let size = Size::default();
        assert_eq!((size.width, size.height), (1920, 1080));
        assert_eq!((size.plot_width(), size.plot_height()), (1740, 992));
        assert_eq!(fft_size(size.plot_height()), SHORTEST_FFT);
        assert_eq!(size.validate(), Ok(()));
    }

    #[test]
    fn the_fft_grows_only_when_the_rows_outnumber_its_bins() {
        assert_eq!(fft_size(1024), 2048);
        assert_eq!(fft_size(1025), 4096);
        assert_eq!(fft_size(2072), 8192);
    }

    #[test]
    fn a_picture_is_exactly_the_size_asked_for() {
        let audio = tone(1, 5_000.0);
        let size = Size {
            width: 1920,
            height: 1080,
        };
        let picture = draw(&Plot {
            size,
            ..plot(&audio, &[])
        });
        let dir = std::env::temp_dir().join(format!("draudio-size-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("graph.png");
        picture.save(&path).unwrap();
        let reader = png::Decoder::new(io::BufReader::new(File::open(&path).unwrap()))
            .read_info()
            .unwrap();
        assert_eq!((reader.info().width, reader.info().height), (1920, 1080));
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Whether any pixel of the plot has the stripes that mean missing audio.
    fn has_stripes(picture: &Picture) -> bool {
        let (columns, rows) = (picture.size.plot_width(), picture.size.plot_height());
        (0..rows).any(|y| {
            (0..columns).any(|x| {
                let colour = picture.get(LEFT + x, TOP + y);
                colour == STRIPE || colour == BETWEEN_STRIPES
            })
        })
    }

    #[test]
    fn a_tall_picture_doesnt_show_whole_audio_as_missing() {
        let audio = tone(2, 5_000.0);
        for height in [1067, 1069, 1112, 1113, 2160, 4400] {
            let picture = draw(&Plot {
                size: Size {
                    width: SMALLEST.width,
                    height,
                },
                ..plot(&audio, &[])
            });
            assert!(!has_stripes(&picture), "{height}");
        }
    }

    #[test]
    fn a_tone_stays_at_its_own_frequency_at_any_size() {
        let audio = tone(2, 5_000.0);
        for (width, height) in [(640, 240), (1920, 1080), (1000, 2160)] {
            let size = Size { width, height };
            let picture = draw(&Plot {
                size,
                ..plot(&audio, &[])
            });
            let rows = size.plot_height();
            let row = |hz: f64| rows - 1 - (hz / 22050.0 * rows as f64) as usize;
            let middle = size.plot_width() / 2;
            assert!(brightness(&picture, middle, row(5_000.0)) > 400, "{height}");
            assert!(
                brightness(&picture, middle, row(15_000.0)) < 100,
                "{height}"
            );
        }
    }

    /// The brightest pixel between two frequencies, and the dimmest pixel between those two peaks.
    fn the_gap_between_two_tones(height: usize) -> (u32, u32) {
        let (low, high) = (tone(2, 5_000.0), tone(2, 5_060.0));
        let audio: Vec<f32> = low.iter().zip(&high).map(|(a, b)| a + b).collect();
        let size = Size {
            width: SMALLEST.width,
            height,
        };
        let picture = draw(&Plot {
            size,
            ..plot(&audio, &[])
        });
        let rows = size.plot_height();
        let row = |hz: f64| rows - 1 - (hz / 22050.0 * rows as f64) as usize;
        let at = |hz: f64| brightness(&picture, 200, row(hz));
        (at(5_000.0).max(at(5_060.0)), at(5_030.0))
    }

    #[test]
    fn a_taller_picture_tells_apart_tones_a_shorter_one_cant() {
        let (peak, gap) = the_gap_between_two_tones(488);
        assert!(gap + 60 > peak, "{peak} against {gap}");
        let (peak, gap) = the_gap_between_two_tones(4400);
        assert!(gap + 60 < peak, "{peak} against {gap}");
    }

    #[test]
    fn the_smallest_picture_holds_everything_a_graph_can_say() {
        let audio = tone(4, 5_000.0);
        let missing = [Span {
            start: 2.0,
            seconds: 2.0,
        }];
        let title = "x".repeat(1000);
        draw(&Plot {
            title: &title,
            size: SMALLEST,
            cutoff_hz: Some(21_000.0),
            note: Some("SILENT: EVERY SAMPLE IS ZERO"),
            ..plot(&audio, &missing)
        });
    }

    #[test]
    fn a_size_is_refused_outside_what_a_graph_can_use() {
        let check = |width, height| Size { width, height }.validate();
        assert_eq!(check(640, 240), Ok(()));
        assert_eq!(check(LARGEST_SIDE, LARGEST_SIDE), Ok(()));
        let refusal = check(639, 240).unwrap_err();
        assert_eq!(refusal, "graphs.width must be from 640 to 16384, not 639");
        let refusal = check(640, 239).unwrap_err();
        assert_eq!(refusal, "graphs.height must be from 240 to 16384, not 239");
        assert!(check(16385, 240).is_err());
        assert!(check(640, 16385).is_err());
    }

    #[test]
    fn colours_run_from_dark_to_bright_and_stop_at_the_ends() {
        assert_eq!(colour_of(-200.0), COLOURS[0]);
        assert_eq!(colour_of(0.0), COLOURS[8]);
        let sum = |c: Colour| c.iter().map(|&v| u32::from(v)).sum::<u32>();
        assert!(sum(colour_of(-60.0)) > sum(colour_of(-100.0)));
    }

    #[test]
    fn a_graph_never_takes_the_place_of_a_file() {
        let dir = std::env::temp_dir().join(format!("draudio-graph-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let picture = draw(&plot(&[], &[]));
        let track = Path::new("/music/01. Song.flac");
        let first = free_name(&dir, track);
        picture.save(&first).unwrap();
        let second = free_name(&dir, track);
        assert_ne!(first, second);
        assert!(second.to_string_lossy().ends_with("01. Song (2).png"));
        assert_eq!(
            picture.save(&first).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let saved = fs::read(&first).unwrap();
        assert_eq!(&saved[1..4], b"PNG");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_graph_beside_a_file_is_named_after_it() {
        let graph = |file: &str| beside(Path::new(file));
        assert_eq!(
            graph("/music/01. Song.flac"),
            Path::new("/music/01. Song-spectrograph.png")
        );
        assert_eq!(
            graph("/music/Mr. Big feat. Someone.m4a"),
            Path::new("/music/Mr. Big feat. Someone-spectrograph.png")
        );
    }

    fn name_bytes(path: &Path) -> Vec<u8> {
        path.file_name().unwrap().as_bytes().to_vec()
    }

    #[test]
    fn a_short_name_is_left_alone() {
        let name = OsStr::from_bytes(b"caf\xe9");
        assert_eq!(fitted(name, ".png"), OsStr::from_bytes(b"caf\xe9.png"));
    }

    #[test]
    fn a_long_name_still_fits_the_disk_with_room_to_be_written() {
        for stem in [
            "a".repeat(250),
            "é".repeat(125),
            "日".repeat(83),
            "😀".repeat(62),
        ] {
            let file = format!("/music/{stem}.flac");
            let graph = name_bytes(&beside(Path::new(&file)));
            assert!(graph.len() + PART.len() <= LONGEST_NAME, "{}", graph.len());
            assert!(str::from_utf8(&graph).is_ok(), "cut through a character");
            assert!(graph.ends_with(b"-spectrograph.png"));
            assert!(graph.starts_with(&stem.as_bytes()[..4]));
        }
    }

    #[test]
    fn long_names_that_start_the_same_get_graphs_of_their_own() {
        let long = "日".repeat(82);
        let graph = |ending: &str| beside(Path::new(&format!("/m/{long}{ending}.flac")));
        assert_ne!(graph("一"), graph("二"));
    }

    #[test]
    fn a_name_that_isnt_text_keeps_its_bytes_in_the_folder_of_graphs() {
        let dir = std::env::temp_dir().join(format!("draudio-bytes-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = PathBuf::from(OsStr::from_bytes(b"/m/caf\xe9.flac"));
        assert_eq!(name_bytes(&free_name(&dir, &file)), b"caf\xe9.png");
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_title_of_a_graph_is_drawn_in_any_script() {
        let audio = tone(1, 5_000.0);
        let drawn = |title| {
            draw(&Plot {
                title,
                ..plot(&audio, &[])
            })
            .pixels
        };
        assert_ne!(drawn("残酷な天使"), drawn("残酷な天国"));
        assert_ne!(drawn("Motörhead"), drawn("Motorhead"));
        assert_ne!(drawn("😀"), drawn("🎵"));
        assert_ne!(drawn("x\u{301}"), drawn("x"));
    }

    #[test]
    fn a_graph_beside_a_file_replaces_the_last_one_and_leaves_nothing_else() {
        let dir = std::env::temp_dir().join(format!("draudio-beside-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("01. Song-spectrograph.png");
        fs::write(&path, "the last one").unwrap();
        draw(&plot(&[], &[])).replace(&path).unwrap();
        assert_eq!(&fs::read(&path).unwrap()[1..4], b"PNG");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_graph_that_cant_take_its_place_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("draudio-blocked-{}", std::process::id()));
        let path = dir.join("01. Song-spectrograph.png");
        fs::create_dir_all(&path).unwrap();
        assert!(draw(&plot(&[], &[])).replace(&path).is_err());
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_saved_picture_reads_back_as_the_same_pixels_from_a_palette() {
        let audio = tone(4, 5_000.0);
        let missing = [Span {
            start: 2.0,
            seconds: 2.0,
        }];
        let picture = draw(&Plot {
            cutoff_hz: Some(16_000.0),
            note: Some("A NOTE"),
            ..plot(&audio, &missing)
        });
        let dir = std::env::temp_dir().join(format!("draudio-palette-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("graph.png");
        picture.save(&path).unwrap();

        let file = io::BufReader::new(File::open(&path).unwrap());
        let mut reader = png::Decoder::new(file).read_info().unwrap();
        let palette = reader.info().palette.clone().unwrap();
        assert_eq!(reader.info().color_type, png::ColorType::Indexed);
        assert!(palette.len() <= 256 * 3);
        let mut indexed = vec![0; reader.output_buffer_size().unwrap()];
        reader.next_frame(&mut indexed).unwrap();
        let expanded = indexed
            .iter()
            .flat_map(|&at| palette[usize::from(at) * 3..][..3].to_vec());
        assert!(expanded.eq(picture.pixels.iter().copied()));
        fs::remove_dir_all(&dir).unwrap();
    }
}
