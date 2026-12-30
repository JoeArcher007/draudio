//! `draudio compare` (`docs/SPEC.md` §9): the report.

use std::path::Path;
use std::process::ExitCode;

use draudio::compare::packets::{self, PacketReport, PacketSide, PacketVerdict};
use draudio::compare::{self, Place, Placed, Report, Side, Stretch, Summary, Verdict};
use draudio::health::Decoders;
use draudio::medic::pcm::Format;
use draudio::settings::Settings;
use draudio::text::shown;
use draudio::tools::{self, Tool};

use crate::{counted, load_settings};

/// Adds a line to a report, as `say!` would print it.
macro_rules! tell {
    ($out:expr, $($line:tt)*) => {
        $out.push(format!($($line)*))
    };
}

/// `command` if it runs and is new enough, after saying so.
fn decoder(out: &mut Vec<String>, tool: &Tool, command: &str, files: &str) -> Option<String> {
    match tool.version(command) {
        Ok(version) => {
            tell!(out, "Decoding {files} with {version}");
            Some(command.to_string())
        }
        Err(why) => {
            tell!(out, "WARNING: {why}, so {files} can't be compared");
            None
        }
    }
}

/// A comparison's report, as lines for the command line to print or the TUI to show, as `draudio
/// compare` says it and as `-v` does; what stopped it, if anything did; and how it came out, as
/// `draudio compare` exits: 0 the same audio, 1 not, 2 nothing compared or something left out.
pub struct Compared {
    pub lines: Vec<String>,
    pub whole: Vec<String>,
    pub error: Option<String>,
    pub code: u8,
}

pub fn compare(a: &Path, b: &Path, verbose: bool, config: Option<&Path>) -> ExitCode {
    let settings = match load_settings(config) {
        Ok(settings) => settings,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::from(2);
        }
    };
    let sides = (compare::side(a), compare::side(b));
    let (a, b) = match sides {
        (Ok(a), Ok(b)) => (a, b),
        (Err(error), _) | (_, Err(error)) => {
            complain!("draudio: {error}");
            return ExitCode::from(2);
        }
    };
    let compared = compared(&a, &b, &settings);
    let lines = if verbose {
        &compared.whole
    } else {
        &compared.lines
    };
    for line in lines {
        say!("{line}");
    }
    if let Some(error) = &compared.error {
        complain!("draudio: {error}");
    }
    ExitCode::from(compared.code)
}

/// Compares two sides as `draudio compare` does, by their samples, or by their packets if neither
/// has lossless audio and both have lossy.
pub fn compared(a: &Side, b: &Side, settings: &Settings) -> Compared {
    let mut before = Vec::new();
    let report = |verbose: bool, before: &[String], print: &dyn Fn(&mut Vec<String>, bool)| {
        let mut lines = before.to_vec();
        print(&mut lines, verbose);
        lines
    };
    let ended = if a.only_lossy() && b.only_lossy() {
        compare_packets(&mut before, a, b, &settings.ffmpeg_command).map(|(code, found)| {
            let print = |out: &mut Vec<String>, verbose: bool| {
                print_packet_side(out, "A", &found.a, a);
                print_packet_side(out, "B", &found.b, b);
                tell!(out, "");
                print_packet_report(out, &found, verbose);
            };
            (
                code,
                report(false, &before, &print),
                report(true, &before, &print),
            )
        })
    } else {
        compare_samples(&mut before, a, b, settings).map(|(code, found)| {
            let print = |out: &mut Vec<String>, verbose: bool| print_report(out, &found, verbose);
            (
                code,
                report(false, &before, &print),
                report(true, &before, &print),
            )
        })
    };
    match ended {
        Ok((code, lines, whole)) => Compared {
            lines,
            whole,
            error: None,
            code,
        },
        Err(error) => Compared {
            lines: before.clone(),
            whole: before,
            error: Some(error),
            code: 2,
        },
    }
}

fn compare_samples(
    out: &mut Vec<String>,
    a: &Side,
    b: &Side,
    settings: &Settings,
) -> Result<(u8, Report), String> {
    let needs = |side: &Side, test: fn(compare::Kind) -> bool| {
        side.files.iter().any(|file| test(file.kind))
    };
    let flac = |kind| kind == compare::Kind::Flac;
    let ffmpeg = |kind| !matches!(kind, compare::Kind::Flac | compare::Kind::Wav);
    let decoders = Decoders {
        flac: (needs(a, flac) || needs(b, flac))
            .then(|| decoder(out, &tools::FLAC, &settings.flac_command, "FLACs"))
            .flatten(),
        ffmpeg: (needs(a, ffmpeg) || needs(b, ffmpeg))
            .then(|| {
                decoder(
                    out,
                    &tools::FFMPEG,
                    &settings.ffmpeg_command,
                    "ALAC, AIFF, WavPack, Monkey's Audio and TAK",
                )
            })
            .flatten(),
    };
    let report = compare::compare(a, b, &decoders)?;
    let left_out = !report.a.left_out.is_empty() || !report.b.left_out.is_empty();
    let code = match report.verdict {
        Verdict::Nothing => 2,
        _ if left_out => 2,
        Verdict::BitForBit | Verdict::Same => 0,
        _ => 1,
    };
    Ok((code, report))
}

/// Two sides of lossy files, packet for packet, since neither has samples that can be compared.
fn compare_packets(
    out: &mut Vec<String>,
    a: &Side,
    b: &Side,
    ffmpeg: &str,
) -> Result<(u8, PacketReport), String> {
    let version = tools::FFMPEG
        .version(ffmpeg)
        .map_err(|why| format!("{why}, so lossy files' packets can't be compared"))?;
    tell!(
        out,
        "Both sides are lossy, so their packets are compared, with {version}: nothing is decoded"
    );
    let read = |side: &Side| {
        let mut read = PacketSide::read(&side.path, &side.lossy, ffmpeg);
        read.left_out.extend(
            side.left_out
                .iter()
                .filter(|(path, _)| !side.lossy.contains(path))
                .cloned(),
        );
        read
    };
    let report = packets::compare(read(a), read(b));
    let left_out = !report.a.left_out.is_empty() || !report.b.left_out.is_empty();
    let code = match report.verdict {
        PacketVerdict::Nothing => 2,
        _ if left_out => 2,
        PacketVerdict::Same | PacketVerdict::Reordered => 0,
        _ => 1,
    };
    Ok((code, report))
}

fn print_packet_side(out: &mut Vec<String>, letter: &str, side: &PacketSide, found: &Side) {
    tell!(out, "{letter}: {}", shown(&side.path));
    if side.files.is_empty() {
        tell!(out, "   no packets that can be compared");
    } else {
        tell!(
            out,
            "   {}, {}, lossy, {}, {}",
            counted(side.files.len(), "file", "files"),
            side.kinds().join(" and "),
            clock(side.frames(), side.rate()),
            packet_count(side.count())
        );
    }
    for (path, why) in &side.left_out {
        tell!(out, "   left out: {}: {why}", relative_to(&side.path, path));
    }
    for folder in &found.hidden {
        tell!(out, "   hidden, so not looked in: {}", shown(folder));
    }
}

fn packet_count(count: usize) -> String {
    format!(
        "{} {}",
        thousands(count as u64),
        if count == 1 { "packet" } else { "packets" }
    )
}

/// Where a side's packets `start..end` are, file by file.
fn packet_whereabouts(side: &PacketSide, start: usize, end: usize) -> Vec<String> {
    let rate = side.rate();
    side.whereabouts(start, end)
        .into_iter()
        .map(|(index, from, to, whole)| {
            let name = relative_to(&side.path, &side.files[index].path);
            if whole {
                format!("all of {name}")
            } else {
                format!("{name} {}–{}", clock(from, rate), clock(to, rate))
            }
        })
        .collect()
}

fn print_packet_report(out: &mut Vec<String>, report: &PacketReport, verbose: bool) {
    let (a, b) = (&report.a, &report.b);
    let amount = |side: &PacketSide, count: usize, frames: u64| {
        format!(
            "{} {} ({})",
            thousands(count as u64),
            if count == 1 { "packet" } else { "packets" },
            clock(frames, side.rate())
        )
    };
    let only =
        |out: &mut Vec<String>, letter: &str, side: &PacketSide, stretches: &[packets::Only]| {
            let shown_at_most = if verbose { usize::MAX } else { 10 };
            for stretch in stretches.iter().take(shown_at_most) {
                let frames: u64 = side
                    .whereabouts(stretch.start, stretch.end)
                    .iter()
                    .map(|&(_, from, to, _)| to - from)
                    .sum();
                tell!(
                    out,
                    "    Only {letter} has {}, in {}",
                    amount(side, stretch.end - stretch.start, frames),
                    packet_whereabouts(side, stretch.start, stretch.end).join(", ")
                );
            }
            if stretches.len() > shown_at_most {
                tell!(
                    out,
                    "    and {} more stretches only {letter} has (-v lists them all)",
                    stretches.len() - shown_at_most
                );
            }
        };
    match report.verdict {
        PacketVerdict::Nothing => {
            let which = if a.files.is_empty() { "A" } else { "B" };
            tell!(
                out,
                "Nothing to compare: {which} has no packets that can be read"
            );
        }
        PacketVerdict::Same => {
            tell!(
                out,
                "Packet for packet: A's encoded audio is B's, every packet in the same order, and \
                 B has nothing more"
            );
            let lengths = |side: &PacketSide| -> Vec<usize> {
                side.files.iter().map(|file| file.packets.len()).collect()
            };
            if lengths(a) != lengths(b) {
                tell!(out, "    though they're cut into files at other places");
            }
            tell!(
                out,
                "    Lossy audio is never the samples it came from, so this is as alike as two \
                 copies of it can be"
            );
        }
        PacketVerdict::Reordered => {
            tell!(
                out,
                "The same packets: every packet of A is B's, and of B A's, but in another order"
            );
        }
        PacketVerdict::AInB | PacketVerdict::BInA => {
            let (inner, outer, more, stretches) = if report.verdict == PacketVerdict::AInB {
                ("A", "B", b, &report.b_only)
            } else {
                ("B", "A", a, &report.a_only)
            };
            let count = more.count()
                - if inner == "A" {
                    report.b_alike.0
                } else {
                    report.a_alike.0
                };
            let frames = more.frames()
                - if inner == "A" {
                    report.b_alike.1
                } else {
                    report.a_alike.1
                };
            tell!(
                out,
                "All of {inner}'s packets are in {outer}, in the same order, and {outer} has {} more",
                amount(more, count, frames)
            );
            only(out, outer, more, stretches);
        }
        PacketVerdict::Partly => {
            tell!(
                out,
                "Partly the same packets: {} of A's {} are B's, and {} of B's {} are A's",
                amount(a, report.a_alike.0, report.a_alike.1),
                thousands(a.count() as u64),
                amount(b, report.b_alike.0, report.b_alike.1),
                thousands(b.count() as u64)
            );
            only(out, "A", a, &report.a_only);
            only(out, "B", b, &report.b_only);
        }
        PacketVerdict::Unlike => {
            tell!(out, "No packets alike: they aren't copies of one encoding");
            tell!(
                out,
                "    They may still be the same music, encoded apart, or one edited in place, as \
                 MP3Gain edits every frame: lossy audio can't be compared sample for sample, so \
                 this says nothing more"
            );
        }
    }
    let left = a.left_out.len() + b.left_out.len();
    if left > 0 {
        tell!(
            out,
            "{} left out, so this says nothing of {}",
            counted(left, "file was", "files were"),
            if left == 1 { "it" } else { "them" }
        );
    }
}

/// 1,234,567.
fn thousands(number: u64) -> String {
    let digits = number.to_string();
    let mut out = String::new();
    for (at, digit) in digits.chars().enumerate() {
        if at > 0 && (digits.len() - at).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// A length of audio as a clock: 3:40.250, or 1:02:03.456.
fn clock(frames: u64, rate: u32) -> String {
    let millis = (frames as u128 * 1000 + u128::from(rate) / 2) / u128::from(rate.max(1));
    let (seconds, millis) = (millis / 1000, millis % 1000);
    let (minutes, seconds) = (seconds / 60, seconds % 60);
    if minutes >= 60 {
        format!(
            "{}:{:02}:{seconds:02}.{millis:03}",
            minutes / 60,
            minutes % 60
        )
    } else {
        format!("{minutes}:{seconds:02}.{millis:03}")
    }
}

/// How much audio: a short stretch in samples and seconds, and in CD frames where it's a whole
/// number of them of CD audio; a long one as a clock.
fn amount(frames: u64, format: Format) -> String {
    let rate = format.rate.max(1);
    if frames >= 10 * u64::from(rate) {
        return clock(frames, rate);
    }
    // A CD frame is 588 samples of stereo at 44.1 kHz, whatever bits a copy has been given.
    let cd_rate = (format.rate, format.channels) == (44_100, 2);
    let cd = if cd_rate && frames > 0 && frames.is_multiple_of(588) {
        format!(
            "{}, ",
            counted((frames / 588) as usize, "CD frame", "CD frames")
        )
    } else {
        String::new()
    };
    let seconds = frames as f64 / f64::from(rate);
    let time = if seconds < 0.1 {
        format!("{:.2} ms", seconds * 1000.0)
    } else {
        format!("{seconds:.3} s")
    };
    format!(
        "{} {} ({cd}{time})",
        thousands(frames),
        if frames == 1 { "sample" } else { "samples" }
    )
}

/// A file's name as the report gives it: its path under the side's folder, or its own name if
/// the side is the file.
fn relative(summary: &Summary, path: &Path) -> String {
    relative_to(&summary.path, path)
}

fn relative_to(root: &Path, path: &Path) -> String {
    let under = path
        .strip_prefix(root)
        .ok()
        .filter(|under| !under.as_os_str().is_empty());
    shown(under.unwrap_or_else(|| path.file_name().map_or(path, Path::new)))
}

fn name(summary: &Summary, file: &Placed) -> String {
    relative(summary, &file.audio.path)
}

/// Where a stretch of a side's audio is, file by file.
fn whereabouts(summary: &Summary, start: u64, len: u64) -> Vec<String> {
    let end = start + len;
    let rate = summary.format().map_or(44_100, |format| format.rate);
    summary
        .files
        .iter()
        .filter(|file| file.start < end && file.end() > start)
        .map(|file| {
            let (from, to) = (
                start.max(file.start) - file.start,
                end.min(file.end()) - file.start,
            );
            if from == 0 && to == file.frames {
                format!("all of {}", name(summary, file))
            } else {
                format!(
                    "{} {}–{}",
                    name(summary, file),
                    clock(from, rate),
                    clock(to, rate)
                )
            }
        })
        .collect()
}

fn describe(summary: &Summary) -> String {
    let Some(format) = summary.format() else {
        return "no audio that can be compared".to_string();
    };
    let kinds: Vec<&str> = summary.kinds().iter().map(|kind| kind.name()).collect();
    let bits: Vec<String> = summary.bits().iter().map(u32::to_string).collect();
    let channels = match format.channels {
        1 => "mono".to_string(),
        2 => "stereo".to_string(),
        n => format!("{n} channels"),
    };
    format!(
        "{}, {}, {}-bit {channels} at {} kHz, {}",
        counted(summary.files.len(), "file", "files"),
        kinds.join(" and "),
        bits.join(" and "),
        f64::from(format.rate) / 1000.0,
        clock(summary.frames, format.rate)
    )
}

fn print_side(out: &mut Vec<String>, letter: &str, summary: &Summary) {
    tell!(out, "{letter}: {}", shown(&summary.path));
    tell!(out, "   {}", describe(summary));
    for (path, why) in &summary.left_out {
        tell!(out, "   left out: {}: {why}", relative(summary, path));
    }
    for folder in &summary.hidden {
        tell!(out, "   hidden, so not looked in: {}", shown(folder));
    }
}

fn print_report(out: &mut Vec<String>, report: &Report, verbose: bool) {
    print_side(out, "A", &report.a);
    print_side(out, "B", &report.b);
    tell!(out, "");
    let format = report.a.format().or(report.b.format());
    let Some(format) = format else {
        tell!(
            out,
            "Nothing to compare: neither has audio that can be compared"
        );
        return;
    };
    // What only one side has, and what it has more often than the other, not counting its
    // silence: silence holds no music to lose.
    let sounding =
        |stretches: &[Stretch]| -> u64 { stretches.iter().map(|stretch| stretch.sounding).sum() };
    let a_more = sounding(&report.a_only) + sounding(&report.a_again);
    let b_more = sounding(&report.b_only) + sounding(&report.b_again);
    match report.verdict {
        Verdict::Nothing => {
            let which = if report.a.files.is_empty() { "A" } else { "B" };
            tell!(
                out,
                "Nothing to compare: {which} has no audio that can be compared"
            );
            return;
        }
        Verdict::BitForBit => tell!(
            out,
            "Bit for bit: every file of A is a file of B, sample for sample, and B has nothing \
             more"
        ),
        Verdict::Same => tell!(out, "The same audio: every sample of each is in the other"),
        Verdict::AInB => tell!(
            out,
            "All of A's audio is in B, and B has {} more, not counting silence",
            amount(b_more, format)
        ),
        Verdict::BInA => tell!(
            out,
            "All of B's audio is in A, and A has {} more, not counting silence",
            amount(a_more, format)
        ),
        Verdict::Partly => {
            // A side can have none of its audio missing from the other, only more of it.
            let all_but = |only: &[Stretch]| match sounding(only) {
                0 => "all".to_string(),
                missing => format!("all but {}", amount(missing, format)),
            };
            tell!(
                out,
                "Partly the same: {} of A's audio is in B, and {} of B's is in A, not counting \
                 silence",
                all_but(&report.a_only),
                all_but(&report.b_only)
            )
        }
        Verdict::NotSame => {
            print_unlike(out, report, format);
            if verbose {
                print_places(out, report, format);
            }
            print_left_out(out, report);
            return;
        }
    }
    print_layout(out, report, format);
    print_only(out, report, format, verbose);
    if report.verdict == Verdict::Partly {
        print_likeness(out, report, true);
    }
    if verbose {
        print_places(out, report, format);
    }
    print_left_out(out, report);
}

/// A reminder, under the verdict, that it's only of what could be read, and only as exact as
/// memory let it be.
fn print_left_out(out: &mut Vec<String>, report: &Report) {
    if let (Some(frames), Some(format)) = (report.followed, report.a.format()) {
        tell!(
            out,
            "    So much differs that each edge was followed at most {}, to keep within memory, \
             and some had further to go: what's said to differ there may begin the same",
            amount(frames, format)
        );
    }
    let left_out = report.a.left_out.len() + report.b.left_out.len();
    if left_out > 0 {
        tell!(
            out,
            "    {} left out, so this says nothing of {}",
            counted(left_out, "file was", "files were"),
            if left_out == 1 { "it" } else { "them" }
        );
    }
}

/// How what's the same is laid out: shifted, cut elsewhere, in another order.
fn print_layout(out: &mut Vec<String>, report: &Report, format: Format) {
    let mut shifts: Vec<i64> = report.runs.iter().map(|run| run.shift()).collect();
    shifts.sort_unstable();
    shifts.dedup();
    let later = |shift: i64| {
        format!(
            "{} {}",
            amount(shift.unsigned_abs(), format),
            if shift > 0 { "later" } else { "earlier" }
        )
    };
    match shifts.as_slice() {
        [0] => {}
        [shift] => tell!(out, "    B's audio is {} than A's", later(*shift)),
        [first, .., last] => tell!(
            out,
            "    Lined up at {} shifts, from {} to {}",
            shifts.len(),
            later(*first),
            later(*last)
        ),
        [] => {}
    }
    if report.verdict == Verdict::BitForBit {
        return;
    }
    let bit_for_bit = report
        .places
        .iter()
        .filter(|place| matches!(place, Place::BitForBit(_)))
        .count();
    let moved: Vec<(i64, i64)> = report
        .places
        .iter()
        .filter_map(|place| match place {
            Place::Moved { starts, ends, .. } => Some((*starts, *ends)),
            _ => None,
        })
        .collect();
    let total = report.a.files.len();
    let are = |count: usize| if count == 1 { "is" } else { "are" };
    let most = moved
        .iter()
        .map(|&(starts, ends)| starts.unsigned_abs().max(ends.unsigned_abs()))
        .max()
        .unwrap_or(0);
    // "A's one file", "All 3 of A's files", or "2 of A's 3 files".
    let of_a = |some: usize| match (some, total) {
        (1, 1) => "A's one file".to_string(),
        (all, total) if all == total => format!("All {all} of A's files"),
        (some, total) => format!("{some} of A's {}", counted(total, "file", "files")),
    };
    match (bit_for_bit, moved.len()) {
        (0, 0) => {}
        (same, 0) => tell!(
            out,
            "    {} {} bit for bit one of B's",
            of_a(same),
            are(same)
        ),
        (0, elsewhere) => tell!(
            out,
            "    {} {} in B, but cut elsewhere, by up to {}",
            of_a(elsewhere),
            are(elsewhere),
            amount(most, format)
        ),
        (same, elsewhere) => tell!(
            out,
            "    {same} of A's {} {} bit for bit one of B's, and {elsewhere} {} in B but cut \
             elsewhere, by up to {}",
            counted(total, "file", "files"),
            are(same),
            are(elsewhere),
            amount(most, format)
        ),
    }
    let order: Vec<usize> = report
        .places
        .iter()
        .filter_map(|place| match place {
            Place::BitForBit(file) | Place::Moved { file, .. } => Some(*file),
            _ => None,
        })
        .collect();
    if order.windows(2).any(|pair| pair[1] < pair[0]) {
        tell!(out, "    B has them in another order");
    }
}

/// How long a stretch is, how much of it is silence, and where it is.
fn stretch_line(summary: &Summary, stretch: &Stretch, format: Format) -> String {
    let how = if stretch.silent() {
        format!("{} of silence", amount(stretch.len, format))
    } else if stretch.sounding == stretch.len {
        amount(stretch.len, format)
    } else if stretch.sounding * 2 < stretch.len {
        format!(
            "{}, silence but for {}",
            amount(stretch.len, format),
            amount(stretch.sounding, format)
        )
    } else {
        format!(
            "{}, {} of it silence",
            amount(stretch.len, format),
            amount(stretch.len - stretch.sounding, format)
        )
    };
    format!(
        "{how}, in {}",
        whereabouts(summary, stretch.start, stretch.len).join(", ")
    )
}

/// What only one side has, silence that differs and audio, and what it has of the other's audio
/// more often than the other does.
fn print_only(out: &mut Vec<String>, report: &Report, format: Format, verbose: bool) {
    for (letter, other, summary, only, again) in [
        ("A", "B", &report.a, &report.a_only, &report.a_again),
        ("B", "A", &report.b, &report.b_only, &report.b_again),
    ] {
        // "Only A has 1 second, in ...", but "A has some of B's audio again: 1 second, in ...".
        let mut list = |heading: String, between: &str, stretches: &[Stretch]| match stretches {
            [] => {}
            [stretch] => tell!(
                out,
                "    {heading}{between} {}",
                stretch_line(summary, stretch, format)
            ),
            _ => {
                tell!(out, "    {heading}, in {} stretches:", stretches.len());
                let shown = if verbose { stretches.len() } else { LISTED };
                for stretch in stretches.iter().take(shown) {
                    tell!(out, "        {}", stretch_line(summary, stretch, format));
                }
                if stretches.len() > shown {
                    tell!(
                        out,
                        "        and {} more (-v lists them all)",
                        stretches.len() - shown
                    );
                }
            }
        };
        list(format!("Only {letter} has"), "", only);
        list(
            format!("{letter} has some of {other}'s audio again"),
            ":",
            again,
        );
    }
}

/// The most stretches a side's list shows without -v.
const LISTED: usize = 12;

/// Where each of A's files is in B.
fn print_places(out: &mut Vec<String>, report: &Report, format: Format) {
    tell!(out, "    Each of A's files:");
    for (file, place) in report.a.files.iter().zip(&report.places) {
        let name = name(&report.a, file);
        let b_name = |index: usize| self::name(&report.b, &report.b.files[index]);
        let line = match *place {
            Place::BitForBit(index) => format!("bit for bit {}", b_name(index)),
            Place::Moved { file, starts, ends } => {
                let edge = |by: i64, at: &str| match by {
                    0 => None,
                    by => Some(format!(
                        "{at} {} {}",
                        amount(by.unsigned_abs(), format),
                        if by > 0 { "later" } else { "earlier" }
                    )),
                };
                let edges: Vec<String> = [edge(starts, "starts"), edge(ends, "ends")]
                    .into_iter()
                    .flatten()
                    .collect();
                if edges.is_empty() {
                    format!("in {}", b_name(file))
                } else {
                    format!("in {}, which {}", b_name(file), edges.join(" and "))
                }
            }
            Place::Partly(frames) => format!(
                "{} of its {} is in B",
                amount(frames, format),
                amount(file.frames, format)
            ),
            Place::Nowhere => "not in B".to_string(),
        };
        tell!(out, "        {name}: {line}");
    }
}

/// For sides not the same: how little is, then what their files' lengths and levels suggest.
fn print_unlike(out: &mut Vec<String>, report: &Report, format: Format) {
    let (Some(a), Some(b)) = (report.a.format(), report.b.format()) else {
        return;
    };
    if !report.comparable {
        tell!(
            out,
            "Not the same samples: A is {} and B {}, so none can be",
            a.describe(),
            b.describe()
        );
    } else if report.runs.is_empty() {
        tell!(out, "Not the same samples: nothing in A is in B");
    } else {
        let (a_matched, b_matched) = report.matched();
        tell!(
            out,
            "Not the same samples: only {} of A's audio is in B, and {} of B's is in A, not \
             counting silence. That little can be alike without being a copy: a copy at another \
             level keeps its faintest samples as they were",
            amount(a_matched, format),
            amount(b_matched, format)
        );
    }
    // A file of silence has no level to compare, so a side of nothing else says only that.
    let silence = |summary: &Summary| summary.sounding() == 0;
    match (silence(&report.a), silence(&report.b)) {
        (true, true) => tell!(out, "    Both are nothing but silence"),
        (true, false) => tell!(out, "    A is nothing but silence"),
        (false, true) => tell!(out, "    B is nothing but silence"),
        (false, false) => print_likeness(out, report, false),
    }
}

/// What the lengths and levels of files mostly not in the other suggest, as only a guess.
fn print_likeness(out: &mut Vec<String>, report: &Report, partly: bool) {
    let pairs = &report.paired;
    let are = if pairs.len() == 1 { "is" } else { "are" };
    match (pairs.is_empty(), partly) {
        (true, true) => return,
        (true, false) => {
            tell!(
                out,
                "    No file of A is as long as one of B's, to within {} s: most likely other \
                 recordings, or other edits",
                compare::PAIRED_WITHIN
            );
            return;
        }
        (false, true) => tell!(
            out,
            "    Of the files mostly not in the other, {} of A's {are} as long as one of B's, to \
             within {} s",
            pairs.len(),
            compare::PAIRED_WITHIN
        ),
        (false, false) => {
            let which = match (pairs.len(), report.a.files.len()) {
                (1, 1) => "A's one file".to_string(),
                (all, total) if all == total => format!("All {all} of A's files"),
                (some, total) => format!("{some} of A's {}", counted(total, "file", "files")),
            };
            tell!(
                out,
                "    {which} {are} as long as one of B's, to within {} s",
                compare::PAIRED_WITHIN
            )
        }
    }
    let spread = |values: Vec<f64>| {
        let low = values.iter().copied().fold(f64::INFINITY, f64::min);
        let high = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        (low, high)
    };
    let (peak_low, peak_high) = spread(pairs.iter().map(|pair| pair.peak).collect());
    let (low, high) = spread(pairs.iter().map(|pair| pair.average).collect());
    let mean = (low + high) / 2.0;
    let louder = |db: f64| {
        format!(
            "{:.2} dB {}",
            db.abs(),
            if db < 0.0 { "quieter" } else { "louder" }
        )
    };
    let every = if pairs.len() == 1 {
        "In it"
    } else {
        "In every one"
    };
    let alike = high - low <= 0.05
        && peak_high - peak_low <= 0.05
        && (mean - (peak_low + peak_high) / 2.0).abs() <= 0.05;
    if alike && mean.abs() < 0.005 {
        // As loud, to a hundredth of a decibel: what's left to tell them apart is how the samples
        // were made, if the sides say.
        let (a, b) = (&report.a, &report.b);
        let how = match (a.format(), b.format()) {
            (Some(x), Some(y)) if x.rate != y.rate => "at another sample rate",
            (Some(x), Some(y)) if x.channels != y.channels => "with other channels",
            _ if a.bits() != b.bits() => "at another bit depth",
            _ => "rounded or dithered otherwise",
        };
        tell!(
            out,
            "    {every}, B is as loud as A, at its peak and on average: most likely the same \
             master, {how}. That's only a guess, since their samples aren't the same"
        );
    } else if alike {
        tell!(
            out,
            "    {every}, B is {}, at its peak and on average alike: most likely the same master \
             at another level. That's only a guess, since their samples aren't the same: a copy \
             at another level is rounded again, so it never is",
            louder(mean)
        );
    } else {
        tell!(
            out,
            "    On average, B is {}, file by file, and at their peaks {}: most likely another \
             master. That's only a guess, since their samples aren't the same",
            levels(low, high, " than A", " as A"),
            levels(peak_low, peak_high, "", "")
        );
    }
}

/// How much louder or quieter B is than A, from `low` to `high` decibels, to a hundredth: "as
/// loud", "0.40 dB louder", "0.10 to 0.40 dB louder", or "0.20 dB quieter to 0.40 dB louder",
/// with `than` after a difference and `as_loud` after none.
fn levels(low: f64, high: f64, than: &str, as_loud: &str) -> String {
    let hundredths = |db: f64| (db * 100.0).round() as i64;
    let db = |hundredths: i64| format!("{}.{:02}", hundredths.abs() / 100, hundredths.abs() % 100);
    match (hundredths(low), hundredths(high)) {
        (0, 0) => format!("as loud{as_loud}"),
        (low, high) if low == high => {
            let way = if low < 0 { "quieter" } else { "louder" };
            format!("{} dB {way}{than}", db(low))
        }
        (low, high) if low >= 0 => format!("{} to {} dB louder{than}", db(low), db(high)),
        (low, high) if high <= 0 => format!("{} to {} dB quieter{than}", db(high), db(low)),
        (low, high) => format!("{} dB quieter to {} dB louder{than}", db(low), db(high)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn levels_say_each_difference_once() {
        let peaks = |low, high| levels(low, high, "", "");
        assert_eq!(peaks(0.001, -0.002), "as loud");
        assert_eq!(levels(0.0, 0.004, " than A", " as A"), "as loud as A");
        assert_eq!(
            levels(0.40, 0.401, " than A", " as A"),
            "0.40 dB louder than A"
        );
        assert_eq!(peaks(0.0, 0.41), "0.00 to 0.41 dB louder");
        assert_eq!(peaks(-2.5, -0.1), "0.10 to 2.50 dB quieter");
        assert_eq!(peaks(-0.2, 0.4), "0.20 dB quieter to 0.40 dB louder");
        assert_eq!(peaks(-12.345, -12.345), "12.35 dB quieter");
    }

    #[test]
    fn lengths_are_given_in_samples_cd_frames_and_seconds() {
        let cd = draudio::medic::pcm::CD;
        assert_eq!(amount(7056, cd), "7,056 samples (12 CD frames, 0.160 s)");
        assert_eq!(amount(646, cd), "646 samples (14.65 ms)");
        assert_eq!(amount(1, cd), "1 sample (0.02 ms)");
        assert_eq!(amount(588, cd), "588 samples (1 CD frame, 13.33 ms)");
        assert_eq!(amount(16_050_636, cd), "6:03.960");
        assert_eq!(clock(44_100 * 3725, 44_100), "1:02:05.000");
        assert_eq!(thousands(1_234_567), "1,234,567");
    }
}
