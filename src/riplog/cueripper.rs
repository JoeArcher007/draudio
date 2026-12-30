//! CUERipper's own logs. By default CUERipper writes its log in EAC's layout, which the EAC reader
//! takes, but it can write one of its own, which this reads: `CUERipper v2.2.6 Copyright ...`,
//! then `Extraction logfile from : ...`, the table of contents drawn as EAC's, the files it wrote,
//! and CUETools' AccurateRip tables.
//!
//! The first table gives each track's AccurateRip checksums, v1 and v2, in lowercase hex,
//! `[ab2bb0b9|955d4d4b]`, then how many rips agreed with each out of how many the database has,
//! `(06+13/21)`. Tables after it, under `Offsetted by 6:`, are the same disc read at another
//! offset, which the files don't hold, and aren't read. The last table gives each track's CRC-32
//! with silence and without, and the whole disc's on the row numbered `--`.

use super::{AccurateRip, Image, Rip, Ripper, Track, Verdict, audio_tracks, file_name, toc_row};

/// True if a log is in CUERipper's own layout.
pub(super) fn is_cueripper(head: &str) -> bool {
    let mut lines = head.lines().map(str::trim).filter(|line| !line.is_empty());
    lines
        .next()
        .is_some_and(|line| line.starts_with("CUERipper v"))
        && lines
            .next()
            .is_some_and(|line| line.starts_with("Extraction logfile from"))
}

/// The rip in a log in CUERipper's own layout.
pub(super) fn parse(text: &str) -> Vec<Rip> {
    let lines: Vec<&str> = text
        .lines()
        .map(|line| line.trim_end_matches('\r'))
        .collect();
    let mut rip = Rip {
        ripper: Some(Ripper::CueRipper),
        version: lines.first().and_then(|line| version(line)),
        toc: audio_tracks(lines.iter().filter_map(|line| toc_row(line)).collect()),
        ..Rip::default()
    };
    let mut files = Vec::new();
    let mut accuraterip: Vec<(u32, AccurateRip)> = Vec::new();
    let mut crcs: Vec<(Option<u32>, u32, u32)> = Vec::new();
    #[derive(PartialEq)]
    enum Under {
        Nothing,
        Files,
        Checksums,
        Offset,
        Crcs,
    }
    let mut under = Under::Nothing;
    // `[AccurateRip ID: ...] disk not present in database.`, with no table.
    let absent = lines
        .iter()
        .any(|line| line.starts_with("[AccurateRip ID:") && line.contains("not present"));
    for line in &lines {
        let trimmed = line.trim();
        if trimmed == "Destination files" {
            under = Under::Files;
            continue;
        }
        if trimmed.starts_with("Track") && trimmed.contains("[  CRC   |   V2   ]") {
            under = Under::Checksums;
            continue;
        }
        if trimmed.starts_with("Offsetted by") || trimmed.starts_with("More than 16 offsets") {
            under = Under::Offset;
            continue;
        }
        if trimmed.starts_with("Track Peak") && trimmed.contains("[ CRC32  ]") {
            under = Under::Crcs;
            continue;
        }
        match under {
            Under::Files if line.starts_with([' ', '\t']) && !trimmed.is_empty() => {
                files.push(file_name(trimmed));
            }
            Under::Checksums => {
                if let Some(row) = checksums(trimmed) {
                    accuraterip.push(row);
                }
            }
            Under::Crcs => {
                if let Some(row) = crc_row(trimmed) {
                    crcs.push(row);
                }
            }
            _ => {}
        }
        if trimmed.is_empty() && under == Under::Files {
            under = Under::Nothing;
        }
    }
    let numbers: Vec<u32> = if rip.toc.is_empty() {
        let mut numbers: Vec<u32> = accuraterip
            .iter()
            .map(|(n, _)| *n)
            .chain(crcs.iter().filter_map(|(n, _, _)| *n))
            .collect();
        numbers.sort_unstable();
        numbers.dedup();
        numbers
    } else {
        rip.toc.iter().map(|toc| toc.number).collect()
    };
    for number in numbers {
        let crc = crcs.iter().find(|(n, _, _)| *n == Some(number));
        let track = Track {
            number,
            filename: (files.len() == rip.toc.len().max(1) && files.len() > 1)
                .then(|| files.get(number as usize - 1).cloned())
                .flatten(),
            copy: crc.map(|(_, all, _)| *all),
            skip_zero: crc.map(|(_, _, nonzero)| *nonzero),
            accuraterip: accuraterip
                .iter()
                .find(|(n, _)| *n == number)
                .map(|(_, ar)| *ar)
                .or_else(|| {
                    absent.then(|| AccurateRip {
                        verdict: Verdict::NotInDatabase,
                        ..AccurateRip::default()
                    })
                }),
            ..Track::default()
        };
        if track.copy.is_some() || track.accuraterip.is_some() {
            rip.tracks.push(track);
        }
    }
    // One file for the disc is an image, whose CRC is the row for the whole disc.
    if files.len() == 1 && rip.tracks.len() > 1 {
        rip.image = Some(Image {
            filename: files.pop(),
            copy: crcs.iter().find(|(n, _, _)| n.is_none()).map(|row| row.1),
            test: None,
            range: None,
        });
    }
    if rip.tracks.is_empty() && rip.image.is_none() {
        Vec::new()
    } else {
        vec![rip]
    }
}

/// `v2.2.6` from `CUERipper v2.2.6 Copyright (C) 2008-2025 Grigory Chudov`.
fn version(line: &str) -> Option<String> {
    let rest = line.trim().strip_prefix("CUERipper ")?;
    rest.split_whitespace().next().map(str::to_string)
}

/// A row of the first AccurateRip table: ` 01     [ab2bb0b9|955d4d4b] (06+13/21) Accurately
/// ripped`. The two counts are the rips agreeing with v1 and with v2, out of all the database has.
fn checksums(line: &str) -> Option<(u32, AccurateRip)> {
    let (number, rest) = line.split_once(char::is_whitespace)?;
    let number: u32 = number.parse().ok()?;
    let inside = rest.trim().strip_prefix('[')?.split(']').next()?;
    let (v1, v2) = inside.split_once('|')?;
    let hex = |text: &str| u32::from_str_radix(text.trim(), 16).ok();
    let (v1, v2) = (hex(v1)?, hex(v2)?);
    let counts = rest.split('(').nth(1)?.split(')').next()?;
    let (agreed, total) = counts.split_once('/')?;
    let total: u32 = total.trim().parse().ok()?;
    let agreed: u32 = agreed
        .split('+')
        .map(|n| n.trim().parse::<u32>().unwrap_or(0))
        .sum();
    let verdict = if total == 0 {
        Verdict::NotInDatabase
    } else if agreed > 0 {
        Verdict::Accurate
    } else {
        Verdict::NotAccurate
    };
    Some((
        number,
        AccurateRip {
            v1: Some(v1),
            v2: Some(v2),
            verdict,
            confidence: (total > 0).then_some(if agreed > 0 { agreed } else { total }),
        },
    ))
}

/// A row of the CRC-32 table: ` 01   98.0 [0BADF00D] [0BADBEEF]`, the track's CRC with silence
/// and without, or the whole disc's on the row numbered `--`.
fn crc_row(line: &str) -> Option<(Option<u32>, u32, u32)> {
    let first = line.split_whitespace().next()?;
    let number = match first {
        "--" => None,
        number => Some(number.parse::<u32>().ok()?),
    };
    let found = super::bracketed(line);
    let [all, nonzero, ..] = found.as_slice() else {
        return None;
    };
    Some((number, *all, *nonzero))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A log in CUERipper's own layout, as CUETools writes one, of a made-up two-track disc.
    const LOG: &str = "CUERipper v2.2.6 Copyright (C) 2008-2025 Grigory Chudov\r
Extraction logfile from : 14/02/2026 10:11:12\r
Used drive              : PLEXTOR DVDR   PX-755A\r
Read offset correction  : 30\r
Read command            : BEh, 10h\r
Secure mode             : 2\r
Disk length             : 7:13:50\r
AccurateRip             : ok\r
\r
TOC of the extracted CD\r
\r
     Track |   Start  |  Length  | Start sector | End sector \r
    ---------------------------------------------------------\r
        1  |  0:00.00 |  3:12.40 |         0    |    14439   \r
        2  |  3:12.40 |  4:01.10 |     14440    |    32524   \r
\r
     Track |   Pregap  | Indexes\r
    ---------------------------------------------------------\r
        1  |  0:02.00 |     1\r
        2  |  0:00.00 |     1\r
\r
Destination files\r
    C:\\Music\\Paper Lanterns\\Pine Street\\01. Corner Store.flac\r
    C:\\Music\\Paper Lanterns\\Pine Street\\02. Rust and Gold.flac\r
\r
AccurateRip summary\r
\r
[AccurateRip ID: 0001b2c3-000d4e5f-1a0a3c02] found.\r
Track   [  CRC   |   V2   ] Status\r
 01     [ab2bb0b9|955d4d4b] (06+13/21) Accurately ripped\r
 02     [0123abcd|4567ef01] (00+00/21) No match\r
Offsetted by 6:\r
 01     [deadbeef] (03/21) Accurately ripped\r
 02     [feedface] (03/21) Accurately ripped\r
\r
Track Peak [ CRC32  ] [W/O NULL] \r
 --  98.0 [4A1B2C3D] [5B2C3D4E]           \r
 01  98.0 [0BADF00D] [0BADBEEF]           \r
 02  91.2 [5EED5EED] [5EEDBEEF]           \r
\r
End of status report\r
";

    #[test]
    fn reads_cueripper_s_own_layout() {
        let rips = super::super::parse(LOG);
        assert_eq!(rips.len(), 1);
        let rip = &rips[0];
        assert_eq!(rip.describe(), "CUERipper v2.2.6");
        assert_eq!(rip.toc.len(), 2);
        assert!(rip.image.is_none());
        let one = &rip.tracks[0];
        assert_eq!(one.filename.as_deref(), Some("01. Corner Store.flac"));
        assert_eq!(
            (one.copy, one.skip_zero),
            (Some(0x0BAD_F00D), Some(0x0BAD_BEEF))
        );
        // Only the table at the files' own offset counts.
        assert_eq!(
            one.accuraterip,
            Some(AccurateRip {
                v1: Some(0xab2b_b0b9),
                v2: Some(0x955d_4d4b),
                verdict: Verdict::Accurate,
                confidence: Some(19),
            })
        );
        let two = &rip.tracks[1];
        assert_eq!(two.copy, Some(0x5EED_5EED));
        assert_eq!(
            two.accuraterip.map(|ar| (ar.verdict, ar.v1)),
            Some((Verdict::NotAccurate, Some(0x0123_abcd)))
        );
    }

    #[test]
    fn a_disc_ripped_to_one_file_is_an_image() {
        let log = LOG.replace(
            "    C:\\Music\\Paper Lanterns\\Pine Street\\01. Corner Store.flac\r\n    \
             C:\\Music\\Paper Lanterns\\Pine Street\\02. Rust and Gold.flac\r\n",
            "    C:\\Music\\Paper Lanterns\\Pine Street\\Pine Street.flac\r\n",
        );
        let rips = super::super::parse(&log);
        let image = rips[0].image.as_ref().expect("an image");
        assert_eq!(image.filename.as_deref(), Some("Pine Street.flac"));
        assert_eq!(image.copy, Some(0x4A1B_2C3D));
        assert_eq!(rips[0].tracks.len(), 2);
        assert!(rips[0].tracks[0].filename.is_none());
    }

    #[test]
    fn the_accuraterip_verify_log_of_cuetools_is_no_rip() {
        // CUETools' own `.accurip` log has the same tables, but of files checked, not ripped.
        let log = "[CUETools log; Date: 14/02/2026 10:11:12; Version: 2.2.6]\r\n\
                   [AccurateRip ID: 0001b2c3-000d4e5f-1a0a3c02] found.\r\n\
                   Track   [  CRC   |   V2   ] Status\r\n \
                   01     [ab2bb0b9|955d4d4b] (06+13/21) Accurately ripped\r\n";
        assert!(super::super::parse(log).is_empty());
    }
}
