//! WAV and AIFF. Both are a list of chunks inside one outer chunk: RIFF little-endian, AIFF
//! big-endian. The tag is an ID3v2.4 tag in a chunk of its own, the audio is never touched, and
//! the tag lives last so that it can grow without moving anything else.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use super::id3::{self, Frame, Tag};
use super::mp3::ID3_VERSION;
use super::trailer::{self, Trailer};
use super::{
    Change, LAYOUT, Stored, TagError, Tidy, changed_range, diff, keeping_times, layout, swap_in,
};
use crate::grouping::{Identity, or_else};
use crate::journal::{Edit, Journal};
use crate::settings::Settings;
use crate::values::Wanted;

const OUTER_HEADER_LEN: u64 = 12;
const CHUNK_HEADER_LEN: u64 = 8;

/// Room to leave whenever a tag has to be written from scratch, so that it only happens once.
const NEW_PADDING: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Order {
    Little,
    Big,
}

impl Order {
    pub(crate) fn read(self, bytes: [u8; 4]) -> u32 {
        match self {
            Order::Little => u32::from_le_bytes(bytes),
            Order::Big => u32::from_be_bytes(bytes),
        }
    }

    fn write(self, value: u32) -> [u8; 4] {
        match self {
            Order::Little => value.to_le_bytes(),
            Order::Big => value.to_be_bytes(),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Chunk {
    pub kind: [u8; 4],
    /// Where its 8-byte header starts.
    pub start: u64,
    pub len: u64,
}

impl Chunk {
    /// Where the next chunk starts: chunks keep an even length with a padding byte.
    pub(crate) fn end(&self) -> u64 {
        self.start + CHUNK_HEADER_LEN + self.len + (self.len & 1)
    }
}

/// The byte order of a file with these first 12 bytes, or None if it isn't WAV or AIFF.
pub(crate) fn order_of(header: &[u8; 12]) -> Option<Order> {
    match (&header[..4], &header[8..12]) {
        (b"RIFF", b"WAVE") => Some(Order::Little),
        (b"FORM", b"AIFF" | b"AIFC") => Some(Order::Big),
        _ => None,
    }
}

/// The chunks inside the outer chunk, up to `end`. The last can run past the end of a cut-off file.
pub(crate) fn chunks(file: &File, order: Order, end: u64) -> io::Result<Vec<Chunk>> {
    let mut found = Vec::new();
    let mut at = OUTER_HEADER_LEN;
    while at + CHUNK_HEADER_LEN <= end {
        let mut header = [0; 8];
        file.read_exact_at(&mut header, at)?;
        let chunk = Chunk {
            kind: header[..4].try_into().unwrap(),
            start: at,
            len: u64::from(order.read(header[4..8].try_into().unwrap())),
        };
        at = chunk.end();
        found.push(chunk);
    }
    Ok(found)
}

pub struct RiffFile {
    path: PathBuf,
    order: Order,
    /// `id3 ` or `ID3 `.
    tag_kind: [u8; 4],
    /// The tag's chunk, if there is one.
    chunk: Option<Chunk>,
    /// True if nothing follows that chunk inside the outer chunk.
    chunk_is_last: bool,
    /// Where the outer chunk ends.
    outer_end: u64,
    tag: Tag,
    trailer: Option<Trailer>,
    file_len: u64,
}

fn invalid(path: &Path, message: &str) -> TagError {
    TagError::Invalid(format!("{}: {message}", crate::text::shown(path)))
}

impl RiffFile {
    pub fn open(path: &Path) -> Result<RiffFile, TagError> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut header = [0; 12];
        file.read_exact_at(&mut header, 0)
            .map_err(|_| invalid(path, "not a WAV or AIFF file"))?;
        let order = order_of(&header).ok_or_else(|| invalid(path, "not a WAV or AIFF file"))?;
        let outer = u64::from(order.read(header[4..8].try_into().unwrap()));
        let outer_end = (outer + CHUNK_HEADER_LEN).min(file_len);

        let found = chunks(&file, order, outer_end)?;
        if found.iter().any(|chunk| chunk.end() > outer_end + 1)
            && found.last().is_none_or(|last| !is_audio(last))
        {
            return Err(invalid(path, "damaged chunk list"));
        }
        let index = found
            .iter()
            .position(|chunk| chunk.kind.eq_ignore_ascii_case(b"id3 "));
        let chunk = index.map(|index| found[index]);
        let chunk_is_last = index.is_some_and(|index| index + 1 == found.len());
        let tag = match chunk {
            Some(chunk) => {
                if chunk.end() > outer_end + 1 {
                    return Err(invalid(path, "the tag is cut short"));
                }
                let mut data = vec![0; chunk.len as usize];
                file.read_exact_at(&mut data, chunk.start + CHUNK_HEADER_LEN)?;
                Tag::from_chunk(&data).map_err(|message| invalid(path, &message))?
            }
            None => Tag::empty(),
        };
        let trailer = if outer_end < file_len {
            trailer::find(&file, file_len, outer_end)?
        } else {
            None
        };
        let tag_kind = match (chunk, order) {
            (Some(chunk), _) => chunk.kind,
            (None, Order::Little) => *b"id3 ",
            (None, Order::Big) => *b"ID3 ",
        };
        let mut riff = RiffFile {
            path: path.to_path_buf(),
            order,
            tag_kind,
            chunk,
            chunk_is_last,
            outer_end,
            tag,
            trailer,
            file_len,
        };
        riff.take_in_trailer();
        Ok(riff)
    }

    fn take_in_trailer(&mut self) {
        if let Some(trailer) = &mut self.trailer {
            let before = self.tag.frames.len();
            for block in &trailer.blocks {
                self.tag.absorb_block(block);
            }
            if let Some(v1) = &trailer.v1 {
                self.tag.absorb(v1);
            }
            trailer.moved = self.tag.frames.len() > before;
        }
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

    pub fn stored(&self) -> Vec<Stored> {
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

    /// How much the file holds apart from the tag and what's coming off the end.
    fn rest_len(&self) -> u64 {
        let tag = self.chunk.map_or(0, |chunk| chunk.end() - chunk.start);
        let trailer = self.trailer.as_ref().map_or(0, |trailer| trailer.len);
        self.file_len - tag - trailer
    }

    /// A whole chunk holding a tag with these frames and fresh padding.
    fn new_chunk(&self, frames: &[Frame]) -> Result<Vec<u8>, TagError> {
        let needed = id3::frames_len(frames).ok_or_else(|| self.too_big())?;
        let mut body = id3::render(frames, needed + NEW_PADDING);
        if !body.len().is_multiple_of(2) {
            body.push(0);
        }
        let mut chunk = self.tag_kind.to_vec();
        chunk.extend_from_slice(&self.order.write(body.len() as u32));
        chunk.extend_from_slice(&body);
        Ok(chunk)
    }

    fn too_big(&self) -> TagError {
        invalid(&self.path, "too many tags for an ID3 tag")
    }

    /// A tag that fits its chunk only changes the chunk, and nothing else moves.
    fn write_in_chunk(&self, frames: &[Frame], journal: &Journal) -> Result<bool, TagError> {
        let Some(chunk) = self.chunk else {
            return Ok(false);
        };
        let needed = id3::frames_len(frames).ok_or_else(|| self.too_big())?;
        let total = chunk.len as usize;
        if needed > total {
            return Ok(false);
        }
        let start = chunk.start + CHUNK_HEADER_LEN;
        let new = id3::render(frames, total);
        let mut old = vec![0; total];
        File::open(&self.path)?.read_exact_at(&mut old, start)?;
        let range = changed_range(&old, &new);
        let edit = (!range.is_empty()).then(|| Edit {
            offset: start + range.start as u64,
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

    /// A tag that's the last chunk can grow where it is, along with the file. If the file has
    /// nothing after the outer chunk, this needs nothing moved at all.
    fn write_at_end(&self, frames: &[Frame], journal: &Journal) -> Result<bool, TagError> {
        if self.outer_end != self.file_len {
            return Ok(false);
        }
        let start = match self.chunk {
            Some(chunk) if self.chunk_is_last => chunk.start,
            None if self.file_len & 1 == 0 => self.file_len,
            _ => return Ok(false),
        };
        let chunk = self.new_chunk(frames)?;
        let mut old = vec![0; (self.file_len - start) as usize];
        File::open(&self.path)?.read_exact_at(&mut old, start)?;
        let new_outer = (start + chunk.len() as u64 - CHUNK_HEADER_LEN) as u32;
        let new_size = self.order.write(new_outer);
        let mut old_size = [0; 4];
        File::open(&self.path)?.read_exact_at(&mut old_size, 4)?;
        journal.replace_tail(
            &self.path,
            &[
                Edit {
                    offset: 4,
                    old: &old_size,
                    new: &new_size,
                },
                Edit {
                    offset: start,
                    old: &old,
                    new: &chunk,
                },
            ],
        )?;
        Ok(true)
    }

    /// Anything else builds a new file, with the tag as the last chunk from now on.
    fn rewrite(&self, frames: &[Frame], journal: &Journal) -> Result<(), TagError> {
        let chunk = self.new_chunk(frames)?;
        let old_tag = self.chunk;
        let outer_end = self.outer_end;
        let odd_end = outer_end & 1 != 0;
        swap_in(&self.path, journal, |source, out| {
            let (before, after) = match old_tag {
                Some(tag) => (tag.start, outer_end.saturating_sub(tag.end())),
                None => (outer_end, 0),
            };
            io::copy(&mut (&mut *source).take(before), out)?;
            if let Some(tag) = old_tag {
                source.seek(SeekFrom::Start(tag.end().min(outer_end)))?;
                io::copy(&mut (&mut *source).take(after), out)?;
            }
            if odd_end {
                out.write_all(&[0])?;
            }
            out.write_all(&chunk)?;
            let len = out.stream_position()?;
            let size = self.order.write((len - CHUNK_HEADER_LEN) as u32);
            out.write_all_at(&size, 4)?;
            Ok(())
        })
    }
}

fn is_audio(chunk: &Chunk) -> bool {
    &chunk.kind == b"data" || &chunk.kind == b"SSND"
}

/// What `apply` would change, without writing anything.
pub fn plan(path: &Path, want: &Wanted, tidy: Tidy) -> Result<Vec<Change>, TagError> {
    Ok(RiffFile::open(path)?.planned(want, tidy))
}

/// Bring a file's gain tags in line with `want`, upgrade its tag if it's an old one, take off old
/// tags after the audio, and verify the result. Returns what changed, and doesn't open the file
/// for writing at all if that's nothing.
pub fn apply(
    path: &Path,
    want: &Wanted,
    settings: &Settings,
    journal: &Journal,
) -> Result<Vec<Change>, TagError> {
    let file = RiffFile::open(path)?;
    let planned = file.planned(want, Tidy::of(settings));
    if planned.is_empty() {
        return Ok(planned);
    }
    let tidy = planned.iter().any(|change| change.name == LAYOUT);

    let changes = diff(&file.stored(), want, false);
    let frames = file.tag.edited(&changes, tidy);
    keeping_times(path, settings, || {
        if !file.write_in_chunk(&frames, journal)? && !file.write_at_end(&frames, journal)? {
            file.rewrite(&frames, journal)?;
        }
        Ok(())
    })?;

    let written = RiffFile::open(path)?;
    let left = diff(&written.stored(), want, false);
    if !left.is_empty() {
        let names: Vec<_> = left.iter().map(|change| change.name).collect();
        return Err(TagError::Unverified(names.join(", ")));
    }
    if written.tag.frames != frames || written.tag.version != id3::VERSION {
        return Err(TagError::Unverified("the other frames".to_string()));
    }
    let padding = |riff: &RiffFile| riff.outer_end & 1;
    if written.rest_len() != file.rest_len() + padding(&file) - padding(&written) {
        return Err(TagError::Unverified("the audio's length".to_string()));
    }

    Ok(planned)
}

#[cfg(test)]
mod tests {
    use super::super::id3::tests::{frame_v23, frame_v24, latin1, tag};
    use super::*;
    use crate::rsgain::{AlbumScans, Measurement, Scan};
    use crate::values::wanted_tags;
    use std::fs;

    const AUDIO: &[u8] = b"sixteen bytes!!!";

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("draudio-riff-{}-{name}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("song.wav")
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

    fn chunk(order: Order, kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut out = kind.to_vec();
        out.extend_from_slice(&order.write(body.len() as u32));
        out.extend_from_slice(body);
        if !body.len().is_multiple_of(2) {
            out.push(0);
        }
        out
    }

    fn file(order: Order, chunks: &[Vec<u8>]) -> Vec<u8> {
        let body = chunks.concat();
        let (outer, form) = match order {
            Order::Little => (b"RIFF", b"WAVE"),
            Order::Big => (b"FORM", b"AIFF"),
        };
        let mut out = outer.to_vec();
        out.extend_from_slice(&order.write(body.len() as u32 + 4));
        out.extend_from_slice(form);
        out.extend_from_slice(&body);
        out
    }

    fn wav(chunks: &[Vec<u8>]) -> Vec<u8> {
        file(Order::Little, chunks)
    }

    fn format() -> Vec<u8> {
        chunk(Order::Little, b"fmt ", &[1; 16])
    }

    fn audio() -> Vec<u8> {
        chunk(Order::Little, b"data", AUDIO)
    }

    fn id3_chunk(frames: &[Vec<u8>], padding: usize) -> Vec<u8> {
        chunk(Order::Little, b"id3 ", &tag(4, 0, frames, padding))
    }

    fn run(temp: &Temp, data: &[u8]) -> Vec<u8> {
        fs::write(temp.file(), data).unwrap();
        apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        fs::read(temp.file()).unwrap()
    }

    /// Chunk kinds and bodies, read without any code from above.
    fn parsed(data: &[u8], big: bool) -> Vec<(String, Vec<u8>)> {
        let size = |bytes: &[u8]| {
            let bytes: [u8; 4] = bytes.try_into().unwrap();
            if big {
                u32::from_be_bytes(bytes)
            } else {
                u32::from_le_bytes(bytes)
            }
        } as usize;
        assert_eq!(size(&data[4..8]) + 8, data.len(), "the outer size");
        let mut at = 12;
        let mut found = Vec::new();
        while at < data.len() {
            let len = size(&data[at + 4..at + 8]);
            found.push((
                String::from_utf8_lossy(&data[at..at + 4]).into_owned(),
                data[at + 8..at + 8 + len].to_vec(),
            ));
            at += 8 + len + (len & 1);
        }
        found
    }

    fn gain_values(temp: &Temp) -> usize {
        RiffFile::open(&temp.file()).unwrap().stored().len()
    }

    #[test]
    fn a_new_tag_goes_last_and_the_audio_stays_put() {
        let temp = Temp::new("new");
        let old = wav(&[format(), audio()]);
        let found = parsed(&run(&temp, &old), false);
        assert_eq!(found[0].0, "fmt ");
        assert_eq!(found[1], ("data".to_string(), AUDIO.to_vec()));
        assert_eq!(found[2].0, "id3 ");
        assert_eq!(&found[2].1[..4], b"ID3\x04");
        assert_eq!(gain_values(&temp), 4);
    }

    #[test]
    fn aiff_is_big_endian_with_its_own_chunk_name() {
        let temp = Temp::new("aiff");
        let comm = chunk(Order::Big, b"COMM", &[1; 18]);
        let ssnd = chunk(Order::Big, b"SSND", AUDIO);
        let found = parsed(&run(&temp, &file(Order::Big, &[comm, ssnd])), true);
        assert_eq!(found[1], ("SSND".to_string(), AUDIO.to_vec()));
        assert_eq!(found[2].0, "ID3 ");
    }

    #[test]
    fn a_tag_with_room_only_touches_the_tag() {
        let temp = Temp::new("room");
        let old = wav(&[
            format(),
            audio(),
            id3_chunk(&[frame_v24(b"TIT2", 0, &latin1("Song"))], 2000),
            chunk(Order::Little, b"LIST", b"after the tag"),
        ]);
        let new = run(&temp, &old);
        assert_eq!(new.len(), old.len());
        let found = parsed(&new, false);
        assert_eq!(found[3].1, b"after the tag");
        assert_eq!(gain_values(&temp), 4);
    }

    #[test]
    fn a_last_tag_grows_in_place() {
        let temp = Temp::new("grow");
        let old = wav(&[
            format(),
            audio(),
            id3_chunk(&[frame_v24(b"TIT2", 0, &latin1("Song"))], 8),
        ]);
        let found = parsed(&run(&temp, &old), false);
        assert_eq!(found[1].1, AUDIO);
        assert_eq!(found.len(), 3);
        assert_eq!(gain_values(&temp), 4);
    }

    #[test]
    fn a_tag_that_isnt_last_moves_there_when_it_has_to_grow() {
        let temp = Temp::new("move");
        let old = wav(&[
            format(),
            id3_chunk(&[frame_v24(b"TIT2", 0, &latin1("Song"))], 8),
            audio(),
            chunk(Order::Little, b"LIST", b"odd length"),
        ]);
        let found = parsed(&run(&temp, &old), false);
        let kinds: Vec<_> = found.iter().map(|chunk| chunk.0.as_str()).collect();
        assert_eq!(kinds, ["fmt ", "data", "LIST", "id3 "]);
        assert_eq!(found[1].1, AUDIO);
        assert_eq!(found[2].1, b"odd length");
    }

    #[test]
    fn an_upper_case_chunk_name_is_kept() {
        let temp = Temp::new("name");
        let tag_chunk = chunk(
            Order::Little,
            b"ID3 ",
            &tag(4, 0, &[frame_v24(b"TIT2", 0, &latin1("Song"))], 2000),
        );
        let found = parsed(&run(&temp, &wav(&[audio(), tag_chunk])), false);
        assert_eq!(found[1].0, "ID3 ");
    }

    #[test]
    fn a_v23_tag_is_upgraded() {
        let temp = Temp::new("upgrade");
        let frames = [
            frame_v23(b"TIT2", 0, &latin1("Song")),
            frame_v23(b"TYER", 0, &latin1("2001")),
        ];
        let tag_chunk = chunk(Order::Little, b"id3 ", &tag(3, 0, &frames, 2000));
        fs::write(temp.file(), wav(&[audio(), tag_chunk])).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(changes.last().unwrap().name, ID3_VERSION);
        let file = RiffFile::open(&temp.file()).unwrap();
        assert_eq!(file.tag.version, 4);
        assert_eq!(file.tag.text(b"TDRC"), "2001");
    }

    #[test]
    fn right_tags_mean_nothing_is_written() {
        let temp = Temp::new("nothing");
        let first = run(&temp, &wav(&[format(), audio()]));
        assert_eq!(
            apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap(),
            []
        );
        assert_eq!(fs::read(temp.file()).unwrap(), first);
    }

    #[test]
    fn an_odd_file_gets_its_padding_byte_before_a_new_tag() {
        let temp = Temp::new("odd");
        let odd = wav(&[format(), chunk(Order::Little, b"data", b"odd")]);
        let mut data = odd.clone();
        data.pop(); // some writers leave the padding byte off the last chunk
        let body_len = (data.len() - 8) as u32;
        data[4..8].copy_from_slice(&body_len.to_le_bytes());
        let found = parsed(&run(&temp, &data), false);
        assert_eq!(found[1].1, b"odd");
        assert_eq!(found[2].0, "id3 ");
    }

    #[test]
    fn an_id3v1_tag_after_the_wave_comes_off() {
        let temp = Temp::new("v1");
        let mut v1 = vec![0; 128];
        v1[..3].copy_from_slice(b"TAG");
        v1[3..7].copy_from_slice(b"Song");
        v1[93..97].copy_from_slice(b"1999");
        v1[127] = 255;
        let found = parsed(&run(&temp, &[wav(&[audio()]), v1].concat()), false);
        assert_eq!(found[0].1, AUDIO);
        let file = RiffFile::open(&temp.file()).unwrap();
        assert_eq!(file.tag.text(b"TIT2"), "Song");
    }

    #[test]
    fn identity_comes_from_the_tag() {
        let temp = Temp::new("identity");
        let frames = [
            frame_v24(b"TALB", 0, &latin1("Album")),
            frame_v24(b"TRCK", 0, &latin1("3/12")),
        ];
        fs::write(temp.file(), wav(&[audio(), id3_chunk(&frames, 8)])).unwrap();
        let identity = RiffFile::open(&temp.file()).unwrap().identity();
        assert_eq!(identity.album, "Album");
        assert_eq!(identity.track, "3/12");
    }

    #[test]
    fn a_crash_growing_the_tail_leaves_the_file_whole() {
        let temp = Temp::new("crash");
        let old = wav(&[
            format(),
            audio(),
            id3_chunk(&[frame_v24(b"TIT2", 0, &latin1("Song"))], 8),
        ]);
        let new = run(&temp, &old);
        let first_tail = 12 + 24 + 24;
        let edits = [
            Edit {
                offset: 4,
                old: &old[4..8],
                new: &new[4..8],
            },
            Edit {
                offset: first_tail,
                old: &old[first_tail as usize..],
                new: &new[first_tail as usize..],
            },
        ];
        for landed in (0..new.len() - first_tail as usize).step_by(97) {
            let journal = temp.journal();
            fs::write(temp.file(), &old).unwrap();
            journal
                .record_all(&temp.file(), &edits, old.len() as u64, new.len() as u64)
                .unwrap();
            let cut = first_tail as usize + landed;
            let torn = [&new[..cut]].concat();
            fs::write(temp.file(), torn).unwrap();
            journal.recover().unwrap();
            assert!(fs::read(temp.file()).unwrap() == old, "cut at {landed}");
        }
    }

    #[test]
    fn files_we_cannot_trust_are_refused_and_left_alone() {
        let temp = Temp::new("refuse");
        let mut rf64 = wav(&[audio()]);
        rf64[..4].copy_from_slice(b"RF64");
        let mut bad_tag = wav(&[audio(), chunk(Order::Little, b"id3 ", b"not a tag")]);
        bad_tag.push(0);
        for (name, data) in [
            ("not audio", b"OggS and something else".to_vec()),
            ("empty", Vec::new()),
            ("RF64", rf64),
            ("damaged tag", bad_tag),
        ] {
            fs::write(temp.file(), &data).unwrap();
            let result = apply(&temp.file(), &want(), &Settings::default(), &temp.journal());
            assert!(matches!(result, Err(TagError::Invalid(_))), "{name}");
            assert_eq!(fs::read(temp.file()).unwrap(), data, "{name}");
        }
    }
}
