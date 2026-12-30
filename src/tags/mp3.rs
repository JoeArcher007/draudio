//! MP3 and MP2: an ID3v2 tag at the start of the file, then the audio, which is never touched.
//! Old tags at the end come off, once what they hold has moved into the v2.4 tag.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use super::id3::{self, Frame, Tag};
use super::trailer::{self, Trailer};
use super::{Change, LAYOUT, TagError, Tidy, changed_range, diff, keeping_times, layout, swap_in};
use crate::grouping::{Identity, or_else};
use crate::journal::{Edit, Journal};
use crate::settings::Settings;
use crate::values::Wanted;

/// Room to leave when a file has to be rewritten anyway, so that it only happens once.
const NEW_PADDING: usize = 4096;

/// Shows up alongside the tags in `apply`'s changes when an old tag was upgraded.
pub const ID3_VERSION: &str = "id3_version";

pub struct Mp3File {
    path: PathBuf,
    tag: Tag,
    /// How many bytes the tag takes up, padding included. Zero if there isn't one.
    tag_len: usize,
    trailer: Option<Trailer>,
    file_len: u64,
}

fn invalid(path: &Path, message: &str) -> TagError {
    TagError::Invalid(format!("{}: {message}", crate::text::shown(path)))
}

impl Mp3File {
    pub fn open(path: &Path) -> Result<Mp3File, TagError> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut header = [0; id3::HEADER_LEN];
        let read = file.read(&mut header)?;
        let (mut tag, tag_len) = if read >= 2 && &header[..3] == b"ID3" {
            let cut_short = || invalid(path, "the ID3 tag is cut short");
            let tag_len = (read == header.len())
                .then(|| id3::tag_len(&header))
                .flatten()
                .filter(|&len| len as u64 <= file_len)
                .ok_or_else(cut_short)?;
            let mut data = vec![0; tag_len];
            file.seek(SeekFrom::Start(0))?;
            file.read_exact(&mut data)?;
            let tag = Tag::parse(&data).map_err(|message| invalid(path, &message))?;
            (tag, tag_len)
        } else if read >= 2 && header[0] == 0xff && header[1] & 0xe0 == 0xe0 {
            (Tag::empty(), 0)
        } else {
            // With no tag the audio has to start right away. Some .mp2 files are video stills.
            return Err(invalid(path, "not an MPEG audio file"));
        };

        let mut trailer = trailer::find(&file, file_len, tag_len as u64)?;
        if let Some(trailer) = &mut trailer {
            let frames_before = tag.frames.len();
            // The blocks first, because their names are the full ones ID3v1 cut short.
            for block in &trailer.blocks {
                tag.absorb_block(block);
            }
            if let Some(v1) = &trailer.v1 {
                tag.absorb(v1);
            }
            trailer.moved = tag.frames.len() > frames_before;
        }
        Ok(Mp3File {
            path: path.to_path_buf(),
            tag,
            tag_len,
            trailer,
            file_len,
        })
    }

    pub fn identity(&self) -> Identity {
        Identity {
            path: self.path.clone(),
            albumid: self.tag.user_text("MusicBrainz Album Id"),
            recordingid: self.tag.unique_id("http://musicbrainz.org"),
            releasetrackid: self.tag.user_text("MusicBrainz Release Track Id"),
            album: self.tag.text(b"TALB"),
            artist: or_else(self.tag.text(b"TPE2"), || self.tag.text(b"TPE1")),
            disc: self.tag.text(b"TPOS"),
            discs: String::new(),
            track: self.tag.text(b"TRCK"),
        }
    }

    pub fn stored(&self) -> Vec<super::Stored> {
        self.tag.stored()
    }

    /// Everything this file needs: new gain tags, a newer tag, and old tags gone.
    fn planned(&self, want: &Wanted, tidy: Tidy) -> Vec<Change> {
        let mut changes = diff(&self.stored(), want, false);
        if self.tag.version != id3::VERSION {
            changes.push(Change {
                name: ID3_VERSION,
                old: Some(format!("2.{}", self.tag.version)),
                new: Some(format!("2.{}", id3::VERSION)),
            });
        }
        changes.extend(self.tag.old_gain_change());
        changes.extend(self.trailer.as_ref().map(Trailer::change));
        if tidy.wanted() && !self.tag.gains_last() {
            changes.push(layout("gain tags before others", "gain tags last"));
        }
        changes
    }

    fn audio_len(&self) -> u64 {
        let trailer_len = self.trailer.as_ref().map_or(0, |trailer| trailer.len);
        self.file_len - self.tag_len as u64 - trailer_len
    }

    /// Swap in the new tag without moving the audio. False if there isn't room.
    fn write_in_place(&self, frames: &[Frame], journal: &Journal) -> Result<bool, TagError> {
        let needed = id3::frames_len(frames).ok_or_else(|| self.too_big())?;
        if self.tag_len == 0 || needed > self.tag_len {
            return Ok(false);
        }
        let new = id3::render(frames, self.tag_len);
        let mut old = vec![0; self.tag_len];
        File::open(&self.path)?.read_exact_at(&mut old, 0)?;
        let range = changed_range(&old, &new);
        let edit = (!range.is_empty()).then(|| Edit {
            offset: range.start as u64,
            old: &old[range.clone()],
            new: &new[range.clone()],
        });
        trailer::edit_and_cut(
            &self.path,
            journal,
            edit,
            self.trailer.as_ref(),
            self.file_len,
        )?;
        Ok(true)
    }

    /// The tag doesn't fit, so the audio has to move.
    fn rewrite(&self, frames: &[Frame], journal: &Journal) -> Result<(), TagError> {
        let needed = id3::frames_len(frames).ok_or_else(|| self.too_big())?;
        swap_in(&self.path, journal, |source, out| {
            out.write_all(&id3::render(frames, needed + NEW_PADDING))?;
            source.seek(SeekFrom::Start(self.tag_len as u64))?;
            io::copy(&mut source.take(self.audio_len()), out)?;
            Ok(())
        })
    }

    fn too_big(&self) -> TagError {
        invalid(&self.path, "too many tags for an ID3 tag")
    }
}

/// What `apply` would change, without writing anything.
pub fn plan(path: &Path, want: &Wanted, tidy: Tidy) -> Result<Vec<Change>, TagError> {
    Ok(Mp3File::open(path)?.planned(want, tidy))
}

/// Bring a file's gain tags in line with `want`, upgrade its tag if it's an old one, take off
/// any ID3v1 and Lyrics3 tags, and verify the result. Returns what changed, and doesn't open the
/// file for writing at all if that's nothing.
pub fn apply(
    path: &Path,
    want: &Wanted,
    settings: &Settings,
    journal: &Journal,
) -> Result<Vec<Change>, TagError> {
    let file = Mp3File::open(path)?;
    let planned = file.planned(want, Tidy::of(settings));
    if planned.is_empty() {
        return Ok(planned);
    }
    let tidy = planned.iter().any(|change| change.name == LAYOUT);

    let changes = diff(&file.stored(), want, false);
    let frames = file.tag.edited(&changes, tidy);
    keeping_times(path, settings, || {
        if !file.write_in_place(&frames, journal)? {
            file.rewrite(&frames, journal)?;
        }
        Ok(())
    })?;

    let written = Mp3File::open(path)?;
    let left = diff(&written.stored(), want, false);
    if !left.is_empty() {
        let names: Vec<_> = left.iter().map(|change| change.name).collect();
        return Err(TagError::Unverified(names.join(", ")));
    }
    if written.tag.frames != frames || written.tag.version != id3::VERSION {
        return Err(TagError::Unverified("the other frames".to_string()));
    }
    if written.audio_len() != file.audio_len() {
        return Err(TagError::Unverified("the audio's length".to_string()));
    }

    Ok(planned)
}

#[cfg(test)]
mod tests {
    use super::super::id3::OLD_GAIN_FRAMES;
    use super::super::id3::tests::{frame_v23, frame_v24, latin1, tag, txxx};
    use super::super::trailer::LEGACY_TAGS;
    use super::*;
    use crate::rsgain::{AlbumScans, Measurement, Scan};
    use crate::values::wanted_tags;
    use std::fs;
    use std::sync::Arc;

    const AUDIO: &[u8] = b"\xff\xfbpretend these are audio frames";

    fn v1_tag(title: &str, comment: &str, track: u8, genre: u8) -> Vec<u8> {
        let mut tag = vec![0; 128];
        tag[..3].copy_from_slice(b"TAG");
        tag[3..3 + title.len()].copy_from_slice(title.as_bytes());
        tag[93..97].copy_from_slice(b"1999");
        tag[97..97 + comment.len()].copy_from_slice(comment.as_bytes());
        tag[126] = track;
        tag[127] = genre;
        tag
    }

    fn lyrics3(fields: &[(&str, &str)]) -> Vec<u8> {
        let mut block = b"LYRICSBEGIN".to_vec();
        for (id, value) in fields {
            block.extend_from_slice(format!("{id}{:05}{value}", value.len()).as_bytes());
        }
        let size = block.len();
        block.extend_from_slice(format!("{size:06}LYRICS200").as_bytes());
        block
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("draudio-mp3-{}-{name}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("song.mp3")
        }

        fn journal(&self) -> Journal {
            Journal::open(&self.0.join("journal")).unwrap()
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn want_with(track: &str, album: &str) -> Wanted {
        let measurement = |gain: &str, peak: &str| Measurement {
            gain: gain.to_string(),
            peak: peak.to_string(),
        };
        let scans = AlbumScans {
            replaygain: Some(Scan {
                tracks: vec![measurement(track, "0.988553")],
                album: Some(measurement(album, "1.020000")),
            }),
            r128: None,
        };
        wanted_tags(&Settings::default(), &scans, 0, false, false).unwrap()
    }

    fn want() -> Wanted {
        want_with("-6.54", "-7.10")
    }

    fn with_audio(tag: Vec<u8>) -> Vec<u8> {
        [&tag, AUDIO].concat()
    }

    fn run(temp: &Temp, data: &[u8]) -> Vec<u8> {
        fs::write(temp.file(), data).unwrap();
        apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        fs::read(temp.file()).unwrap()
    }

    /// (ID, flags, body)
    type Parsed = Vec<(String, u16, Vec<u8>)>;

    /// The version, every frame, and what follows the tag, without any draudio code.
    fn parse(data: &[u8]) -> (u8, Parsed, Vec<u8>) {
        assert_eq!(&data[..3], b"ID3");
        let size = data[6..10]
            .iter()
            .fold(0, |n, &b| (n << 7) | usize::from(b));
        let end = 10 + size;
        let mut at = 10;
        let mut frames = Vec::new();
        while at < end && data[at] != 0 {
            let len = data[at + 4..at + 8]
                .iter()
                .fold(0, |n, &b| (n << 7) | usize::from(b));
            frames.push((
                String::from_utf8_lossy(&data[at..at + 4]).into_owned(),
                u16::from_be_bytes([data[at + 8], data[at + 9]]),
                data[at + 10..at + 10 + len].to_vec(),
            ));
            at += 10 + len;
        }
        assert!(data[at..end].iter().all(|&b| b == 0));
        (data[3], frames, data[end..].to_vec())
    }

    fn frame_body<'a>(frames: &'a Parsed, id: &str) -> &'a [u8] {
        let frame = frames.iter().find(|frame| frame.0 == id);
        &frame.unwrap_or_else(|| panic!("no {id}")).2
    }

    fn ids(frames: &Parsed) -> Vec<&str> {
        frames.iter().map(|frame| frame.0.as_str()).collect()
    }

    fn changed_span(a: &[u8], b: &[u8]) -> usize {
        let range = changed_range(a, b);
        range.end - range.start
    }

    const GAIN_FRAMES: [&str; 4] = [
        "\0REPLAYGAIN_ALBUM_GAIN\0-7.10 dB",
        "\0REPLAYGAIN_ALBUM_PEAK\x001.020000",
        "\0REPLAYGAIN_TRACK_GAIN\0-6.54 dB",
        "\0REPLAYGAIN_TRACK_PEAK\x000.988553",
    ];

    fn gain_bodies(frames: &Parsed) -> Vec<String> {
        frames
            .iter()
            .filter(|frame| frame.0 == "TXXX" && frame.2.windows(6).any(|w| w == b"REPLAY"))
            .map(|frame| String::from_utf8_lossy(&frame.2).into_owned())
            .collect()
    }

    fn v24_file(padding: usize) -> Vec<u8> {
        with_audio(tag(
            4,
            0,
            &[frame_v24(b"TIT2", 0, &latin1("Song"))],
            padding,
        ))
    }

    #[test]
    fn padding_pays_for_new_tags_and_the_audio_stays_put() {
        let temp = Temp::new("padding");
        let old = v24_file(500);
        let new = run(&temp, &old);

        assert_eq!(new.len(), old.len());
        let (version, frames, rest) = parse(&new);
        assert_eq!(version, 4);
        assert_eq!(rest, AUDIO);
        assert_eq!(ids(&frames)[0], "TIT2");
        assert_eq!(gain_bodies(&frames), GAIN_FRAMES);
        assert!(frames[1..].iter().all(|frame| frame.1 == 0x2000));
    }

    #[test]
    fn an_edit_touches_only_the_end_of_the_tag() {
        let temp = Temp::new("small");
        let picture: Vec<u8> = (0..=255).cycle().take(50_000).collect();
        let old = with_audio(tag(4, 0, &[frame_v24(b"APIC", 0, &picture)], 500));
        let new = run(&temp, &old);
        // The new frames, and the size of the tag doesn't change at all.
        assert!(changed_span(&old, &new) < 300);
    }

    #[test]
    fn no_room_means_a_new_file_with_fresh_padding() {
        let temp = Temp::new("rewrite");
        let old = v24_file(10);
        let new = run(&temp, &old);

        let (_, frames, rest) = parse(&new);
        assert_eq!(rest, AUDIO);
        assert_eq!(gain_bodies(&frames), GAIN_FRAMES);
        let tag_len = new.len() - AUDIO.len();
        let used = 10 + frames.iter().map(|f| 10 + f.2.len()).sum::<usize>();
        assert_eq!(tag_len - used, 4096);
        assert_eq!(
            fs::read_dir(&temp.0).unwrap().count(),
            2,
            "the song and the journal, and no temp file"
        );
    }

    #[test]
    fn a_bare_mp3_gets_a_v24_tag() {
        let temp = Temp::new("bare");
        let new = run(&temp, AUDIO);
        let (version, frames, rest) = parse(&new);
        assert_eq!(version, 4);
        assert_eq!(rest, AUDIO);
        assert_eq!(gain_bodies(&frames), GAIN_FRAMES);
    }

    #[test]
    fn id3v1_comes_off_and_the_audio_stays_where_it_was() {
        let temp = Temp::new("v1");
        let old = [v24_file(500), v1_tag("Song", "", 0, 255)].concat();
        let new = run(&temp, &old);
        assert_eq!(new.len(), old.len() - 128);
        let (_, frames, rest) = parse(&new);
        assert_eq!(rest, AUDIO);
        assert_eq!(gain_bodies(&frames), GAIN_FRAMES);
        assert!(changed_span(&old[..new.len()], &new) < 300);
    }

    #[test]
    fn id3v1_is_left_out_of_a_rewritten_file() {
        let temp = Temp::new("v1-rewrite");
        let old = [v24_file(10), v1_tag("Song", "", 0, 255)].concat();
        assert_eq!(parse(&run(&temp, &old)).2, AUDIO);
    }

    #[test]
    fn a_file_with_only_id3v1_keeps_everything_it_had() {
        let temp = Temp::new("v1-only");
        let old = [AUDIO, &v1_tag("Song", "Ripped", 7, 18)].concat();
        let (version, frames, rest) = parse(&run(&temp, &old));
        assert_eq!(version, 4);
        assert_eq!(rest, AUDIO);
        assert_eq!(ids(&frames)[..5], ["TIT2", "TDRC", "TRCK", "TCON", "COMM"]);
        assert_eq!(frames[0].2, latin1("Song"));
        assert_eq!(frames[1].2, latin1("1999"));
        assert_eq!(frames[2].2, latin1("7"));
        assert_eq!(frames[3].2, latin1("18"));
    }

    #[test]
    fn id3v1_counts_as_a_change_and_reports_it() {
        let temp = Temp::new("v1-change");
        let tagged = run(&temp, &v24_file(500));
        let mut v1 = v1_tag("", "", 0, 255);
        v1[93..97].copy_from_slice(b"    ");
        fs::write(temp.file(), [tagged.clone(), v1].concat()).unwrap();

        // Everything else is already right, which is where a crash before the cut would leave it.
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(
            changes,
            [Change {
                name: LEGACY_TAGS,
                old: Some("ID3v1".to_string()),
                new: None
            }]
        );
        assert_eq!(fs::read(temp.file()).unwrap(), tagged);
        assert_eq!(
            apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap(),
            []
        );
    }

    #[test]
    fn a_lyrics3_block_with_only_names_goes_with_id3v1() {
        let temp = Temp::new("lyrics-names");
        let block = lyrics3(&[("IND", "00"), ("ETT", "Song_Original Mix")]);
        let old = [v24_file(500), block, v1_tag("Song", "", 0, 255)].concat();
        assert_eq!(parse(&run(&temp, &old)).2, AUDIO);
    }

    #[test]
    fn a_blank_lyr_field_and_a_checksum_are_nothing_to_keep() {
        let temp = Temp::new("lyrics-blank");
        let block = lyrics3(&[("IND", "00"), ("LYR", " "), ("CRC", "6B0F3A2C")]);
        let old = [v24_file(500), block, v1_tag("Song", "", 0, 255)].concat();
        assert_eq!(parse(&run(&temp, &old)).2, AUDIO);
    }

    #[test]
    fn a_lyrics3_block_whose_id3v1_tag_is_already_gone_comes_off() {
        let temp = Temp::new("lyrics-orphan");
        let block = lyrics3(&[
            ("IND", "00"),
            ("ETT", "Song_Original Mix"),
            ("CRC", "6B0F3A2C"),
        ]);
        fs::write(temp.file(), [v24_file(500), block.clone()].concat()).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(changes.last().unwrap().name, LEGACY_TAGS);
        assert_eq!(changes.last().unwrap().old.as_deref(), Some("Lyrics3"));
        assert_eq!(parse(&fs::read(temp.file()).unwrap()).2, AUDIO);
    }

    #[test]
    fn stacked_lyrics3_blocks_come_off_together() {
        let temp = Temp::new("lyrics-stacked");
        let lower = lyrics3(&[("IND", "00"), ("ETT", "Song"), ("CRC", "6B0F3A2C")]);
        let upper = lyrics3(&[("ETT", "Song_Original Mix")]);
        let old = [v24_file(500), lower, upper].concat();
        assert_eq!(parse(&run(&temp, &old)).2, AUDIO);
    }

    #[test]
    fn everything_in_a_stack_moves() {
        let temp = Temp::new("lyrics-stacked-real");
        let lower = lyrics3(&[("LYR", "Some words")]);
        let upper = lyrics3(&[("EAR", "Someone")]);
        let old = [v24_file(500), lower, upper, v1_tag("Song", "", 0, 255)].concat();
        let (_, frames, rest) = parse(&run(&temp, &old));
        assert_eq!(rest, AUDIO);
        assert_eq!(frame_body(&frames, "TPE1"), latin1("Someone"));
        assert_eq!(frame_body(&frames, "USLT"), b"\0XXXLyrics3\0Some words");
    }

    #[test]
    fn an_orphaned_lyrics3_block_moves_too() {
        let temp = Temp::new("lyrics-orphan-real");
        let block = lyrics3(&[("IND", "00"), ("LYR", "Some words")]);
        let (_, frames, rest) = parse(&run(&temp, &[v24_file(500), block].concat()));
        assert_eq!(rest, AUDIO);
        assert_eq!(frame_body(&frames, "USLT"), b"\0XXXLyrics3\0Some words");
        assert_eq!(
            apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap(),
            []
        );
    }

    #[test]
    fn a_lyrics3_v1_block_moves_too() {
        let temp = Temp::new("lyrics-v1");
        let block = b"LYRICSBEGINSome wordsLYRICSEND".to_vec();
        let old = [v24_file(500), block, v1_tag("Song", "", 0, 255)].concat();
        let (_, frames, rest) = parse(&run(&temp, &old));
        assert_eq!(rest, AUDIO);
        assert_eq!(frame_body(&frames, "USLT"), b"\0XXXLyrics3\0Some words");
    }

    #[test]
    fn a_name_the_tag_doesnt_have_moves_into_it() {
        let temp = Temp::new("lyrics-name");
        let block = lyrics3(&[("IND", "00"), ("EAR", "An Artist the Tag Lacks")]);
        let old = [v24_file(500), block, v1_tag("Song", "", 0, 255)].concat();
        let (_, frames, rest) = parse(&run(&temp, &old));
        assert_eq!(rest, AUDIO);
        assert_eq!(
            frame_body(&frames, "TPE1"),
            latin1("An Artist the Tag Lacks")
        );
    }

    #[test]
    fn real_lyrics_move_into_the_tag_before_the_blocks_come_off() {
        let temp = Temp::new("lyrics-real");
        let block = lyrics3(&[("IND", "00"), ("LYR", "First line\r\nSecond line")]);
        let old = [v24_file(500), block, v1_tag("Song", "", 0, 255)].concat();
        let (_, frames, rest) = parse(&run(&temp, &old));
        assert_eq!(rest, AUDIO);
        assert_eq!(
            frame_body(&frames, "USLT"),
            b"\0XXXLyrics3\0First line\nSecond line"
        );
        assert_eq!(gain_bodies(&frames), GAIN_FRAMES);
        assert_eq!(
            apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap(),
            [],
            "nothing is left to do"
        );
    }

    #[test]
    fn lyrics_too_big_for_the_padding_go_into_a_rewrite() {
        let temp = Temp::new("lyrics-big");
        let words = "la ".repeat(1000);
        let block = lyrics3(&[("LYR", words.trim())]);
        let old = [v24_file(500), block, v1_tag("Song", "", 0, 255)].concat();
        let (_, frames, rest) = parse(&run(&temp, &old));
        assert_eq!(rest, AUDIO);
        let expected = [b"\0XXXLyrics3\0", words.trim().as_bytes()].concat();
        assert_eq!(frame_body(&frames, "USLT"), expected);
    }

    #[test]
    fn a_damaged_size_doesnt_stop_a_lyrics3_block_coming_off() {
        let temp = Temp::new("lyrics-bad-size");
        let mut block = lyrics3(&[("LYR", "Some words")]);
        let digit = block.len() - 10;
        block[digit] = b'x';
        let old = [v24_file(500), block, v1_tag("Song", "", 0, 255)].concat();
        let (_, frames, rest) = parse(&run(&temp, &old));
        assert_eq!(rest, AUDIO);
        assert_eq!(frame_body(&frames, "USLT"), b"\0XXXLyrics3\0Some words");
    }

    fn musicmatch_block() -> Vec<u8> {
        let mut block = b"    \0\0\0\0\0\0\0\x0018273645\0\x001.010000\0\x003.120000\0\0".to_vec();
        block.resize(268, b' ');
        for name in ["Track 5", "An Album", "Someone"] {
            block.extend_from_slice(&(name.len() as u16).to_le_bytes());
            block.extend_from_slice(name.as_bytes());
        }
        block.resize(8000, b'-');
        block.extend_from_slice(&[0; 20]);
        block.extend_from_slice(b"Brava Software Inc.             3.12            ");
        block
    }

    #[test]
    fn a_musicmatch_block_comes_off_and_its_names_fill_gaps() {
        let temp = Temp::new("musicmatch");
        let old = [v24_file(500), musicmatch_block()].concat();
        fs::write(temp.file(), &old).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(changes.last().unwrap().old.as_deref(), Some("MusicMatch"));
        assert_eq!(
            changes.last().unwrap().new.as_deref(),
            Some("moved into the file's tags")
        );
        let (_, frames, rest) = parse(&fs::read(temp.file()).unwrap());
        assert_eq!(rest, AUDIO);
        assert_eq!(
            frame_body(&frames, "TIT2"),
            latin1("Song"),
            "the v2 tag wins"
        );
        assert_eq!(frame_body(&frames, "TALB"), latin1("An Album"));
        assert_eq!(frame_body(&frames, "TPE1"), latin1("Someone"));
    }

    #[test]
    fn musicmatch_lyrics3_and_id3v1_all_come_off_together() {
        let temp = Temp::new("musicmatch-stack");
        let trailer = [
            musicmatch_block(),
            lyrics3(&[("LYR", "Some words")]),
            v1_tag("Song", "", 0, 255),
        ]
        .concat();
        fs::write(temp.file(), [v24_file(500), trailer].concat()).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(
            changes.last().unwrap().old.as_deref(),
            Some("ID3v1, Lyrics3, MusicMatch")
        );
        assert_eq!(parse(&fs::read(temp.file()).unwrap()).2, AUDIO);
    }

    #[test]
    fn a_musicmatch_block_with_an_image_stays() {
        let temp = Temp::new("musicmatch-image");
        let mut block = musicmatch_block();
        block[..8].copy_from_slice(b"jpg \xff\x00\x00\x00");
        let new = run(&temp, &[v24_file(500), block.clone()].concat());
        assert_eq!(parse(&new).2, [AUDIO, &block].concat());
    }

    #[test]
    fn a_change_says_when_nothing_had_to_move() {
        let temp = Temp::new("nothing-moved");
        let mut v1 = v1_tag("Song", "", 0, 255);
        v1[93..97].copy_from_slice(b"    ");
        let tagged = run(&temp, &v24_file(500));
        fs::write(temp.file(), [tagged, v1].concat()).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(changes.last().unwrap().new, None);
    }

    #[test]
    fn what_has_no_home_in_the_tag_goes_with_the_block() {
        let temp = Temp::new("lyrics-no-home");
        let block = lyrics3(&[("IMG", "C:\\cover.jpg||||"), ("XYZ", "who knows")]);
        let old = [v24_file(500), block].concat();
        let (_, frames, rest) = parse(&run(&temp, &old));
        assert_eq!(rest, AUDIO);
        assert_eq!(ids(&frames)[..2], ["TIT2", "TXXX"]);
        assert_eq!(frames.len(), 5);
    }

    #[test]
    fn the_full_title_in_lyrics3_beats_the_one_id3v1_cut_short() {
        let temp = Temp::new("lyrics-title");
        let title = "A Title That Runs Well Past Thirty Characters";
        let block = lyrics3(&[("ETT", title)]);
        let old = [
            AUDIO,
            &block,
            &v1_tag("A Title That Runs Well Past Th", "", 0, 255),
        ]
        .concat();
        let (_, frames, rest) = parse(&run(&temp, &old));
        assert_eq!(rest, AUDIO);
        assert_eq!(frame_body(&frames, "TIT2"), latin1(title));
    }

    #[test]
    fn what_we_dont_understand_at_the_end_stays() {
        let temp = Temp::new("end");
        let v1 = v1_tag("Song", "", 0, 255);
        let tag_plus = {
            let mut block = vec![0; 227];
            block[..4].copy_from_slice(b"TAG+");
            block
        };
        let mut chance = v1.clone();
        chance[93..97].copy_from_slice(&[0xff, 0xfb, 0x90, 0x44]);
        let mut ape = v1.clone();
        ape[96..104].copy_from_slice(b"APETAGEX");
        for (name, trailer) in [
            (
                "Lyrics3 v1 with no start",
                [b"wordsLYRICSEND".to_vec(), v1.clone()].concat(),
            ),
            ("TAG+", [tag_plus, v1.clone()].concat()),
            (
                "a Lyrics3 footer with no start",
                [b"000099LYRICS200".to_vec(), v1.clone()].concat(),
            ),
            ("audio that ends in TAG", chance),
            ("an APE footer", ape),
        ] {
            let new = run(&temp, &[v24_file(500), trailer.clone()].concat());
            assert_eq!(parse(&new).2, [AUDIO, &trailer].concat(), "{name}");
        }
    }

    #[test]
    fn id3v1_fills_in_the_album_for_grouping() {
        let temp = Temp::new("v1-identity");
        let mut v1 = v1_tag("Song", "", 7, 255);
        v1[63..68].copy_from_slice(b"Album");
        fs::write(temp.file(), [AUDIO, &v1].concat()).unwrap();
        let identity = Mp3File::open(&temp.file()).unwrap().identity();
        assert_eq!(identity.album, "Album");
        assert_eq!(identity.track, "7");
    }

    #[test]
    fn an_old_tag_becomes_v24_and_reports_it() {
        let temp = Temp::new("upgrade");
        let old = with_audio(tag(
            3,
            0,
            &[
                frame_v23(b"TIT2", 0, &latin1("Song")),
                frame_v23(b"TYER", 0, &latin1("2001")),
                frame_v23(b"TDAT", 0, &latin1("0405")),
                frame_v23(b"TORY", 0, &latin1("1994")),
                frame_v23(b"APIC", 0, &[7; 400]),
            ],
            500,
        ));
        fs::write(temp.file(), &old).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(changes.last().unwrap().name, ID3_VERSION);
        assert_eq!(changes.last().unwrap().old.as_deref(), Some("2.3"));
        assert_eq!(changes.last().unwrap().new.as_deref(), Some("2.4"));

        let new = fs::read(temp.file()).unwrap();
        assert_eq!(new.len(), old.len());
        let (version, frames, rest) = parse(&new);
        assert_eq!(version, 4);
        assert_eq!(rest, AUDIO);
        assert_eq!(ids(&frames)[..4], ["TIT2", "TDRC", "TDOR", "APIC"]);
        assert_eq!(frames[1].2, latin1("2001-05-04"));
        assert_eq!(frames[3].2, [7; 400]);
        assert_eq!(gain_bodies(&frames), GAIN_FRAMES);
    }

    #[test]
    fn an_old_tag_is_upgraded_even_if_its_gain_tags_are_right() {
        let temp = Temp::new("right");
        let frames: Vec<_> = [
            ("REPLAYGAIN_ALBUM_GAIN", "-7.10 dB"),
            ("REPLAYGAIN_ALBUM_PEAK", "1.020000"),
            ("REPLAYGAIN_TRACK_GAIN", "-6.54 dB"),
            ("REPLAYGAIN_TRACK_PEAK", "0.988553"),
        ]
        .iter()
        .map(|(key, value)| frame_v23(b"TXXX", 0, &txxx(key, value)))
        .collect();
        fs::write(temp.file(), with_audio(tag(3, 0, &frames, 100))).unwrap();

        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].name, ID3_VERSION);
        assert_eq!(fs::read(temp.file()).unwrap()[3], 4);

        let again = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(again, []);
    }

    #[test]
    fn a_v22_tag_is_upgraded_too() {
        let temp = Temp::new("v22");
        let mut frame = b"TT2\0\0\x05".to_vec();
        frame.extend_from_slice(&latin1("Song"));
        let new = run(&temp, &with_audio(tag(2, 0, &[frame], 500)));
        let (version, frames, rest) = parse(&new);
        assert_eq!(version, 4);
        assert_eq!(rest, AUDIO);
        assert_eq!(ids(&frames)[0], "TIT2");
    }

    #[test]
    fn right_tags_in_a_current_tag_mean_nothing_is_written() {
        let temp = Temp::new("nothing");
        let first = run(&temp, &v24_file(500));
        let mode = fs::metadata(temp.file()).unwrap().modified().unwrap();
        assert_eq!(
            apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap(),
            []
        );
        assert_eq!(fs::read(temp.file()).unwrap(), first);
        assert_eq!(fs::metadata(temp.file()).unwrap().modified().unwrap(), mode);
    }

    #[test]
    fn a_right_value_with_other_flags_or_encoding_is_left_alone() {
        let temp = Temp::new("flags");
        let frames: Vec<_> = [
            ("REPLAYGAIN_ALBUM_GAIN", "-7.10 dB"),
            ("REPLAYGAIN_ALBUM_PEAK", "1.020000"),
            ("REPLAYGAIN_TRACK_GAIN", "-6.54 dB"),
            ("REPLAYGAIN_TRACK_PEAK", "0.988553"),
        ]
        .iter()
        .map(|(key, value)| {
            let mut body = txxx(key, value);
            body[0] = 3;
            frame_v24(b"TXXX", 0, &body)
        })
        .collect();
        let old = with_audio(tag(4, 0, &frames, 100));
        assert_eq!(run(&temp, &old), old);
    }

    #[test]
    fn a_lower_case_key_becomes_upper_case_without_moving_anything() {
        let temp = Temp::new("case");
        let frames: Vec<_> = [
            ("replaygain_album_gain", "-7.10 dB"),
            ("replaygain_album_peak", "1.020000"),
            ("replaygain_track_gain", "-6.54 dB"),
            ("replaygain_track_peak", "0.988553"),
        ]
        .iter()
        .map(|(key, value)| frame_v24(b"TXXX", 0, &txxx(key, value)))
        .chain([frame_v24(b"APIC", 0, &[7; 5000])])
        .collect();
        let old = with_audio(tag(4, 0, &frames, 100));
        let new = run(&temp, &old);

        let (_, frames, _) = parse(&new);
        assert_eq!(ids(&frames).last(), Some(&"APIC"));
        assert_eq!(gain_bodies(&frames), GAIN_FRAMES);
        assert!(changed_span(&old, &new) < 300);
    }

    #[test]
    fn force_tidy_moves_right_gain_frames_last_and_nothing_else() {
        let temp = Temp::new("force-tidy");
        let picture: Vec<u8> = (0..=255).cycle().take(5000).collect();
        let gains: Vec<Vec<u8>> = [
            ("REPLAYGAIN_ALBUM_GAIN", "-7.10 dB"),
            ("REPLAYGAIN_ALBUM_PEAK", "1.020000"),
            ("REPLAYGAIN_TRACK_GAIN", "-6.54 dB"),
            ("REPLAYGAIN_TRACK_PEAK", "0.988553"),
        ]
        .iter()
        .map(|(key, value)| txxx(key, value))
        .collect();
        let frames: Vec<Vec<u8>> = gains
            .iter()
            .map(|body| frame_v24(b"TXXX", 0, body))
            .chain([frame_v24(b"APIC", 0, &picture)])
            .collect();
        let old = with_audio(tag(4, 0, &frames, 100));
        fs::write(temp.file(), &old).unwrap();
        assert_eq!(plan(&temp.file(), &want(), Tidy::No).unwrap(), []);

        let planned = plan(&temp.file(), &want(), Tidy::InPlace).unwrap();
        assert_eq!(planned.iter().map(|c| c.name).collect::<Vec<_>>(), [LAYOUT]);
        let tidy = Settings {
            force_tidy: true,
            ..Settings::default()
        };
        assert_eq!(
            apply(&temp.file(), &want(), &tidy, &temp.journal()).unwrap(),
            planned
        );
        let new = fs::read(temp.file()).unwrap();
        assert_eq!(new.len(), old.len());
        let (version, parsed, rest) = parse(&new);
        assert_eq!(version, 4);
        assert_eq!(ids(&parsed), ["APIC", "TXXX", "TXXX", "TXXX", "TXXX"]);
        assert_eq!(parsed[0].2, picture);
        let bodies: Vec<_> = parsed[1..].iter().map(|frame| frame.2.clone()).collect();
        assert_eq!(
            bodies, gains,
            "the gain frames are byte for byte as they were"
        );
        assert!(rest.ends_with(AUDIO));
        assert_eq!(plan(&temp.file(), &want(), Tidy::InPlace).unwrap(), []);
    }

    #[test]
    fn once_the_gain_frames_are_last_later_edits_stay_small() {
        let temp = Temp::new("tidied");
        let picture: Vec<u8> = (0..=255).cycle().take(20_000).collect();
        let frames = [
            frame_v24(b"TXXX", 0, &txxx("REPLAYGAIN_TRACK_GAIN", "-12.00 dB")),
            frame_v24(b"APIC", 0, &picture),
        ];
        let old = with_audio(tag(4, 0, &frames, 500));
        let first = run(&temp, &old);
        assert!(
            changed_span(&old, &first) > 20_000,
            "the first edit shifts it"
        );
        let (_, parsed, _) = parse(&first);
        assert_eq!(ids(&parsed)[0], "APIC", "the gain frames are now last");
        assert_eq!(parsed[0].2, picture);

        // One character longer, which would shift the picture again in the old layout.
        let longer = want_with("-10.54", "-7.10");
        apply(&temp.file(), &longer, &Settings::default(), &temp.journal()).unwrap();
        let second = fs::read(temp.file()).unwrap();
        assert_eq!(parse(&second).1[0].2, picture);
        assert!(changed_span(&first, &second) < 300);
    }

    #[test]
    fn stale_tags_are_removed() {
        let temp = Temp::new("stale");
        let old = with_audio(tag(
            4,
            0,
            &[frame_v24(
                b"TXXX",
                0,
                &txxx("REPLAYGAIN_REFERENCE_LOUDNESS", "-18.00 LUFS"),
            )],
            500,
        ));
        let (_, frames, _) = parse(&run(&temp, &old));
        assert_eq!(gain_bodies(&frames), GAIN_FRAMES);
    }

    #[test]
    fn identity_comes_from_the_tag() {
        let temp = Temp::new("identity");
        let data = with_audio(tag(
            4,
            0,
            &[
                frame_v24(b"TALB", 0, &latin1("Album")),
                frame_v24(b"TPOS", 0, &latin1("1/2")),
                frame_v24(b"TRCK", 0, &latin1("3/12")),
                frame_v24(b"TXXX", 0, &txxx("MusicBrainz Album Id", "release")),
                frame_v24(b"TXXX", 0, &txxx("MusicBrainz Release Track Id", "track")),
                frame_v24(b"UFID", 0, b"http://musicbrainz.org\0recording"),
            ],
            8,
        ));
        fs::write(temp.file(), data).unwrap();
        let identity = Mp3File::open(&temp.file()).unwrap().identity();
        assert_eq!(identity.albumid, "release");
        assert_eq!(identity.recordingid, "recording");
        assert_eq!(identity.releasetrackid, "track");
        assert_eq!(identity.album, "Album");
        assert_eq!(identity.disc, "1/2");
        assert_eq!(identity.track, "3/12");
    }

    #[test]
    fn timestamps_are_kept_when_asked() {
        let temp = Temp::new("times");
        let settings = Settings {
            preserve_timestamps: true,
            ..Settings::default()
        };
        let with_v1 = [v24_file(500), v1_tag("Song", "", 0, 255)].concat();
        fs::write(temp.file(), with_v1).unwrap();
        let file = File::options().write(true).open(temp.file()).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        file.set_modified(old).unwrap();
        drop(file);

        apply(&temp.file(), &want(), &settings, &temp.journal()).unwrap();
        assert_eq!(fs::metadata(temp.file()).unwrap().modified().unwrap(), old);
    }

    #[test]
    fn a_crash_at_any_byte_of_an_upgrade_leaves_the_file_whole() {
        let temp = Temp::new("crash");
        let picture: Vec<u8> = (0..=255).cycle().take(1200).collect();
        let old = with_audio(tag(
            3,
            0,
            &[
                frame_v23(b"TYER", 0, &latin1("2001")),
                frame_v23(b"TDAT", 0, &latin1("0405")),
                frame_v23(b"APIC", 0, &picture),
            ],
            500,
        ));
        let new = run(&temp, &old);
        let range = changed_range(&old, &new);
        assert!(range.len() > 1000);

        for written in 0..range.len() {
            let mut damaged = old.clone();
            let cut = range.start + written;
            damaged[range.start..cut].copy_from_slice(&new[range.start..cut]);
            let journal = temp.journal();
            fs::write(temp.file(), &old).unwrap();
            journal
                .record(
                    &temp.file(),
                    range.start as u64,
                    &old[range.clone()],
                    &new[range.clone()],
                )
                .unwrap();
            fs::write(temp.file(), &damaged).unwrap();
            journal.recover().unwrap();
            assert!(
                fs::read(temp.file()).unwrap() == old,
                "cut at byte {written}"
            );
        }
    }

    #[test]
    fn a_crash_with_sectors_landing_out_of_order_leaves_the_file_whole() {
        let temp = Temp::new("sectors");
        let picture: Vec<u8> = (0..=255).cycle().take(9000).collect();
        let old = with_audio(tag(
            3,
            0,
            &[
                frame_v23(b"TYER", 0, &latin1("2001")),
                frame_v23(b"TDAT", 0, &latin1("0405")),
                frame_v23(b"APIC", 0, &picture),
            ],
            500,
        ));
        let new = run(&temp, &old);
        let range = changed_range(&old, &new);

        let mut state = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..300 {
            let mut damaged = old.clone();
            for (sector, landed) in damaged[range.clone()]
                .chunks_mut(512)
                .zip(new[range.clone()].chunks(512))
            {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                if state & 1 == 0 {
                    sector.copy_from_slice(landed);
                }
            }
            let journal = temp.journal();
            fs::write(temp.file(), &old).unwrap();
            journal
                .record(
                    &temp.file(),
                    range.start as u64,
                    &old[range.clone()],
                    &new[range.clone()],
                )
                .unwrap();
            fs::write(temp.file(), &damaged).unwrap();
            journal.recover().unwrap();
            assert!(fs::read(temp.file()).unwrap() == old);
        }
    }

    #[test]
    fn files_we_cannot_trust_are_refused_and_left_alone() {
        let temp = Temp::new("refuse");
        let truncated = {
            let mut data = v24_file(500);
            data.truncate(40);
            data
        };
        let chapters = with_audio(tag(3, 0, &[frame_v23(b"CHAP", 0, &[0; 20])], 500));
        for (name, data) in [
            ("not audio", b"OggS and something else".to_vec()),
            ("empty", Vec::new()),
            ("one byte", vec![0xff]),
            ("video still", vec![0, 0, 1, 0xba, 0x44, 0]),
            ("just the start of a tag", b"ID3\x04".to_vec()),
            ("truncated", truncated),
            ("can't be upgraded", chapters),
        ] {
            fs::write(temp.file(), &data).unwrap();
            let result = apply(&temp.file(), &want(), &Settings::default(), &temp.journal());
            assert!(matches!(result, Err(TagError::Invalid(_))), "{name}");
            assert_eq!(fs::read(temp.file()).unwrap(), data, "{name}");
        }
    }

    fn refused(journal: &Journal, path: &Path) {
        journal.guard(path, Arc::new(|_: &Path| Err("no".to_string())));
    }

    #[test]
    fn the_older_forms_of_gain_come_off() {
        let temp = Temp::new("old-gain");
        let rva2 = |name: &str| [name.as_bytes(), b"\0\x01\x00\x00\x00"].concat();
        let data = with_audio(tag(
            4,
            0,
            &[
                frame_v24(b"RGAD", 0, &[0; 8]),
                frame_v24(b"RVA2", 0, &rva2("track")),
                frame_v24(b"RVA2", 0, &rva2("Album")),
                frame_v24(b"RVA2", 0, &rva2("mine")),
                frame_v24(b"TXXX", 0, &txxx("MP3GAIN_UNDO", "+003,+003,N")),
                frame_v24(b"TXXX", 0, &txxx("REPLAYGAIN_ALGORITHM", "ITU-R BS.1770")),
                frame_v24(b"TXXX", 0, &txxx("replaygain_track_minmax", "100,200")),
            ],
            4000,
        ));
        fs::write(temp.file(), &data).unwrap();
        let journal = temp.journal();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &journal).unwrap();
        let old = changes.iter().find(|change| change.name == OLD_GAIN_FRAMES);
        assert_eq!(old.unwrap().old.as_deref(), Some("RGAD, RVA2, RVA2"));

        let (_, frames, _) = parse(&fs::read(temp.file()).unwrap());
        assert!(!frames.iter().any(|frame| frame.0 == "RGAD"));
        let volumes: Vec<_> = frames.iter().filter(|frame| frame.0 == "RVA2").collect();
        assert_eq!(volumes.len(), 1, "someone's own volume setting stays");
        assert!(volumes[0].2.starts_with(b"mine\0"));
        let text: Vec<_> = frames
            .iter()
            .map(|frame| String::from_utf8_lossy(&frame.2).into_owned())
            .collect();
        assert!(text.iter().any(|body| body.contains("MP3GAIN_UNDO")));
        assert!(!text.iter().any(|body| body.contains("ALGORITHM")));
        assert!(!text.iter().any(|body| body.contains("minmax")));

        assert_eq!(
            apply(&temp.file(), &want(), &Settings::default(), &journal).unwrap(),
            []
        );
    }

    #[test]
    fn tags_and_the_old_tags_after_the_audio_are_one_edit() {
        let temp = Temp::new("one-edit");
        let frames = [frame_v23(b"TIT2", 0, &latin1("Song"))];
        let tail = v1_tag("Song", "A comment", 3, 17);
        let data = [with_audio(tag(3, 0, &frames, 4000)), tail].concat();
        fs::write(temp.file(), &data).unwrap();
        let journal = temp.journal();
        refused(&journal, &temp.file());
        apply(&temp.file(), &want(), &Settings::default(), &journal).unwrap();

        let held = fs::read_dir(temp.0.join("journal"))
            .unwrap()
            .filter(|item| {
                item.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|kind| kind == "undo")
            })
            .count();
        assert_eq!(held, 1, "a crash has to undo both or neither");
        assert!(fs::read(temp.file()).unwrap().len() < data.len());
        assert_eq!(journal.prove(&temp.file()).unwrap().as_deref(), Some("no"));
        assert_eq!(fs::read(temp.file()).unwrap(), data);
    }

    /// The song with a second name beside it, and settings that do `hard_links` with them.
    fn linked(temp: &Temp, data: &[u8], links: crate::settings::HardLinks) -> (PathBuf, Settings) {
        fs::write(temp.file(), data).unwrap();
        let other = temp.0.join("other name.mp3");
        fs::hard_link(temp.file(), &other).unwrap();
        let settings = Settings {
            hard_links: links,
            ..Settings::default()
        };
        (other, settings)
    }

    fn inode(path: &Path) -> u64 {
        use std::os::unix::fs::MetadataExt;
        fs::metadata(path).unwrap().ino()
    }

    /// Nothing but the song, its other name and the journal, which holds no entry.
    fn nothing_left_behind(temp: &Temp, journal: &Journal) {
        assert_eq!(fs::read_dir(&temp.0).unwrap().count(), 3);
        assert_eq!(journal.entries().unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn a_read_only_file_is_left_alone_however_it_would_be_written() {
        use crate::settings::HardLinks;
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root can write a read-only file");
            return;
        }
        // In place, as a new copy, and with other names kept as one file or split from it.
        let cases = [
            (500, None),
            (10, None),
            (10, Some(HardLinks::Keep)),
            (10, Some(HardLinks::Split)),
        ];
        for (padding, links) in cases {
            let temp = Temp::new(&format!("read-only-{padding}-{links:?}"));
            let old = v24_file(padding);
            let settings = match links {
                Some(links) => linked(&temp, &old, links).1,
                None => {
                    fs::write(temp.file(), &old).unwrap();
                    Settings::default()
                }
            };
            fs::set_permissions(temp.file(), fs::Permissions::from_mode(0o444)).unwrap();
            let before = inode(&temp.file());
            let journal = temp.journal();
            let error =
                super::super::apply(&temp.file(), &want(), &settings, &journal).unwrap_err();
            assert_eq!(
                error.to_string(),
                super::super::READ_ONLY,
                "{padding} {links:?}"
            );
            assert_eq!(fs::read(temp.file()).unwrap(), old);
            assert_eq!(inode(&temp.file()), before);
            let names = 2 + usize::from(links.is_some());
            assert_eq!(
                fs::read_dir(&temp.0).unwrap().count(),
                names,
                "nothing new beside it"
            );
            assert_eq!(journal.entries().unwrap(), Vec::<PathBuf>::new());
        }
    }

    #[test]
    fn a_file_with_other_names_is_refused_unless_hard_links_says() {
        use crate::settings::HardLinks;
        let temp = Temp::new("links-leave");
        let old = v24_file(500);
        let (other, settings) = linked(&temp, &old, HardLinks::Leave);
        let journal = temp.journal();
        let error = super::super::apply(&temp.file(), &want(), &settings, &journal).unwrap_err();
        assert_eq!(
            error.to_string(),
            "it has 2 names (hard links) now, and hard_links leaves those alone"
        );
        assert_eq!(fs::read(temp.file()).unwrap(), old);
        assert_eq!(inode(&temp.file()), inode(&other));
        nothing_left_behind(&temp, &journal);
    }

    #[test]
    fn keep_writes_even_a_file_with_no_room_in_place_so_every_name_sees_it() {
        use crate::settings::HardLinks;
        for padding in [500, 10] {
            let temp = Temp::new(&format!("links-keep-{padding}"));
            let old = v24_file(padding);
            let (other, settings) = linked(&temp, &old, HardLinks::Keep);
            let before = inode(&temp.file());
            let journal = temp.journal();
            super::super::apply(&temp.file(), &want(), &settings, &journal).unwrap();

            let new = fs::read(temp.file()).unwrap();
            assert_ne!(new, old);
            assert_eq!(fs::read(&other).unwrap(), new, "the other name sees it too");
            assert_eq!((inode(&temp.file()), inode(&other)), (before, before));
            let (_, frames, rest) = parse(&new);
            assert_eq!(rest, AUDIO);
            assert_eq!(gain_bodies(&frames), GAIN_FRAMES);
            nothing_left_behind(&temp, &journal);
        }
    }

    #[test]
    fn keep_puts_a_file_back_in_place_when_its_proof_fails() {
        use crate::settings::HardLinks;
        let temp = Temp::new("links-keep-proof");
        let old = v24_file(10);
        let (other, settings) = linked(&temp, &old, HardLinks::Keep);
        let journal = temp.journal();
        journal.guard(&temp.file(), Arc::new(|_: &Path| Err("no".to_string())));
        super::super::apply(&temp.file(), &want(), &settings, &journal).unwrap();
        assert_eq!(journal.prove(&temp.file()).unwrap().as_deref(), Some("no"));
        assert_eq!(fs::read(temp.file()).unwrap(), old);
        assert_eq!(fs::read(&other).unwrap(), old);
        assert_eq!(inode(&temp.file()), inode(&other));
        nothing_left_behind(&temp, &journal);
    }

    #[test]
    fn split_gives_the_name_a_file_of_its_own_and_the_others_keep_the_old_one() {
        use crate::settings::HardLinks;
        // Room to edit in place, which split doesn't, and no room, which needs a copy anyway.
        for padding in [500, 10] {
            let temp = Temp::new(&format!("links-split-{padding}"));
            let old = v24_file(padding);
            let (other, settings) = linked(&temp, &old, HardLinks::Split);
            let before = inode(&temp.file());
            let journal = temp.journal();
            super::super::apply(&temp.file(), &want(), &settings, &journal).unwrap();

            assert_eq!(
                fs::read(&other).unwrap(),
                old,
                "the other name is untouched"
            );
            assert_eq!(inode(&other), before);
            assert_ne!(inode(&temp.file()), before);
            let (_, frames, rest) = parse(&fs::read(temp.file()).unwrap());
            assert_eq!(rest, AUDIO);
            assert_eq!(gain_bodies(&frames), GAIN_FRAMES);
            nothing_left_behind(&temp, &journal);
        }
    }

    #[test]
    fn split_leaves_both_names_as_they_were_when_the_copy_fails_its_proof() {
        use crate::settings::HardLinks;
        let temp = Temp::new("links-split-proof");
        let old = v24_file(500);
        let (other, settings) = linked(&temp, &old, HardLinks::Split);
        let before = inode(&temp.file());
        let journal = temp.journal();
        journal.guard(&temp.file(), Arc::new(|_: &Path| Err("no".to_string())));
        let error = super::super::apply(&temp.file(), &want(), &settings, &journal).unwrap_err();
        assert!(matches!(error, TagError::Unproven(_)), "{error}");
        assert_eq!(fs::read(temp.file()).unwrap(), old);
        assert_eq!((inode(&temp.file()), inode(&other)), (before, before));
        nothing_left_behind(&temp, &journal);
    }

    #[test]
    fn split_copies_nothing_when_nothing_would_change() {
        use crate::settings::HardLinks;
        let temp = Temp::new("links-split-nothing");
        let (other, mut settings) = linked(&temp, &v24_file(500), HardLinks::Keep);
        let journal = temp.journal();
        super::super::apply(&temp.file(), &want(), &settings, &journal).unwrap();
        settings.hard_links = HardLinks::Split;
        let changes = super::super::apply(&temp.file(), &want(), &settings, &journal).unwrap();
        assert_eq!(changes, []);
        assert_eq!(inode(&temp.file()), inode(&other), "still one file");
        nothing_left_behind(&temp, &journal);
    }
}
