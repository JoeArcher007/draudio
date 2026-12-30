//! dBpoweramp's logs, from its `Secure Ripping Log` files and the older `ripinfo.txt`.
//!
//! Each track starts `Track 3:  Ripped LBA 11477 to 22803 (2:31) in 0:08. Filename: ...`, which
//! gives its length in sectors, and has `CRC32: ...  AccurateRip CRC: ... (CRCv2)` under it.
//! `AccurateRip Verified` lines for other pressings, which say `Using Pressing Offset`, are about
//! other people's discs, not this rip.

use super::{Rip, Ripper, Toc, Track, Verdict, file_name, hex8, number_before};

pub(super) fn parse(text: &str) -> Vec<Rip> {
    let version = text.lines().find_map(|line| {
        let at = line.find("dBpoweramp ")?;
        let rest = &line[at + "dBpoweramp ".len()..];
        let version = rest.split(" Digital").next()?.trim();
        (!version.is_empty() && version.len() < 30).then(|| version.to_string())
    });
    let new_rip = || Rip {
        ripper: Some(Ripper::Dbpoweramp),
        version: version.clone(),
        ..Rip::default()
    };
    let mut rips = Vec::new();
    let mut rip = new_rip();
    let mut current: Option<Track> = None;
    for line in text.lines() {
        let line = line.trim();
        if let Some((track, start)) = track_line(line) {
            rip.tracks.extend(current.take());
            // Another rip, in a log of several: of another disc, or of this one again.
            if rip.tracks.iter().any(|seen| seen.number == track.number) {
                rips.push(std::mem::replace(&mut rip, new_rip()));
            }
            if let Some(sectors) = track.sectors {
                rip.toc.push(Toc {
                    number: track.number,
                    start,
                    sectors,
                });
            }
            current = Some(track);
            continue;
        }
        // A rule, a total or the next rip's heading ends a track, whose settings would otherwise
        // be read as its own (`AccurateRip: Active`).
        if line.starts_with("--") || line.starts_with("==") || line.contains("Extraction Log") {
            rip.tracks.extend(current.take());
            if line.contains("Digital Audio Extraction Log") && !rip.tracks.is_empty() {
                rips.push(std::mem::replace(&mut rip, new_rip()));
            }
            continue;
        }
        let Some(track) = current.as_mut() else {
            continue;
        };
        if let Some(rest) = line.strip_prefix("CRC32:") {
            track.copy = rest.split_whitespace().next().and_then(hex8);
            if let Some(at) = rest.find("AccurateRip CRC:") {
                let after = &rest[at + "AccurateRip CRC:".len()..];
                if let Some(crc) = after.split_whitespace().next().and_then(hex8) {
                    let found = track.accuraterip.get_or_insert_default();
                    // Older releases don't say which, and some say `(NEW)` for v2: both are tried.
                    if after.contains("(CRCv2") {
                        found.v2 = Some(crc);
                    } else if after.contains("(CRCv1") {
                        found.v1 = Some(crc);
                    } else {
                        found.v1 = Some(crc);
                        found.v2 = Some(crc);
                    }
                }
            }
        } else if let Some(rest) = line.strip_prefix("AccurateRip:") {
            let rest = rest.trim();
            let found = track.accuraterip.get_or_insert_default();
            found.verdict = if rest.starts_with("Accurate") {
                Verdict::Accurate
            } else if rest.starts_with("Inaccurate") || rest.starts_with("Not Accurate") {
                Verdict::NotAccurate
            } else if rest.contains("Not Present") || rest.contains("Database") {
                Verdict::NotInDatabase
            } else {
                Verdict::Unknown
            };
            if rest.contains('(') {
                found.confidence = number_before(rest, ')');
            }
        }
    }
    rip.tracks.extend(current);
    rips.push(rip);
    rips
}

/// `Track 3:  Ripped LBA 11477 to 22803 (2:31) in 0:08. Filename: E:\...\03 Song.flac`, and where
/// it starts. The end LBA is where the next track starts.
fn track_line(line: &str) -> Option<(Track, u32)> {
    let rest = line.strip_prefix("Track ")?;
    let (number, rest) = rest.split_once(':')?;
    let number = number.trim().parse().ok()?;
    let rest = rest.trim().strip_prefix("Ripped LBA ")?;
    let mut words = rest.split_whitespace();
    let start: u32 = words.next()?.parse().ok()?;
    let _to = words.next()?;
    let end: u32 = words.next()?.parse().ok()?;
    let filename = rest
        .split_once("Filename:")
        .map(|(_, path)| file_name(path));
    let track = Track {
        number,
        filename,
        sectors: Some(end.checked_sub(start)?),
        ..Track::default()
    };
    Some((track, start))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_secure_ripping_log() {
        let text = "dBpoweramp Release 17.7 Digital Audio Extraction Log from March 16, 2024 08:19\r
\r
AccurateRip: Active,  Using C2: Yes,  Cache: 75 KB,  FUA Cache Invalidate: Yes\r
\r
Track 0:  Ripped LBA 0 to 1151 (0:15) in 0:46. Filename: E:\\RIPS\\00 Hidden First Track.flac\r
    [Pass 1]\r
  CRC32: B494B77C\r
\r
Track 1:  Ripped LBA 1151 to 2351 (0:16) in 0:01. Filename: E:\\RIPS\\01 Publisher Intro.flac\r
  AccurateRip: Accurate (confidence 2)     [Pass 1]\r
  CRC32: 5BCDFFB9     AccurateRip CRC: 3149C564 (CRCv2)     [DiscID: 013-000953e6-005a557b-bd03fd0d-1]\r
  AccurateRip Verified Confidence 2 [CRCv2 3149c564]\r
  AccurateRip Verified Confidence 2 [CRCv2 970aefe], Using Pressing Offset +676\r
\r
Track 2:  Ripped LBA 2351 to 11477 (2:01) in 0:07. Filename: E:\\RIPS\\02 Counting Song.flac\r
  AccurateRip: Inaccurate (confidence 3)   Insecure  [Pass 1, Ultra 1 to 6, Re-Rip 2 Frames]\r
  CRC32: 72A60234     AccurateRip CRC: EBFB7B03     [DiscID: 013-000953e6-005a557b-bd03fd0d-2]\r
";
        let again = "\r\n--------------\r\n\r\n14 Tracks Ripped: 13 Accurate\r\n\r\n====================\r\n\r\n\
dBpoweramp Release 17.7 Digital Audio Extraction Log from March 16, 2024 08:23\r\n\
AccurateRip: Active,  Using C2: Yes,  Cache: 75 KB,  FUA Cache Invalidate: Yes\r\n\
Track 0:  Ripped LBA 0 to 1151 (0:15) in 0:46. Filename: E:\\RIPS\\00 Hidden First Track.flac\r\n\
User Stopped Ripping\r\n";
        let rips = parse(&format!("{text}{again}"));
        assert_eq!(rips.len(), 2);
        assert_eq!(rips[1].tracks.len(), 1);
        assert_eq!(
            rips[1].toc,
            [Toc {
                number: 0,
                start: 0,
                sectors: 1151
            }]
        );
        let rip = &rips[0];
        assert_eq!(
            rip.toc[2],
            Toc {
                number: 2,
                start: 2351,
                sectors: 9126
            }
        );
        assert_eq!(rip.version.as_deref(), Some("Release 17.7"));
        assert_eq!(rip.tracks.len(), 3);
        let hidden = &rip.tracks[0];
        assert_eq!((hidden.number, hidden.copy), (0, Some(0xB494_B77C)));
        assert_eq!(hidden.sectors, Some(1151));
        assert_eq!(hidden.accuraterip, None);
        let one = &rip.tracks[1];
        assert_eq!(one.filename.as_deref(), Some("01 Publisher Intro.flac"));
        assert_eq!((one.copy, one.sectors), (Some(0x5BCD_FFB9), Some(1200)));
        let ar = one.accuraterip.unwrap();
        assert_eq!((ar.v1, ar.v2), (None, Some(0x3149_C564)));
        assert_eq!((ar.verdict, ar.confidence), (Verdict::Accurate, Some(2)));
        let ar = rip.tracks[2].accuraterip.unwrap();
        assert_eq!((ar.v1, ar.v2), (Some(0xEBFB_7B03), Some(0xEBFB_7B03)));
        // Not the next rip's `AccurateRip: Active`.
        assert_eq!(ar.verdict, Verdict::NotAccurate);
    }

    #[test]
    fn reads_the_older_ripinfo_and_splits_discs() {
        let text = "Information ripping to FLAC, 'Track 1' to 'E:\\Music\\CD Rips\\Paper Lanterns\\Pine Street\\1-01 Corner Store.flac'
   Track 1:  Ripped LBA 0 to 9570 (2:07) in 0:10. Filename: E:\\Music\\CD Rips\\Paper Lanterns\\Pine Street\\1-01 Corner Store.flac
     AccurateRip: Accurate (confidence 15)     [Pass 1]
     CRC32: C02BBE6C     AccurateRip CRC: 75DEF3FD (CRCv2)     [DiscID: 014-00144dd1-00d7a083-b109520e-1]
   Track 1:  Ripped LBA 0 to 9000 (2:00) in 0:10. Filename: E:\\Music\\Disc 2\\2-01 Other.flac
     CRC32: 00C95B16
";
        let rips = parse(text);
        assert_eq!(rips.len(), 2);
        assert_eq!(rips[0].version, None);
        assert_eq!(rips[0].tracks[0].copy, Some(0xC02B_BE6C));
        assert_eq!(
            rips[1].tracks[0].filename.as_deref(),
            Some("2-01 Other.flac")
        );
    }
}
