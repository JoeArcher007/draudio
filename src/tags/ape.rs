//! WavPack, Monkey's Audio, Musepack and TAK. All of them end in an APEv2 tag, so the audio is
//! never touched, and only the tag's tail usually changes.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use super::trailer::{self, Trailer};
use super::{
    Change, Entry, LAYOUT, Stored, TagError, Tidy, changed_range, diff, edited, gains_last,
    keeping_times, layout,
};
use crate::grouping::{Identity, or_else};
use crate::journal::{Edit, Journal};
use crate::settings::Settings;
use crate::values::{RG_TAGS, Wanted};

const PREAMBLE: &[u8; 8] = b"APETAGEX";
const FRAME_LEN: u64 = 32; // the header, and the footer
const VERSION_1: u32 = 1000;
const VERSION_2: u32 = 2000;
const HAS_HEADER: u32 = 1 << 31;
const IS_HEADER: u32 = 1 << 29;
const TYPE_MASK: u32 = 0b110; // what an item's value is
const TEXT: u32 = 0;
const BINARY: u32 = 0b010;

/// One item, as its bytes in the tag.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item(Vec<u8>);

impl Item {
    fn new(key: &str, value: &str) -> Item {
        let mut bytes = (value.len() as u32).to_le_bytes().to_vec();
        bytes.extend_from_slice(&TEXT.to_le_bytes());
        bytes.extend_from_slice(key.as_bytes());
        bytes.push(0);
        bytes.extend_from_slice(value.as_bytes());
        Item(bytes)
    }

    fn flags(&self) -> u32 {
        u32::from_le_bytes(self.0[4..8].try_into().unwrap())
    }

    fn key_bytes(&self) -> &[u8] {
        let rest = &self.0[8..];
        &rest[..rest.iter().position(|&b| b == 0).unwrap_or(rest.len())]
    }

    fn value(&self) -> &[u8] {
        &self.0[8 + self.key_bytes().len() + 1..]
    }

    fn name(&self) -> String {
        String::from_utf8_lossy(self.key_bytes()).into_owned()
    }

    fn text(&self) -> Option<String> {
        (self.flags() & TYPE_MASK == TEXT)
            .then(|| String::from_utf8_lossy(self.value()).replace('\0', "; "))
    }
}

impl Entry for Item {
    fn key(&self) -> Option<String> {
        Some(self.name())
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

/// The items in a tag's body, or None if they don't add up.
fn parse_items(mut body: &[u8], count: u32) -> Option<Vec<Item>> {
    let mut items = Vec::new();
    for _ in 0..count {
        let value_len = u32::from_le_bytes(body.get(..4)?.try_into().ok()?) as usize;
        let key_len = body.get(8..)?.iter().position(|&b| b == 0)?;
        let len = (8 + key_len + 1).checked_add(value_len)?;
        items.push(Item(body.get(..len)?.to_vec()));
        body = &body[len..];
    }
    Some(items)
}

fn frame(size: u32, count: u32, flags: u32) -> [u8; FRAME_LEN as usize] {
    let mut out = [0; FRAME_LEN as usize];
    out[..8].copy_from_slice(PREAMBLE);
    out[8..12].copy_from_slice(&VERSION_2.to_le_bytes());
    out[12..16].copy_from_slice(&size.to_le_bytes());
    out[16..20].copy_from_slice(&count.to_le_bytes());
    out[20..24].copy_from_slice(&flags.to_le_bytes());
    out
}

/// A whole tag, with a header, which APEv2 lets readers find from the front.
fn render(items: &[Item]) -> Vec<u8> {
    let body: Vec<u8> = items.iter().flat_map(|item| item.0.clone()).collect();
    let size = (body.len() as u64 + FRAME_LEN) as u32;
    let count = items.len() as u32;
    let mut out = frame(size, count, HAS_HEADER | IS_HEADER).to_vec();
    out.extend_from_slice(&body);
    out.extend_from_slice(&frame(size, count, HAS_HEADER));
    out
}

pub struct ApeFile {
    path: PathBuf,
    items: Vec<Item>,
    /// Where the tag starts, which is the end of the audio if there's no tag yet.
    tag_start: u64,
    old_version: u32,
    trailer: Option<Trailer>,
    file_len: u64,
}

fn invalid(path: &Path, message: &str) -> TagError {
    TagError::Invalid(format!("{}: {message}", crate::text::shown(path)))
}

/// The text items of a file's APEv2 tag, each as its key and its value as stored: UTF-8, with a
/// zero byte between values if there's more than one. What only an old ID3v1 tag after it holds is
/// among them, as a write would move it in.
pub fn text_items(path: &Path) -> Result<Vec<(String, Vec<u8>)>, TagError> {
    let ape = ApeFile::open(path)?;
    Ok(ape
        .items
        .iter()
        .filter(|item| item.flags() & TYPE_MASK == TEXT)
        .map(|item| (item.name(), item.value().to_vec()))
        .collect())
}

/// The binary items of a file's APEv2 tag, each as its key and its value as stored. Cover art is
/// a file name, a zero byte, and the picture.
pub fn binary_items(path: &Path) -> Result<Vec<(String, Vec<u8>)>, TagError> {
    let ape = ApeFile::open(path)?;
    Ok(ape
        .items
        .iter()
        .filter(|item| item.flags() & TYPE_MASK == BINARY)
        .map(|item| (item.name(), item.value().to_vec()))
        .collect())
}

/// A file these formats can hold a tag on, by the marker its audio starts with.
fn is_known(data: &[u8]) -> bool {
    matches!(
        data.get(..4),
        Some(b"wvpk" | b"MAC " | b"MPCK" | b"tBaK" | b"ID3\x03" | b"ID3\x04")
    ) || data.starts_with(b"MP+")
}

/// (version, size, count, flags) of a header or footer.
fn read_frame(bytes: &[u8; FRAME_LEN as usize]) -> Option<(u32, u32, u32, u32)> {
    let word = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    (&bytes[..8] == PREAMBLE).then(|| (word(8), word(12), word(16), word(20)))
}

impl ApeFile {
    pub fn open(path: &Path) -> Result<ApeFile, TagError> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut start = [0; 4];
        if file.read(&mut start)? < start.len() || !is_known(&start) {
            return Err(invalid(
                path,
                "not a WavPack, Monkey's Audio, Musepack or TAK file",
            ));
        }

        // Whatever comes last goes first: any old tag, then the APE tag before it.
        let mut trailer = trailer::find(&file, file_len, 0)?;
        let trailer_len = trailer.as_ref().map_or(0, |trailer| trailer.len);
        let end = file_len - trailer_len;

        let mut footer = [0; FRAME_LEN as usize];
        let found = end >= FRAME_LEN
            && file.read_exact_at(&mut footer, end - FRAME_LEN).is_ok()
            && &footer[..8] == PREAMBLE;
        let mut ape = ApeFile {
            path: path.to_path_buf(),
            items: Vec::new(),
            tag_start: end,
            old_version: VERSION_2,
            trailer: None,
            file_len,
        };
        if found {
            let damaged = || invalid(path, "damaged APE tag");
            let (version, size, count, flags) = read_frame(&footer).ok_or_else(damaged)?;
            if version != VERSION_1 && version != VERSION_2 {
                return Err(invalid(path, "unknown APE tag version"));
            }
            let size = u64::from(size);
            let header = if flags & HAS_HEADER != 0 {
                FRAME_LEN
            } else {
                0
            };
            let total = size + header;
            if size < FRAME_LEN || total > end {
                return Err(damaged());
            }
            let mut body = vec![0; (size - FRAME_LEN) as usize];
            file.seek(SeekFrom::Start(end - size))?;
            file.read_exact(&mut body)?;
            ape.items = parse_items(&body, count).ok_or_else(damaged)?;
            ape.tag_start = end - total;
            ape.old_version = version;
            if version == VERSION_1 {
                ape.upgrade_items();
            }
        }
        if let Some(trailer) = &mut trailer {
            ape.take_in(trailer);
        }
        ape.trailer = trailer;
        Ok(ape)
    }

    /// APEv1 text had no set encoding. v2's is UTF-8.
    fn upgrade_items(&mut self) {
        for item in &mut self.items {
            let key = item.name();
            if let Some(text) = super::id3::old_tag_text(item.value()) {
                *item = Item::new(&key, &text);
            }
        }
    }

    fn take_in(&mut self, trailer: &mut Trailer) {
        let mut moved = false;
        let mut add = |items: &mut Vec<Item>, key: &str, value: &str| {
            let held = items
                .iter()
                .any(|item| item.name().eq_ignore_ascii_case(key));
            if !value.is_empty() && !held {
                items.push(Item::new(key, value));
                moved = true;
            }
        };
        for block in &trailer.blocks {
            for (key, value) in block.ape_fields() {
                add(&mut self.items, key, value);
            }
        }
        if let Some(v1) = &trailer.v1 {
            for (key, value) in v1.ape_fields() {
                add(&mut self.items, key, &value);
            }
        }
        trailer.moved = moved;
    }

    fn field(&self, name: &str) -> String {
        self.items
            .iter()
            .find(|item| item.name().eq_ignore_ascii_case(name))
            .and_then(Item::text)
            .unwrap_or_default()
    }

    pub fn identity(&self) -> Identity {
        Identity {
            path: self.path.clone(),
            albumid: self.field("MUSICBRAINZ_ALBUMID"),
            recordingid: self.field("MUSICBRAINZ_TRACKID"),
            releasetrackid: self.field("MUSICBRAINZ_RELEASETRACKID"),
            album: self.field("Album"),
            artist: or_else(self.field("Album Artist"), || self.field("Artist")),
            disc: self.field("Disc"),
            discs: String::new(),
            track: self.field("Track"),
        }
    }

    /// Every gain tag in the file, in any letter case.
    pub fn stored(&self) -> Vec<Stored> {
        self.items
            .iter()
            .filter_map(|item| {
                let key = item.name();
                RG_TAGS
                    .iter()
                    .any(|name| key.eq_ignore_ascii_case(name))
                    .then(|| {
                        Some(Stored {
                            key,
                            value: item.text()?,
                        })
                    })?
            })
            .collect()
    }

    /// Everything this file needs: new gain tags, a newer tag, and old tags gone.
    fn planned(&self, want: &Wanted, tidy: Tidy) -> Vec<Change> {
        let mut changes = diff(&self.stored(), want, false);
        if self.old_version != VERSION_2 {
            changes.push(Change {
                name: "ape_version",
                old: Some("1.0".to_string()),
                new: Some("2.0".to_string()),
            });
        }
        changes.extend(self.trailer.as_ref().map(Trailer::change));
        if tidy.wanted() && !gains_last(&self.items) {
            changes.push(layout("gain tags before others", "gain tags last"));
        }
        changes
    }

    fn audio_len(&self) -> u64 {
        self.tag_start
    }

    /// Swap in the new tag. Everything before the first byte that changes stays put, and the
    /// file ends where the new tag does, so that old tags after it go at the same moment.
    fn write(&self, items: &[Item], journal: &Journal) -> Result<(), TagError> {
        let new = render(items);
        let mut old = vec![0; (self.file_len - self.tag_start) as usize];
        File::open(&self.path)?.read_exact_at(&mut old, self.tag_start)?;

        if new.len() == old.len() {
            let range = changed_range(&old, &new);
            if !range.is_empty() {
                journal.replace(
                    &self.path,
                    self.tag_start + range.start as u64,
                    &old[range.clone()],
                    &new[range],
                )?;
            }
            return Ok(());
        }
        // The header's counts are at the front and the changes are at the back, so what's
        // between them can stay. Without an old header, all of it is new.
        let frame_len = FRAME_LEN as usize;
        let edits = if old.starts_with(PREAMBLE) {
            let same = old[frame_len..]
                .iter()
                .zip(&new[frame_len..])
                .take_while(|(a, b)| a == b)
                .count();
            let tail = frame_len + same;
            vec![
                Edit {
                    offset: self.tag_start,
                    old: &old[..frame_len],
                    new: &new[..frame_len],
                },
                Edit {
                    offset: self.tag_start + tail as u64,
                    old: &old[tail..],
                    new: &new[tail..],
                },
            ]
        } else {
            vec![Edit {
                offset: self.tag_start,
                old: &old,
                new: &new,
            }]
        };
        journal.replace_tail(&self.path, &edits)?;
        Ok(())
    }
}

/// What `apply` would change, without writing anything.
pub fn plan(path: &Path, want: &Wanted, tidy: Tidy) -> Result<Vec<Change>, TagError> {
    Ok(ApeFile::open(path)?.planned(want, tidy))
}

/// Bring a file's gain tags in line with `want`, upgrade an APEv1 tag, take off old tags after
/// the audio, and verify the result. Returns what changed, and doesn't open the file for writing
/// at all if that's nothing.
pub fn apply(
    path: &Path,
    want: &Wanted,
    settings: &Settings,
    journal: &Journal,
) -> Result<Vec<Change>, TagError> {
    let file = ApeFile::open(path)?;
    let planned = file.planned(want, Tidy::of(settings));
    if planned.is_empty() {
        return Ok(planned);
    }
    let tidy = planned.iter().any(|change| change.name == LAYOUT);
    let changes = diff(&file.stored(), want, false);
    let items = edited(&file.items, &changes, tidy, Item::new);
    keeping_times(path, settings, || file.write(&items, journal))?;

    let written = ApeFile::open(path)?;
    let left = diff(&written.stored(), want, false);
    if !left.is_empty() {
        let names: Vec<_> = left.iter().map(|change| change.name).collect();
        return Err(TagError::Unverified(names.join(", ")));
    }
    if written.items != items {
        return Err(TagError::Unverified("the other tags".to_string()));
    }
    if written.audio_len() != file.audio_len() {
        return Err(TagError::Unverified("the audio's length".to_string()));
    }
    Ok(planned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rsgain::{AlbumScans, Measurement, Scan};
    use crate::values::wanted_tags;
    use std::fs;

    const AUDIO: &[u8] = b"wvpkpretend these are audio blocks";

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("draudio-ape-{}-{name}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("song.wv")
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

    fn want() -> Wanted {
        let measurement = |gain: &str, peak: &str| Measurement {
            gain: gain.to_string(),
            peak: peak.to_string(),
        };
        let scans = AlbumScans {
            replaygain: Some(Scan {
                tracks: vec![measurement("-6.54", "0.988553")],
                album: Some(measurement("-7.10", "1.020000")),
            }),
            r128: None,
        };
        wanted_tags(&Settings::default(), &scans, 0, false, false).unwrap()
    }

    fn tag_of(pairs: &[(&str, &str)]) -> Vec<u8> {
        let items: Vec<_> = pairs.iter().map(|(k, v)| Item::new(k, v)).collect();
        render(&items)
    }

    fn run(temp: &Temp, data: &[u8]) -> Vec<u8> {
        fs::write(temp.file(), data).unwrap();
        apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        fs::read(temp.file()).unwrap()
    }

    fn v1(title: &str) -> Vec<u8> {
        let mut tag = vec![0; 128];
        tag[..3].copy_from_slice(b"TAG");
        tag[3..3 + title.len()].copy_from_slice(title.as_bytes());
        tag[93..97].copy_from_slice(b"1999");
        tag[127] = 255;
        tag
    }

    const RIGHT: [(&str, &str); 4] = [
        ("REPLAYGAIN_ALBUM_GAIN", "-7.10 dB"),
        ("REPLAYGAIN_ALBUM_PEAK", "1.020000"),
        ("REPLAYGAIN_TRACK_GAIN", "-6.54 dB"),
        ("REPLAYGAIN_TRACK_PEAK", "0.988553"),
    ];

    #[test]
    fn a_new_tag_goes_after_the_audio() {
        let temp = Temp::new("new");
        let new = run(&temp, AUDIO);
        assert!(new.starts_with(AUDIO));
        assert_eq!(new[AUDIO.len()..], tag_of(&RIGHT));
    }

    #[test]
    fn right_tags_mean_nothing_is_written() {
        let temp = Temp::new("nothing");
        let data = [AUDIO, &tag_of(&RIGHT)].concat();
        fs::write(temp.file(), &data).unwrap();
        assert_eq!(
            apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap(),
            []
        );
        assert_eq!(fs::read(temp.file()).unwrap(), data);
    }

    #[test]
    fn other_items_keep_their_place_and_bytes() {
        let temp = Temp::new("others");
        let cover = {
            let mut bytes = 6u32.to_le_bytes().to_vec();
            bytes.extend_from_slice(&2u32.to_le_bytes());
            bytes.extend_from_slice(b"Cover Art (Front)\0\xff\xd8\xff\xe0\x00\x10");
            bytes
        };
        let items = vec![Item::new("Title", "Song"), Item(cover.clone())];
        let new = run(&temp, &[AUDIO, &render(&items)].concat());
        let tag = ApeFile::open(&temp.file()).unwrap();
        assert_eq!(tag.items[0], items[0]);
        assert_eq!(tag.items[1].0, cover);
        assert_eq!(tag.items.len(), 6);
        assert!(new.starts_with(AUDIO));
    }

    #[test]
    fn force_tidy_moves_right_gain_items_last_and_nothing_else() {
        let temp = Temp::new("force-tidy");
        let mut pairs = RIGHT.to_vec();
        pairs.push(("Title", "Song"));
        let data = [AUDIO, &tag_of(&pairs)].concat();
        fs::write(temp.file(), &data).unwrap();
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
        let mut tidied = vec![("Title", "Song")];
        tidied.extend(RIGHT);
        assert_eq!(
            fs::read(temp.file()).unwrap(),
            [AUDIO, &tag_of(&tidied)].concat()
        );
        assert_eq!(plan(&temp.file(), &want(), Tidy::InPlace).unwrap(), []);
    }

    #[test]
    fn a_lower_case_key_becomes_upper_case_in_place() {
        let temp = Temp::new("case");
        let mut pairs = RIGHT.to_vec();
        pairs[0].0 = "replaygain_album_gain";
        let old = [AUDIO, &tag_of(&pairs)].concat();
        let new = run(&temp, &old);
        assert_eq!(new.len(), old.len());
        assert_eq!(ApeFile::open(&temp.file()).unwrap().stored().len(), 4);
    }

    #[test]
    fn a_tag_without_a_header_gets_one() {
        let temp = Temp::new("no-header");
        let items = [Item::new("Title", "Song")];
        let mut tag = items[0].0.clone();
        let size = tag.len() as u32 + 32;
        tag.extend_from_slice(&frame(size, 1, 0));
        let new = run(&temp, &[AUDIO, &tag].concat());
        assert_eq!(&new[AUDIO.len()..AUDIO.len() + 8], PREAMBLE);
        assert_eq!(ApeFile::open(&temp.file()).unwrap().field("Title"), "Song");
    }

    #[test]
    fn an_id3v1_tag_after_the_tag_comes_off_and_moves_in() {
        let temp = Temp::new("v1");
        let old = [AUDIO, &tag_of(&[("Artist", "Someone")]), &v1("Song")].concat();
        fs::write(temp.file(), &old).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(changes.last().unwrap().old.as_deref(), Some("ID3v1"));
        let new = fs::read(temp.file()).unwrap();
        assert_ne!(&new[new.len() - 128..new.len() - 125], b"TAG");
        let tag = ApeFile::open(&temp.file()).unwrap();
        assert_eq!(tag.field("Title"), "Song");
        assert_eq!(tag.field("Artist"), "Someone");
        assert_eq!(tag.field("Year"), "1999");
        assert!(new.starts_with(AUDIO));
    }

    #[test]
    fn apev1_becomes_apev2_with_utf8_text() {
        let temp = Temp::new("v1-ape");
        let mut item = 6u32.to_le_bytes().to_vec();
        item.extend_from_slice(&0u32.to_le_bytes());
        item.extend_from_slice(b"Title\0Bj\xf6rk\0");
        let size = item.len() as u32 + 32;
        let mut footer = frame(size, 1, 0);
        footer[8..12].copy_from_slice(&VERSION_1.to_le_bytes());
        let data = [AUDIO, &item, &footer].concat();
        fs::write(temp.file(), &data).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(changes.last().unwrap().name, "ape_version");
        let tag = ApeFile::open(&temp.file()).unwrap();
        assert_eq!(tag.old_version, VERSION_2);
        assert_eq!(tag.field("Title"), "Björk");
    }

    #[test]
    fn identity_comes_from_the_tag() {
        let temp = Temp::new("identity");
        let tag = tag_of(&[
            ("album", "Album"),
            ("Track", "3/12"),
            ("Disc", "2"),
            ("MUSICBRAINZ_ALBUMID", "release"),
            ("MUSICBRAINZ_TRACKID", "recording"),
            ("MUSICBRAINZ_RELEASETRACKID", "track"),
        ]);
        fs::write(temp.file(), [AUDIO, &tag].concat()).unwrap();
        let identity = ApeFile::open(&temp.file()).unwrap().identity();
        assert_eq!(identity.albumid, "release");
        assert_eq!(identity.recordingid, "recording");
        assert_eq!(identity.releasetrackid, "track");
        assert_eq!(identity.album, "Album");
        assert_eq!(identity.track, "3/12");
        assert_eq!(identity.disc, "2");
    }

    #[test]
    fn the_other_formats_are_known_by_their_start() {
        let temp = Temp::new("formats");
        for start in [&b"MAC \0"[..], b"MPCK\0", b"MP+\x07\0", b"tBaK\0"] {
            let new = run(&temp, start);
            assert!(new.starts_with(start));
            assert_eq!(ApeFile::open(&temp.file()).unwrap().stored().len(), 4);
        }
    }

    #[test]
    fn a_crash_at_any_point_of_a_growing_tag_leaves_the_file_whole() {
        let temp = Temp::new("crash");
        let old = [AUDIO, &tag_of(&[("Title", "Song")])].concat();
        let new = run(&temp, &old);
        let start = AUDIO.len();
        let tail = start + 32 + Item::new("Title", "Song").0.len();
        let edits = [
            Edit {
                offset: start as u64,
                old: &old[start..start + 32],
                new: &new[start..start + 32],
            },
            Edit {
                offset: tail as u64,
                old: &old[tail..],
                new: &new[tail..],
            },
        ];
        for cut in (tail..new.len()).step_by(7) {
            let journal = temp.journal();
            fs::write(temp.file(), &old).unwrap();
            journal
                .record_all(&temp.file(), &edits, old.len() as u64, new.len() as u64)
                .unwrap();
            fs::write(temp.file(), &new[..cut]).unwrap();
            journal.recover().unwrap();
            assert!(fs::read(temp.file()).unwrap() == old, "cut at {cut}");
        }
    }

    #[test]
    fn files_we_cannot_trust_are_refused_and_left_alone() {
        let temp = Temp::new("refuse");
        let mut short = [AUDIO, &tag_of(&[("Title", "Song")])].concat();
        let at = short.len() - 32 + 16; // the footer's count
        short[at] = 200;
        let mut huge = [AUDIO, &tag_of(&[("Title", "Song")])].concat();
        let at = huge.len() - 32 + 12; // the footer's size
        huge[at + 3] = 0x7f;
        let mut newer = [AUDIO, &tag_of(&[("Title", "Song")])].concat();
        let at = newer.len() - 32 + 8;
        newer[at + 2] = 9;
        for (name, data) in [
            ("not audio", b"OggS and something else".to_vec()),
            ("empty", Vec::new()),
            ("too many items", short),
            ("too big", huge),
            ("newer version", newer),
        ] {
            fs::write(temp.file(), &data).unwrap();
            let result = apply(&temp.file(), &want(), &Settings::default(), &temp.journal());
            assert!(matches!(result, Err(TagError::Invalid(_))), "{name}");
            assert_eq!(fs::read(temp.file()).unwrap(), data, "{name}");
        }
    }
}
