//! FLAC (RFC 9639). Only the Vorbis comment block and the padding that pays for its growth
//! change: every other block keeps its bytes and its place, and the audio isn't touched. Old tags
//! after the audio come off, because FLAC has no place for them and `flac --test` fails on them.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use super::trailer::{self, Trailer};
use super::vorbis::Comments;
use super::{
    Change, LAYOUT, Stored, TagError, Tidy, changed_range, diff, is_gain_key, keeping_times,
    layout, swap_in_checked,
};
use crate::grouping::{Identity, or_else};
use crate::journal::{Edit, Journal};
use crate::settings::Settings;
use crate::values::Wanted;

const PADDING: u8 = 1;
const VORBIS_COMMENT: u8 = 4;
const INVALID_BLOCK: u8 = 127;
const LAST_BLOCK: u8 = 0x80;
const MAX_BLOCK_LEN: usize = (1 << 24) - 1;

/// Room to leave when a file has to be rewritten anyway, so that it only happens once.
const NEW_PADDING: usize = 4096;

struct Block {
    kind: u8,
    last: bool,
    offset: u64, // of its 4-byte header
    len: usize,
}

impl Block {
    fn end(&self) -> u64 {
        self.offset + 4 + self.len as u64
    }
}

pub struct FlacFile {
    path: PathBuf,
    /// Where the `fLaC` marker is. Not zero if an ID3v2 tag was put in front of the stream.
    start: u64,
    blocks: Vec<Block>,
    comments: Comments,
    has_comments: bool,
    trailer: Option<Trailer>,
    file_len: u64,
}

fn invalid(path: &Path, message: &str) -> TagError {
    TagError::Invalid(format!("{}: {message}", crate::text::shown(path)))
}

impl FlacFile {
    /// Reads the block headers and the comments, and seeks past everything else.
    pub fn open(path: &Path) -> Result<FlacFile, TagError> {
        let mut file = File::open(path)?;
        let size = file.metadata()?.len();
        let start = id3v2_size(&mut file)?;
        file.seek(SeekFrom::Start(start))?;
        let mut marker = [0; 4];
        file.read_exact(&mut marker)
            .map_err(|_| invalid(path, "not a FLAC file"))?;
        if &marker != b"fLaC" {
            return Err(invalid(path, "not a FLAC file"));
        }

        let mut flac = FlacFile {
            path: path.to_path_buf(),
            start,
            blocks: Vec::new(),
            comments: Comments::default(),
            has_comments: false,
            trailer: None,
            file_len: size,
        };
        let mut offset = start + 4;
        loop {
            let mut header = [0; 4];
            file.read_exact(&mut header)
                .map_err(|_| invalid(path, "metadata is cut short"))?;
            let block = Block {
                kind: header[0] & !LAST_BLOCK,
                last: header[0] & LAST_BLOCK != 0,
                offset,
                len: u32::from_be_bytes([0, header[1], header[2], header[3]]) as usize,
            };
            if block.kind == INVALID_BLOCK {
                return Err(invalid(path, "invalid metadata block"));
            }
            if block.end() > size {
                return Err(invalid(path, "metadata is cut short"));
            }
            if block.kind == VORBIS_COMMENT {
                if flac.has_comments {
                    return Err(invalid(path, "more than one Vorbis comment block"));
                }
                let mut body = vec![0; block.len];
                file.read_exact(&mut body)?;
                let (comments, _) = Comments::parse(&body)
                    .ok_or_else(|| invalid(path, "damaged Vorbis comment block"))?;
                flac.comments = comments;
                flac.has_comments = true;
            } else {
                file.seek(SeekFrom::Current(block.len as i64))?;
            }
            offset = block.end();
            let last = block.last;
            flac.blocks.push(block);
            if last {
                break;
            }
        }
        flac.trailer = trailer::find(&file, size, offset)?;
        flac.take_in_trailer();
        Ok(flac)
    }

    /// What only the old tags at the end hold becomes comments, so that it isn't lost.
    fn take_in_trailer(&mut self) {
        let Some(mut trailer) = self.trailer.take() else {
            return;
        };
        let mut moved = false;
        for block in &trailer.blocks {
            for (key, value) in block.vorbis_fields() {
                moved |= self.comments.add(key, value);
            }
        }
        if let Some(v1) = &trailer.v1 {
            for (key, value) in v1.vorbis_fields() {
                moved |= self.comments.add(key, &value);
            }
        }
        trailer.moved = moved;
        self.trailer = Some(trailer);
    }

    fn audio_start(&self) -> u64 {
        self.blocks.last().map_or(0, Block::end)
    }

    fn audio_len(&self) -> u64 {
        let trailer_len = self.trailer.as_ref().map_or(0, |trailer| trailer.len);
        self.file_len - self.audio_start() - trailer_len
    }

    pub fn identity(&self) -> Identity {
        Identity {
            path: self.path.clone(),
            albumid: self.comments.field("MUSICBRAINZ_ALBUMID"),
            recordingid: self.comments.field("MUSICBRAINZ_TRACKID"),
            releasetrackid: self.comments.field("MUSICBRAINZ_RELEASETRACKID"),
            album: self.comments.field("ALBUM"),
            artist: or_else(self.comments.field("ALBUMARTIST"), || {
                self.comments.field("ARTIST")
            }),
            disc: self.comments.field("DISCNUMBER"),
            discs: or_else(self.comments.field("DISCTOTAL"), || {
                self.comments.field("TOTALDISCS")
            }),
            track: self.comments.field("TRACKNUMBER"),
        }
    }

    /// Every gain tag in the file, in any letter case.
    pub fn stored(&self) -> Vec<Stored> {
        self.comments.stored()
    }

    /// Everything this file needs: new gain tags, old tags gone, and with `tidy` its padding right
    /// after the tags.
    fn planned(&self, want: &Wanted, tidy: Tidy) -> Vec<Change> {
        let mut changes = diff(&self.stored(), want, false);
        changes.extend(self.trailer.as_ref().map(Trailer::change));
        if tidy != Tidy::No && !self.is_tidy(tidy == Tidy::MovingAudio) {
            let old = if self.blocks.iter().any(|block| block.kind == PADDING) {
                "padding apart from the tags"
            } else {
                "no padding"
            };
            changes.push(layout(old, "padding right after the tags"));
        }
        changes
    }

    /// True if padding follows the tags. Only a new copy of the file can give padding to one with
    /// none, which moves the audio, so unless that's `moving` allowed, having none is tidy too.
    fn is_tidy(&self, moving: bool) -> bool {
        let Some(comments) = self.blocks.iter().position(|b| b.kind == VORBIS_COMMENT) else {
            return true;
        };
        let after = self.blocks.get(comments + 1);
        after.is_some_and(|block| block.kind == PADDING)
            || (!moving && !self.blocks.iter().any(|block| block.kind == PADDING))
    }

    fn comment_body(&self, changes: &[Change]) -> Result<Vec<u8>, TagError> {
        let body = self.comments.render(changes);
        if body.len() > MAX_BLOCK_LEN {
            return Err(invalid(
                &self.path,
                "too many tags for a FLAC metadata block",
            ));
        }
        Ok(body)
    }

    /// Swap in the new comments without moving the audio. False if there isn't room.
    ///
    /// An edit that keeps the size touches only the comments, unless it's `tidy`. Otherwise the
    /// room comes from the nearest padding block with enough of it, and that padding ends up right
    /// after the tags: the blocks in between have to shift anyway, and after this later edits
    /// don't move them.
    fn write_in_place(&self, body: &[u8], tidy: bool, journal: &Journal) -> Result<bool, TagError> {
        let Some(comments) = self.blocks.iter().position(|b| b.kind == VORBIS_COMMENT) else {
            return Ok(false);
        };
        let old_len = self.blocks[comments].len;
        let remaining = |index: usize| {
            let block = &self.blocks[index];
            (block.kind == PADDING && block.len + old_len >= body.len())
                .then(|| block.len + old_len - body.len())
        };
        let padding = if body.len() == old_len && !tidy {
            None
        } else {
            let nearest = (0..self.blocks.len())
                .filter(|&index| remaining(index).is_some())
                .min_by_key(|&index| index.abs_diff(comments));
            let Some(nearest) = nearest else {
                return Ok(false);
            };
            Some(nearest)
        };

        // The blocks this edit rewrites, in their new order.
        let order: Vec<usize> = match padding {
            None => vec![comments],
            Some(padding) if padding > comments => [comments, padding]
                .into_iter()
                .chain(comments + 1..padding)
                .collect(),
            Some(padding) => (padding + 1..comments).chain([comments, padding]).collect(),
        };
        let first = padding.map_or(comments, |padding| padding.min(comments));
        let last = padding.map_or(comments, |padding| padding.max(comments));
        let start = self.blocks[first].offset;
        let mut old = vec![0; (self.blocks[last].end() - start) as usize];
        File::open(&self.path)?.read_exact_at(&mut old, start)?;

        let mut new = Vec::with_capacity(old.len());
        for (position, &index) in order.iter().enumerate() {
            let block = &self.blocks[index];
            let is_last = self.blocks[last].last && position == order.len() - 1;
            if index == comments {
                push_header(&mut new, block.kind, is_last, body.len());
                new.extend_from_slice(body);
            } else if Some(index) == padding {
                let len = remaining(index).unwrap_or(0);
                push_header(&mut new, block.kind, is_last, len);
                new.resize(new.len() + len, 0);
            } else {
                push_header(&mut new, block.kind, is_last, block.len);
                let from = (block.offset + 4 - start) as usize;
                new.extend_from_slice(&old[from..from + block.len]);
            }
        }
        debug_assert_eq!(old.len(), new.len());

        // Touch as little as possible: untouched padding at the end doesn't need rewriting.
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

    /// The tags don't fit, so the audio has to move.
    /// The new copy has to pass `proved_copy` before it can take the file's place.
    fn rewrite(&self, body: &[u8], journal: &Journal) -> Result<(), TagError> {
        let cut = self.trailer.as_ref().map_or(0, |trailer| trailer.len) as usize;
        let audio_len = self.audio_len() as usize;
        swap_in_checked(
            &self.path,
            journal,
            |source, out| self.write_copy(body, source, out),
            |old, new| proved_copy(old, new, audio_len, cut),
        )
    }

    fn write_copy(&self, body: &[u8], source: &mut File, out: &mut File) -> Result<(), TagError> {
        let mut metadata = vec![0; (self.start + 4) as usize];
        source.read_exact(&mut metadata)?;

        // The kept blocks in order, with the tags and fresh padding after everything that came
        // before the tags. A file with no comment block gets one right after STREAMINFO.
        let kept = || {
            self.blocks
                .iter()
                .filter(|block| block.kind != PADDING && block.kind != VORBIS_COMMENT)
        };
        let before = if self.has_comments {
            self.blocks
                .iter()
                .take_while(|block| block.kind != VORBIS_COMMENT)
                .filter(|block| block.kind != PADDING)
                .count()
        } else {
            1
        };
        let after = kept().count() - before.min(kept().count());
        for block in kept().take(before) {
            push_kept_block(&mut metadata, source, block)?;
        }
        push_header(&mut metadata, VORBIS_COMMENT, false, body.len());
        metadata.extend_from_slice(body);
        push_header(&mut metadata, PADDING, after == 0, NEW_PADDING);
        metadata.resize(metadata.len() + NEW_PADDING, 0);
        for block in kept().skip(before) {
            push_kept_block(&mut metadata, source, block)?;
        }
        if after > 0 {
            // The last block must carry the flag that ends the metadata.
            let (kind, len) = kept()
                .next_back()
                .map(|b| (b.kind, b.len))
                .unwrap_or((0, 0));
            let header = metadata.len() - len - 4;
            metadata[header] = kind | LAST_BLOCK;
        }
        out.write_all(&metadata)?;

        source.seek(SeekFrom::Start(self.audio_start()))?;
        io::copy(&mut source.take(self.audio_len()), out)?;
        Ok(())
    }
}

fn push_kept_block(out: &mut Vec<u8>, source: &File, block: &Block) -> io::Result<()> {
    push_header(out, block.kind, false, block.len);
    let at = out.len();
    out.resize(at + block.len, 0);
    source.read_exact_at(&mut out[at..], block.offset + 4)
}

fn push_header(out: &mut Vec<u8>, kind: u8, last: bool, len: usize) {
    out.push(kind | if last { LAST_BLOCK } else { 0 });
    out.extend_from_slice(&(len as u32).to_be_bytes()[1..]);
}

/// The size of an ID3v2 tag at the start of the file, or 0.
fn id3v2_size(file: &mut File) -> io::Result<u64> {
    let mut header = [0; 10];
    if file.read_exact(&mut header).is_err() || &header[..3] != b"ID3" {
        return Ok(0);
    }
    let size = header[6..10]
        .iter()
        .fold(0u64, |size, &byte| (size << 7) | u64::from(byte & 0x7f));
    let footer = if header[5] & 0x10 != 0 { 10 } else { 0 };
    Ok(10 + size + footer)
}

/// What `apply` would change, without writing anything.
pub fn plan(path: &Path, want: &Wanted, tidy: Tidy) -> Result<Vec<Change>, TagError> {
    Ok(FlacFile::open(path)?.planned(want, tidy))
}

/// Bring a file's gain tags in line with `want`, take off old tags after the audio, and verify
/// the result. Returns what changed, and doesn't open the file for writing at all if that's
/// nothing.
pub fn apply(
    path: &Path,
    want: &Wanted,
    settings: &Settings,
    journal: &Journal,
) -> Result<Vec<Change>, TagError> {
    let file = FlacFile::open(path)?;
    let planned = file.planned(want, Tidy::of(settings));
    if planned.is_empty() {
        return Ok(planned);
    }
    let tidy = planned.iter().any(|change| change.name == LAYOUT);
    let changes = diff(&file.stored(), want, false);
    let body = file.comment_body(&changes)?;
    keeping_times(path, settings, || {
        if !file.write_in_place(&body, tidy, journal)? {
            file.rewrite(&body, journal)?;
        }
        Ok(())
    })?;

    let written = FlacFile::open(path)?;
    let left = diff(&written.stored(), want, false);
    if !left.is_empty() {
        let names: Vec<_> = left.iter().map(|change| change.name).collect();
        return Err(TagError::Unverified(names.join(", ")));
    }
    if written.audio_len() != file.audio_len() {
        return Err(TagError::Unverified("the audio's length".to_string()));
    }
    if tidy && !written.is_tidy(true) {
        return Err(TagError::Unverified("the padding".to_string()));
    }
    Ok(planned)
}

/// A FLAC as what comes before its stream (an ID3v2 tag, if any), its metadata blocks and its
/// audio, read here without `FlacFile`, so that checking a copy can't share the copy's mistakes.
struct LaidOut<'a> {
    prefix: &'a [u8],
    blocks: Vec<(u8, &'a [u8])>,
    audio: &'a [u8],
}

fn laid_out(data: &[u8]) -> Option<LaidOut<'_>> {
    let prefix = if data.get(..3) == Some(b"ID3") {
        let size = data.get(6..10)?.iter();
        let size = size.fold(0usize, |size, &byte| (size << 7) | usize::from(byte & 0x7f));
        10 + size + if data.get(5)? & 0x10 != 0 { 10 } else { 0 }
    } else {
        0
    };
    if data.get(prefix..prefix + 4)? != b"fLaC" {
        return None;
    }
    let mut at = prefix + 4;
    let mut blocks = Vec::new();
    loop {
        let head = *data.get(at)?;
        let len = data.get(at + 1..at + 4)?;
        let len = (usize::from(len[0]) << 16) | (usize::from(len[1]) << 8) | usize::from(len[2]);
        blocks.push((head & 0x7f, data.get(at + 4..at + 4 + len)?));
        at += 4 + len;
        if head & LAST_BLOCK != 0 {
            break;
        }
    }
    Some(LaidOut {
        prefix: &data[..prefix],
        blocks,
        audio: &data[at..],
    })
}

/// A comment block's vendor, and every entry that isn't a gain tag.
type OtherTags<'a> = (&'a [u8], Vec<&'a [u8]>);

fn other_comments(body: &[u8]) -> Option<OtherTags<'_>> {
    let field = |at: usize| -> Option<(&[u8], usize)> {
        let len = u32::from_le_bytes(body.get(at..at + 4)?.try_into().ok()?) as usize;
        Some((body.get(at + 4..at + 4 + len)?, at + 4 + len))
    };
    let (vendor, mut at) = field(0)?;
    let count = u32::from_le_bytes(body.get(at..at + 4)?.try_into().ok()?);
    at += 4;
    let mut entries = Vec::new();
    for _ in 0..count {
        let (entry, next) = field(at)?;
        let key = entry.split(|&byte| byte == b'=').next().unwrap_or_default();
        if !is_gain_key(&String::from_utf8_lossy(key)) {
            entries.push(entry);
        }
        at = next;
    }
    Some((vendor, entries))
}

/// Whether a new copy of a FLAC can take its place, besides being as healthy as the old one. Its
/// audio has to be `audio_len` bytes as this file finds it, `FlacFile` as well, so that a mistake
/// in either is caught, and the same byte for byte, with only `cut` bytes of old tags after it
/// coming off. Every block but the tags and the padding has to be the same, in the same order, and
/// so does every tag but the gain tags. Only old tags coming off may add any.
fn proved_copy(old: &[u8], new: &[u8], audio_len: usize, cut: usize) -> Result<(), String> {
    let old = laid_out(old).ok_or("the file can't be read as FLAC")?;
    let new = laid_out(new).ok_or("it can't be read as FLAC")?;
    if old.audio.len() != audio_len + cut || new.audio.len() != audio_len {
        return Err("its audio isn't where it was expected to be".to_string());
    }
    if new.audio != &old.audio[..audio_len] {
        return Err("its audio isn't the same, byte for byte".to_string());
    }
    if new.prefix != old.prefix {
        return Err("what comes before its stream changed".to_string());
    }
    let others = |file: &LaidOut<'_>| -> Vec<(u8, Vec<u8>)> {
        let kept = file
            .blocks
            .iter()
            .filter(|(kind, _)| *kind != VORBIS_COMMENT && *kind != PADDING);
        kept.map(|(kind, body)| (*kind, body.to_vec())).collect()
    };
    if others(&new) != others(&old) {
        return Err("a picture or another block changed".to_string());
    }
    fn comments<'a>(file: &LaidOut<'a>) -> Option<Option<OtherTags<'a>>> {
        let block = file.blocks.iter().find(|(kind, _)| *kind == VORBIS_COMMENT);
        block.map(|(_, body)| other_comments(body))
    }
    match (comments(&old), comments(&new)) {
        (_, Some(None)) | (Some(None), _) => return Err("its tags can't be read".to_string()),
        (_, None) => return Err("its tags are gone".to_string()),
        (Some(Some((vendor, old))), Some(Some((new_vendor, new)))) => {
            let kept = new.len() >= old.len() && new[..old.len()] == old[..];
            if vendor != new_vendor || !kept || (cut == 0 && new.len() != old.len()) {
                return Err("a tag other than the gain tags changed".to_string());
            }
        }
        (None, Some(Some((_, new)))) if cut == 0 && !new.is_empty() => {
            return Err("tags other than the gain tags appeared".to_string());
        }
        (None, Some(Some(_))) => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rsgain::{AlbumScans, Measurement, Scan};
    use crate::values::wanted_tags;
    use std::fs::{self, FileTimes, OpenOptions};
    use std::os::unix::ffi::OsStrExt;
    use std::sync::Arc;

    const INFO: (u8, &[u8]) = (0, &[7; 34]);
    const AUDIO: &[u8] = b"pretend these are audio frames";

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("draudio-flac-{}-{name}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("song.flac")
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

    fn comments(entries: &[&str]) -> Vec<u8> {
        comments_raw(
            &entries
                .iter()
                .map(|e| e.as_bytes().to_vec())
                .collect::<Vec<_>>(),
        )
    }

    fn comments_raw(entries: &[Vec<u8>]) -> Vec<u8> {
        let mut body = 6u32.to_le_bytes().to_vec();
        body.extend_from_slice(b"vendor");
        body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for entry in entries {
            body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            body.extend_from_slice(entry);
        }
        body
    }

    fn flac(prefix: &[u8], blocks: &[(u8, &[u8])]) -> Vec<u8> {
        let mut out = prefix.to_vec();
        out.extend_from_slice(b"fLaC");
        for (index, (kind, body)) in blocks.iter().enumerate() {
            push_header(&mut out, *kind, index == blocks.len() - 1, body.len());
            out.extend_from_slice(body);
        }
        out.extend_from_slice(AUDIO);
        out
    }

    /// Block kinds and bodies, and the audio, read back independently of `FlacFile`.
    fn parse(data: &[u8]) -> (Vec<(u8, Vec<u8>)>, Vec<u8>) {
        let mut at = data.windows(4).position(|w| w == b"fLaC").unwrap() + 4;
        let mut blocks = Vec::new();
        loop {
            let head = data[at];
            let len = u32::from_be_bytes([0, data[at + 1], data[at + 2], data[at + 3]]) as usize;
            blocks.push((head & 0x7f, data[at + 4..at + 4 + len].to_vec()));
            at += 4 + len;
            if head & 0x80 != 0 {
                return (blocks, data[at..].to_vec());
            }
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

    fn kinds(blocks: &[(u8, Vec<u8>)]) -> Vec<u8> {
        blocks.iter().map(|block| block.0).collect()
    }

    /// How many bytes lie between the first and last difference.
    fn changed_span(a: &[u8], b: &[u8]) -> usize {
        let start = a.iter().zip(b).take_while(|(x, y)| x == y).count();
        let end = a
            .iter()
            .rev()
            .zip(b.iter().rev())
            .take_while(|(x, y)| x == y)
            .count();
        a.len().saturating_sub(start + end)
    }

    const NEW_TAGS: [&str; 4] = [
        "REPLAYGAIN_ALBUM_GAIN=-7.10 dB",
        "REPLAYGAIN_ALBUM_PEAK=1.020000",
        "REPLAYGAIN_TRACK_GAIN=-6.54 dB",
        "REPLAYGAIN_TRACK_PEAK=0.988553",
    ];

    fn entries_of(blocks: &[(u8, Vec<u8>)]) -> Vec<String> {
        let body = &blocks.iter().find(|(kind, _)| *kind == 4).unwrap().1;
        let mut at = 4 + u32::from_le_bytes(body[..4].try_into().unwrap()) as usize;
        let count = u32::from_le_bytes(body[at..at + 4].try_into().unwrap());
        at += 4;
        (0..count)
            .map(|_| {
                let len = u32::from_le_bytes(body[at..at + 4].try_into().unwrap()) as usize;
                let entry = String::from_utf8_lossy(&body[at + 4..at + 4 + len]).into_owned();
                at += 4 + len;
                entry
            })
            .collect()
    }

    fn run(temp: &Temp, data: &[u8]) -> Vec<u8> {
        fs::write(temp.file(), data).unwrap();
        apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        fs::read(temp.file()).unwrap()
    }

    #[test]
    fn padding_right_after_the_tags_pays_for_them() {
        let temp = Temp::new("adjacent");
        let vc = comments(&["TITLE=Song"]);
        let old = flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]);
        let new = run(&temp, &old);

        assert_eq!(new.len(), old.len());
        let (blocks, audio) = parse(&new);
        assert_eq!(audio, AUDIO);
        assert_eq!(kinds(&blocks), [0, 4, 1]);
        assert_eq!(entries_of(&blocks)[0], "TITLE=Song");
        assert_eq!(entries_of(&blocks)[1..], NEW_TAGS);
        assert!(blocks[2].1.iter().all(|&b| b == 0));
    }

    fn tidy() -> Settings {
        Settings {
            force_tidy: true,
            ..Settings::default()
        }
    }

    #[test]
    fn force_tidy_moves_the_padding_to_right_tags_and_nothing_else() {
        let temp = Temp::new("force-tidy");
        let picture: Vec<u8> = (0..=255).cycle().take(5000).collect();
        let mut entries = vec!["TITLE=Song"];
        entries.extend(NEW_TAGS);
        let vc = comments(&entries);
        let old = flac(b"", &[INFO, (4, &vc), (6, &picture), (1, &[0; 500])]);
        fs::write(temp.file(), &old).unwrap();
        // Off, right tags mean the file isn't touched, wherever its padding is.
        assert_eq!(plan(&temp.file(), &want(), Tidy::No).unwrap(), []);
        let journal = temp.journal();
        assert_eq!(
            apply(&temp.file(), &want(), &Settings::default(), &journal).unwrap(),
            []
        );
        assert_eq!(fs::read(temp.file()).unwrap(), old);

        let planned = plan(&temp.file(), &want(), Tidy::InPlace).unwrap();
        assert_eq!(planned.iter().map(|c| c.name).collect::<Vec<_>>(), [LAYOUT]);
        assert_eq!(
            apply(&temp.file(), &want(), &tidy(), &journal).unwrap(),
            planned
        );
        let new = fs::read(temp.file()).unwrap();
        assert_eq!(new.len(), old.len());
        let (blocks, audio) = parse(&new);
        assert_eq!(audio, AUDIO);
        assert_eq!(kinds(&blocks), [0, 4, 1, 6]);
        assert_eq!(blocks[1].1, vc, "the tags are byte for byte as they were");
        assert_eq!(blocks[3].1, picture);
        assert_eq!(
            plan(&temp.file(), &want(), Tidy::InPlace).unwrap(),
            [],
            "once is enough"
        );
    }

    fn moving() -> Settings {
        Settings {
            force_tidy: true,
            tidy_moves_audio: true,
            ..Settings::default()
        }
    }

    #[test]
    fn moving_the_audio_gives_padding_to_a_flac_with_none_and_changes_nothing_else() {
        let temp = Temp::new("moving");
        let picture: Vec<u8> = (0..=255).cycle().take(5000).collect();
        let mut entries = vec!["TITLE=Song"];
        entries.extend(NEW_TAGS);
        let vc = comments(&entries);
        let old = flac(b"", &[INFO, (4, &vc), (6, &picture)]);
        fs::write(temp.file(), &old).unwrap();
        assert_eq!(plan(&temp.file(), &want(), Tidy::InPlace).unwrap(), []);

        let planned = plan(&temp.file(), &want(), Tidy::MovingAudio).unwrap();
        assert_eq!(planned.iter().map(|c| c.name).collect::<Vec<_>>(), [LAYOUT]);
        assert_eq!(
            apply(&temp.file(), &want(), &moving(), &temp.journal()).unwrap(),
            planned
        );
        let (blocks, audio) = parse(&fs::read(temp.file()).unwrap());
        assert_eq!(audio, AUDIO);
        assert_eq!(kinds(&blocks), [0, 4, 1, 6]);
        assert_eq!(blocks[1].1, vc);
        assert_eq!(blocks[2].1.len(), NEW_PADDING);
        assert_eq!(blocks[3].1, picture);
        assert_eq!(plan(&temp.file(), &want(), Tidy::MovingAudio).unwrap(), []);
    }

    #[test]
    fn a_copy_is_refused_unless_its_audio_and_its_other_tags_are_the_same() {
        let picture = vec![9; 300];
        let old = flac(
            b"",
            &[
                INFO,
                (4, &comments(&["TITLE=Song", "ARTIST=Someone"])),
                (6, &picture),
            ],
        );
        let gains = comments(&[
            "TITLE=Song",
            "ARTIST=Someone",
            "REPLAYGAIN_TRACK_GAIN=-6.54 dB",
        ]);
        let good = flac(b"", &[INFO, (4, &gains), (1, &[0; 4096]), (6, &picture)]);
        let len = AUDIO.len();
        assert_eq!(proved_copy(&old, &good, len, 0), Ok(()));

        let mut flipped = good.clone();
        *flipped.last_mut().unwrap() ^= 1;
        let refused = |new: &[u8], len: usize| proved_copy(&old, new, len, 0).unwrap_err();
        assert!(refused(&flipped, len).contains("audio"));
        let repainted = flac(b"", &[INFO, (4, &gains), (6, &[8; 300])]);
        assert!(refused(&repainted, len).contains("picture"));
        let lost = flac(b"", &[INFO, (4, &comments(&["TITLE=Song"])), (6, &picture)]);
        assert!(refused(&lost, len).contains("tag"));
        assert!(refused(&good, len - 1).contains("expected"));
    }

    #[test]
    fn force_tidy_leaves_a_flac_with_no_padding_for_an_edit_that_moves_the_audio() {
        let temp = Temp::new("no-padding");
        let mut entries = vec!["TITLE=Song"];
        entries.extend(NEW_TAGS);
        let old = flac(b"", &[INFO, (4, &comments(&entries)), (6, &[1; 100])]);
        fs::write(temp.file(), &old).unwrap();
        assert_eq!(plan(&temp.file(), &want(), Tidy::InPlace).unwrap(), []);
    }

    #[test]
    fn a_picture_between_the_tags_and_the_padding_moves_intact() {
        let temp = Temp::new("picture");
        let picture: Vec<u8> = (0..=255).cycle().take(5000).collect();
        let seek = [9; 54];
        let vc = comments(&["TITLE=Song", "ARTIST=Someone"]);
        let old = flac(
            b"",
            &[INFO, (3, &seek), (4, &vc), (6, &picture), (1, &[0; 500])],
        );
        let new = run(&temp, &old);

        assert_eq!(new.len(), old.len());
        let (blocks, audio) = parse(&new);
        assert_eq!(audio, AUDIO);
        assert_eq!(
            kinds(&blocks),
            [0, 3, 4, 1, 6],
            "padding belongs right after the tags"
        );
        assert_eq!(blocks[4].1, picture);
        assert_eq!(blocks[1].1, seek);
        assert!(blocks[3].1.iter().all(|&b| b == 0));
    }

    #[test]
    fn once_tidied_later_edits_stay_small() {
        let temp = Temp::new("tidied");
        let picture: Vec<u8> = (0..=255).cycle().take(20_000).collect();
        let vc = comments(&["TITLE=Song"]);
        let old = flac(b"", &[INFO, (4, &vc), (6, &picture), (1, &[0; 500])]);
        let first = run(&temp, &old);
        assert!(
            changed_span(&old, &first) > 20_000,
            "the first edit shifts the picture"
        );

        // One character longer, which would shift the picture again in the old layout.
        let longer = want_with("-10.54", "-7.10");
        apply(&temp.file(), &longer, &Settings::default(), &temp.journal()).unwrap();
        let second = fs::read(temp.file()).unwrap();
        assert!(
            changed_span(&first, &second) < 500,
            "{}",
            changed_span(&first, &second)
        );
        assert_eq!(parse(&second).0[3].1, picture);
    }

    #[test]
    fn an_edit_of_the_same_size_moves_nothing() {
        let temp = Temp::new("same-size");
        let picture: Vec<u8> = (0..=255).cycle().take(20_000).collect();
        let vc = comments(&[
            "REPLAYGAIN_ALBUM_GAIN=-1.10 dB",
            "REPLAYGAIN_ALBUM_PEAK=1.020000",
            "REPLAYGAIN_TRACK_GAIN=-1.54 dB",
            "REPLAYGAIN_TRACK_PEAK=0.988553",
        ]);
        let old = flac(b"", &[INFO, (4, &vc), (6, &picture), (1, &[0; 500])]);
        let new = run(&temp, &old);
        assert_eq!(kinds(&parse(&new).0), [0, 4, 6, 1]);
        assert!(
            changed_span(&old, &new) < 300,
            "{}",
            changed_span(&old, &new)
        );
    }

    #[test]
    fn padding_is_tidied_from_either_side() {
        let temp = Temp::new("sides");
        let vc = comments(&["TITLE=Song"]);
        let picture = [8; 300];
        let old = flac(b"", &[INFO, (1, &[0; 500]), (6, &picture), (4, &vc)]);
        let new = run(&temp, &old);
        let (blocks, audio) = parse(&new);
        assert_eq!(new.len(), old.len());
        assert_eq!(audio, AUDIO);
        assert_eq!(kinds(&blocks), [0, 6, 4, 1]);
        assert_eq!(blocks[1].1, picture);
    }

    #[test]
    fn the_end_of_the_metadata_stays_marked_when_padding_moves() {
        let temp = Temp::new("last-flag");
        let vc = comments(&["TITLE=Song"]);
        let old = flac(b"", &[INFO, (4, &vc), (6, &[8; 300]), (1, &[0; 500])]);
        let new = run(&temp, &old);
        // Reading finds the audio only if the very last block, and no other, has the flag.
        assert_eq!(parse(&new).1, AUDIO);
        let reread = FlacFile::open(&temp.file()).unwrap();
        assert_eq!(reread.blocks.iter().filter(|block| block.last).count(), 1);
        assert!(reread.blocks.last().unwrap().last);
    }

    #[test]
    fn a_picture_before_the_tags_stays_there() {
        let temp = Temp::new("picture-first");
        let vc = comments(&["TITLE=Song"]);
        let old = flac(b"", &[INFO, (6, &[8; 300]), (4, &vc), (1, &[0; 500])]);
        assert_eq!(kinds(&parse(&run(&temp, &old)).0), [0, 6, 4, 1]);
    }

    fn differing_range(old: &[u8], new: &[u8]) -> (usize, usize) {
        let start = old.iter().zip(new).take_while(|(a, b)| a == b).count();
        let same_end = old
            .iter()
            .rev()
            .zip(new.iter().rev())
            .take_while(|(a, b)| a == b);
        (start, old.len() - same_end.count())
    }

    #[test]
    fn a_crash_at_any_byte_of_an_edit_leaves_the_file_whole() {
        let temp = Temp::new("crash");
        let picture: Vec<u8> = (0..=255).cycle().take(1200).collect();
        let vc = comments(&["TITLE=Song", "ARTIST=Someone"]);
        let old = flac(b"", &[INFO, (4, &vc), (6, &picture), (1, &[0; 300])]);
        let new = run(&temp, &old);
        let (start, end) = differing_range(&old, &new);
        assert!(end - start > 1000);

        for written in 0..end - start {
            let mut torn = old[start..end].to_vec();
            torn[..written].copy_from_slice(&new[start..start + written]);
            let journal = temp.journal();
            fs::write(temp.file(), &old).unwrap();
            journal
                .record(
                    &temp.file(),
                    start as u64,
                    &old[start..end],
                    &new[start..end],
                )
                .unwrap();
            let mut damaged = old.clone();
            damaged[start..end].copy_from_slice(&torn);
            fs::write(temp.file(), &damaged).unwrap();
            journal.recover().unwrap();
            assert!(
                fs::read(temp.file()).unwrap() == old,
                "cut at byte {written}"
            );
        }

        // The whole edit landed: it's kept, not undone.
        let journal = temp.journal();
        fs::write(temp.file(), &new).unwrap();
        journal
            .record(
                &temp.file(),
                start as u64,
                &old[start..end],
                &new[start..end],
            )
            .unwrap();
        journal.recover().unwrap();
        assert!(fs::read(temp.file()).unwrap() == new);
        assert_eq!(
            fs::read_dir(temp.0.join("journal"))
                .unwrap()
                .filter(|item| item
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|kind| kind == "undo"))
                .count(),
            0
        );
    }

    #[test]
    fn a_crash_with_sectors_landing_out_of_order_leaves_the_file_whole() {
        let temp = Temp::new("sectors");
        let picture: Vec<u8> = (0..=255).cycle().take(9000).collect();
        let vc = comments(&["TITLE=Song"]);
        let old = flac(b"", &[INFO, (4, &vc), (6, &picture), (1, &[0; 300])]);
        let new = run(&temp, &old);
        let (start, end) = differing_range(&old, &new);

        let mut state = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..300 {
            let mut damaged = old.clone();
            for (sector, landed) in damaged[start..end]
                .chunks_mut(512)
                .zip(new[start..end].chunks(512))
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
                    start as u64,
                    &old[start..end],
                    &new[start..end],
                )
                .unwrap();
            fs::write(temp.file(), &damaged).unwrap();
            journal.recover().unwrap();
            assert!(fs::read(temp.file()).unwrap() == old);
        }
    }

    #[test]
    fn padding_before_the_tags_works_too() {
        let temp = Temp::new("before");
        let vc = comments(&["TITLE=Song"]);
        let old = flac(b"", &[INFO, (1, &[0; 500]), (4, &vc)]);
        let new = run(&temp, &old);
        assert_eq!(new.len(), old.len());
        let (blocks, audio) = parse(&new);
        assert_eq!(audio, AUDIO);
        assert_eq!(kinds(&blocks), [0, 4, 1]);
        assert_eq!(entries_of(&blocks)[1..], NEW_TAGS);
    }

    #[test]
    fn the_nearest_padding_is_used() {
        let temp = Temp::new("nearest");
        let vc = comments(&["TITLE=Song"]);
        let old = flac(
            b"",
            &[
                INFO,
                (1, &[0; 500]),
                (6, &[5; 300]),
                (4, &vc),
                (1, &[0; 400]),
            ],
        );
        let new = run(&temp, &old);
        let (blocks, _) = parse(&new);
        assert_eq!(blocks[1].1.len(), 500);
        assert!(blocks[4].1.len() < 400);
    }

    #[test]
    fn exactly_enough_padding_leaves_an_empty_block() {
        let temp = Temp::new("exact");
        let vc = comments(&["TITLE=Song"]);
        let need = NEW_TAGS.iter().map(|tag| tag.len() + 4).sum::<usize>();
        let padding = vec![0; need];
        let old = flac(b"", &[INFO, (4, &vc), (1, &padding)]);
        let new = run(&temp, &old);
        assert_eq!(new.len(), old.len());
        assert_eq!(parse(&new).0[2].1.len(), 0);
    }

    #[test]
    fn too_little_padding_rewrites_and_leaves_room_for_next_time() {
        let temp = Temp::new("rewrite");
        let picture = [3; 700];
        let vc = comments(&["TITLE=Song"]);
        let old = flac(b"", &[INFO, (4, &vc), (6, &picture), (1, &[0; 10])]);
        let new = run(&temp, &old);

        let (blocks, audio) = parse(&new);
        assert_eq!(audio, AUDIO);
        assert_eq!(kinds(&blocks), [0, 4, 1, 6]);
        assert_eq!(blocks[3].1, picture);
        assert_eq!(blocks[2].1.len(), NEW_PADDING);
        assert_eq!(
            fs::read_dir(&temp.0)
                .unwrap()
                .filter(|e| { e.as_ref().unwrap().file_name().as_bytes().starts_with(b".") })
                .count(),
            0,
            "temp file left behind"
        );
    }

    #[test]
    fn a_file_with_no_comment_block_gets_one() {
        let temp = Temp::new("none");
        let old = flac(b"", &[INFO, (3, &[1; 18])]);
        let new = run(&temp, &old);
        let (blocks, audio) = parse(&new);
        assert_eq!(audio, AUDIO);
        assert_eq!(kinds(&blocks), [0, 4, 1, 3]);
        assert_eq!(entries_of(&blocks), NEW_TAGS);
    }

    #[test]
    fn a_rewrite_keeps_the_file_mode() {
        use std::os::unix::fs::PermissionsExt;
        let temp = Temp::new("mode");
        fs::write(temp.file(), flac(b"", &[INFO, (4, &comments(&[]))])).unwrap();
        fs::set_permissions(temp.file(), fs::Permissions::from_mode(0o640)).unwrap();
        apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(
            fs::metadata(temp.file()).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn other_tags_keep_their_order_and_exact_bytes() {
        let temp = Temp::new("others");
        let latin1 = b"COMMENT=caf\xe9".to_vec();
        let entries = vec![
            b"zebra=1".to_vec(),
            latin1.clone(),
            b"Artist=A".to_vec(),
            b"no equals sign".to_vec(),
        ];
        let vc = comments_raw(&entries);
        let old = flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]);
        let new = run(&temp, &old);
        let body = &parse(&new).0[1].1;
        for entry in &entries {
            assert!(body.windows(entry.len()).any(|w| w == entry.as_slice()));
        }
        let text = entries_of(&parse(&new).0);
        assert_eq!(text[0], "zebra=1");
        assert_eq!(text[2], "Artist=A");
        assert_eq!(text[3], "no equals sign");
    }

    #[test]
    fn every_spelling_of_a_tag_becomes_one_upper_case_entry() {
        let temp = Temp::new("case");
        let vc = comments(&[
            "replaygain_track_gain=-1.00 dB",
            "TITLE=Song",
            "ReplayGain_Track_Gain=-2.00 dB",
            "replaygain_track_peak=0.988553",
        ]);
        let old = flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]);
        let text = entries_of(&parse(&run(&temp, &old)).0);
        assert_eq!(text[0], "TITLE=Song");
        assert_eq!(text[1..], NEW_TAGS);
    }

    #[test]
    fn stale_tags_go_and_r128_stays() {
        let temp = Temp::new("stale");
        let vc = comments(&[
            "REPLAYGAIN_TRACK_RANGE=5 dB",
            "R128_TRACK_GAIN=-100",
            "r128_album_gain=-5",
        ]);
        let old = flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]);
        let text = entries_of(&parse(&run(&temp, &old)).0);
        assert_eq!(text[..2], ["R128_TRACK_GAIN=-100", "r128_album_gain=-5"]);
        assert_eq!(text[2..], NEW_TAGS);
    }

    #[test]
    fn a_shrinking_block_leaves_clean_padding() {
        let temp = Temp::new("shrink");
        let long = format!("REPLAYGAIN_TRACK_RANGE={}", "x".repeat(300));
        let vc = comments(&[&long, "TITLE=Song"]);
        let old = flac(b"", &[INFO, (4, &vc), (1, &[0; 20])]);
        let new = run(&temp, &old);
        assert_eq!(new.len(), old.len());
        let padding = &parse(&new).0[2].1;
        assert!(padding.iter().all(|&b| b == 0));
        assert!(padding.len() > 20);
    }

    #[test]
    fn nothing_is_written_when_the_tags_are_already_right() {
        let temp = Temp::new("again");
        let vc = comments(&["TITLE=Song"]);
        let old = flac(b"", &[INFO, (4, &vc), (6, &[1; 40]), (1, &[0; 500])]);
        let new = run(&temp, &old);
        // A write would fail on a read-only file, so this proves nothing tried to.
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(temp.file(), fs::Permissions::from_mode(0o444)).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(changes, []);
        assert_eq!(fs::read(temp.file()).unwrap(), new);
    }

    #[test]
    fn an_id3v2_tag_in_front_is_kept() {
        let temp = Temp::new("id3");
        let mut prefix = b"ID3\x03\0\0\0\0\0\x05".to_vec();
        prefix.extend_from_slice(b"12345");
        let vc = comments(&["TITLE=Song"]);
        let old = flac(&prefix, &[INFO, (4, &vc), (1, &[0; 500])]);
        let new = run(&temp, &old);
        assert_eq!(new[..15], prefix[..]);
        assert_eq!(entries_of(&parse(&new).0)[1..], NEW_TAGS);
    }

    #[test]
    fn timestamps_are_kept_when_asked() {
        let temp = Temp::new("times");
        let vc = comments(&["TITLE=Song"]);
        fs::write(temp.file(), flac(b"", &[INFO, (4, &vc), (1, &[0; 500])])).unwrap();
        let then = std::time::SystemTime::UNIX_EPOCH
            + std::time::Duration::new(1_600_000_000, 123_456_789);
        OpenOptions::new()
            .write(true)
            .open(temp.file())
            .unwrap()
            .set_times(FileTimes::new().set_modified(then))
            .unwrap();
        let settings = Settings {
            preserve_timestamps: true,
            ..Settings::default()
        };
        apply(&temp.file(), &want(), &settings, &temp.journal()).unwrap();
        assert_eq!(fs::metadata(temp.file()).unwrap().modified().unwrap(), then);
    }

    #[test]
    fn no_undo_entry_is_left_after_a_write() {
        let temp = Temp::new("journal");
        let vc = comments(&["TITLE=Song"]);
        run(&temp, &flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]));
        assert_eq!(
            fs::read_dir(temp.0.join("journal"))
                .unwrap()
                .filter(|item| item
                    .as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|kind| kind == "undo"))
                .count(),
            0
        );
    }

    #[test]
    fn identity_fields_ignore_case() {
        let temp = Temp::new("identity");
        let vc = comments(&[
            "musicbrainz_albumid=rel",
            "Album=Name",
            "TRACKNUMBER=3/12",
            "discnumber=1",
        ]);
        fs::write(temp.file(), flac(b"", &[INFO, (4, &vc)])).unwrap();
        let identity = FlacFile::open(&temp.file()).unwrap().identity();
        assert_eq!(identity.albumid, "rel");
        assert_eq!(identity.album, "Name");
        assert_eq!(identity.track, "3/12");
        assert_eq!(identity.disc, "1");
        assert_eq!(identity.path, temp.file());
    }

    fn id3v1(title: &str, year: &[u8; 4]) -> Vec<u8> {
        let mut tag = vec![0; 128];
        tag[..3].copy_from_slice(b"TAG");
        tag[3..3 + title.len()].copy_from_slice(title.as_bytes());
        tag[93..97].copy_from_slice(year);
        tag[127] = 255;
        tag
    }

    #[test]
    fn id3v1_comes_off_and_the_audio_stays_where_it_was() {
        let temp = Temp::new("v1");
        let vc = comments(&["TITLE=Song", "DATE=1999"]);
        let old = flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]);
        let new = run(&temp, &[old.clone(), id3v1("Song", b"1999")].concat());
        assert_eq!(new.len(), old.len());
        assert_eq!(parse(&new).1, AUDIO);
    }

    #[test]
    fn id3v1_is_left_out_of_a_rewritten_file() {
        let temp = Temp::new("v1-rewrite");
        let vc = comments(&["TITLE=Song"]);
        let old = flac(b"", &[INFO, (4, &vc)]);
        let new = run(&temp, &[old, id3v1("Song", b"    ")].concat());
        assert_eq!(parse(&new).1, AUDIO);
    }

    #[test]
    fn what_only_old_tags_hold_becomes_comments() {
        let temp = Temp::new("v1-moved");
        let vc = comments(&["TITLE=Song, in Full"]);
        let old = flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]);
        fs::write(temp.file(), [old, id3v1("Song", b"1999")].concat()).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        let last = changes.last().unwrap();
        assert_eq!(last.old.as_deref(), Some("ID3v1"));
        assert_eq!(last.new.as_deref(), Some("moved into the file's tags"));
        let entries = entries_of(&parse(&fs::read(temp.file()).unwrap()).0);
        assert_eq!(entries[0], "TITLE=Song, in Full", "the comment wins");
        assert_eq!(entries[1], "DATE=1999");
    }

    #[test]
    fn right_tags_and_id3v1_mean_only_the_cut() {
        let temp = Temp::new("v1-only");
        let vc = comments(&["TITLE=Song", "DATE=1999"]);
        let tagged = run(&temp, &flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]));
        let with_v1 = [tagged.clone(), id3v1("Song", b"1999")].concat();
        fs::write(temp.file(), with_v1).unwrap();
        let changes = apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(fs::read(temp.file()).unwrap(), tagged);
        assert_eq!(
            apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap(),
            []
        );
    }

    #[test]
    fn lyrics_in_a_lyrics3_block_become_a_comment() {
        let temp = Temp::new("lyrics");
        let vc = comments(&["TITLE=Song"]);
        let old = flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]);
        let mut block = b"LYRICSBEGINLYR00010Some words".to_vec();
        let size = block.len();
        block.extend_from_slice(format!("{size:06}LYRICS200").as_bytes());
        let new = run(&temp, &[old, block, id3v1("Song", b"    ")].concat());
        let (blocks, audio) = parse(&new);
        assert_eq!(audio, AUDIO);
        assert!(entries_of(&blocks).contains(&"LYRICS=Some words".to_string()));
    }

    #[test]
    fn files_we_cannot_trust_are_refused_and_left_alone() {
        let temp = Temp::new("refuse");
        let vc = comments(&["TITLE=Song"]);
        let truncated = {
            let mut data = flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]);
            data.truncate(60);
            data
        };
        let mut damaged_vc = vc.clone();
        damaged_vc[10] = 0xff; // a comment count far larger than the block
        for (name, data) in [
            ("not flac", b"OggS and something else".to_vec()),
            ("empty", Vec::new()),
            ("two comment blocks", flac(b"", &[INFO, (4, &vc), (4, &vc)])),
            ("truncated", truncated),
            ("damaged comments", flac(b"", &[INFO, (4, &damaged_vc)])),
            ("invalid block type", flac(b"", &[INFO, (127, &[0; 4])])),
        ] {
            fs::write(temp.file(), &data).unwrap();
            let result = apply(&temp.file(), &want(), &Settings::default(), &temp.journal());
            assert!(matches!(result, Err(TagError::Invalid(_))), "{name}");
            assert_eq!(fs::read(temp.file()).unwrap(), data, "{name}");
        }
    }

    fn no_temporary_files(temp: &Temp) -> bool {
        fs::read_dir(&temp.0).unwrap().all(|entry| {
            !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".draudio")
        })
    }

    #[test]
    fn a_new_file_that_fails_its_guard_never_takes_the_old_ones_place() {
        let temp = Temp::new("swap-refused");
        let vc = comments(&["TITLE=Song"]);
        let data = flac(b"", &[INFO, (4, &vc)]); // no padding, so this has to rewrite
        fs::write(temp.file(), &data).unwrap();
        let journal = temp.journal();
        let path = temp.file();
        journal.guard(&path, Arc::new(|_: &Path| Err("no".to_string())));

        let error = apply(&path, &want(), &Settings::default(), &journal).unwrap_err();
        assert!(matches!(error, TagError::Unproven(_)), "{error}");
        assert_eq!(fs::read(&path).unwrap(), data);
        assert!(no_temporary_files(&temp));
    }

    #[test]
    fn the_guard_sees_the_new_file_before_the_swap() {
        let temp = Temp::new("swap-seen");
        let vc = comments(&["TITLE=Song"]);
        let data = flac(b"", &[INFO, (4, &vc)]);
        fs::write(temp.file(), &data).unwrap();
        let journal = temp.journal();
        let path = temp.file();
        let old_path = path.clone();
        journal.guard(
            &path,
            Arc::new(move |new: &Path| {
                assert_ne!(new, old_path, "that's the old file");
                let new = fs::read(new).unwrap();
                assert!(new.windows(11).any(|bytes| bytes == b"REPLAYGAIN_"));
                Ok(())
            }),
        );
        apply(&path, &want(), &Settings::default(), &journal).unwrap();
        assert_eq!(journal.prove(&path).unwrap(), None);
        assert_ne!(fs::read(&path).unwrap(), data);
        assert!(no_temporary_files(&temp));
    }

    #[test]
    fn tags_from_other_gain_tools_come_off() {
        let temp = Temp::new("other-tools");
        let vc = comments(&[
            "TITLE=Song",
            "REPLAYGAIN_ALGORITHM=ITU-R BS.1770",
            "replaygain_reference_algorithm=EBU R128",
            "replaygain_track_minmax=100,200",
            "REPLAYGAIN_ALBUM_MINMAX=90,210",
        ]);
        let written = run(&temp, &flac(b"", &[INFO, (4, &vc), (1, &[0; 500])]));
        let text = String::from_utf8_lossy(&written).to_ascii_uppercase();
        assert!(!text.contains("ALGORITHM"));
        assert!(!text.contains("MINMAX"));
        assert!(text.contains("TITLE=SONG"));
    }
}
