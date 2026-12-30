//! whipper's logs, which are YAML: `Log created by: whipper 0.10.0 (internal logger)`, then the
//! disc's table of contents and each track's CRCs and AccurateRip results, nested by indent.
//!
//! The table gives each track's first and last sector from the start of track 1, as EAC's does,
//! and whipper rips from each track's index 1 to the next one's, so a track's file holds the gap
//! after it, as EAC's do by default. A track's `Local CRC` under `AccurateRip v1` and `v2` is the
//! checksum of the rip itself, and `Remote CRC` the database's.

use super::{AccurateRip, Rip, Ripper, Toc, Track, Verdict, audio_tracks, file_name};

/// The rip in a whipper log, if it has one. whipper writes one log for each rip.
pub(super) fn parse(text: &str) -> Vec<Rip> {
    let mut reader = Reader {
        rip: Rip {
            ripper: Some(Ripper::Whipper),
            ..Rip::default()
        },
        ..Reader::default()
    };
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let indent = line.len() - line.trim_start().len();
        let (key, value) = match line.trim().split_once(':') {
            Some((key, value)) => (key.trim(), value.trim()),
            None => (line.trim(), ""),
        };
        reader.line(indent, key, value);
    }
    reader.finish_entry();
    let mut rip = reader.rip;
    rip.toc = audio_tracks(reader.toc);
    if rip.tracks.is_empty() {
        Vec::new()
    } else {
        vec![rip]
    }
}

/// Where a log is being read: the section, the numbered entry in it, and the AccurateRip block
/// within a track.
#[derive(Default)]
struct Reader {
    rip: Rip,
    toc: Vec<Toc>,
    section: Section,
    entry: Option<u32>,
    block: Option<u8>,
    first: Option<u32>,
    last: Option<u32>,
    track: Track,
    results: Vec<Result>,
}

#[derive(Default, PartialEq)]
enum Section {
    Toc,
    Tracks,
    #[default]
    Other,
}

impl Reader {
    fn line(&mut self, indent: usize, key: &str, value: &str) {
        if indent == 0 {
            self.finish_entry();
            self.section = match key {
                "TOC" => Section::Toc,
                "Tracks" => Section::Tracks,
                _ => Section::Other,
            };
            if key == "Log created by" {
                self.rip.version = version(value);
            }
            return;
        }
        if self.section == Section::Other {
            return;
        }
        if indent <= 2 {
            self.finish_entry();
            self.entry = key.parse().ok().filter(|_| value.is_empty());
            return;
        }
        if self.entry.is_none() {
            return;
        }
        if indent <= 4 {
            self.block = match key {
                "AccurateRip v1" => Some(1),
                "AccurateRip v2" => Some(2),
                _ => None,
            };
            match (&self.section, key) {
                (Section::Toc, "Start sector") => self.first = value.parse().ok(),
                (Section::Toc, "End sector") => self.last = value.parse().ok(),
                (Section::Tracks, "Filename") => {
                    let name = unquoted(value);
                    self.track.filename = (!name.is_empty()).then(|| file_name(&name));
                }
                (Section::Tracks, "Copy CRC") => self.track.copy = hex(value),
                (Section::Tracks, "Test CRC") => self.track.test = hex(value),
                _ => {}
            }
            return;
        }
        let Some(version) = self.block else {
            return;
        };
        if self.results.last().is_none_or(|r| r.version != version) {
            self.results.push(Result {
                version,
                ..Result::default()
            });
        }
        let result = self.results.last_mut().expect("just pushed");
        match key {
            "Result" => result.said = value.to_string(),
            "Confidence" => result.confidence = value.parse().ok(),
            "Local CRC" => result.local = hex(value),
            _ => {}
        }
    }

    /// Keeps the entry read so far, a row of the table or a track, and starts afresh.
    fn finish_entry(&mut self) {
        self.block = None;
        let (first, last) = (self.first.take(), self.last.take());
        let track = std::mem::take(&mut self.track);
        let results = std::mem::take(&mut self.results);
        let Some(number) = self.entry.take() else {
            return;
        };
        match self.section {
            Section::Toc => {
                // Track 0 is the audio hidden before track 1, which isn't a track of the disc.
                if let (Some(first), Some(last)) = (first, last)
                    && number > 0
                    && last >= first
                {
                    self.toc.push(Toc {
                        number,
                        start: first,
                        sectors: last - first + 1,
                    });
                }
            }
            Section::Tracks => self.rip.tracks.push(Track {
                number,
                accuraterip: verdict(&results),
                ..track
            }),
            Section::Other => {}
        }
    }
}

/// What one of a track's AccurateRip blocks says.
#[derive(Debug, Default)]
struct Result {
    version: u8,
    said: String,
    confidence: Option<u32>,
    local: Option<u32>,
}

/// A track's AccurateRip, from its v1 and v2 blocks: accurate if either found it.
fn verdict(results: &[Result]) -> Option<AccurateRip> {
    if results.is_empty() {
        return None;
    }
    let says = |words: &str| results.iter().find(|r| r.said.starts_with(words));
    let local = |version: u8| {
        results
            .iter()
            .find(|r| r.version == version)
            .and_then(|r| r.local)
    };
    let (verdict, confidence) = if let Some(found) = says("Found, exact match") {
        (Verdict::Accurate, found.confidence)
    } else if let Some(found) = says("Found, NO exact match") {
        (Verdict::NotAccurate, found.confidence)
    } else if says("Track not present").is_some() {
        (Verdict::NotInDatabase, None)
    } else {
        (Verdict::Unknown, None)
    };
    Some(AccurateRip {
        v1: local(1),
        v2: local(2),
        verdict,
        confidence,
    })
}

/// `0.10.0` from `whipper 0.10.0 (internal logger)`.
fn version(value: &str) -> Option<String> {
    let rest = value.strip_prefix("whipper")?.trim();
    let version = rest.split(" (").next()?.trim();
    (!version.is_empty()).then(|| version.to_string())
}

/// A CRC as whipper writes it, in hex, which AccurateRip's checksums don't always pad to eight
/// digits.
fn hex(value: &str) -> Option<u32> {
    let value = unquoted(value);
    (!value.is_empty() && value.len() <= 8 && value.bytes().all(|b| b.is_ascii_hexdigit()))
        .then(|| u32::from_str_radix(&value, 16).ok())
        .flatten()
}

/// A YAML scalar's text, without the quotes YAML puts around a value with a `:` or `#` in it.
fn unquoted(value: &str) -> String {
    let value = value.trim();
    if let Some(inner) = value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')) {
        return inner.replace("''", "'");
    }
    if let Some(inner) = value.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
        return inner.replace("\\\"", "\"").replace("\\\\", "\\");
    }
    value.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A whipper log as its logger lays one out, of a made-up disc: track 1 accurate by v2 only,
    /// track 2 found with another checksum, track 3 not in the database, and an enhanced CD's data
    /// track last in the table.
    const LOG: &str = "Log created by: whipper 0.10.0 (internal logger)
Log creation date: 2024-03-02T10:11:12Z

Ripping phase information:
  Drive: PLEXTOR DVDR   PX-755A   (revision 1.08)
  Extraction engine: cdparanoia III 10.2 libcdio 2.1.0 x86_64-pc-linux-gnu
  Defeat audio cache: true
  Read offset correction: +30
  Overread into lead-out: false
  Gap detection: cdrdao 1.2.4
  CD-R detected: false

CD metadata:
  Release:
    Artist: Paper Lanterns
    Title: Pine Street
  CDDB Disc ID: 1a0a3c04
  MusicBrainz Disc ID: AbCdEfGhIjKlMnOpQrStUvWxYz0-

TOC:
  1:
    Start: 00:00:00
    Length: 03:12:40
    Start sector: 0
    End sector: 14439

  2:
    Start: 03:12:40
    Length: 04:01:10
    Start sector: 14440
    End sector: 32524

  3:
    Start: 07:13:50
    Length: 02:30:00
    Start sector: 32525
    End sector: 43774

  4:
    Start: 12:46:24
    Length: 10:00:00
    Start sector: 55175
    End sector: 100174

Tracks:
  1:
    Filename: ./Paper Lanterns - Pine Street/01. Paper Lanterns - Corner Store.flac
    Peak level: 0.948425
    Pre-emphasis:
    Extraction speed: 4.8 X
    Extraction quality: 100.00 %
    Test CRC: 0BADF00D
    Copy CRC: 0BADF00D
    AccurateRip v1:
      Result: Track not present in AccurateRip database
    AccurateRip v2:
      Result: Found, exact match
      Confidence: 12
      Local CRC: 3182EB6A
      Remote CRC: 3182EB6A
    Status: Copy OK

  2:
    Filename: './Paper Lanterns - Pine Street/02. Paper Lanterns - Night Train Home: Live.flac'
    Pre-gap length: 00:00:34
    Peak level: 0.981049
    Test CRC: 5EED5EED
    Copy CRC: 5EED5EED
    AccurateRip v1:
      Result: Found, NO exact match
      Confidence: 3
      Local CRC: 9A374E7
      Remote CRC: 1234ABCD
    AccurateRip v2:
      Result: Found, NO exact match
      Confidence: 3
      Local CRC: 79A374E7
      Remote CRC: 4321DCBA
    Status: Copy OK

  3:
    Filename: ./Paper Lanterns - Pine Street/03. Paper Lanterns - Rust and Gold.flac
    Peak level: 0.5
    Copy CRC: 1A2B3C4D
    AccurateRip v1:
      Result: Track not present in AccurateRip database
    AccurateRip v2:
      Result: Track not present in AccurateRip database
    Status: Copy OK

Conclusive status report:
  AccurateRip summary: Some tracks could not be verified as accurate (2/3 got no match)
  Health status: No errors occurred
  EOF: End of status report

SHA-256 hash: 0000000000000000000000000000000000000000000000000000000000000000
";

    #[test]
    fn reads_a_whipper_log() {
        let rips = super::super::parse(LOG);
        assert_eq!(rips.len(), 1);
        let rip = &rips[0];
        assert_eq!(rip.ripper, Some(Ripper::Whipper));
        assert_eq!(rip.describe(), "whipper 0.10.0");
        // The data track, after its session's gap, isn't audio.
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
                Toc {
                    number: 3,
                    start: 32525,
                    sectors: 11250
                },
            ]
        );
        assert_eq!(rip.tracks.len(), 3);
        let one = &rip.tracks[0];
        assert_eq!(one.number, 1);
        assert_eq!(
            one.filename.as_deref(),
            Some("01. Paper Lanterns - Corner Store.flac")
        );
        assert_eq!((one.copy, one.test), (Some(0x0BAD_F00D), Some(0x0BAD_F00D)));
        assert_eq!(
            one.accuraterip,
            Some(AccurateRip {
                v1: None,
                v2: Some(0x3182_EB6A),
                verdict: Verdict::Accurate,
                confidence: Some(12),
            })
        );
        let two = &rip.tracks[1];
        assert_eq!(
            two.filename.as_deref(),
            Some("02. Paper Lanterns - Night Train Home: Live.flac")
        );
        // whipper leaves a checksum unpadded.
        assert_eq!(
            two.accuraterip,
            Some(AccurateRip {
                v1: Some(0x09A3_74E7),
                v2: Some(0x79A3_74E7),
                verdict: Verdict::NotAccurate,
                confidence: Some(3),
            })
        );
        let three = &rip.tracks[2];
        assert_eq!((three.copy, three.test), (Some(0x1A2B_3C4D), None));
        assert_eq!(
            three.accuraterip.map(|ar| ar.verdict),
            Some(Verdict::NotInDatabase)
        );
    }

    #[test]
    fn a_track_whipper_couldnt_check_has_no_verdict() {
        let log = "Log created by: whipper 0.7.3 (internal logger)\n\
                   Tracks:\n  1:\n    Filename: a.flac\n    Copy CRC: 0000ABCD\n\
                   \x20   AccurateRip v1:\n    AccurateRip v2:\n    Status: Copy OK\n";
        let rips = super::super::parse(log);
        assert_eq!(rips[0].tracks[0].copy, Some(0xABCD));
        assert_eq!(
            rips[0].tracks[0].accuraterip.map(|ar| ar.verdict),
            None,
            "an empty block says nothing"
        );
    }
}
