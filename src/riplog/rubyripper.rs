//! Rubyripper's logs. Since 0.6 each track is a heading, `Track  1`, or `Disc Image` for a disc
//! ripped as one file, with its details indented under it: a CRC-32 of the samples for each trial
//! read, `Trial 1 (Copy) CRC 0BADF00D`, and when the trials differed and were put right, the
//! `Corrected CRC` of what was kept, which comes last. So the last CRC is the file's, and the
//! first is the first read's. Rubyripper's table of contents is drawn as EAC's.
//!
//! Rubyripper 0.5 kept no CRC, only an `MD5 sum` of each WAV file, header and all: its tracks are
//! read so that the files are known to be the rip's, though nothing in the log can prove them.

use super::{Image, Rip, Ripper, Track, audio_tracks, hex8, toc_row};

/// The rip in a Rubyripper log.
pub(super) fn parse(text: &str) -> Vec<Rip> {
    let lines: Vec<&str> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    let mut rip = Rip {
        ripper: Some(Ripper::Rubyripper),
        version: lines.iter().find_map(|line| version(line)),
        toc: audio_tracks(lines.iter().filter_map(|line| toc_row(line)).collect()),
        ..Rip::default()
    };
    let mut images = Vec::new();
    let mut at = 0;
    while at < lines.len() {
        let line = lines[at];
        if line.trim().is_empty() || indented(line) {
            at += 1;
            continue;
        }
        let mut end = at + 1;
        while end < lines.len() && (indented(lines[end]) || lines[end].trim().is_empty()) {
            end += 1;
        }
        let body = &lines[at + 1..end];
        let crcs: Vec<u32> = body.iter().filter_map(|line| crc(line)).collect();
        let filename = body.iter().find_map(|line| path_in(line));
        if let Some(number) = heading(line) {
            rip.tracks.push(Track {
                number,
                filename,
                copy: crcs.last().copied(),
                test: (crcs.len() > 1).then(|| crcs[0]),
                ..Track::default()
            });
        } else if !crcs.is_empty() {
            images.push(Image {
                filename,
                copy: crcs.last().copied(),
                test: (crcs.len() > 1).then(|| crcs[0]),
                range: None,
            });
        }
        at = end;
    }
    // A log with tracks, or more than one section with CRCs and no heading, is in a layout this
    // doesn't know for an image.
    if rip.tracks.is_empty() && images.len() == 1 {
        rip.image = images.pop();
        // Its table of contents says what tracks the image holds.
        rip.tracks = rip
            .toc
            .iter()
            .map(|toc| Track {
                number: toc.number,
                ..Track::default()
            })
            .collect();
    }
    if rip.tracks.is_empty() && rip.image.is_none() {
        rip.tracks = started(&lines);
    }
    if rip.tracks.is_empty() && rip.image.is_none() {
        Vec::new()
    } else {
        vec![rip]
    }
}

/// `0.8.0` from `Rubyripper version 0.8.0`, or `0.5.2` from 0.5's `This log is created by
/// Rubyripper, version 0.5.2`.
fn version(line: &str) -> Option<String> {
    let at = line.find("Rubyripper")?;
    let rest = &line[at..];
    let words: Vec<&str> = rest.split_whitespace().collect();
    let word = words.iter().position(|w| *w == "version")?;
    words
        .get(word + 1)
        .filter(|v| v.starts_with(|c: char| c.is_ascii_digit()))
        .map(|v| v.to_string())
}

fn indented(line: &str) -> bool {
    line.starts_with([' ', '\t'])
}

/// A track's heading, `Track  1`: a word and the track's number, and nothing else.
fn heading(line: &str) -> Option<u32> {
    let words: Vec<&str> = line.split_whitespace().collect();
    let [word, number] = words.as_slice() else {
        return None;
    };
    // Not a line of 0.5's list of titles, `05. 22`.
    if word.contains([':', '|', '/']) || word.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    number.parse().ok().filter(|n| (1..=99).contains(n))
}

/// A CRC line, indented and ending in eight hex digits, which names a CRC in English.
fn crc(line: &str) -> Option<u32> {
    if !indented(line) {
        return None;
    }
    hex8(line.split_whitespace().last()?)
}

/// The file's name, from a `File name /path/to/it.flac` line.
fn path_in(line: &str) -> Option<String> {
    let at = line.find('/')?;
    let path = line[at..].trim();
    let name = path.rsplit('/').next()?;
    (!name.is_empty() && name.contains('.')).then(|| name.to_string())
}

/// Rubyripper 0.5's tracks, which it names only as it starts each: `Starting to rip track 3,
/// trial #1`.
fn started(lines: &[&str]) -> Vec<Track> {
    let mut numbers: Vec<u32> = lines
        .iter()
        .filter_map(|line| {
            let rest = line.trim().strip_prefix("Starting to rip track ")?;
            rest.split(',').next()?.trim().parse().ok()
        })
        .filter(|n| (1..=99).contains(n))
        .collect();
    numbers.sort_unstable();
    numbers.dedup();
    numbers
        .into_iter()
        .map(|number| Track {
            number,
            ..Track::default()
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::super::Toc;

    /// A log as Rubyripper's logger writes one, of a made-up disc: track 1's two trials agreed,
    /// and track 2's were put right.
    const LOG: &str = "Rubyripper version 0.8.0rc3
Website: https://github.com/bleskodev/rubyripper

Rubyripper extraction logfile from:
Sat 14 Feb 2026 10:11:12 AM UTC

Paper Lanterns / Pine Street

Used drive     : PLEXTOR DVDR   PX-755A     Device: /dev/sr0

Used ripper    : cdparanoia III release 10.2 (September 11, 2008)
Selected options : -Z
Matches required for all chunks       : 2
Matches required for erroneous chunks : 3

Read offset correction                      : 30
Overread into Lead-In and Lead-Out          : No
Fill up missing offset samples with silence : Yes
Null samples used in CRC calculations       : Yes

Used output encoder : flac 1.4.3
Selected options      : --best -V

TOC of the extracted CD

     Track |   Start  |  Length  | Start sector | End sector
    ---------------------------------------------------------
        1  | 00:00.00 | 03:12.40 |         0    |    14439
        2  | 03:12.40 | 04:01.10 |     14440    |    32524

Track  1

     File name /home/someone/music/Paper Lanterns/Pine Street/01 - Corner Store.flac

     Trial 1: 30 seconds (6.40x)
     Trial 2: 31 seconds (6.20x)
     All chunks matched!

     Peak level 98.0 %
     Trial 1 (Copy) CRC 0BADF00D
     Trial 2 (Test) CRC 0BADF00D
     Copy OK

     Copy MD5: d41d8cd98f00b204e9800998ecf8427e

Track  2

     File name /home/someone/music/Paper Lanterns/Pine Street/02 - Rust and Gold.flac

     Trial 1: 40 seconds (6.00x)
     Trial 2: 41 seconds (5.90x)
       Mismatch at 01:02 - 01:03
     Corrected all sector mismatches! (3 matches found for each chunk)

     Peak level 91.2 %
     Trial 1 (Copy) CRC 11111111
     Trial 2 (Test) CRC 22222222
     Corrected CRC 5EED5EED
     Copy OK

     Copy MD5: 0cc175b9c0f1b6a831c399e269772661

There were errors which required correction
";

    #[test]
    fn reads_a_rubyripper_log() {
        let rips = super::super::parse(LOG);
        assert_eq!(rips.len(), 1);
        let rip = &rips[0];
        assert_eq!(rip.describe(), "Rubyripper 0.8.0rc3");
        assert_eq!(
            rip.toc,
            vec![
                Toc {
                    number: 1,
                    start: 0,
                    sectors: 14440
                },
                Toc {
                    number: 2,
                    start: 14440,
                    sectors: 18085
                },
            ]
        );
        assert_eq!(rip.tracks.len(), 2);
        assert_eq!(
            rip.tracks[0].filename.as_deref(),
            Some("01 - Corner Store.flac")
        );
        assert_eq!(
            (rip.tracks[0].copy, rip.tracks[0].test),
            (Some(0x0BAD_F00D), Some(0x0BAD_F00D))
        );
        // What was kept is the corrected read, and the first read is kept as a test.
        assert_eq!(
            (rip.tracks[1].copy, rip.tracks[1].test),
            (Some(0x5EED_5EED), Some(0x1111_1111))
        );
        assert!(rip.image.is_none());
    }

    #[test]
    fn reads_a_disc_rubyripper_ripped_as_one_file() {
        let log = "Rubyripper version 0.7.0\n\nDisc Image\n\n     File name /music/Pine Street.flac\n\n\
                   \x20    Peak level 98.0 %\n     Trial 1 (Copy) CRC 4A1B2C3D\n     Copy OK\n\nNo errors occurred\n";
        let rips = super::super::parse(log);
        assert_eq!(rips.len(), 1);
        assert!(rips[0].tracks.is_empty());
        let image = rips[0].image.as_ref().unwrap();
        assert_eq!(image.copy, Some(0x4A1B_2C3D));
        assert_eq!(image.filename.as_deref(), Some("Pine Street.flac"));

        // With a table of contents, its tracks are the ones that says.
        let (before, _) = LOG.split_once("Track  1\n").unwrap();
        let (_, section) = log.split_once("Disc Image").unwrap();
        let rips = super::super::parse(&format!("{before}Disc Image{section}"));
        assert_eq!(rips.len(), 1);
        assert!(rips[0].image.is_some());
        let numbers: Vec<u32> = rips[0].tracks.iter().map(|track| track.number).collect();
        assert_eq!(numbers, [1, 2]);
    }

    #[test]
    fn rubyripper_0_5_names_its_tracks_with_no_checksum() {
        let log = "This log is created by Rubyripper, version 0.5.2\r\n\
                   Website: http://code.google.com/p/rubyripper\r\n\r\nSTATUS\r\n\r\n\
                   Starting to rip track 1, trial #1\r\nStarting to rip track 1, trial #2\r\n\
                   Every chunk matched 2 times :)\r\nMD5 sum: 0123456789abcdef0123456789abcdef\r\n\r\n\
                   Starting to rip track 2, trial #1\r\nStarting to rip track 2, trial #2\r\n";
        let rips = super::super::parse(log);
        assert_eq!(rips.len(), 1);
        assert_eq!(rips[0].describe(), "Rubyripper 0.5.2");
        let numbers: Vec<u32> = rips[0].tracks.iter().map(|t| t.number).collect();
        assert_eq!(numbers, [1, 2]);
        assert!(rips[0].tracks.iter().all(|t| t.crcs().next().is_none()));
    }
}
