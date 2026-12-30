//! Exact Audio Copy's logs, from 0.95 to 1.6, in whatever language EAC was set to, and CUERipper's,
//! which by default writes its log in EAC's layout, in English, under a line of its own name.
//!
//! Only the layout is read, which is the same in every language: each track is a line ending in
//! its number, like `Track  1` or `Трек  1`, with its details indented under it. Among those, a
//! line ending in eight hex digits is a CRC, the test read's and then the copy's, and the line with
//! a checksum in brackets is AccurateRip's: one checksum if it agreed, a second if it returned
//! another. A line naming AccurateRip with no checksum, right after the copy's CRC, says the
//! database didn't have the track, as `Track not present in AccurateRip database` or `Трек не
//! обнаружен в базе AccurateRip` does: other languages keep AccurateRip's name too. A whole disc
//! ripped as one file has its CRCs under a heading with no number, and AccurateRip's per track in
//! a summary under a heading naming AccurateRip, of `Track  1  ... [checksum]` lines, or `Track  3
//! not present in database` with no checksum for a track the database didn't have.

use super::{
    AccurateRip, Image, Rip, Ripper, Track, Verdict, audio_tracks, bracketed, file_name, hex8,
    number_before, toc_row,
};

/// Every rip in an EAC log. EAC adds a rip of the same disc to the end of the log it already
/// wrote, so one file can hold several.
pub(super) fn parse(text: &str) -> Vec<Rip> {
    let lines: Vec<&str> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    let mut starts = Vec::new();
    let mut previous: Option<&str> = None;
    for (index, line) in lines.iter().enumerate() {
        let after_name = previous.is_some_and(names_the_ripper);
        if names_the_ripper(line) || (opening(line) && !after_name) {
            starts.push(index);
        }
        if !line.trim().is_empty() {
            previous = Some(line);
        }
    }
    if starts.first() != Some(&0) {
        starts.insert(0, 0);
    }
    starts.push(lines.len());
    starts
        .windows(2)
        .map(|range| parse_one(&lines[range[0]..range[1]]))
        .filter(|rip| !rip.tracks.is_empty() || rip.image.is_some())
        .collect()
}

/// The line EAC opens a log with, in whatever language it was set to: `EAC extraction logfile from
/// 15. January 2009, 14:29 for CD`, `Отчёт EAC об извлечении, выполненном 14. февраля 2007, 10:53`
/// or `EAC Auslese-Logdatei vom 13. April 2007, 12:13 für CD`. EAC 0.95 wrote nothing before it,
/// so it's all an old log is known by, and every translation keeps EAC's name, the year and the
/// time of day.
pub(super) fn opening(line: &str) -> bool {
    let line = line.trim_start_matches('\u{feff}');
    // In English it can have no date: `EAC extraction logfile for CD`.
    if line.starts_with("EAC extraction logfile") {
        return true;
    }
    if indented(line) {
        return false;
    }
    let bytes = line.as_bytes();
    let alone = |at: usize, len: usize| {
        let before = at.checked_sub(1).map(|i| bytes[i]);
        let after = bytes.get(at + len).copied();
        !before.is_some_and(|b| b.is_ascii_alphanumeric())
            && !after.is_some_and(|b| b.is_ascii_alphanumeric())
    };
    let named = line
        .match_indices("EAC")
        .any(|(at, word)| alone(at, word.len()));
    // Runs of digits, and the byte after each, for the year and the time.
    let mut runs: Vec<(&str, Option<u8>)> = Vec::new();
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at].is_ascii_digit() {
            let start = at;
            while at < bytes.len() && bytes[at].is_ascii_digit() {
                at += 1;
            }
            runs.push((&line[start..at], bytes.get(at).copied()));
        } else {
            at += 1;
        }
    }
    let year = runs.iter().any(|(digits, _)| {
        digits.len() == 4
            && digits
                .parse::<u32>()
                .is_ok_and(|y| (1998..2100).contains(&y))
    });
    let time = runs.windows(2).any(|pair| {
        let ((hours, after), (minutes, _)) = (pair[0], pair[1]);
        after == Some(b':')
            && (1..=2).contains(&hours.len())
            && minutes.len() == 2
            && hours.parse::<u8>().is_ok_and(|h| h < 24)
            && minutes.parse::<u8>().is_ok_and(|m| m < 60)
    });
    named && year && time
}

/// The line naming the ripper and its version that EAC and CUERipper start a rip with:
/// `Exact Audio Copy V1.3 from 2. September 2016`, or `CUERipper v2.2.6 Copyright (C) 2008-2025
/// Grigory Chudov`.
fn names_the_ripper(line: &str) -> bool {
    line.starts_with("Exact Audio Copy V") || line.starts_with("CUERipper v")
}

fn indented(line: &str) -> bool {
    line.starts_with([' ', '\t'])
}

/// A track's heading: a word or two and its number, with nothing else on the line.
fn heading(line: &str) -> Option<u32> {
    if indented(line) || line.contains([':', '|', '[', '(', '/', '\\', '=']) {
        return None;
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    if !(2..=3).contains(&words.len()) || words[0].parse::<u32>().is_ok() {
        return None;
    }
    let number: u32 = words.last()?.parse().ok()?;
    (1..=99).contains(&number).then_some(number)
}

/// The indented lines under line `at`, and where the next section starts.
/// A log copied somewhere that took out its spaces is flat, and then a track's lines run to the
/// next track's heading, leaving out the summary that ends the log.
fn body<'a>(lines: &[&'a str], at: usize, flat: bool) -> (Vec<&'a str>, usize) {
    let mut end = at + 1;
    let goes_on = |line: &str| {
        if flat {
            heading(line).is_none()
        } else {
            indented(line) || line.trim().is_empty()
        }
    };
    while end < lines.len() && goes_on(lines[end]) {
        end += 1;
    }
    let body = lines[at + 1..end]
        .iter()
        .copied()
        .filter(|line| !line.trim().is_empty() && !(flat && summary(line).is_some()))
        .collect();
    (body, end)
}

/// A CRC line: anything ending in eight hex digits, with no checksum in brackets.
fn crc(line: &str) -> Option<u32> {
    if line.contains('[') {
        return None;
    }
    hex8(line.split_whitespace().last()?)
}

/// Where a Windows path starts in a line, after its label in whatever language.
fn path_in(line: &str) -> Option<&str> {
    if let Some(at) = line.find(":\\")
        && at > 0
        && line.as_bytes()[at - 1].is_ascii_alphabetic()
    {
        return Some(&line[at - 1..]);
    }
    line.find("\\\\").map(|at| &line[at..])
}

/// A line with AccurateRip's checksums in brackets, in any of EAC's wordings and languages.
fn accuraterip(line: &str) -> Option<AccurateRip> {
    let found = bracketed(line);
    let ours = *found.first()?;
    let before = line.split('[').next().unwrap_or(line);
    let confidence = before
        .contains('(')
        .then(|| number_before(before, ')'))
        .flatten();
    // EAC before 1.0 only knew v1, and from 1.0 says which.
    let v2 = line.contains("AR v2");
    let verdict = if found.len() > 1 {
        Verdict::NotAccurate
    } else {
        Verdict::Accurate
    };
    Some(AccurateRip {
        v1: (!v2).then_some(ours),
        v2: v2.then_some(ours),
        verdict,
        confidence,
    })
}

/// What a log says of a track AccurateRip doesn't have: no checksum, since there was none to
/// compare.
fn not_in_database() -> AccurateRip {
    AccurateRip {
        verdict: Verdict::NotInDatabase,
        ..AccurateRip::default()
    }
}

/// A line naming AccurateRip with no checksum in brackets. Right after a track's copy CRC, it says
/// the database didn't have the track: `Track not present in AccurateRip database`, or `Трек не
/// обнаружен в базе AccurateRip`.
fn names_accuraterip(line: &str) -> bool {
    line.contains("AccurateRip") && !line.contains('[')
}

/// The heading of the summary EAC gives an image: `AccurateRip summary`, or `AccurateRip: сводка`,
/// a few words naming AccurateRip.
fn summary_heading(line: &str) -> bool {
    names_accuraterip(line) && line.split_whitespace().count() <= 3
}

/// A line under a summary's heading saying the database didn't have a track: `Track  3  not
/// present in database`, or `Трек  4  отсутствует в базе данных`. It doesn't name AccurateRip, so
/// it's only taken under the heading. Gives the track's number.
fn absent_from_summary(line: &str) -> Option<u32> {
    if line.contains('[') {
        return None;
    }
    let words: Vec<&str> = line.split_whitespace().collect();
    if words.len() < 3 || words[0].parse::<u32>().is_ok() {
        return None;
    }
    words[1]
        .parse()
        .ok()
        .filter(|number| (1..=99).contains(number))
}

/// A line of the summary EAC gives an image: `Track  3  accurately ripped (...)  [checksum]`.
fn summary(line: &str) -> Option<(u32, AccurateRip)> {
    let words: Vec<&str> = line.split_whitespace().take(2).collect();
    if words.len() < 2 || words[0].parse::<u32>().is_ok() {
        return None;
    }
    let number = words[1].parse().ok()?;
    Some((number, accuraterip(line)?))
}

fn track(number: u32, body: &[&str]) -> Track {
    let mut track = Track {
        number,
        ..Track::default()
    };
    let mut crcs = Vec::new();
    for (index, line) in body.iter().enumerate() {
        if let Some(found) = accuraterip(line) {
            track.accuraterip.get_or_insert(found);
        } else if let Some(crc) = crc(line) {
            crcs.push(crc);
        } else if names_accuraterip(line) && index > 0 && crc(body[index - 1]).is_some() {
            // Right after the copy's CRC, as EAC writes it, and never a line of what ends the log,
            // which a log whose spaces were taken out runs into its last track.
            track.accuraterip.get_or_insert(not_in_database());
        } else if track.filename.is_none()
            && let Some(path) = path_in(line)
        {
            track.filename = Some(file_name(path));
        }
    }
    track.copy = crcs.last().copied();
    track.test = (crcs.len() > 1).then(|| crcs[0]);
    track
}

/// An image's section: its CRCs, and the range of sectors its heading names, if it names one.
fn image(heading: Option<&str>, body: &[&str]) -> Image {
    let crcs: Vec<u32> = body.iter().filter_map(|line| crc(line)).collect();
    Image {
        filename: body.iter().find_map(|line| path_in(line)).map(file_name),
        copy: crcs.last().copied(),
        test: (crcs.len() > 1).then(|| crcs[0]),
        range: heading.and_then(sector_range),
    }
}

/// The sectors a range's heading names, the `0-32999` of `Selected range   (Sectors 0-32999)`, in
/// whatever language: two numbers and a dash, last in brackets. EAC writes them when it was given a
/// range of the disc to rip, which needn't be all of it.
fn sector_range(line: &str) -> Option<(u32, u32)> {
    let inside = line.rsplit_once('(')?.1.split_once(')')?.0;
    let (first, last) = inside.split_whitespace().last()?.split_once('-')?;
    let (first, last): (u32, u32) = (first.parse().ok()?, last.parse().ok()?);
    (first <= last).then_some((first, last))
}

fn parse_one(lines: &[&str]) -> Rip {
    let cueripper = lines
        .iter()
        .find_map(|line| line.strip_prefix("CUERipper "));
    let mut rip = Rip {
        ripper: Some(if cueripper.is_some() {
            Ripper::CueRipper
        } else {
            Ripper::Eac
        }),
        version: match cueripper {
            Some(rest) => rest.split_whitespace().next().map(str::to_string),
            None => lines.iter().find_map(|line| {
                let rest = line.strip_prefix("Exact Audio Copy ")?;
                Some(rest.split(" from ").next()?.trim().to_string())
            }),
        },
        toc: audio_tracks(lines.iter().filter_map(|line| toc_row(line)).collect()),
        ..Rip::default()
    };
    let per_track = lines.iter().any(|line| heading(line).is_some());
    let flat = !lines
        .iter()
        .any(|line| indented(line) && crc(line).is_some());
    let mut summaries = Vec::new();
    // With no tracks, the one section with CRCs in it is the image's. A log with more than one is
    // in a layout this doesn't know, and is better not read at all than read wrong.
    let mut images = Vec::new();
    // Under a summary's heading, where a line with a track's number and no checksum says the
    // database didn't have it.
    let mut under_summary = false;
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        if let Some(number) = heading(line) {
            let (body, end) = body(lines, at, flat);
            rip.tracks.push(track(number, &body));
            under_summary = false;
            at = end;
            continue;
        }
        let absent = absent_from_summary(line).filter(|_| under_summary);
        if summary_heading(line) {
            under_summary = true;
        } else if !line.trim().is_empty() && absent.is_none() && summary(line).is_none() {
            under_summary = false;
        }
        if let Some(found) = summary(line) {
            summaries.push(found);
        } else if let Some(number) = absent {
            summaries.push((number, not_in_database()));
        } else if !per_track && !flat && !indented(line) && !line.trim().is_empty() {
            let (body, _) = body(lines, at, flat);
            if body.iter().any(|line| crc(line).is_some()) {
                images.push(image(Some(line), &body));
            }
        }
        at += 1;
    }
    // A flat image's CRCs are the only ones after its table of contents.
    if !per_track && flat {
        let after = lines
            .iter()
            .rposition(|line| toc_row(line).is_some())
            .map_or(0, |at| at + 1);
        let rest: Vec<&str> = lines[after..].to_vec();
        if rest.iter().any(|line| crc(line).is_some()) {
            images.push(image(None, &rest));
        }
    }
    if images.len() == 1 {
        rip.image = images.pop();
    }
    rip.keep_range();
    if rip.image.is_some() {
        rip.tracks = rip
            .toc
            .iter()
            .map(|toc| Track {
                number: toc.number,
                ..Track::default()
            })
            .collect();
    }
    for (number, found) in summaries {
        if let Some(track) = rip.tracks.iter_mut().find(|track| track.number == number) {
            track.accuraterip.get_or_insert(found);
        }
    }
    rip
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riplog::Toc;

    const EAC_099: &str = "Exact Audio Copy V0.99 prebeta 4 from 23. January 2008\r
\r
EAC extraction logfile from 3. May 2009, 21:48\r
\r
Paper Lanterns / Lantern Light 2\r
\r
Null samples used in CRC calculations       : No\r
\r
TOC of the extracted CD\r
\r
     Track |   Start  |  Length  | Start sector | End sector \r
    ---------------------------------------------------------\r
        1  |  0:00.00 |  7:13.73 |         0    |    32547   \r
        2  |  7:13.73 |  5:29.05 |     32548    |    57227   \r
\r
Track  1\r
\r
     Filename C:\\Lantern Light\\Paper Lanterns - 01. Some Things Stay, Whatever.wav\r
\r
     Pre-gap length  0:00:02.00\r
\r
     Peak level 100.0 %\r
     Test CRC F8389B00\r
     Copy CRC F8389B00\r
     Accurately ripped (confidence 3)  [BD9D0D45]\r
     Copy OK\r
\r
Track  2\r
\r
     Filename C:\\Lantern Light\\Paper Lanterns - 02. Complicated Weather.wav\r
\r
     Copy CRC 897CE776\r
     Cannot be verified as accurate (confidence 2)  [9AF233AF], AccurateRip returned [12345678]\r
     Copy OK\r
\r
No errors occurred\r
\r
End of status report\r
";

    #[test]
    fn reads_an_old_log_track_by_track() {
        let rips = parse(EAC_099);
        assert_eq!(rips.len(), 1);
        let rip = &rips[0];
        assert_eq!(rip.version.as_deref(), Some("V0.99 prebeta 4"));
        assert_eq!(rip.toc.len(), 2);
        assert_eq!(rip.tracks.len(), 2);
        let one = &rip.tracks[0];
        assert_eq!(one.number, 1);
        assert_eq!(
            one.filename.as_deref(),
            Some("Paper Lanterns - 01. Some Things Stay, Whatever.wav")
        );
        assert_eq!((one.test, one.copy), (Some(0xF838_9B00), Some(0xF838_9B00)));
        let ar = one.accuraterip.unwrap();
        assert_eq!((ar.v1, ar.v2), (Some(0xBD9D_0D45), None));
        assert_eq!((ar.verdict, ar.confidence), (Verdict::Accurate, Some(3)));
        let two = &rip.tracks[1];
        assert_eq!((two.test, two.copy), (None, Some(0x897C_E776)));
        let ar = two.accuraterip.unwrap();
        assert_eq!(
            (ar.v1, ar.verdict),
            (Some(0x9AF2_33AF), Verdict::NotAccurate)
        );
        assert_eq!(rip.sectors(2), Some(24680));
    }

    #[test]
    fn reads_a_log_in_russian() {
        let text = "Exact Audio Copy V1.3 from 2. September 2016\r
\r
Отчёт EAC об извлечении, выполненном 21. мая 2018, 21:50\r
\r
Various / ORIGINAL GAME SOUND TRACK, Disc 1\r
\r
При вычислениях CRC использовались нулевые сэмплы : Да\r
\r
     Трек |   Старт  | Длительность | Начальный сектор | Конечный сектор \r
    ---------------------------------------------------------------------\r
       1  |  0:00.00 |    1:21.40   |           0      |       6114      \r
\r
Трек  1\r
\r
     Имя файла D:\\Music\\Disc 1\\01. Taro Yamada - Title.wav\r
\r
     Длина предзазора  0:00:02.00\r
\r
     Пиковый уровень 99.8 %\r
     CRC теста B3E1D0A7\r
     CRC копии B3E1D0A7\r
     Точное извлечение (достоверность 5)  [6A3980A8]  (AR v2)\r
     Копирование... OK\r
";
        let rip = &parse(text)[0];
        assert_eq!(rip.toc.len(), 1);
        let track = &rip.tracks[0];
        assert_eq!(
            track.filename.as_deref(),
            Some("01. Taro Yamada - Title.wav")
        );
        assert_eq!(track.copy, Some(0xB3E1_D0A7));
        let ar = track.accuraterip.unwrap();
        assert_eq!((ar.v2, ar.confidence), (Some(0x6A39_80A8), Some(5)));
    }

    #[test]
    fn reads_a_disc_ripped_as_one_file_with_its_summary() {
        let text = "Exact Audio Copy V1.6 from 23. October 2020

EAC extraction logfile from 5. March 2021, 19:20

Paper Lanterns / Second Wind [PL-0042]

TOC of the extracted CD

     Track |   Start  |  Length  | Start sector | End sector
    ---------------------------------------------------------
        1  |  0:00.00 |  3:53.55 |         0    |    17529
        2  |  3:53.55 |  4:14.50 |     17530    |    36629
        3  |  8:08.30 |  4:21.70 |     36630    |    56274
        4  | 12:30.25 |  5:46.50 |     67675    |    93674

Range status and errors

Selected range

     Filename D:\\Paper Lanterns - Second Wind [PL-0042].wav

     Peak level 100.0 %
     Test CRC FE70345A
     Copy CRC FE70345A
     Copy OK

No errors occurred

AccurateRip summary

Track  1  accurately ripped (confidence 4)  [74945B62]  (AR v2)
Track  2  accurately ripped (confidence 4)  [C16DDBE9]  (AR v2)
Track  3  not present in database

All tracks accurately ripped

==== Log checksum 4728E6DCA740D4B402077271A43D3510A095B6D19B08878DCCE7F6731A9B5924 ====
";
        let rip = &parse(text)[0];
        // Track 4 is a data track, in a session of its own.
        assert_eq!(rip.toc.len(), 3);
        let image = rip.image.as_ref().unwrap();
        assert_eq!(image.copy, Some(0xFE70_345A));
        assert_eq!(
            image.filename.as_deref(),
            Some("Paper Lanterns - Second Wind [PL-0042].wav")
        );
        assert_eq!(rip.tracks.len(), 3);
        assert_eq!(
            rip.tracks[1].accuraterip.and_then(|ar| ar.v2),
            Some(0xC16D_DBE9)
        );
        assert_eq!(rip.tracks[2].accuraterip, Some(not_in_database()));
        assert_eq!(rip.tracks[0].copy, None);
    }

    #[test]
    fn reads_two_rips_in_one_log_and_the_oldest_kind() {
        let old = "EAC extraction logfile from 15. January 2009, 14:29 for CD\r
Paper Lanterns / Pine Street\r
\r
Track  1\r
     Filename C:\\My Music\\01 - Paper Lanterns - Corner Store.wav\r
     Test CRC FDC528FA\r
     Copy CRC FDC528FA\r
     Copy OK\r
";
        let both = format!("{old}\r\n{}", EAC_099);
        let rips = parse(&both);
        assert_eq!(rips.len(), 2);
        assert_eq!(rips[0].version, None);
        assert_eq!(rips[0].tracks[0].copy, Some(0xFDC5_28FA));
        assert_eq!(rips[1].tracks.len(), 2);
    }

    /// EAC 0.95 in German, with a test and a copy read of each track.
    const EAC_095_GERMAN: &str = "EAC Auslese-Logdatei vom 13. April 2007, 12:13 für CD\r
Paper Lanterns / Pine Street\r
\r
Benutztes Laufwerk : PLEXTOR DVDR   PX-716A   Adapter: 1  ID: 1\r
Lesemodus          : Sicher mit KEINEM C2, Accurate Stream, Puffer abgeschaltet\r
Leseoffset Korrektur : 30\r
\r
Benutztes Ausgabeformat : C:\\Programme\\FLAC\\flac.exe   (Benutzerdefinierter Komprimierer)\r
                     128 kBit/s\r
                     Zusätzliche Kommandozeilenoptionen : -V -8 %s\r
\r
Andere Einstellungen       : \r
    Fülle fehlende Offsetsample mit Stille auf : Ja\r
\r
\r
Track  1\r
     Dateiname C:\\Musik\\01 - Corner Store.wav\r
\r
     Pausenlänge  0:00:02.00\r
\r
     Spitzenpegel 95.7 %\r
     Track Qualität 100.0 %\r
     Test CRC 1A2B3C4D\r
     Kopie CRC 1A2B3C4D\r
     Kopie OK\r
\r
Track  2\r
     Dateiname C:\\Musik\\02 - Night Bus.wav\r
\r
     Pausenlänge  0:00:00.61\r
\r
     Spitzenpegel 98.1 %\r
     Track Qualität 99.9 %\r
     Test CRC 0BADF00D\r
     Kopie CRC 5EED5EED\r
     Kopie OK\r
\r
Keine Fehler aufgetreten\r
\r
Ende der Status Report\r
";

    /// A log as CUERipper writes one in EAC's layout, which is its default, of a made-up disc.
    const CUERIPPER: &str = "CUERipper v2.2.6 Copyright (C) 2008-2025 Grigory Chudov\r
\r
EAC extraction logfile from 14. February 2026, 10:11\r
\r
Paper Lanterns / Pine Street\r
\r
Used drive  : PLEXTOR DVDR   PX-755A   Adapter: 1  ID: 0\r
\r
Read mode               : Secure\r
Null samples used in CRC calculations       : Yes\r
Gap handling                                : Appended to previous track\r
\r
TOC of the extracted CD\r
\r
     Track |   Start  |  Length  | Start sector | End sector \r
    ---------------------------------------------------------\r
        1  |  0:00.00 |  3:12.40 |         0    |    14439   \r
        2  |  3:12.40 |  4:01.10 |     14440    |    32524   \r
\r
Track  1\r
\r
     Filename C:\\Music\\Paper Lanterns\\Pine Street\\01. Corner Store.wav\r
\r
     Pre-gap length  0:00:02.00\r
\r
     Peak level 98.0 %\r
     Track quality 100.0 %\r
     Test CRC 0BADF00D\r
     Copy CRC 0BADF00D\r
     Accurately ripped (confidence 7)  [AB2BB0B9]\r
     Copy OK\r
\r
Track  2\r
\r
     Filename C:\\Music\\Paper Lanterns\\Pine Street\\02. Rust and Gold.wav\r
\r
     Peak level 91.2 %\r
     Track quality 100.0 %\r
     Copy CRC 5EED5EED\r
     Track not present in AccurateRip database\r
     Copy OK\r
\r
No errors occurred\r
\r
End of status report\r
";

    #[test]
    fn reads_cueripper_s_log_in_eac_s_layout() {
        let rips = super::super::parse(CUERIPPER);
        assert_eq!(rips.len(), 1);
        let rip = &rips[0];
        assert_eq!(rip.ripper, Some(Ripper::CueRipper));
        assert_eq!(rip.describe(), "CUERipper v2.2.6");
        assert_eq!(rip.toc.len(), 2);
        assert_eq!(rip.tracks.len(), 2);
        assert_eq!(
            rip.tracks[0].filename.as_deref(),
            Some("01. Corner Store.wav")
        );
        assert_eq!(
            (rip.tracks[0].copy, rip.tracks[0].test),
            (Some(0x0BAD_F00D), Some(0x0BAD_F00D))
        );
        // CUERipper's checksum here is AccurateRip's first, as EAC's before 1.0 was.
        assert_eq!(
            rip.tracks[0].accuraterip,
            Some(AccurateRip {
                v1: Some(0xAB2B_B0B9),
                v2: None,
                verdict: Verdict::Accurate,
                confidence: Some(7),
            })
        );
        assert_eq!(
            rip.tracks[1].accuraterip.map(|ar| ar.verdict),
            Some(Verdict::NotInDatabase)
        );
    }

    #[test]
    fn knows_eac_s_first_line_in_any_language() {
        for line in [
            "EAC extraction logfile from 15. January 2009, 14:29 for CD",
            "EAC extraction logfile for CD",
            "Отчёт EAC об извлечении, выполненном 14. февраля 2007, 10:53 для диска:",
            "EAC Auslese-Logdatei vom 13. April 2007, 12:13 für CD",
            "EAC extraheringsloggfil från 24. December 2006, 12:21 för CD",
            "\u{feff}EAC 抽出ログファイル 2007年4月13日 9:05",
        ] {
            assert!(opening(line), "{line}");
        }
        for line in [
            "Exact Audio Copy V1.6 from 23. October 2020",
            "     Dateiname C:\\EAC 2007\\01 - Corner Store 12:13.wav",
            "Ripped with EAC on 13. April 2007",
            "EACH logfile from 13. April 2007, 12:13",
            "EAC logfile from 13. April 2007, 25:13",
            "Paper Lanterns / Pine Street",
        ] {
            assert!(!opening(line), "{line}");
        }
    }

    #[test]
    fn reads_an_old_log_in_another_language() {
        let rips = super::super::parse(EAC_095_GERMAN);
        assert_eq!(rips.len(), 1);
        let rip = &rips[0];
        assert_eq!(
            (rip.ripper, rip.version.as_deref()),
            (Some(Ripper::Eac), None)
        );
        assert!(rip.toc.is_empty() && rip.image.is_none());
        assert_eq!(rip.tracks.len(), 2);
        let one = &rip.tracks[0];
        assert_eq!(one.filename.as_deref(), Some("01 - Corner Store.wav"));
        assert_eq!((one.test, one.copy), (Some(0x1A2B_3C4D), Some(0x1A2B_3C4D)));
        assert_eq!(
            (rip.tracks[1].test, rip.tracks[1].copy),
            (Some(0x0BAD_F00D), Some(0x5EED_5EED))
        );
        // In Swedish, and twice in one file, as EAC adds a rip of the same disc to its log.
        let swedish = "EAC extraheringsloggfil från 24. December 2006, 12:21 för CD\r
Paper Lanterns / Pine Street\r
\r
Använd enhet  : PLEXTOR DVDR   PX-716A   Adapter: 1  ID: 0\r
\r
Spår  1\r
     Filnamn C:\\Musik\\01 - Corner Store.wav\r
\r
     Peak-nivå 84.7 %\r
     Spårkvalité 100.0 %\r
     Kopiera CRC 173859B2\r
     Kopia OK\r
\r
Inga fel uppstod\r
\r
Slut på statusrapport\r
";
        let rips = super::super::parse(&format!("{swedish}\r\n{swedish}"));
        assert_eq!(rips.len(), 2);
        for rip in &rips {
            assert_eq!(rip.tracks.len(), 1);
            assert_eq!(
                (rip.tracks[0].test, rip.tracks[0].copy),
                (None, Some(0x1738_59B2))
            );
        }
    }

    #[test]
    fn reads_an_old_image_log_in_another_language() {
        let text = "Отчёт EAC об извлечении, выполненном 3. марта 2007, 21:15 для диска:\r
Paper Lanterns / Pine Street\r
\r
Дисковод: PLEXTOR DVDR   PX-716A   Adapter: 1  ID: 0\r
Режим чтения: Достоверный (C2: нет, Точный поток: да, Отключение кэша: да)\r
Коррекция смещения при чтении: 30\r
\r
Выходной формат: Внутренние WAV-операции\r
                     44.100 Гц; 16 бит; стерео\r
\r
Другие параметры: \r
    Заполнение пропущенных сэмплов тишиной : Да\r
\r
\r
Характеристики диапазона извлечения и сообщения об ошибках\r
Выбранный диапазон\r
     Имя файла C:\\Музыка\\Paper Lanterns - Pine Street.wav\r
\r
     Пиковый уровень 98.0 %\r
     Качество диапазона 100.0 %\r
     CRC 4A1B2C3D\r
     Копирование... OK\r
\r
Ошибок не произошло\r
\r
Конец отчёта\r
";
        let rips = super::super::parse(text);
        assert_eq!(rips.len(), 1);
        let image = rips[0].image.as_ref().unwrap();
        assert_eq!(
            image.filename.as_deref(),
            Some("Paper Lanterns - Pine Street.wav")
        );
        assert_eq!((image.test, image.copy), (None, Some(0x4A1B_2C3D)));
    }

    #[test]
    fn reads_a_log_whose_spaces_were_taken_out() {
        let flat: String = EAC_099
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" ") + "\r\n")
            .collect();
        let rip = &parse(&flat)[0];
        assert_eq!(rip.toc.len(), 2);
        assert_eq!(rip.tracks.len(), 2);
        assert_eq!(rip.tracks[0].copy, Some(0xF838_9B00));
        assert_eq!(rip.tracks[1].copy, Some(0x897C_E776));
        assert_eq!(
            rip.tracks[1].accuraterip.and_then(|ar| ar.v1),
            Some(0x9AF2_33AF)
        );
    }

    #[test]
    fn a_track_the_database_didnt_have_is_said_in_any_language() {
        let not_present = |language: &str, line: &str| {
            let text = EAC_099.replace(
                "     Accurately ripped (confidence 3)  [BD9D0D45]\r\n",
                &format!("     {line}\r\n"),
            );
            let rip = &parse(&text)[0];
            assert_eq!(
                rip.tracks[0].accuraterip,
                Some(not_in_database()),
                "{language}"
            );
            assert_eq!(rip.tracks[0].copy, Some(0xF838_9B00), "{language}");
            assert_eq!(
                rip.tracks[1].accuraterip.map(|ar| ar.verdict),
                Some(Verdict::NotAccurate),
                "{language}"
            );
        };
        not_present("English", "Track not present in AccurateRip database");
        not_present("Russian", "Трек не обнаружен в базе AccurateRip");
        // A log's ending names AccurateRip too, which isn't any track's: in a log whose spaces
        // were taken out, the last track's lines run into it.
        let ending = EAC_099
            .replace("     Accurately ripped (confidence 3)  [BD9D0D45]\r\n", "")
            .replace(
                "     Cannot be verified as accurate (confidence 2)  [9AF233AF], AccurateRip \
                 returned [12345678]\r\n",
                "",
            )
            .replace(
                "No errors occurred\r\n",
                "None of the tracks are present in the AccurateRip database\r\n\r\n\
                 2 track(s) not present in the AccurateRip database\r\n",
            );
        let flat: String = ending
            .lines()
            .map(|line| line.split_whitespace().collect::<Vec<_>>().join(" ") + "\r\n")
            .collect();
        for text in [&ending, &flat] {
            let rip = &parse(text)[0];
            assert_eq!(rip.tracks.len(), 2);
            assert!(rip.tracks.iter().all(|track| track.accuraterip.is_none()));
        }
    }

    #[test]
    fn a_summary_says_which_tracks_the_database_didnt_have() {
        let text = "Exact Audio Copy V1.3 from 2. September 2016

TOC of the extracted CD

     Track |   Start  |  Length  | Start sector | End sector
    ---------------------------------------------------------
        1  |  0:00.00 |  3:53.55 |         0    |    17529
        2  |  3:53.55 |  4:14.50 |     17530    |    36629
        3  |  8:08.30 |  4:21.70 |     36630    |    56274

Range status and errors

Selected range

     Filename D:\\Paper Lanterns - Second Wind [PL-0042].wav

     Copy CRC FE70345A
     Copy OK

Ошибок не произошло

AccurateRip: сводка

Трек  1  : извлечено точно (доверие 1)  [461CD6B6]  (AR v2)
Трек  2  отсутствует в базе данных
Трек  3  отсутствует в базе данных

Конец отчёта
";
        let rip = &parse(text)[0];
        assert_eq!(rip.tracks.len(), 3);
        assert_eq!(
            rip.tracks[0].accuraterip.map(|ar| ar.verdict),
            Some(Verdict::Accurate)
        );
        assert_eq!(rip.tracks[1].accuraterip, Some(not_in_database()));
        assert_eq!(rip.tracks[2].accuraterip, Some(not_in_database()));
        // Only under the heading: the same words elsewhere are no summary.
        let elsewhere = text.replace("AccurateRip: сводка", "Сводка");
        let rip = &parse(&elsewhere)[0];
        assert!(
            rip.tracks[1..]
                .iter()
                .all(|track| track.accuraterip.is_none())
        );
    }

    #[test]
    fn a_title_or_setting_is_never_a_track() {
        assert_eq!(heading("Track  1"), Some(1));
        assert_eq!(heading("Трек 12"), Some(12));
        assert_eq!(heading("Paper Lanterns / Lantern Light 2"), None);
        assert_eq!(heading("Used drive  : HL-DT-ST   Adapter: 1  ID: 0"), None);
        assert_eq!(heading("     Track  1"), None);
        assert_eq!(
            heading("Track  1  accurately ripped (confidence 4)  [74945B62]"),
            None
        );
        assert_eq!(heading("No errors occurred"), None);
        assert_eq!(heading("1999 2"), None);
    }

    /// An image log of a range EAC was given, with the TOC of a disc whose track 1 starts after a
    /// pregap of 300 sectors, the hidden track.
    fn range_log(range: &str) -> String {
        format!(
            "Exact Audio Copy V1.0 beta 3 from 29. August 2011

EAC extraction logfile from 24. October 2013, 18:18

Paper Lanterns / Far Shore

TOC of the extracted CD

     Track |   Start  |  Length  | Start sector | End sector
    ---------------------------------------------------------
        1  |  0:04.00 |  0:10.00 |       300    |      1049
        2  |  0:14.00 |  0:20.00 |      1050    |      2549
        3  |  0:34.00 |  0:10.00 |      2550    |      3299

Range status and errors

Selected range   {range}

     Filename D:\\Rips\\Far Shore\\00 - Hidden Track.wav

     Peak level 14.9 %
     Range quality 100.0 %
     Copy CRC 6C1E40A7
     Copy OK

No errors occurred

End of status report
"
        )
    }

    #[test]
    fn a_range_of_the_pregap_alone_is_the_hidden_track() {
        let rip = &parse(&range_log("(Sectors 0-299)"))[0];
        let image = rip.image.as_ref().unwrap();
        assert_eq!(image.copy, Some(0x6C1E_40A7));
        assert_eq!(image.range, Some((0, 299)));
        assert_eq!(
            rip.toc,
            vec![Toc {
                number: 0,
                start: 0,
                sectors: 300,
            }]
        );
        assert_eq!(rip.tracks.len(), 1);
        assert_eq!(rip.tracks[0].number, 0);
    }

    #[test]
    fn a_range_of_some_tracks_holds_only_those() {
        // Tracks 2 and 3, counted from the range's first sector, where its image starts.
        let rip = &parse(&range_log("(Sectors 1050-3299)"))[0];
        assert_eq!(
            rip.toc,
            vec![
                Toc {
                    number: 2,
                    start: 0,
                    sectors: 1500,
                },
                Toc {
                    number: 3,
                    start: 1500,
                    sectors: 750,
                },
            ]
        );
        // The pregap and track 1, in another language.
        let rip = &parse(&range_log("(Секторы 0-1049)"))[0];
        let numbers: Vec<u32> = rip.toc.iter().map(|toc| toc.number).collect();
        assert_eq!(numbers, [0, 1]);
        assert_eq!(rip.toc[1].start, 300);
    }

    #[test]
    fn a_range_of_the_whole_disc_is_no_range() {
        for whole in ["(Sectors 0-3299)", "(Sectors 300-3299)"] {
            let rip = &parse(&range_log(whole))[0];
            assert_eq!(rip.image.as_ref().unwrap().range, None, "{whole}");
            assert_eq!(rip.toc.len(), 3, "{whole}");
            assert_eq!(rip.toc[0].start, 300, "{whole}");
        }
        // Nor is a heading with no range, as most image logs have.
        let rip = &parse(&range_log(""))[0];
        assert_eq!(rip.image.as_ref().unwrap().range, None);
        assert_eq!(rip.toc.len(), 3);
    }

    #[test]
    fn a_range_that_cuts_a_track_leaves_no_table_of_contents() {
        let rip = &parse(&range_log("(Sectors 0-1500)"))[0];
        assert_eq!(rip.image.as_ref().unwrap().range, Some((0, 1500)));
        assert!(rip.toc.is_empty());
        assert!(rip.tracks.is_empty());
        assert_eq!(sector_range("Selected range (Sectors 9-3)"), None);
        assert_eq!(sector_range("Selected range"), None);
    }
}
