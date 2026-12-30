//! CUE sheets: which audio file holds which track, and where each one starts (`docs/SPEC.md` §10).
//!
//! A `.cue` is text, in whatever code page the ripper's computer used, so it's decoded the way rip
//! logs are. A FLAC can carry one too, as a `CUESHEET` tag in the same text, or as a CUESHEET block
//! (RFC 9639 §8.7), which counts in samples rather than CD frames.

/// Where an index is: in CD frames of 1/75 s from the start of its file, as a `.cue` counts, or in
/// samples, as a FLAC's own CUESHEET block does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Spot {
    Frames(u64),
    Samples(u64),
}

impl Spot {
    /// In samples, at `rate`. None if `rate` has no whole number of samples in a CD frame.
    pub fn samples(self, rate: u32) -> Option<u64> {
        match self {
            Spot::Samples(samples) => Some(samples),
            Spot::Frames(frames) => rate
                .is_multiple_of(75)
                .then(|| frames * u64::from(rate / 75)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Sheet {
    pub catalog: Option<String>,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub songwriter: Option<String>,
    /// `REM` lines, like `REM GENRE Rock`, with their key in capitals.
    pub rem: Vec<(String, String)>,
    /// The audio files it names, in order.
    pub files: Vec<String>,
    pub tracks: Vec<SheetTrack>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SheetTrack {
    pub number: u32,
    /// Which of the sheet's files its INDEX 01 is in, which is where it starts.
    pub file: usize,
    /// False for a data track, which an image's audio doesn't hold.
    pub audio: bool,
    pub title: Option<String>,
    pub performer: Option<String>,
    pub songwriter: Option<String>,
    pub isrc: Option<String>,
    /// Each index's number and where it is in the track's file.
    pub indexes: Vec<(u32, Spot)>,
}

impl SheetTrack {
    /// INDEX 01, where the track itself starts.
    pub fn start(&self) -> Option<Spot> {
        self.index(1)
    }

    pub fn index(&self, number: u32) -> Option<Spot> {
        self.indexes
            .iter()
            .find(|(index, _)| *index == number)
            .map(|&(_, spot)| spot)
    }
}

impl Sheet {
    pub fn rem(&self, key: &str) -> Option<&str> {
        self.rem
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
    }

    pub fn audio_tracks(&self) -> impl Iterator<Item = &SheetTrack> {
        self.tracks.iter().filter(|track| track.audio)
    }
}

/// `mm:ss:ff`, in CD frames. Minutes can pass 99 in an image longer than a CD.
fn msf(text: &str) -> Option<u64> {
    let mut parts = text.split(':');
    let mut next = || -> Option<u64> {
        let part = parts.next()?;
        (!part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| part.parse().ok())?
    };
    let (minutes, seconds, frames) = (next()?, next()?, next()?);
    if parts.next().is_some() || seconds >= 60 || frames >= 75 {
        return None;
    }
    Some((minutes * 60 + seconds) * 75 + frames)
}

/// What follows a command: the text in quotes if it starts with one, or else the rest of the line.
fn value(rest: &str) -> String {
    let rest = rest.trim();
    match rest.strip_prefix('"') {
        Some(quoted) => match quoted.rfind('"') {
            Some(end) => quoted[..end].to_string(),
            None => quoted.to_string(),
        },
        None => rest.to_string(),
    }
}

/// A value that becomes a tag or a name: none if it's empty, or holds text that didn't decode,
/// which would be a box (`docs/SPEC.md` §6).
fn shown_value(rest: &str) -> Option<String> {
    Some(value(rest)).filter(|text| !text.is_empty() && !text.contains('\u{fffd}'))
}

/// The first word of a line, and what's after it.
fn split_word(line: &str) -> (&str, &str) {
    let line = line.trim_start();
    match line.find(char::is_whitespace) {
        Some(at) => (&line[..at], &line[at..]),
        None => (line, ""),
    }
}

/// Reads a `.cue` sheet's text. Says what's wrong with it if it can't be cut by.
pub fn parse(text: &str) -> Result<Sheet, String> {
    let mut sheet = Sheet::default();
    for (number, line) in text.lines().enumerate() {
        let at = || format!("line {}", number + 1);
        let line = line.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
        if line.is_empty() {
            continue;
        }
        let (command, rest) = split_word(line);
        let command = command.to_ascii_uppercase();
        let track = sheet.tracks.last_mut();
        match command.as_str() {
            "REM" => {
                let (key, rest) = split_word(rest);
                if !key.is_empty()
                    && let Some(text) = shown_value(rest)
                {
                    sheet.rem.push((key.to_ascii_uppercase(), text));
                }
            }
            "CATALOG" => sheet.catalog = shown_value(rest),
            "TITLE" | "PERFORMER" | "SONGWRITER" => {
                let text = shown_value(rest);
                let slot = match (track, command.as_str()) {
                    (Some(track), "TITLE") => &mut track.title,
                    (Some(track), "PERFORMER") => &mut track.performer,
                    (Some(track), _) => &mut track.songwriter,
                    (None, "TITLE") => &mut sheet.title,
                    (None, "PERFORMER") => &mut sheet.performer,
                    (None, _) => &mut sheet.songwriter,
                };
                *slot = text;
            }
            "FILE" => {
                let rest = rest.trim();
                let name = if rest.starts_with('"') {
                    value(rest)
                } else {
                    // The type is the last word, and the name may have spaces.
                    match rest.rsplit_once(char::is_whitespace) {
                        Some((name, _)) => name.trim().to_string(),
                        None => rest.to_string(),
                    }
                };
                if name.is_empty() {
                    return Err(format!("{}: a FILE with no name", at()));
                }
                sheet.files.push(name);
            }
            "TRACK" => {
                let (number, kind) = split_word(rest);
                let number = number
                    .parse()
                    .map_err(|_| format!("{}: TRACK {number} isn't a track number", at()))?;
                if sheet.files.is_empty() {
                    return Err(format!("{}: TRACK {number} comes before any FILE", at()));
                }
                sheet.tracks.push(SheetTrack {
                    number,
                    file: sheet.files.len() - 1,
                    audio: kind.trim().eq_ignore_ascii_case("AUDIO"),
                    ..SheetTrack::default()
                });
            }
            "INDEX" => {
                let Some(track) = track else {
                    return Err(format!("{}: INDEX outside any TRACK", at()));
                };
                let (index, spot) = split_word(rest);
                let index = index
                    .parse()
                    .map_err(|_| format!("{}: INDEX {index} isn't an index number", at()))?;
                let frames = msf(spot.trim())
                    .ok_or_else(|| format!("{}: INDEX {index} has no time like 01:02:03", at()))?;
                // A track starts where its INDEX 01 is, which can be in a later file than its gap.
                if index == 1 {
                    track.file = sheet.files.len() - 1;
                }
                track.indexes.push((index, Spot::Frames(frames)));
            }
            "ISRC" => {
                if let Some(track) = track {
                    track.isrc = shown_value(rest);
                }
            }
            // FLAGS, PREGAP, POSTGAP and CDTEXTFILE say nothing about where audio is in a file.
            _ => {}
        }
    }
    check(&sheet)?;
    Ok(sheet)
}

/// Every audio track has an INDEX 01, and each starts after the one before it in the same file.
fn check(sheet: &Sheet) -> Result<(), String> {
    if sheet.tracks.is_empty() {
        return Err("it has no tracks".to_string());
    }
    let mut last: Option<(usize, u64)> = None;
    for track in sheet.audio_tracks() {
        // Only INDEX 01 is a place to cut. A track's INDEX 00 can be in the file before.
        let Some(Spot::Frames(start) | Spot::Samples(start)) = track.start() else {
            return Err(format!("track {} has no INDEX 01", track.number));
        };
        let file = track.file;
        if let Some((before, at)) = last
            && before == file
            && start <= at
        {
            return Err(format!(
                "track {} doesn't start after the track before it",
                track.number
            ));
        }
        last = Some((file, start));
    }
    Ok(())
}

/// A FLAC's CUESHEET block (RFC 9639 §8.7): the media catalog number, the lead-in, whether it's a
/// CD, then each track's offset in samples and its indexes', ending with the lead-out.
pub fn parse_block(body: &[u8]) -> Result<Sheet, String> {
    let damaged = || "its CUESHEET block is damaged".to_string();
    let header = body.get(..396).ok_or_else(damaged)?;
    let catalog = text_field(&header[..128]);
    let count = usize::from(header[395]);
    let mut sheet = Sheet {
        catalog,
        files: vec![String::new()],
        ..Sheet::default()
    };
    let mut at = 396;
    for _ in 0..count {
        let track = body.get(at..at + 36).ok_or_else(damaged)?;
        let offset = u64::from_be_bytes(track[..8].try_into().expect("8 bytes"));
        let number = u32::from(track[8]);
        let isrc = text_field(&track[9..21]);
        let audio = track[21] & 0x80 == 0;
        let indexes = usize::from(track[35]);
        at += 36;
        let mut entry = SheetTrack {
            number,
            file: 0,
            audio,
            isrc,
            ..SheetTrack::default()
        };
        for _ in 0..indexes {
            let index = body.get(at..at + 12).ok_or_else(damaged)?;
            let within = u64::from_be_bytes(index[..8].try_into().expect("8 bytes"));
            let spot = offset.checked_add(within).ok_or_else(damaged)?;
            entry
                .indexes
                .push((u32::from(index[8]), Spot::Samples(spot)));
            at += 12;
        }
        // The lead-out, 170 on a CD and 255 otherwise, marks where the last track ends.
        if number != 170 && number != 255 {
            sheet.tracks.push(entry);
        }
    }
    check(&sheet)?;
    Ok(sheet)
}

/// Text in a fixed field, padded with NULs.
fn text_field(bytes: &[u8]) -> Option<String> {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    let text = String::from_utf8_lossy(&bytes[..end]).trim().to_string();
    (!text.is_empty() && !text.contains('\u{fffd}')).then_some(text)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EAC: &str = "REM GENRE \"Hard Rock\"\r
REM DATE 1974\r
REM DISCID 1F0A2B03\r
REM COMMENT \"ExactAudioCopy v1.6\"\r
CATALOG 1234567890128\r
PERFORMER \"Paper Lanterns\"\r
TITLE \"Second Wind\"\r
FILE \"Paper Lanterns - Second Wind.wav\" WAVE\r
  TRACK 01 AUDIO\r
    TITLE \"Night Train Home\"\r
    PERFORMER \"Paper Lanterns\"\r
    ISRC QZABC7400001\r
    INDEX 01 00:00:00\r
  TRACK 02 AUDIO\r
    TITLE \"Rust and Gold\"\r
    FLAGS DCP\r
    INDEX 00 03:51:40\r
    INDEX 01 03:53:55\r
  TRACK 03 MODE1/2352\r
    INDEX 01 112:00:00\r
";

    #[test]
    fn reads_an_eac_sheet() {
        let sheet = parse(EAC).unwrap();
        assert_eq!(sheet.title.as_deref(), Some("Second Wind"));
        assert_eq!(sheet.performer.as_deref(), Some("Paper Lanterns"));
        assert_eq!(sheet.catalog.as_deref(), Some("1234567890128"));
        assert_eq!(sheet.rem("GENRE"), Some("Hard Rock"));
        assert_eq!(sheet.rem("DATE"), Some("1974"));
        assert_eq!(sheet.files, ["Paper Lanterns - Second Wind.wav"]);
        assert_eq!(sheet.tracks.len(), 3);
        let two = &sheet.tracks[1];
        assert_eq!(two.title.as_deref(), Some("Rust and Gold"));
        assert_eq!(two.performer, None);
        assert_eq!(two.index(0), Some(Spot::Frames((3 * 60 + 51) * 75 + 40)));
        // 3:53.55 is sector 17530, as the disc's EAC log has it.
        assert_eq!(two.start(), Some(Spot::Frames(17_530)));
        assert_eq!(two.start().unwrap().samples(44_100), Some(17_530 * 588));
        assert_eq!(sheet.tracks[0].isrc.as_deref(), Some("QZABC7400001"));
        assert!(!sheet.tracks[2].audio);
        assert_eq!(sheet.audio_tracks().count(), 2);
        assert_eq!(
            sheet.tracks[2].start(),
            Some(Spot::Frames(112 * 60 * 75)),
            "minutes past 99"
        );
    }

    #[test]
    fn text_that_did_not_decode_is_no_tag() {
        let sheet = parse(
            "TITLE \"\u{fffd}\u{fffd}\"\nFILE \"a.wav\" WAVE\n  TRACK 01 AUDIO\n    \
             TITLE \"\u{fffd}x\"\n    PERFORMER \"Fine\"\n    INDEX 01 00:00:00\n",
        )
        .unwrap();
        assert_eq!(sheet.title, None);
        assert_eq!(sheet.tracks[0].title, None);
        assert_eq!(sheet.tracks[0].performer.as_deref(), Some("Fine"));
    }

    #[test]
    fn unquoted_values_and_names_with_spaces() {
        let text = "TITLE Some Album\nFILE My Image File.flac WAVE\nTRACK 1 AUDIO\nTITLE Song One\n\
                    INDEX 1 0:00:00\nTRACK 2 AUDIO\nINDEX 1 1:00:00\n";
        let sheet = parse(text).unwrap();
        assert_eq!(sheet.title.as_deref(), Some("Some Album"));
        assert_eq!(sheet.files, ["My Image File.flac"]);
        assert_eq!(sheet.tracks[0].title.as_deref(), Some("Song One"));
        assert_eq!(sheet.tracks[1].start(), Some(Spot::Frames(4500)));
    }

    #[test]
    fn several_files() {
        let text = "FILE \"a.wav\" WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:00\nTRACK 02 AUDIO\n\
                    INDEX 00 03:00:00\nFILE \"b.wav\" WAVE\nINDEX 01 00:02:00\nTRACK 03 AUDIO\n\
                    INDEX 01 04:00:00\n";
        let sheet = parse(text).unwrap();
        assert_eq!(sheet.files, ["a.wav", "b.wav"]);
        // Track 2's gap is in a.wav, and the track itself starts in b.wav.
        assert_eq!(sheet.tracks[1].file, 1);
        assert_eq!(sheet.tracks[1].start(), Some(Spot::Frames(150)));
        assert_eq!(sheet.tracks[2].file, 1);
    }

    #[test]
    fn refuses_what_it_cant_cut_by() {
        assert!(parse("").is_err());
        assert!(parse("TRACK 01 AUDIO\nINDEX 01 00:00:00\n").is_err());
        assert!(parse("FILE a.wav WAVE\nTRACK 01 AUDIO\nINDEX 00 00:00:00\n").is_err());
        assert!(parse("FILE a.wav WAVE\nTRACK 01 AUDIO\nINDEX 01 00:61:00\n").is_err());
        assert!(parse("FILE a.wav WAVE\nTRACK 01 AUDIO\nINDEX 01 00:00:75\n").is_err());
        let backwards = "FILE a.wav WAVE\nTRACK 01 AUDIO\nINDEX 01 01:00:00\nTRACK 02 AUDIO\n\
                         INDEX 01 00:30:00\n";
        assert!(parse(backwards).is_err());
    }

    #[test]
    fn frames_need_a_rate_75_divides() {
        assert_eq!(Spot::Frames(75).samples(48_000), Some(48_000));
        assert_eq!(Spot::Frames(75).samples(96_000), Some(96_000));
        assert_eq!(Spot::Frames(75).samples(22_050), Some(22_050));
        assert_eq!(Spot::Frames(75).samples(32_000), None);
        assert_eq!(Spot::Samples(5).samples(32_000), Some(5));
    }

    #[test]
    fn reads_a_flac_cuesheet_block() {
        let mut body = vec![0u8; 396];
        body[..13].copy_from_slice(b"1234567890128");
        body[395] = 3;
        let mut track = |offset: u64, number: u8, indexes: &[(u64, u8)]| {
            body.extend_from_slice(&offset.to_be_bytes());
            body.push(number);
            body.extend_from_slice(b"QZABC7400001");
            body.extend_from_slice(&[0; 14]);
            body.push(indexes.len() as u8);
            for &(at, index) in indexes {
                body.extend_from_slice(&at.to_be_bytes());
                body.extend_from_slice(&[index, 0, 0, 0]);
            }
        };
        track(0, 1, &[(0, 1)]);
        track(1000 * 588, 2, &[(0, 0), (150 * 588, 1)]);
        track(5000 * 588, 170, &[]);
        let sheet = parse_block(&body).unwrap();
        assert_eq!(sheet.catalog.as_deref(), Some("1234567890128"));
        assert_eq!(sheet.tracks.len(), 2, "the lead-out isn't a track");
        assert_eq!(sheet.tracks[1].start(), Some(Spot::Samples(1150 * 588)));
        assert_eq!(sheet.tracks[1].index(0), Some(Spot::Samples(1000 * 588)));
        assert_eq!(sheet.tracks[0].isrc.as_deref(), Some("QZABC7400001"));
        assert!(parse_block(&body[..400]).is_err());
    }
}
