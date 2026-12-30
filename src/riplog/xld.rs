//! X Lossless Decoder's logs. Each track is `Track 01` with `key : value` lines under it, and
//! `All Tracks` has the CRC of the whole disc, which is the image's when it was ripped as one file.

use super::{Image, Rip, Ripper, Track, Verdict, audio_tracks, file_name, hex8, toc_row};

pub(super) fn parse(text: &str) -> Vec<Rip> {
    let mut rip = Rip {
        ripper: Some(Ripper::Xld),
        version: text.lines().find_map(|line| {
            let rest = line.trim().strip_prefix("X Lossless Decoder version ")?;
            Some(rest.split_whitespace().next()?.to_string())
        }),
        toc: text.lines().filter_map(toc_row).collect(),
        ..Rip::default()
    };
    let mut current: Option<Track> = None;
    let mut whole: Option<Image> = None;
    let mut in_whole = false;
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if !line.starts_with([' ', '\t']) && !line.trim().is_empty() {
            rip.tracks.extend(current.take());
            in_whole = line.trim() == "All Tracks";
            if in_whole {
                whole = Some(Image::default());
            } else if let Some(number) = line.trim().strip_prefix("Track ")
                && let Ok(number) = number.trim().parse()
            {
                current = Some(Track {
                    number,
                    ..Track::default()
                });
            }
            continue;
        }
        let line = line.trim();
        if let Some(verdict) = line.strip_prefix("->") {
            if let Some(track) = current.as_mut() {
                let found = track.accuraterip.get_or_insert_default();
                found.verdict = if verdict.starts_with("Accurately ripped") {
                    Verdict::Accurate
                } else if verdict.contains("not present") {
                    Verdict::NotInDatabase
                } else if verdict.contains("not be accurate") || verdict.contains("not accurate") {
                    Verdict::NotAccurate
                } else {
                    Verdict::Unknown
                };
                found.confidence = verdict.split_once("confidence ").and_then(|(_, rest)| {
                    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
                    digits.parse().ok()
                });
            }
            continue;
        }
        let Some((key, value)) = line.split_once(" : ") else {
            continue;
        };
        let (key, value) = (key.trim(), value.trim());
        if in_whole {
            if key == "CRC32 hash"
                && let Some(whole) = whole.as_mut()
            {
                whole.copy = hex8(value);
            } else if key == "Filename"
                && let Some(whole) = whole.as_mut()
            {
                whole.filename = Some(file_name(value));
            }
            continue;
        }
        let Some(track) = current.as_mut() else {
            continue;
        };
        match key {
            "Filename" => track.filename = Some(file_name(value)),
            "CRC32 hash" => track.copy = hex8(value),
            "CRC32 hash (test run)" => track.test = hex8(value),
            "CRC32 hash (skip zero)" => track.skip_zero = hex8(value),
            "AccurateRip v1 signature" | "AccurateRip signature" => {
                track.accuraterip.get_or_insert_default().v1 = hex8(value);
            }
            "AccurateRip v2 signature" => {
                track.accuraterip.get_or_insert_default().v2 = hex8(value);
            }
            _ => {}
        }
    }
    rip.tracks.extend(current);
    // An enhanced CD's data track ends XLD's table of contents, after its session's gap, as it
    // does EAC's, but has no section, since nothing was ripped from it. Left in, an image of the
    // disc was taken to run on to its end. A track past such a gap that has a section, audio in a
    // second session, stays.
    let last = rip.toc.last().map(|toc| toc.number);
    if !rip.tracks.iter().any(|track| Some(track.number) == last) {
        rip.toc = audio_tracks(rip.toc);
    }
    // The disc's CRC is an image's when `All Tracks` names the file it was ripped to, as XLD's image
    // rips do, beside a CRC for each track worked out from the image. Tracks ripped one by one,
    // with a CRC each and no file named there, say more on their own.
    let imaged = whole.as_ref().is_some_and(|whole| whole.filename.is_some());
    if imaged || rip.tracks.iter().all(|track| track.copy.is_none()) {
        rip.image = whole.filter(|whole| whole.copy.is_some());
    }
    vec![rip]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_a_log_and_its_verdicts() {
        let text = "X Lossless Decoder version 20120908 (141.1)

XLD extraction logfile from 2012-10-11 01:15:29 -0400

TOC of the extracted CD
     Track |   Start  |  Length  | Start sector | End sector
    ---------------------------------------------------------
        1  | 00:00:00 | 06:15:18 |         0    |    28142

Track 01
    Filename : /Users/me/Music/Paper Lanterns - Album Title Goes Here/01 - Underpass.flac
    Pre-gap length : 00:02:00
    CRC32 hash (test run)    : 4E0C0C52
    CRC32 hash               : 4E0C0C52
    CRC32 hash (skip zero)   : F5420BBD
    AccurateRip v1 signature : 7B052050
    AccurateRip v2 signature : 9F09E7DF
        ->Accurately ripped (v1+v2, confidence 3+2/5)
    Statistics
        Read error                           : 0

Track 02
    Filename : /Users/me/02 - Channel 9.flac
    CRC32 hash               : 94EF9A5F
    AccurateRip signature    : B6F28744
        ->Track not present in AccurateRip database.

All Tracks
    CRC32 hash               : 12345678
";
        let rip = &parse(text)[0];
        assert_eq!(rip.version.as_deref(), Some("20120908"));
        assert_eq!(rip.toc[0].sectors, 28143);
        assert_eq!(rip.tracks.len(), 2);
        let one = &rip.tracks[0];
        assert_eq!(one.filename.as_deref(), Some("01 - Underpass.flac"));
        assert_eq!(
            (one.test, one.copy, one.skip_zero),
            (Some(0x4E0C_0C52), Some(0x4E0C_0C52), Some(0xF542_0BBD))
        );
        let ar = one.accuraterip.unwrap();
        assert_eq!((ar.v1, ar.v2), (Some(0x7B05_2050), Some(0x9F09_E7DF)));
        assert_eq!((ar.verdict, ar.confidence), (Verdict::Accurate, Some(3)));
        let ar = rip.tracks[1].accuraterip.unwrap();
        assert_eq!(
            (ar.v1, ar.verdict),
            (Some(0xB6F2_8744), Verdict::NotInDatabase)
        );
        assert_eq!(rip.image, None);
    }

    #[test]
    fn an_image_rip_names_its_file_under_all_tracks_beside_each_tracks_crc() {
        // Laid out as a real image rip's log is, whose tracks a splitter cut wrongly.
        let text = "X Lossless Decoder version 20210101 (153.1)

TOC of the extracted CD
     Track |   Start  |  Length  | Start sector | End sector 
    ---------------------------------------------------------
        1  | 00:00:37 | 04:13:38 |        37    |    19049   
        2  | 04:14:00 | 05:41:50 |     19050    |    44674   

All Tracks
    Filename : /Users/admin/Desktop/Second Wind.flac
    CRC32 hash               : 4D437235
    CRC32 hash (skip zero)   : 8037A121

Track 01
    Pre-gap length : 00:02:37

    CRC32 hash               : C33E6B1E
    AccurateRip v1 signature : 6D2C86E0

Track 02
    CRC32 hash               : 7B17DB21
";
        let rip = &parse(text)[0];
        let image = rip.image.as_ref().expect("an image rip");
        assert_eq!(image.filename.as_deref(), Some("Second Wind.flac"));
        assert_eq!(image.copy, Some(0x4D43_7235));
        assert_eq!(
            rip.tracks[0].copy,
            Some(0xC33E_6B1E),
            "and each track's CRC too"
        );
        assert_eq!(rip.tracks[1].copy, Some(0x7B17_DB21));
    }

    #[test]
    fn an_enhanced_cds_data_track_is_no_track_of_the_disc() {
        // Laid out as a CD single's is, with a data session after its three songs: track 4 has no
        // section, since nothing was ripped from it.
        let log = |fourth: &str| {
            format!(
                "X Lossless Decoder version 20120908 (141.1)

TOC of the extracted CD
     Track |   Start  |  Length  | Start sector | End sector
    ---------------------------------------------------------
        1  | 00:00:00 | 04:29:44 |         0    |    20218
        2  | 04:29:44 | 06:40:12 |     20219    |    50230
        3  | 11:09:56 | 04:19:16 |     50231    |    69671
        4  | 18:00:72 | 27:00:61 |     81072    |   202632

Track 01
    CRC32 hash               : C364F1FC

Track 02
    CRC32 hash               : 0EC94888

Track 03
    CRC32 hash               : 9962F922
{fourth}"
            )
        };
        let rip = &parse(&log(""))[0];
        let toc: Vec<u32> = rip.toc.iter().map(|toc| toc.number).collect();
        assert_eq!(toc, [1, 2, 3]);
        // Audio in a second session, ripped, stays.
        let rip = &parse(&log(
            "\nTrack 04\n    CRC32 hash               : F5DFF71E\n",
        ))[0];
        assert_eq!(rip.toc.len(), 4);
    }
}
