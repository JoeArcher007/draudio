//! MP4 and M4A (ISO/IEC 14496-12). Tags live in `moov/udta/meta/ilst`, the way iTunes lays them
//! out. `moov` also holds offsets into the audio, so if the audio moves, they all have to move
//! with it (`docs/SPEC.md` §3).

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use super::{
    Change, Entry, LAYOUT, Stored, TagError, Tidy, changed_ranges, diff, edited, gains_last,
    keeping_times, layout, swap_in,
};
use crate::grouping::{Identity, or_else};
use crate::journal::{Edit, Journal};
use crate::settings::Settings;
use crate::values::{RG_TAGS, Wanted};

const ITUNES: &[u8] = b"com.apple.iTunes";
const FREEFORM: [u8; 4] = *b"----";
const TEXT_DATA: u32 = 1;
const HEADER_LEN: usize = 8;
const VERSION_LEN: usize = 4;

/// Room to leave when a file has to be rewritten anyway, so that it only happens once.
const NEW_PADDING: usize = 4096;

/// One atom in a buffer. `body` is where its header ends.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Atom {
    pub kind: [u8; 4],
    pub start: usize,
    pub body: usize,
    pub end: usize,
}

/// The atoms in `data[start..end]`, or None if they don't add up.
pub(crate) fn children(data: &[u8], start: usize, end: usize) -> Option<Vec<Atom>> {
    let mut atoms = Vec::new();
    let mut at = start;
    while at < end {
        let header = data.get(at..(at + HEADER_LEN).min(end))?;
        let size = u32::from_be_bytes(header.get(..4)?.try_into().ok()?) as usize;
        let kind: [u8; 4] = header.get(4..8)?.try_into().ok()?;
        let (len, body) = match size {
            0 => (end - at, at + HEADER_LEN),
            1 => {
                let wide = data.get(at + HEADER_LEN..at + 16)?;
                let wide = u64::from_be_bytes(wide.try_into().ok()?);
                (usize::try_from(wide).ok()?, at + 16)
            }
            _ => (size, at + HEADER_LEN),
        };
        let atom_end = at.checked_add(len)?;
        if atom_end > end || body > atom_end {
            return None;
        }
        atoms.push(Atom {
            kind,
            start: at,
            body,
            end: atom_end,
        });
        at = atom_end;
    }
    Some(atoms)
}

/// (kind, start, length)
type TopAtom = ([u8; 4], u64, u64);

/// A file's top-level atoms. The last can run past the end of the file if the file was cut off,
/// which is the audio's problem and not the tags'.
fn top_level(file: &mut File, file_len: u64) -> io::Result<Option<Vec<TopAtom>>> {
    let mut atoms = Vec::new();
    let mut at = 0;
    while at < file_len {
        let mut header = [0; 16];
        let read = file.read_at(&mut header, at)?;
        if read < HEADER_LEN {
            return Ok(None);
        }
        let size = u32::from_be_bytes(header[..4].try_into().unwrap());
        let kind: [u8; 4] = header[4..8].try_into().unwrap();
        let len = match size {
            0 => file_len - at,
            1 if read == header.len() => u64::from_be_bytes(header[8..16].try_into().unwrap()),
            _ => u64::from(size),
        };
        if len < HEADER_LEN as u64 {
            return Ok(None);
        }
        atoms.push((kind, at, len));
        at = at.saturating_add(len);
    }
    Ok(Some(atoms))
}

/// The `moov` atom and where it starts, or None if the file doesn't have one it can trust.
pub(crate) fn read_moov(file: &mut File) -> io::Result<Option<(Vec<u8>, u64)>> {
    let file_len = file.metadata()?.len();
    let Some(atoms) = top_level(file, file_len)? else {
        return Ok(None);
    };
    let Some(&(_, start, len)) = atoms.iter().find(|atom| &atom.0 == b"moov") else {
        return Ok(None);
    };
    if start + len > file_len {
        return Ok(None);
    }
    let mut moov = vec![0; len as usize];
    file.read_exact_at(&mut moov, start)?;
    Ok(Some((moov, start)))
}

/// One tag in `ilst`, as the bytes of its whole atom.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item(Vec<u8>);

impl Item {
    fn kind(&self) -> &[u8] {
        &self.0[4..8]
    }

    fn parts(&self) -> Vec<Atom> {
        children(&self.0, HEADER_LEN, self.0.len()).unwrap_or_default()
    }

    /// The payload of each `data` atom in it.
    fn values(&self) -> Vec<&[u8]> {
        self.parts()
            .iter()
            .filter(|part| &part.kind == b"data")
            .filter_map(|part| self.0.get(part.body + 8..part.end))
            .collect()
    }

    /// The name of a `----` tag that's in iTunes' namespace.
    fn name(&self) -> Option<String> {
        if self.kind() != FREEFORM {
            return None;
        }
        let parts = self.parts();
        let text = |kind: &[u8; 4]| {
            let part = parts.iter().find(|part| &part.kind == kind)?;
            self.0.get(part.body + VERSION_LEN..part.end)
        };
        (text(b"mean")? == ITUNES)
            .then(|| String::from_utf8_lossy(text(b"name").unwrap_or_default()).into_owned())
    }

    fn text(&self) -> String {
        let values: Vec<_> = self
            .values()
            .iter()
            .map(|value| String::from_utf8_lossy(value).into_owned())
            .collect();
        values.join("; ")
    }

    /// The first number in a `trkn` or `disk` tag.
    fn number(&self) -> String {
        let values = self.values();
        match values.first() {
            Some([_, _, high, low, ..]) => u16::from_be_bytes([*high, *low]).to_string(),
            _ => String::new(),
        }
    }

    /// The total after the number, as `disk` and `trkn` give it, or nothing if it's 0 or missing.
    fn total(&self) -> String {
        match self.values().first() {
            Some([_, _, _, _, high, low, ..]) if [*high, *low] != [0, 0] => {
                u16::from_be_bytes([*high, *low]).to_string()
            }
            _ => String::new(),
        }
    }
}

impl Entry for Item {
    fn key(&self) -> Option<String> {
        self.name()
    }

    fn size(&self) -> usize {
        self.0.len()
    }
}

fn atom(kind: &[u8; 4], parts: &[&[u8]]) -> Vec<u8> {
    let len = HEADER_LEN + parts.iter().map(|part| part.len()).sum::<usize>();
    let mut out = Vec::with_capacity(len);
    out.extend_from_slice(&(len as u32).to_be_bytes());
    out.extend_from_slice(kind);
    for part in parts {
        out.extend_from_slice(part);
    }
    out
}

fn free_atom(len: usize) -> Vec<u8> {
    if len == 0 {
        Vec::new()
    } else {
        atom(b"free", &[&vec![0; len - HEADER_LEN]])
    }
}

/// True if a `free` atom of exactly this size can exist, which takes its 8-byte header, or none.
fn fits_free(len: usize) -> bool {
    len == 0 || len >= HEADER_LEN
}

fn gain_item(key: &str, value: &str) -> Item {
    let mean = atom(b"mean", &[&[0; VERSION_LEN], ITUNES]);
    let name = atom(b"name", &[&[0; VERSION_LEN], key.as_bytes()]);
    let data = atom(
        b"data",
        &[&TEXT_DATA.to_be_bytes(), &[0; 4], value.as_bytes()],
    );
    Item(atom(&FREEFORM, &[&mean, &name, &data]))
}

pub struct Mp4File {
    path: PathBuf,
    moov: Vec<u8>,
    moov_at: u64,
    /// The length of a `free` atom right after `moov`, or 0.
    free_after_moov: u64,
    file_len: u64,
    udta: Option<Atom>,
    meta: Option<Atom>,
    /// `ilst`, and how far into `moov` it and any `free` right after it run.
    ilst: Option<(Atom, usize)>,
    items: Vec<Item>,
}

fn invalid(path: &Path, message: &str) -> TagError {
    TagError::Invalid(format!("{}: {message}", crate::text::shown(path)))
}

/// Where `meta`'s children start: QuickTime leaves out the four bytes of version that MP4 has.
fn meta_children(moov: &[u8], meta: &Atom) -> usize {
    let quicktime = moov.get(meta.body + 4..meta.body + 8) == Some(b"hdlr".as_slice());
    meta.body + if quicktime { 0 } else { VERSION_LEN }
}

impl Mp4File {
    pub fn open(path: &Path) -> Result<Mp4File, TagError> {
        let mut file = File::open(path)?;
        let file_len = file.metadata()?.len();
        let mut brand = [0; 8];
        if file.read(&mut brand)? < brand.len() || &brand[4..] != b"ftyp" {
            return Err(invalid(path, "not an MP4 file"));
        }
        let atoms =
            top_level(&mut file, file_len)?.ok_or_else(|| invalid(path, "damaged MP4 file"))?;
        if atoms.iter().any(|atom| &atom.0 == b"moof") {
            return Err(invalid(path, "fragmented MP4 files aren't supported"));
        }
        let (moov, moov_at) = read_moov(&mut file)?.ok_or_else(|| invalid(path, "no moov atom"))?;
        let damaged = || invalid(path, "damaged moov atom");
        let moov_atom = *children(&moov, 0, moov.len())
            .ok_or_else(damaged)?
            .first()
            .ok_or_else(damaged)?;
        if moov_atom.body != HEADER_LEN {
            return Err(invalid(path, "64-bit moov atoms aren't supported"));
        }

        let next = moov_at + moov.len() as u64;
        let free_after_moov = atoms
            .iter()
            .find(|atom| atom.1 == next && &atom.0 == b"free")
            .map_or(0, |atom| atom.2);

        let mut mp4 = Mp4File {
            path: path.to_path_buf(),
            moov,
            moov_at,
            free_after_moov,
            file_len,
            udta: None,
            meta: None,
            ilst: None,
            items: Vec::new(),
        };
        mp4.find_tags(moov_atom).ok_or_else(damaged)?;
        Ok(mp4)
    }

    fn find_tags(&mut self, moov_atom: Atom) -> Option<()> {
        let moov = &self.moov;
        let find = |atoms: &[Atom], kind: &[u8; 4]| atoms.iter().position(|a| &a.kind == kind);

        let kids = children(moov, moov_atom.body, moov_atom.end)?;
        let Some(udta) = find(&kids, b"udta").map(|at| kids[at]) else {
            return Some(());
        };
        let kids = children(moov, udta.body, udta.end)?;
        let meta = find(&kids, b"meta").map(|at| kids[at]);
        self.udta = Some(udta);
        let Some(meta) = meta else {
            return Some(());
        };
        let kids = children(moov, meta_children(moov, &meta), meta.end)?;
        let list = find(&kids, b"ilst");
        self.meta = Some(meta);
        let Some(list) = list else {
            return Some(());
        };
        let ilst = kids[list];
        let room_end = kids
            .get(list + 1)
            .filter(|next| &next.kind == b"free")
            .map_or(ilst.end, |free| free.end);
        let items = children(moov, ilst.body, ilst.end)?
            .iter()
            .map(|item| Item(moov[item.start..item.end].to_vec()))
            .collect();
        self.items = items;
        self.ilst = Some((ilst, room_end));
        Some(())
    }

    fn item(&self, kind: &[u8; 4]) -> Option<&Item> {
        self.items.iter().find(|item| item.kind() == kind)
    }

    fn freeform(&self, name: &str) -> String {
        let held = |item: &&Item| {
            item.name()
                .is_some_and(|key| key.eq_ignore_ascii_case(name))
        };
        self.items
            .iter()
            .find(held)
            .map(Item::text)
            .unwrap_or_default()
    }

    /// Everything this file needs: new gain tags, and with `tidy` the gain tags last.
    fn planned(&self, want: &Wanted, tidy: Tidy) -> Vec<Change> {
        let mut changes = diff(&self.stored(), want, false);
        if tidy.wanted() && !gains_last(&self.items) {
            changes.push(layout("gain tags before others", "gain tags last"));
        }
        changes
    }

    pub fn identity(&self) -> Identity {
        Identity {
            path: self.path.clone(),
            albumid: self.freeform("MusicBrainz Album Id"),
            recordingid: self.freeform("MusicBrainz Track Id"),
            releasetrackid: self.freeform("MusicBrainz Release Track Id"),
            album: self.item(b"\xa9alb").map(Item::text).unwrap_or_default(),
            artist: or_else(
                self.item(b"aART").map(Item::text).unwrap_or_default(),
                || self.item(b"\xa9ART").map(Item::text).unwrap_or_default(),
            ),
            disc: self.item(b"disk").map(Item::number).unwrap_or_default(),
            discs: self.item(b"disk").map(Item::total).unwrap_or_default(),
            track: self.item(b"trkn").map(Item::number).unwrap_or_default(),
        }
    }

    /// Every gain tag in the file, in any letter case.
    pub fn stored(&self) -> Vec<Stored> {
        self.items
            .iter()
            .filter_map(|item| {
                let key = item.name()?;
                RG_TAGS
                    .iter()
                    .any(|name| key.eq_ignore_ascii_case(name))
                    .then(|| Stored {
                        key,
                        value: item.text(),
                    })
            })
            .collect()
    }

    /// `moov` with `items` for tags and `padding` bytes of `free` right after them.
    fn new_moov(&self, items: &[Item], padding: usize) -> Vec<u8> {
        let list: Vec<&[u8]> = items.iter().map(|item| item.0.as_slice()).collect();
        let ilst = [atom(b"ilst", &list), free_atom(padding)].concat();
        let hdlr = atom(b"hdlr", &[&[0; 8], b"mdirappl", &[0; 9]]);

        // What's replaced, what goes there, and the atoms that have to grow around it.
        let moov_end = self.moov.len();
        let (span, new, around): (_, Vec<u8>, Vec<usize>) = match (self.ilst, self.meta, self.udta)
        {
            (Some((ilst_atom, room_end)), Some(meta), Some(udta)) => (
                ilst_atom.start..room_end,
                ilst,
                vec![meta.start, udta.start, 0],
            ),
            (None, Some(meta), Some(udta)) => {
                (meta.end..meta.end, ilst, vec![meta.start, udta.start, 0])
            }
            (_, None, Some(udta)) => {
                let meta = atom(b"meta", &[&[0; VERSION_LEN], &hdlr, &ilst]);
                (udta.end..udta.end, meta, vec![udta.start, 0])
            }
            _ => {
                let meta = atom(b"meta", &[&[0; VERSION_LEN], &hdlr, &ilst]);
                (moov_end..moov_end, atom(b"udta", &[&meta]), vec![0])
            }
        };

        let growth = new.len() as i64 - span.len() as i64;
        let mut out = Vec::with_capacity(self.moov.len() + new.len());
        out.extend_from_slice(&self.moov[..span.start]);
        out.extend_from_slice(&new);
        out.extend_from_slice(&self.moov[span.end..]);
        for at in around {
            let size = u32::from_be_bytes(out[at..at + 4].try_into().unwrap());
            let size = (i64::from(size) + growth) as u32;
            out[at..at + 4].copy_from_slice(&size.to_be_bytes());
        }
        out
    }

    /// How many bytes `ilst` and the `free` after it take up now.
    fn room(&self) -> Option<usize> {
        self.ilst.map(|(ilst, room_end)| room_end - ilst.start)
    }

    /// Swap in the new tags without moving the audio. False if there isn't room.
    fn write_in_place(&self, items: &[Item], journal: &Journal) -> Result<bool, TagError> {
        let list_len = HEADER_LEN + items.iter().map(|item| item.0.len()).sum::<usize>();

        // The room right after the tags.
        if let Some(room) = self.room()
            && room >= list_len
            && fits_free(room - list_len)
        {
            let new = self.new_moov(items, room - list_len);
            self.write_edits(self.moov_at, &self.moov, &new, journal)?;
            return Ok(true);
        }

        // A `free` atom after `moov`, which `moov` can grow into.
        let total = self.free_after_moov as usize;
        if total >= HEADER_LEN {
            for padding in [NEW_PADDING, 0] {
                let new_moov = self.new_moov(items, padding);
                let grown = new_moov.len().saturating_sub(self.moov.len());
                if new_moov.len() >= self.moov.len() && grown <= total && fits_free(total - grown) {
                    self.grow_into_free(&new_moov, total - grown, journal)?;
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn grow_into_free(
        &self,
        new_moov: &[u8],
        left: usize,
        journal: &Journal,
    ) -> Result<(), TagError> {
        let len = self.moov.len() + self.free_after_moov as usize;
        let mut old = vec![0; len];
        File::open(&self.path)?.read_exact_at(&mut old, self.moov_at)?;
        let mut new = old.clone();
        new[..new_moov.len()].copy_from_slice(new_moov);
        if left > 0 {
            let at = new_moov.len();
            new[at..at + 4].copy_from_slice(&(left as u32).to_be_bytes());
            new[at + 4..at + 8].copy_from_slice(b"free");
        }
        self.write_edits(self.moov_at, &old, &new, journal)
    }

    fn write_edits(
        &self,
        start: u64,
        old: &[u8],
        new: &[u8],
        journal: &Journal,
    ) -> Result<(), TagError> {
        let ranges = changed_ranges(old, new);
        if ranges.is_empty() {
            return Ok(());
        }
        let edits: Vec<Edit> = ranges
            .iter()
            .map(|range| Edit {
                offset: start + range.start as u64,
                old: &old[range.clone()],
                new: &new[range.clone()],
            })
            .collect();
        journal.replace_all(&self.path, &edits)?;
        Ok(())
    }

    /// The tags don't fit, so the audio has to move, and every offset into it with it.
    fn rewrite(&self, items: &[Item], journal: &Journal) -> Result<(), TagError> {
        let mut new = self.new_moov(items, NEW_PADDING);
        let shift = new.len() as i64 - self.moov.len() as i64;
        shift_offsets(&mut new, self.moov_at, shift)
            .ok_or_else(|| invalid(&self.path, "the audio offsets don't fit after the move"))?;
        swap_in(&self.path, journal, |source, out| {
            io::copy(&mut (&mut *source).take(self.moov_at), out)?;
            out.write_all(&new)?;
            source.seek(SeekFrom::Start(self.moov_at + self.moov.len() as u64))?;
            io::copy(source, out)?;
            Ok(())
        })
    }
}

/// Moves every chunk offset past `moov_at` by `shift`, in every track. None if one won't fit.
fn shift_offsets(moov: &mut [u8], moov_at: u64, shift: i64) -> Option<()> {
    let tables = offset_tables(moov)?;
    let moved = |offset: u64| -> Option<u64> {
        if offset > moov_at {
            offset.checked_add_signed(shift)
        } else {
            Some(offset)
        }
    };
    for table in tables {
        let wide = &table.kind == b"co64";
        let width = if wide { 8 } else { 4 };
        let count = u32::from_be_bytes(moov.get(table.body + 4..table.body + 8)?.try_into().ok()?);
        let first = table.body + 8;
        if first.checked_add(count as usize * width)? > table.end {
            return None;
        }
        for index in 0..count as usize {
            let entry = &mut moov[first + index * width..first + (index + 1) * width];
            if wide {
                let offset = u64::from_be_bytes((&*entry).try_into().ok()?);
                entry.copy_from_slice(&moved(offset)?.to_be_bytes());
            } else {
                let offset = u32::from_be_bytes((&*entry).try_into().ok()?);
                let offset = u32::try_from(moved(u64::from(offset))?).ok()?;
                entry.copy_from_slice(&offset.to_be_bytes());
            }
        }
    }
    Some(())
}

/// Every `stco` and `co64` atom in `moov`.
fn offset_tables(moov: &[u8]) -> Option<Vec<Atom>> {
    fn walk(moov: &[u8], start: usize, end: usize, found: &mut Vec<Atom>) -> Option<()> {
        for atom in children(moov, start, end)? {
            match &atom.kind {
                b"moov" | b"trak" | b"mdia" | b"minf" | b"stbl" => {
                    walk(moov, atom.body, atom.end, found)?
                }
                b"stco" | b"co64" => found.push(atom),
                _ => {}
            }
        }
        Some(())
    }
    let mut found = Vec::new();
    walk(moov, 0, moov.len(), &mut found)?;
    Some(found)
}

/// What `apply` would change, without writing anything.
pub fn plan(path: &Path, want: &Wanted, tidy: Tidy) -> Result<Vec<Change>, TagError> {
    Ok(Mp4File::open(path)?.planned(want, tidy))
}

/// Bring a file's gain tags in line with `want` and verify the result. Returns what changed, and
/// doesn't open the file for writing at all if that's nothing.
pub fn apply(
    path: &Path,
    want: &Wanted,
    settings: &Settings,
    journal: &Journal,
) -> Result<Vec<Change>, TagError> {
    let file = Mp4File::open(path)?;
    let planned = file.planned(want, Tidy::of(settings));
    if planned.is_empty() {
        return Ok(planned);
    }
    let tidy = planned.iter().any(|change| change.name == LAYOUT);
    let changes = diff(&file.stored(), want, false);
    let items = edited(&file.items, &changes, tidy, gain_item);
    keeping_times(path, settings, || {
        if !file.write_in_place(&items, journal)? {
            file.rewrite(&items, journal)?;
        }
        Ok(())
    })?;

    let written = Mp4File::open(path)?;
    let left = diff(&written.stored(), want, false);
    if !left.is_empty() {
        let names: Vec<_> = left.iter().map(|change| change.name).collect();
        return Err(TagError::Unverified(names.join(", ")));
    }
    if written.items != items {
        return Err(TagError::Unverified("the other tags".to_string()));
    }
    let audio = |mp4: &Mp4File| mp4.file_len - mp4.moov.len() as u64 - mp4.free_after_moov;
    if audio(&written) != audio(&file) {
        return Err(TagError::Unverified("the audio's length".to_string()));
    }
    Ok(planned)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::rsgain::{AlbumScans, Measurement, Scan};
    use crate::values::wanted_tags;
    use std::fs;

    /// Three chunks of audio, each different, so that a wrong offset shows.
    pub(crate) const CHUNKS: [&[u8]; 3] = [b"first chunk..", b"second chunk...", b"third chunk."];

    pub(crate) fn text_item(kind: &[u8; 4], value: &str) -> Vec<u8> {
        let data = atom(
            b"data",
            &[&TEXT_DATA.to_be_bytes(), &[0; 4], value.as_bytes()],
        );
        atom(kind, &[&data])
    }

    fn freeform(name: &str, value: &str) -> Vec<u8> {
        gain_item(name, value).0
    }

    fn cover(len: usize) -> Vec<u8> {
        let picture: Vec<u8> = (0..=255).cycle().take(len).collect();
        let data = atom(b"data", &[&13u32.to_be_bytes(), &[0; 4], &picture]);
        atom(b"covr", &[&data])
    }

    fn table(kind: &[u8; 4], offsets: &[u64]) -> Vec<u8> {
        let mut body = vec![0; 4];
        body.extend_from_slice(&(offsets.len() as u32).to_be_bytes());
        for &offset in offsets {
            if kind == b"co64" {
                body.extend_from_slice(&offset.to_be_bytes());
            } else {
                body.extend_from_slice(&(offset as u32).to_be_bytes());
            }
        }
        atom(kind, &[&body])
    }

    fn track(kind: &[u8; 4], offsets: &[u64]) -> Vec<u8> {
        let stbl = atom(b"stbl", &[&table(kind, offsets)]);
        atom(b"trak", &[&atom(b"mdia", &[&atom(b"minf", &[&stbl])])])
    }

    #[derive(Clone)]
    pub(crate) struct Layout {
        pub items: Vec<Vec<u8>>,
        pub meta_free: usize,
        pub top_free: usize,
        pub moov_last: bool,
        pub tracks: usize,
        pub table: [u8; 4],
        /// Which of `udta`, `meta` and `ilst` to leave out: 3 for all of them, 1 for just `ilst`.
        pub missing: usize,
    }

    pub(crate) fn layout(items: Vec<Vec<u8>>, meta_free: usize) -> Layout {
        Layout {
            items,
            meta_free,
            top_free: 0,
            moov_last: false,
            tracks: 1,
            table: *b"stco",
            missing: 0,
        }
    }

    fn tags() -> Vec<Vec<u8>> {
        vec![
            text_item(b"\xa9nam", "Song"),
            cover(50_000),
            text_item(b"\xa9ART", "Someone"),
        ]
    }

    fn moov(layout: &Layout, offsets: &[u64]) -> Vec<u8> {
        let list: Vec<&[u8]> = layout.items.iter().map(Vec::as_slice).collect();
        let hdlr = atom(b"hdlr", &[&[0; 8], b"mdirappl", &[0; 9]]);
        let ilst = atom(b"ilst", &list);
        let free = free_atom(layout.meta_free);
        let meta_body: Vec<u8> = if layout.missing > 0 {
            [&[0; 4][..], &hdlr].concat()
        } else {
            [&[0; 4][..], &hdlr, &ilst, &free].concat()
        };
        let meta = atom(b"meta", &[&meta_body]);
        let extra = atom(b"Xtra", &[b"something after meta"]);
        let udta = if layout.missing > 1 {
            atom(b"udta", &[&extra])
        } else {
            atom(b"udta", &[&meta, &extra])
        };
        let tracks: Vec<u8> = (0..layout.tracks)
            .flat_map(|_| track(&layout.table, offsets))
            .collect();
        let mvhd = atom(b"mvhd", &[&[1; 100]]);
        if layout.missing > 2 {
            atom(b"moov", &[&mvhd, &tracks])
        } else {
            atom(b"moov", &[&mvhd, &tracks, &udta])
        }
    }

    pub(crate) fn build(layout: &Layout) -> Vec<u8> {
        let ftyp = atom(b"ftyp", &[b"M4A \0\0\0\0M4A mp42"]);
        let top_free = free_atom(layout.top_free);
        let mdat = atom(b"mdat", &[CHUNKS[0], CHUNKS[1], CHUNKS[2]]);
        let moov_len = moov(layout, &[0; 3]).len();
        let audio_at = if layout.moov_last {
            ftyp.len() + HEADER_LEN
        } else {
            ftyp.len() + moov_len + top_free.len() + HEADER_LEN
        } as u64;
        let first = audio_at;
        let second = first + CHUNKS[0].len() as u64;
        let third = second + CHUNKS[1].len() as u64;
        let moov = moov(layout, &[first, second, third]);
        if layout.moov_last {
            [ftyp, mdat, moov].concat()
        } else {
            [ftyp, moov, top_free, mdat].concat()
        }
    }

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("draudio-mp4-{}-{name}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("song.m4a")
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

    fn run(temp: &Temp, data: &[u8]) -> Vec<u8> {
        fs::write(temp.file(), data).unwrap();
        apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap();
        fs::read(temp.file()).unwrap()
    }

    /// Every table's offsets, found without any code from above.
    fn offsets_of(data: &[u8]) -> Vec<Vec<u64>> {
        let mut found = Vec::new();
        let mut at = 0;
        while at + 16 < data.len() {
            let kind = &data[at + 4..at + 8];
            if kind == b"stco" || kind == b"co64" {
                let width = if kind == b"stco" { 4 } else { 8 };
                let entries = (0..3).map(|i| {
                    let start = at + 16 + i * width;
                    data[start..start + width]
                        .iter()
                        .fold(0u64, |n, &b| (n << 8) | u64::from(b))
                });
                found.push(entries.collect());
            }
            at += 1;
        }
        found
    }

    /// The audio still has to be exactly where each table says.
    fn assert_audio_found(data: &[u8]) {
        let tables = offsets_of(data);
        assert!(!tables.is_empty());
        for table in tables {
            for (offset, chunk) in table.iter().zip(CHUNKS) {
                let at = *offset as usize;
                assert_eq!(&data[at..at + chunk.len()], chunk, "offset {offset}");
            }
        }
    }

    fn top_kinds(data: &[u8]) -> Vec<String> {
        children(data, 0, data.len())
            .unwrap()
            .iter()
            .map(|atom| String::from_utf8_lossy(&atom.kind).into_owned())
            .collect()
    }

    fn opened(data: &[u8], temp: &Temp) -> Mp4File {
        fs::write(temp.file(), data).unwrap();
        Mp4File::open(&temp.file()).unwrap()
    }

    fn names(file: &Mp4File) -> Vec<String> {
        file.items.iter().filter_map(Item::name).collect()
    }

    const GAIN_NAMES: [&str; 4] = [
        "REPLAYGAIN_ALBUM_GAIN",
        "REPLAYGAIN_ALBUM_PEAK",
        "REPLAYGAIN_TRACK_GAIN",
        "REPLAYGAIN_TRACK_PEAK",
    ];

    #[test]
    fn room_after_the_tags_pays_for_new_ones() {
        let temp = Temp::new("room");
        let old = build(&layout(tags(), 2000));
        let new = run(&temp, &old);

        assert_eq!(new.len(), old.len());
        assert_audio_found(&new);
        let file = opened(&new, &temp);
        assert_eq!(names(&file), GAIN_NAMES);
        assert_eq!(file.items[0].0, tags()[0]);
        assert_eq!(file.items[1].0, tags()[1], "the picture keeps its bytes");
        assert_eq!(file.items[2].0, tags()[2]);
    }

    #[test]
    fn an_edit_leaves_the_picture_alone() {
        let temp = Temp::new("small");
        let old = build(&layout(tags(), 2000));
        let new = run(&temp, &old);
        let ranges = changed_ranges(&old, &new);
        assert_eq!(ranges.len(), 2, "the list's size, and its end: {ranges:?}");
        let touched: usize = ranges.iter().map(|range| range.len()).sum();
        assert!(touched < 1000, "{touched} bytes");
    }

    #[test]
    fn values_are_utf8_text_in_itunes_namespace() {
        let temp = Temp::new("values");
        let file = opened(&run(&temp, &build(&layout(tags(), 2000))), &temp);
        let item = file
            .items
            .iter()
            .find(|i| i.name().as_deref() == Some("REPLAYGAIN_TRACK_GAIN"));
        let item = item.unwrap();
        assert_eq!(item.text(), "-6.54 dB");
        let data = item
            .parts()
            .into_iter()
            .find(|p| &p.kind == b"data")
            .unwrap();
        assert_eq!(item.0[data.body..data.body + 8], [0, 0, 0, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn right_tags_mean_nothing_is_written() {
        let temp = Temp::new("nothing");
        let first = run(&temp, &build(&layout(tags(), 2000)));
        let stamp = fs::metadata(temp.file()).unwrap().modified().unwrap();
        assert_eq!(
            apply(&temp.file(), &want(), &Settings::default(), &temp.journal()).unwrap(),
            []
        );
        assert_eq!(fs::read(temp.file()).unwrap(), first);
        assert_eq!(
            fs::metadata(temp.file()).unwrap().modified().unwrap(),
            stamp
        );
    }

    #[test]
    fn a_lower_case_key_becomes_upper_case_without_moving_anything() {
        let temp = Temp::new("case");
        let mut items = vec![
            freeform("replaygain_album_gain", "-7.10 dB"),
            freeform("replaygain_album_peak", "1.020000"),
            freeform("replaygain_track_gain", "-6.54 dB"),
            freeform("replaygain_track_peak", "0.988553"),
        ];
        items.extend(tags());
        let old = build(&layout(items, 500));
        let new = run(&temp, &old);
        assert_eq!(new.len(), old.len());
        assert_audio_found(&new);
        let file = opened(&new, &temp);
        assert_eq!(names(&file), GAIN_NAMES);
        assert_eq!(file.item(b"\xa9ART").unwrap().0, tags()[2], "still last");
        assert_eq!(file.items.last().unwrap().kind(), b"\xa9ART");
    }

    #[test]
    fn the_same_tag_twice_ends_up_as_one() {
        let temp = Temp::new("twice");
        let items = vec![
            freeform("REPLAYGAIN_TRACK_GAIN", "-6.54 dB"),
            freeform("replaygain_track_gain", "-6.54 dB"),
        ];
        let file = opened(&run(&temp, &build(&layout(items, 2000))), &temp);
        assert_eq!(names(&file), GAIN_NAMES);
    }

    #[test]
    fn stale_tags_are_removed() {
        let temp = Temp::new("stale");
        let items = vec![freeform("REPLAYGAIN_REFERENCE_LOUDNESS", "-18.00 LUFS")];
        let new = run(&temp, &build(&layout(items, 2000)));
        assert_eq!(names(&opened(&new, &temp)), GAIN_NAMES);
        assert_audio_found(&new);
    }

    #[test]
    fn a_tag_outside_itunes_namespace_isnt_a_gain_tag() {
        let temp = Temp::new("namespace");
        let mean = atom(b"mean", &[&[0; 4], b"org.example"]);
        let name = atom(b"name", &[&[0; 4], b"REPLAYGAIN_TRACK_GAIN"]);
        let data = atom(b"data", &[&[0, 0, 0, 1], &[0; 4], b"mine"]);
        let theirs = atom(&FREEFORM, &[&mean, &name, &data]);
        let file = opened(
            &run(&temp, &build(&layout(vec![theirs.clone()], 2000))),
            &temp,
        );
        assert_eq!(file.items[0].0, theirs);
        assert_eq!(names(&file), GAIN_NAMES);
    }

    #[test]
    fn force_tidy_moves_right_gain_tags_last_and_nothing_else() {
        let temp = Temp::new("force-tidy");
        let right = [
            ("REPLAYGAIN_ALBUM_GAIN", "-7.10 dB"),
            ("REPLAYGAIN_ALBUM_PEAK", "1.020000"),
            ("REPLAYGAIN_TRACK_GAIN", "-6.54 dB"),
            ("REPLAYGAIN_TRACK_PEAK", "0.988553"),
        ];
        let gains: Vec<Vec<u8>> = right.iter().map(|(n, v)| freeform(n, v)).collect();
        let items: Vec<Vec<u8>> = gains.iter().cloned().chain(tags()).collect();
        let old = build(&layout(items, 2000));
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
        assert_audio_found(&new);
        let file = Mp4File::open(&temp.file()).unwrap();
        let expected: Vec<Vec<u8>> = tags().into_iter().chain(gains).collect();
        let found: Vec<Vec<u8>> = file.items.iter().map(|item| item.0.clone()).collect();
        assert_eq!(
            found, expected,
            "every item is byte for byte as it was, the gain tags last"
        );
        assert_eq!(plan(&temp.file(), &want(), Tidy::InPlace).unwrap(), []);
    }

    #[test]
    fn once_the_gain_tags_are_last_later_edits_stay_small() {
        let temp = Temp::new("tidied");
        let mut items = vec![freeform("REPLAYGAIN_TRACK_GAIN", "-12.00 dB")];
        items.extend(tags());
        let old = build(&layout(items, 2000));
        let first = run(&temp, &old);
        let file = opened(&first, &temp);
        assert_eq!(file.items[0].0, tags()[0], "the gain tags moved");

        // One character longer, which would shift the picture in the old layout.
        let longer = want_with("-10.54", "-7.10");
        apply(&temp.file(), &longer, &Settings::default(), &temp.journal()).unwrap();
        let second = fs::read(temp.file()).unwrap();
        let touched: usize = changed_ranges(&first, &second)
            .iter()
            .map(|r| r.len())
            .sum();
        assert!(touched < 1000, "{touched} bytes");
        assert_audio_found(&second);
    }

    /// The room four new tags need.
    fn room_needed() -> usize {
        want()
            .iter()
            .filter_map(|(name, value)| Some(gain_item(&name.to_ascii_uppercase(), value?).0.len()))
            .sum()
    }

    #[test]
    fn exactly_enough_room_uses_up_the_free_atom() {
        let temp = Temp::new("exact");
        let old = build(&layout(tags(), room_needed()));
        let new = run(&temp, &old);
        assert_eq!(new.len(), old.len());
        assert_audio_found(&new);
        assert_eq!(names(&opened(&new, &temp)), GAIN_NAMES);
    }

    #[test]
    fn room_a_free_atom_cant_fill_doesnt_count() {
        for spare in 1..8 {
            let temp = Temp::new(&format!("spare-{spare}"));
            let old = build(&layout(tags(), room_needed() + spare));
            let new = run(&temp, &old);
            assert!(new.len() > old.len(), "{spare} bytes can't be a free atom");
            assert_audio_found(&new);
            assert_eq!(names(&opened(&new, &temp)), GAIN_NAMES);
        }
    }

    #[test]
    fn eight_bytes_left_is_an_empty_free_atom() {
        let temp = Temp::new("eight");
        let old = build(&layout(tags(), room_needed() + 8));
        let new = run(&temp, &old);
        assert_eq!(new.len(), old.len());
        assert_audio_found(&new);
    }

    #[test]
    fn a_top_level_free_atom_takes_the_growth_and_the_audio_stays() {
        let temp = Temp::new("top-free");
        let mut plan = layout(tags(), 0);
        plan.top_free = 20_000;
        let old = build(&plan);
        let new = run(&temp, &old);

        assert_eq!(new.len(), old.len());
        assert_eq!(offsets_of(&new), offsets_of(&old), "the audio didn't move");
        assert_audio_found(&new);
        assert_eq!(top_kinds(&new), ["ftyp", "moov", "free", "mdat"]);
        assert_eq!(names(&opened(&new, &temp)), GAIN_NAMES);
    }

    #[test]
    fn a_small_top_level_free_atom_can_be_used_up() {
        let temp = Temp::new("top-free-small");
        let mut plan = layout(tags(), 0);
        plan.top_free = room_needed();
        let old = build(&plan);
        let new = run(&temp, &old);
        assert_eq!(new.len(), old.len());
        assert_eq!(top_kinds(&new), ["ftyp", "moov", "mdat"]);
        assert_audio_found(&new);
    }

    #[test]
    fn no_room_moves_the_audio_and_every_offset_with_it() {
        let temp = Temp::new("rewrite");
        let old = build(&layout(tags(), 0));
        let new = run(&temp, &old);
        assert!(new.len() > old.len() + 4096);
        assert_ne!(offsets_of(&new), offsets_of(&old));
        assert_audio_found(&new);
        assert_eq!(top_kinds(&new), ["ftyp", "moov", "mdat"]);
        assert_eq!(
            fs::read_dir(&temp.0).unwrap().count(),
            2,
            "no temp file left"
        );
    }

    #[test]
    fn every_track_is_moved() {
        let temp = Temp::new("tracks");
        let mut plan = layout(tags(), 0);
        plan.tracks = 3;
        let new = run(&temp, &build(&plan));
        assert_eq!(offsets_of(&new).len(), 3);
        assert_audio_found(&new);
    }

    #[test]
    fn sixty_four_bit_offsets_move_too() {
        let temp = Temp::new("co64");
        let mut plan = layout(tags(), 0);
        plan.table = *b"co64";
        assert_audio_found(&run(&temp, &build(&plan)));
    }

    #[test]
    fn with_moov_at_the_end_the_audio_doesnt_move() {
        let temp = Temp::new("moov-last");
        let mut plan = layout(tags(), 0);
        plan.moov_last = true;
        let old = build(&plan);
        let new = run(&temp, &old);
        assert_eq!(top_kinds(&new), ["ftyp", "mdat", "moov"]);
        assert_eq!(offsets_of(&new), offsets_of(&old));
        assert_audio_found(&new);
    }

    #[test]
    fn missing_atoms_are_made() {
        for missing in 1..=3 {
            let temp = Temp::new(&format!("missing-{missing}"));
            let mut plan = layout(Vec::new(), 0);
            plan.missing = missing;
            let new = run(&temp, &build(&plan));
            assert_audio_found(&new);
            assert_eq!(names(&opened(&new, &temp)), GAIN_NAMES, "{missing}");
        }
    }

    #[test]
    fn what_follows_meta_survives() {
        let temp = Temp::new("after-meta");
        let new = run(&temp, &build(&layout(tags(), 0)));
        assert!(new.windows(20).any(|w| w == b"something after meta"));
    }

    #[test]
    fn quicktime_meta_has_no_version_field() {
        let temp = Temp::new("quicktime");
        let hdlr = atom(b"hdlr", &[&[0; 8], b"mdirappl", &[0; 9]]);
        let ilst = atom(b"ilst", &[&text_item(b"\xa9nam", "Song")]);
        let free = free_atom(2000);
        let meta = atom(b"meta", &[&hdlr, &ilst, &free]);
        let udta = atom(b"udta", &[&meta]);
        let moov = atom(b"moov", &[&udta]);
        let data = [atom(b"ftyp", &[b"M4A "]), moov, atom(b"mdat", &[b"audio"])].concat();
        let new = run(&temp, &data);
        assert_eq!(new.len(), data.len());
        assert_eq!(names(&opened(&new, &temp)), GAIN_NAMES);
    }

    #[test]
    fn a_cut_off_file_can_still_be_tagged() {
        let temp = Temp::new("cut");
        let mut data = build(&layout(tags(), 2000));
        data.truncate(data.len() - 5);
        let new = run(&temp, &data);
        assert_eq!(new.len(), data.len());
        assert_eq!(names(&opened(&new, &temp)), GAIN_NAMES);

        let mut tight = build(&layout(tags(), 0));
        tight.truncate(tight.len() - 5);
        let new = run(&temp, &tight);
        assert_eq!(names(&opened(&new, &temp)), GAIN_NAMES);
    }

    #[test]
    fn identity_comes_from_the_tags() {
        let temp = Temp::new("identity");
        let number = |kind: &[u8; 4], n: u8| {
            let data = atom(b"data", &[&[0; 4], &[0; 4], &[0, 0, 0, n, 0, 12, 0, 0]]);
            atom(kind, &[&data])
        };
        let items = vec![
            text_item(b"\xa9alb", "Album"),
            number(b"trkn", 3),
            number(b"disk", 2),
            freeform("MusicBrainz Album Id", "release"),
            freeform("MusicBrainz Track Id", "recording"),
            freeform("MusicBrainz Release Track Id", "track"),
        ];
        let identity = opened(&build(&layout(items, 100)), &temp).identity();
        assert_eq!(identity.albumid, "release");
        assert_eq!(identity.recordingid, "recording");
        assert_eq!(identity.releasetrackid, "track");
        assert_eq!(identity.album, "Album");
        assert_eq!(identity.disc, "2");
        assert_eq!(identity.track, "3");
    }

    #[test]
    fn timestamps_are_kept_when_asked() {
        let temp = Temp::new("times");
        let settings = Settings {
            preserve_timestamps: true,
            ..Settings::default()
        };
        fs::write(temp.file(), build(&layout(tags(), 2000))).unwrap();
        let file = File::options().write(true).open(temp.file()).unwrap();
        let old = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000);
        file.set_modified(old).unwrap();
        drop(file);

        apply(&temp.file(), &want(), &settings, &temp.journal()).unwrap();
        assert_eq!(fs::metadata(temp.file()).unwrap().modified().unwrap(), old);
    }

    #[test]
    fn a_crash_at_any_byte_of_an_edit_leaves_the_file_whole() {
        let temp = Temp::new("crash");
        let old = build(&layout(tags(), 2000));
        let new = run(&temp, &old);
        let ranges = changed_ranges(&old, &new);
        assert_eq!(ranges.len(), 2);
        let edits: Vec<Edit> = ranges
            .iter()
            .map(|range| Edit {
                offset: range.start as u64,
                old: &old[range.clone()],
                new: &new[range.clone()],
            })
            .collect();

        let total: usize = ranges.iter().map(|range| range.len()).sum();
        for written in 0..total {
            let mut damaged = old.clone();
            let mut left = written;
            for range in &ranges {
                let landed = left.min(range.len());
                damaged[range.start..range.start + landed]
                    .copy_from_slice(&new[range.start..range.start + landed]);
                left -= landed;
            }
            let journal = temp.journal();
            fs::write(temp.file(), &old).unwrap();
            let len = fs::metadata(temp.file()).unwrap().len();
            journal.record_all(&temp.file(), &edits, len, len).unwrap();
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
        let len = fs::metadata(temp.file()).unwrap().len();
        journal.record_all(&temp.file(), &edits, len, len).unwrap();
        journal.recover().unwrap();
        assert!(fs::read(temp.file()).unwrap() == new);
    }

    #[test]
    fn a_crash_growing_into_free_space_leaves_the_file_whole() {
        let temp = Temp::new("crash-top");
        let mut plan = layout(tags(), 0);
        plan.top_free = 20_000;
        let old = build(&plan);
        let new = run(&temp, &old);
        let ranges = changed_ranges(&old, &new);
        let edits: Vec<Edit> = ranges
            .iter()
            .map(|range| Edit {
                offset: range.start as u64,
                old: &old[range.clone()],
                new: &new[range.clone()],
            })
            .collect();

        let mut state = 0x2545_f491_4f6c_dd1du64;
        for _ in 0..100 {
            let mut damaged = old.clone();
            for range in &ranges {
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
            }
            let journal = temp.journal();
            fs::write(temp.file(), &old).unwrap();
            let len = fs::metadata(temp.file()).unwrap().len();
            journal.record_all(&temp.file(), &edits, len, len).unwrap();
            fs::write(temp.file(), &damaged).unwrap();
            journal.recover().unwrap();
            // Now and then every sector lands, and a finished edit is kept.
            let expected = if damaged == new { &new } else { &old };
            assert!(fs::read(temp.file()).unwrap() == *expected);
        }
    }

    #[test]
    fn files_we_cannot_trust_are_refused_and_left_alone() {
        let temp = Temp::new("refuse");
        let good = build(&layout(tags(), 2000));
        let fragmented = [good.clone(), atom(b"moof", &[b"fragment"])].concat();
        let no_moov = [atom(b"ftyp", &[b"M4A "]), atom(b"mdat", &[b"audio"])].concat();
        let mut damaged = good.clone();
        let ilst = damaged.windows(4).position(|w| w == b"ilst").unwrap();
        damaged[ilst - 4..ilst].copy_from_slice(&u32::MAX.to_be_bytes());
        for (name, data) in [
            ("not MP4", b"OggS and something else".to_vec()),
            ("empty", Vec::new()),
            ("fragmented", fragmented),
            ("no moov", no_moov),
            ("damaged moov", damaged),
        ] {
            fs::write(temp.file(), &data).unwrap();
            let result = apply(&temp.file(), &want(), &Settings::default(), &temp.journal());
            assert!(matches!(result, Err(TagError::Invalid(_))), "{name}");
            assert_eq!(fs::read(temp.file()).unwrap(), data, "{name}");
        }
    }
}
