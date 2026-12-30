//! Ogg Vorbis, Opus, Speex and FLAC. A file is a chain of numbered pages, each with its own CRC,
//! and the tags are a packet near the start. A change that keeps the packet's length only touches
//! its pages. Anything else moves what follows, and if the number of pages changes, every later
//! page needs a new number and CRC (`docs/SPEC.md` §3).

use std::fs;
use std::io::Write;
use std::ops::Range;
use std::path::{Path, PathBuf};

use super::vorbis::Comments;
use super::{
    Change, LAYOUT, Stored, TagError, Tidy, changed_ranges, diff, keeping_times, layout,
    swap_in_checked,
};
use crate::grouping::{Identity, or_else};
use crate::journal::{Edit, Journal};
use crate::settings::Settings;
use crate::values::Wanted;

const CAPTURE: &[u8; 4] = b"OggS";
const PAGE_HEADER_LEN: usize = 27;
const CONTINUED: u8 = 1;
const FIRST: u8 = 2;
const LAST: u8 = 4;
/// What a page's granule position says when no packet finishes on it.
const NO_GRANULE: u64 = u64::MAX;
const MAX_SEGMENTS: usize = 255;

/// Room to leave when a file has to be rewritten anyway, so that it only happens once.
const NEW_PADDING: usize = 4096;

static CRC: [u32; 256] = {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = (byte as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 0x8000_0000 != 0 {
                (crc << 1) ^ 0x04c1_1db7
            } else {
                crc << 1
            };
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
};

/// A page's checksum, with the four bytes it's stored in counted as zero.
pub(crate) fn page_crc(page: &[u8]) -> u32 {
    page.iter().enumerate().fold(0, |crc, (at, &byte)| {
        let byte = if (22..26).contains(&at) { 0 } else { byte };
        (crc << 8) ^ CRC[usize::from((crc >> 24) as u8 ^ byte)]
    })
}

/// One page, as its place in the file.
#[derive(Debug, Clone)]
pub(crate) struct Page {
    pub start: usize,
    pub end: usize,
    pub flags: u8,
    pub granule: u64,
    pub serial: u32,
    pub sequence: u32,
    /// Where the lacing values start and how many there are.
    pub lacing: Range<usize>,
}

/// The page at `at`, or None if there isn't a whole one there.
pub(crate) fn page_at(data: &[u8], at: usize) -> Option<Page> {
    let header = data.get(at..at + PAGE_HEADER_LEN)?;
    if &header[..4] != CAPTURE || header[4] != 0 {
        return None;
    }
    let lacing = at + PAGE_HEADER_LEN..at + PAGE_HEADER_LEN + usize::from(header[26]);
    let body: usize = data
        .get(lacing.clone())?
        .iter()
        .map(|&b| usize::from(b))
        .sum();
    let end = lacing.end + body;
    (end <= data.len()).then(|| Page {
        start: at,
        end,
        flags: header[5],
        granule: u64::from_le_bytes(header[6..14].try_into().unwrap()),
        serial: u32::from_le_bytes(header[14..18].try_into().unwrap()),
        sequence: u32::from_le_bytes(header[18..22].try_into().unwrap()),
        lacing,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Codec {
    Vorbis,
    Opus,
    Speex,
    Flac,
}

/// What a stream holds, from its first packet.
pub(crate) fn codec_of(first_packet: &[u8]) -> Option<Codec> {
    if first_packet.starts_with(b"\x01vorbis") {
        Some(Codec::Vorbis)
    } else if first_packet.starts_with(b"OpusHead") {
        Some(Codec::Opus)
    } else if first_packet.starts_with(b"Speex   ") {
        Some(Codec::Speex)
    } else if first_packet.starts_with(b"\x7fFLAC") {
        Some(Codec::Flac)
    } else {
        None
    }
}

/// The packets that finish on the first pages, up to `wanted` of them, and the pages they took.
fn first_packets(
    data: &[u8],
    wanted: impl Fn(&[Vec<u8>]) -> bool,
) -> Option<(Vec<Vec<u8>>, Vec<Page>)> {
    let mut packets = Vec::new();
    let mut pages = Vec::new();
    let mut current = Vec::new();
    let mut at = 0;
    while let Some(page) = page_at(data, at) {
        let mut body = page.lacing.end;
        for &lace in &data[page.lacing.clone()] {
            let lace = usize::from(lace);
            current.extend_from_slice(&data[body..body + lace]);
            body += lace;
            if lace < 255 {
                packets.push(std::mem::take(&mut current));
                if wanted(&packets) && body != page.end {
                    return None; // audio on the same page as the tags, which nothing may do
                }
            }
        }
        at = page.end;
        pages.push(page);
        if wanted(&packets) && current.is_empty() {
            return Some((packets, pages));
        }
    }
    None
}

/// How many packets a stream's headers are, once the first is there.
fn header_packets(codec: Codec, packets: &[Vec<u8>]) -> Option<usize> {
    let first = packets.first()?;
    match codec {
        Codec::Vorbis => Some(3),
        Codec::Opus => Some(2),
        Codec::Speex => {
            let extra = first.get(68..72)?;
            Some(2 + u32::from_le_bytes(extra.try_into().ok()?) as usize)
        }
        Codec::Flac => {
            let count = first.get(7..9)?;
            Some(1 + usize::from(u16::from_be_bytes(count.try_into().ok()?)))
        }
    }
}

/// Where the comments start in their packet, and which packet that is.
fn comment_packet(codec: Codec, packets: &[Vec<u8>]) -> Option<(usize, usize)> {
    match codec {
        Codec::Vorbis => packets.get(1)?.starts_with(b"\x03vorbis").then_some((1, 7)),
        Codec::Opus => packets.get(1)?.starts_with(b"OpusTags").then_some((1, 8)),
        Codec::Speex => Some((1, 0)),
        Codec::Flac => packets
            .iter()
            .position(|packet| packet.first().is_some_and(|byte| byte & 0x7f == 4))
            .filter(|&index| index > 0)
            .map(|index| (index, 4)),
    }
}

pub struct OggFile {
    path: PathBuf,
    data: Vec<u8>,
    codec: Codec,
    packets: Vec<Vec<u8>>,
    pages: Vec<Page>,
    /// Which packet holds the comments, and where they start and end in it.
    packet: usize,
    comments_at: Range<usize>,
    comments: Comments,
}

fn invalid(path: &Path, message: &str) -> TagError {
    TagError::Invalid(format!("{}: {message}", crate::text::shown(path)))
}

impl OggFile {
    pub fn open(path: &Path) -> Result<OggFile, TagError> {
        let data = fs::read(path)?;
        let page = page_at(&data, 0).ok_or_else(|| invalid(path, "not an Ogg file"))?;
        if page.flags & FIRST == 0 {
            return Err(invalid(path, "not an Ogg file"));
        }

        // A second stream, in parallel or after the first, would need tags of its own.
        let mut at = page.end;
        while let Some(next) = page_at(&data, at) {
            if next.serial != page.serial || next.flags & FIRST != 0 {
                return Err(invalid(
                    path,
                    "Ogg files with several streams aren't supported",
                ));
            }
            at = next.end;
        }

        let damaged = || invalid(path, "damaged Ogg headers");
        let (first, _) = first_packets(&data, |packets| !packets.is_empty()).ok_or_else(damaged)?;
        let codec =
            codec_of(&first[0]).ok_or_else(|| invalid(path, "an unknown kind of Ogg file"))?;
        let count = header_packets(codec, &first).ok_or_else(damaged)?;
        let (packets, pages) =
            first_packets(&data, |packets| packets.len() >= count).ok_or_else(damaged)?;
        let (packet, start) = comment_packet(codec, &packets).ok_or_else(damaged)?;
        let (comments, len) = Comments::parse(packets[packet].get(start..).ok_or_else(damaged)?)
            .ok_or_else(damaged)?;

        Ok(OggFile {
            path: path.to_path_buf(),
            data,
            codec,
            packets,
            pages,
            packet,
            comments_at: start..start + len,
            comments,
        })
    }

    pub fn is_opus(&self) -> bool {
        self.codec == Codec::Opus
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

    pub fn stored(&self) -> Vec<Stored> {
        self.comments.stored()
    }

    /// Bytes after the comments that have to stay, which is someone else's data in Opus. Vorbis
    /// keeps its framing bit there. Anything else after them is only padding.
    fn kept_after(&self) -> Vec<u8> {
        let after = &self.packets[self.packet][self.comments_at.end..];
        match self.codec {
            Codec::Vorbis => vec![1],
            Codec::Opus if after.first().is_some_and(|byte| byte & 1 != 0) => after.to_vec(),
            _ => Vec::new(),
        }
    }

    fn can_pad(&self) -> bool {
        self.codec != Codec::Flac
    }

    /// True if there's room after the comments, or can't be. A new copy of the file is the only
    /// way to make room, which is what `tidy_moves_audio` allows.
    fn has_room(&self) -> bool {
        let room = self.comments_at.end + self.kept_after().len();
        !self.can_pad() || self.packets[self.packet].len() > room
    }

    /// Everything this file needs: new gain tags, and with `Tidy::MovingAudio` room after them.
    fn planned(&self, want: &Wanted, tidy: Tidy) -> Vec<Change> {
        let mut changes = diff(&self.stored(), want, self.is_opus());
        if tidy == Tidy::MovingAudio && !self.has_room() {
            changes.push(layout("no room after the tags", "room after the tags"));
        }
        changes
    }

    /// The comment packet with `body` for comments and `padding` zeros after everything.
    fn new_packet(&self, body: &[u8], padding: usize) -> Vec<u8> {
        let old = &self.packets[self.packet];
        let mut packet = old[..self.comments_at.start].to_vec();
        if self.codec == Codec::Flac {
            let length = (body.len() as u32).to_be_bytes();
            packet[1..4].copy_from_slice(&length[1..]);
        }
        packet.extend_from_slice(body);
        packet.extend_from_slice(&self.kept_after());
        packet.resize(packet.len() + padding, 0);
        packet
    }

    /// Where the bytes of the packet sit in the file, in order.
    fn packet_spans(&self) -> Vec<Range<usize>> {
        let mut index = 0;
        let mut spans = Vec::new();
        for page in &self.pages {
            let mut body = page.lacing.end;
            for &lace in &self.data[page.lacing.clone()] {
                let lace = usize::from(lace);
                if index == self.packet && lace > 0 {
                    spans.push(body..body + lace);
                }
                body += lace;
                index += usize::from(lace < 255);
            }
        }
        spans
    }

    /// A packet of the same length fits the same pages, so only their bytes and CRCs change.
    fn write_in_place(&self, body: &[u8], journal: &Journal) -> Result<bool, TagError> {
        let old_len = self.packets[self.packet].len();
        let needed = self.new_packet(body, 0).len();
        let same = needed == old_len || (self.can_pad() && needed <= old_len);
        if !same {
            return Ok(false);
        }
        let packet = self.new_packet(body, old_len - needed);

        let mut new = self.data[..self.pages.last().map_or(0, |page| page.end)].to_vec();
        let mut used = 0;
        for span in self.packet_spans() {
            let len = span.len();
            new[span].copy_from_slice(&packet[used..used + len]);
            used += len;
        }
        for page in &self.pages {
            let crc = page_crc(&new[page.start..page.end]);
            new[page.start + 22..page.start + 26].copy_from_slice(&crc.to_le_bytes());
        }

        let ranges = changed_ranges(&self.data[..new.len()], &new);
        if ranges.is_empty() {
            return Ok(true);
        }
        let edits: Vec<Edit> = ranges
            .iter()
            .map(|range| Edit {
                offset: range.start as u64,
                old: &self.data[range.clone()],
                new: &new[range.clone()],
            })
            .collect();
        journal.replace_all(&self.path, &edits)?;
        Ok(true)
    }

    /// The headers from the comment packet's first page on, as new pages, numbered from `first`.
    fn new_pages(&self, packets: &[&[u8]], first: u32) -> Vec<u8> {
        let page = &self.pages[0];
        let (mut laces, mut body) = (Vec::new(), Vec::new());
        let mut out = Vec::new();
        let mut sequence = first;
        let mut continued = false;
        let mut flush = |laces: &mut Vec<u8>, body: &mut Vec<u8>, finished: bool, next: bool| {
            let mut bytes = CAPTURE.to_vec();
            bytes.extend_from_slice(&[0, if continued { CONTINUED } else { 0 }]);
            let granule = if finished { 0 } else { NO_GRANULE };
            bytes.extend_from_slice(&granule.to_le_bytes());
            bytes.extend_from_slice(&page.serial.to_le_bytes());
            bytes.extend_from_slice(&sequence.to_le_bytes());
            bytes.extend_from_slice(&[0; 4]);
            bytes.push(laces.len() as u8);
            bytes.append(laces);
            bytes.append(body);
            let crc = page_crc(&bytes);
            bytes[22..26].copy_from_slice(&crc.to_le_bytes());
            out.extend_from_slice(&bytes);
            sequence += 1;
            continued = next;
        };

        let mut finished_on_page = false;
        for packet in packets {
            let mut rest = *packet;
            loop {
                let lace = rest.len().min(255);
                laces.push(lace as u8);
                body.extend_from_slice(&rest[..lace]);
                rest = &rest[lace..];
                let ended = lace < 255;
                finished_on_page |= ended;
                if laces.len() == MAX_SEGMENTS {
                    flush(&mut laces, &mut body, finished_on_page, !ended);
                    finished_on_page = false;
                }
                if ended {
                    break;
                }
            }
        }
        if !laces.is_empty() {
            flush(&mut laces, &mut body, finished_on_page, false);
        }
        out
    }

    /// The headers don't fit where they are, so everything after them moves.
    fn rewrite(&self, body: &[u8], journal: &Journal) -> Result<(), TagError> {
        let padding = if self.can_pad() { NEW_PADDING } else { 0 };
        let packet = self.new_packet(body, padding);

        // The first page holds the first packet alone, and stays.
        let kept = self.pages[0].end;
        let later: Vec<&[u8]> = (1..self.packets.len())
            .map(|index| {
                if index == self.packet {
                    packet.as_slice()
                } else {
                    self.packets[index].as_slice()
                }
            })
            .collect();
        let pages = self.new_pages(&later, 1);
        let new_pages = count_pages(&pages);
        let shift = i64::from(new_pages) - (self.pages.len() as i64 - 1);

        let audio_at = self.pages.last().map_or(0, |page| page.end);
        let mut audio = self.data[audio_at..].to_vec();
        if shift != 0 {
            renumber(&mut audio, shift);
        }
        let (comments, headers) = (self.packet, self.packets.len());
        swap_in_checked(
            &self.path,
            journal,
            |_, out| {
                out.write_all(&self.data[..kept])?;
                out.write_all(&pages)?;
                out.write_all(&audio)?;
                Ok(())
            },
            |old, new| proved_copy(old, new, comments, headers),
        )
    }

    fn audio(&self) -> &[u8] {
        &self.data[self.pages.last().map_or(0, |page| page.end)..]
    }
}

fn count_pages(data: &[u8]) -> u32 {
    let mut at = 0;
    let mut count = 0;
    while let Some(page) = page_at(data, at) {
        at = page.end;
        count += 1;
    }
    count
}

/// Moves every page's number by `shift`, and gives each a new CRC to match.
fn renumber(data: &mut [u8], shift: i64) {
    let mut at = 0;
    while let Some(page) = page_at(data, at) {
        let sequence = (i64::from(page.sequence) + shift) as u32;
        data[at + 18..at + 22].copy_from_slice(&sequence.to_le_bytes());
        let crc = page_crc(&data[page.start..page.end]);
        data[at + 22..at + 26].copy_from_slice(&crc.to_le_bytes());
        at = page.end;
    }
}

/// What's left of the audio once the page numbers and CRCs are ignored.
fn audio_payload(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut at = 0;
    while let Some(page) = page_at(data, at) {
        out.extend_from_slice(&data[page.start + 4..page.start + 18]);
        out.extend_from_slice(&data[page.lacing.start - 1..page.end]);
        at = page.end;
    }
    out.extend_from_slice(&data[at..]);
    out
}

/// True for the page that ends a stream.
pub(crate) fn is_last(page: &Page) -> bool {
    page.flags & LAST != 0
}

/// One page, read here without `Page`, so that checking a copy can't share the copy's mistakes.
struct Paged<'a> {
    flags: u8,
    granule: u64,
    serial: u32,
    sequence: u32,
    laces: &'a [u8],
    body: &'a [u8],
}

/// Every page in `data`, with each CRC checked if `crcs` says to. A damaged original is what it is,
/// but its copy has to be right.
fn paged(data: &[u8], crcs: bool) -> Result<Vec<Paged<'_>>, String> {
    let mut pages = Vec::new();
    let mut at = 0;
    while at < data.len() {
        let head = data
            .get(at..at + PAGE_HEADER_LEN)
            .ok_or("a page is cut short")?;
        if &head[..4] != CAPTURE || head[4] != 0 {
            return Err("there's something that isn't a page".to_string());
        }
        let count = usize::from(head[26]);
        let laces = data
            .get(at + PAGE_HEADER_LEN..at + PAGE_HEADER_LEN + count)
            .ok_or("a page is cut short")?;
        let end = at
            + PAGE_HEADER_LEN
            + count
            + laces.iter().map(|&lace| usize::from(lace)).sum::<usize>();
        let page = data.get(at..end).ok_or("a page is cut short")?;
        let word =
            |range: std::ops::Range<usize>| u32::from_le_bytes(head[range].try_into().unwrap());
        if crcs && page_crc(page) != word(22..26) {
            return Err("a page's CRC is wrong".to_string());
        }
        pages.push(Paged {
            flags: head[5],
            granule: u64::from_le_bytes(head[6..14].try_into().unwrap()),
            serial: word(14..18),
            sequence: word(18..22),
            laces,
            body: &page[PAGE_HEADER_LEN + count..],
        });
        at = end;
    }
    Ok(pages)
}

/// The packets on `pages`, and how many of them each page finishes.
fn packets_of(pages: &[Paged<'_>]) -> (Vec<Vec<u8>>, Vec<usize>) {
    let (mut packets, mut finished) = (Vec::new(), Vec::new());
    let mut packet = Vec::new();
    for page in pages {
        let mut at = 0;
        for &lace in page.laces {
            let lace = usize::from(lace);
            packet.extend_from_slice(&page.body[at..at + lace]);
            at += lace;
            if lace < 255 {
                packets.push(std::mem::take(&mut packet));
            }
        }
        finished.push(packets.len());
    }
    if !packet.is_empty() {
        packets.push(packet);
    }
    (packets, finished)
}

/// Whether a new copy of an Ogg file can take its place, besides being as healthy as the old one:
/// its pages have to be one stream, numbered in order with right CRCs, and every packet but the
/// comments, which is packet `comments`, has to be the same. Every page after the `headers`
/// packets has to keep its flags and granule position, which hold the audio's timing.
fn proved_copy(old: &[u8], new: &[u8], comments: usize, headers: usize) -> Result<(), String> {
    let (old, new) = (paged(old, false)?, paged(new, true)?);
    let serial = new.first().ok_or("it has no pages")?.serial;
    let numbered = new
        .iter()
        .enumerate()
        .all(|(index, page)| page.serial == serial && page.sequence as usize == index);
    if !numbered || old.first().map(|page| page.serial) != Some(serial) {
        return Err("its pages aren't one stream, numbered in order".to_string());
    }
    let ((old_packets, old_done), (new_packets, new_done)) = (packets_of(&old), packets_of(&new));
    if old_packets.len() != new_packets.len() {
        return Err("it doesn't have the same number of packets".to_string());
    }
    for (index, (one, two)) in old_packets.iter().zip(&new_packets).enumerate() {
        if index != comments && one != two {
            return Err(if index < headers {
                "a header other than the tags changed".to_string()
            } else {
                "its audio isn't the same, byte for byte".to_string()
            });
        }
    }
    let timing = |pages: &[Paged<'_>], done: &[usize]| -> Vec<(usize, u8, u64)> {
        let audio = pages.iter().zip(done).filter(|(_, done)| **done > headers);
        audio
            .map(|(page, done)| (*done, page.flags, page.granule))
            .collect()
    };
    if timing(&old, &old_done) != timing(&new, &new_done) {
        return Err("its audio's timing isn't the same".to_string());
    }
    Ok(())
}

/// What `apply` would change, without writing anything.
/// `force_tidy` asks something of Ogg only with `tidy_moves_audio`, since room after the comments
/// takes a new copy of the file.
pub fn plan(path: &Path, want: &Wanted, tidy: Tidy) -> Result<Vec<Change>, TagError> {
    Ok(OggFile::open(path)?.planned(want, tidy))
}

/// Bring a file's gain tags in line with `want` and verify the result. Returns what changed, and
/// doesn't open the file for writing at all if that's nothing.
pub fn apply(
    path: &Path,
    want: &Wanted,
    settings: &Settings,
    journal: &Journal,
) -> Result<Vec<Change>, TagError> {
    let file = OggFile::open(path)?;
    let opus = file.is_opus();
    let planned = file.planned(want, Tidy::of(settings));
    if planned.is_empty() {
        return Ok(planned);
    }
    // Room can only be made in a new copy, so tidying goes straight to one.
    let tidy = planned.iter().any(|change| change.name == LAYOUT);
    let changes = diff(&file.stored(), want, opus);
    let body = file.comments.render(&changes);
    keeping_times(path, settings, || {
        if tidy || !file.write_in_place(&body, journal)? {
            file.rewrite(&body, journal)?;
        }
        Ok(())
    })?;

    let written = OggFile::open(path)?;
    let left = diff(&written.stored(), want, opus);
    if !left.is_empty() {
        let names: Vec<_> = left.iter().map(|change| change.name).collect();
        return Err(TagError::Unverified(names.join(", ")));
    }
    if audio_payload(written.audio()) != audio_payload(file.audio()) {
        return Err(TagError::Unverified("the audio".to_string()));
    }
    if tidy && !written.has_room() {
        return Err(TagError::Unverified("the room after the tags".to_string()));
    }
    Ok(planned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rsgain::{AlbumScans, Measurement, Scan};
    use crate::values::wanted_tags;

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("draudio-ogg-{}-{name}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }

        fn file(&self) -> PathBuf {
            self.0.join("song.ogg")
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

    fn want(opus: bool) -> Wanted {
        let measurement = |gain: &str, peak: &str| Measurement {
            gain: gain.to_string(),
            peak: peak.to_string(),
        };
        let scan = || Scan {
            tracks: vec![measurement("-6.54", "0.988553")],
            album: Some(measurement("-7.10", "1.020000")),
        };
        let scans = AlbumScans {
            replaygain: Some(scan()),
            r128: Some(scan()),
        };
        wanted_tags(&Settings::default(), &scans, 0, opus, false).unwrap()
    }

    fn page(flags: u8, sequence: u32, granule: u64, packets: &[&[u8]]) -> Vec<u8> {
        let mut laces = Vec::new();
        let mut body = Vec::new();
        for packet in packets {
            let mut rest = packet.len();
            while rest >= 255 {
                laces.push(255);
                rest -= 255;
            }
            laces.push(rest as u8);
            body.extend_from_slice(packet);
        }
        let mut bytes = CAPTURE.to_vec();
        bytes.extend_from_slice(&[0, flags]);
        bytes.extend_from_slice(&granule.to_le_bytes());
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.extend_from_slice(&sequence.to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.push(laces.len() as u8);
        bytes.extend_from_slice(&laces);
        bytes.extend_from_slice(&body);
        let crc = page_crc(&bytes);
        bytes[22..26].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn comments(entries: &[&str]) -> Vec<u8> {
        let mut body = 6u32.to_le_bytes().to_vec();
        body.extend_from_slice(b"vendor");
        body.extend_from_slice(&(entries.len() as u32).to_le_bytes());
        for entry in entries {
            body.extend_from_slice(&(entry.len() as u32).to_le_bytes());
            body.extend_from_slice(entry.as_bytes());
        }
        body
    }

    fn audio_pages(first: u32) -> Vec<u8> {
        let packets: [&[u8]; 3] = [b"audio one", b"audio two", b"audio three"];
        (0..3u32)
            .flat_map(|index| {
                let flags = if index == 2 { LAST } else { 0 };
                let granule = u64::from(index + 1) * 1000;
                page(flags, first + index, granule, &[packets[index as usize]])
            })
            .collect()
    }

    fn vorbis(entries: &[&str], padding: usize) -> Vec<u8> {
        let mut comment = b"\x03vorbis".to_vec();
        comment.extend_from_slice(&comments(entries));
        comment.push(1);
        comment.resize(comment.len() + padding, 0);
        let setup = b"\x05vorbis the setup header";
        [
            page(FIRST, 0, 0, &[b"\x01vorbis identification"]),
            page(0, 1, 0, &[&comment, setup]),
            audio_pages(2),
        ]
        .concat()
    }

    fn opus(entries: &[&str], after: &[u8]) -> Vec<u8> {
        let mut tags = b"OpusTags".to_vec();
        tags.extend_from_slice(&comments(entries));
        tags.extend_from_slice(after);
        [
            page(FIRST, 0, 0, &[b"OpusHead identification"]),
            page(0, 1, 0, &[&tags]),
            audio_pages(2),
        ]
        .concat()
    }

    fn run(temp: &Temp, data: &[u8], opus: bool) -> Vec<u8> {
        fs::write(temp.file(), data).unwrap();
        apply(
            &temp.file(),
            &want(opus),
            &Settings::default(),
            &temp.journal(),
        )
        .unwrap();
        fs::read(temp.file()).unwrap()
    }

    /// Every page's number and CRC, and that they all hold up.
    fn check_pages(data: &[u8]) -> Vec<u32> {
        let mut numbers = Vec::new();
        let mut at = 0;
        while let Some(page) = page_at(data, at) {
            let stored = u32::from_le_bytes(data[at + 22..at + 26].try_into().unwrap());
            assert_eq!(
                stored,
                page_crc(&data[page.start..page.end]),
                "page at {at}"
            );
            numbers.push(page.sequence);
            at = page.end;
        }
        assert_eq!(at, data.len());
        numbers
    }

    fn stored_keys(temp: &Temp) -> Vec<String> {
        let file = OggFile::open(&temp.file()).unwrap();
        file.stored().into_iter().map(|tag| tag.key).collect()
    }

    /// The gain tags `want` asks for, as comments.
    fn right(opus: bool) -> Vec<String> {
        let entry = |(name, value): (&str, Option<&str>)| {
            Some(format!("{}={}", name.to_ascii_uppercase(), value?))
        };
        want(opus).iter().filter_map(entry).collect()
    }

    fn moving() -> Settings {
        Settings {
            force_tidy: true,
            tidy_moves_audio: true,
            ..Settings::default()
        }
    }

    fn gives_room(temp: &Temp, old: &[u8], is_opus: bool, entries: &[&str]) {
        fs::write(temp.file(), old).unwrap();
        let audio = audio_payload(OggFile::open(&temp.file()).unwrap().audio());
        assert_eq!(
            plan(&temp.file(), &want(is_opus), Tidy::InPlace).unwrap(),
            []
        );
        let planned = plan(&temp.file(), &want(is_opus), Tidy::MovingAudio).unwrap();
        assert_eq!(planned.iter().map(|c| c.name).collect::<Vec<_>>(), [LAYOUT]);
        let applied = apply(&temp.file(), &want(is_opus), &moving(), &temp.journal()).unwrap();
        assert_eq!(applied, planned);

        let new = fs::read(temp.file()).unwrap();
        check_pages(&new);
        let file = OggFile::open(&temp.file()).unwrap();
        assert!(file.has_room());
        assert_eq!(
            &file.packets[file.packet][file.comments_at.clone()],
            comments(entries)
        );
        assert_eq!(audio_payload(file.audio()), audio);
        assert_eq!(
            plan(&temp.file(), &want(is_opus), Tidy::MovingAudio).unwrap(),
            []
        );
    }

    #[test]
    fn moving_the_audio_gives_room_to_vorbis_with_none_and_changes_nothing_else() {
        let temp = Temp::new("moving-vorbis");
        let right = right(false);
        let mut entries = vec!["TITLE=Song"];
        entries.extend(right.iter().map(String::as_str));
        gives_room(&temp, &vorbis(&entries, 0), false, &entries);
    }

    #[test]
    fn moving_the_audio_gives_room_to_opus_with_none_and_changes_nothing_else() {
        let temp = Temp::new("moving-opus");
        let right = right(true);
        let mut entries = vec!["TITLE=Song"];
        entries.extend(right.iter().map(String::as_str));
        gives_room(&temp, &opus(&entries, b""), true, &entries);
    }

    /// `data` with its page at `index` changed by `change`, and its CRC put right after.
    fn patched(data: &[u8], index: usize, change: impl FnOnce(&mut [u8])) -> Vec<u8> {
        let mut data = data.to_vec();
        let mut at = 0;
        for _ in 0..index {
            at = page_at(&data, at).unwrap().end;
        }
        let page = page_at(&data, at).unwrap();
        change(&mut data[page.start..page.end]);
        let crc = page_crc(&data[page.start..page.end]);
        data[page.start + 22..page.start + 26].copy_from_slice(&crc.to_le_bytes());
        data
    }

    #[test]
    fn a_copy_is_refused_unless_its_audio_and_its_timing_are_the_same() {
        let old = vorbis(&["TITLE=Song"], 0);
        let good = vorbis(&["TITLE=Song", "REPLAYGAIN_TRACK_GAIN=-6.54 dB"], 4096);
        assert_eq!(proved_copy(&old, &good, 1, 3), Ok(()));
        let refused = |new: &[u8]| proved_copy(&old, new, 1, 3).unwrap_err();

        // The audio pages are 2, 3 and 4, each holding one packet.
        let audio = patched(&good, 3, |page| *page.last_mut().unwrap() ^= 1);
        assert!(refused(&audio).contains("audio"));
        let timing = patched(&good, 3, |page| page[6] ^= 1);
        assert!(refused(&timing).contains("timing"));
        let numbered = patched(&good, 4, |page| page[18] = 9);
        assert!(refused(&numbered).contains("numbered"));
        let mut bad_crc = good.clone();
        *bad_crc.last_mut().unwrap() ^= 1;
        assert!(refused(&bad_crc).contains("CRC"));
        let setup = vorbis(&["TITLE=Song"], 0)
            .iter()
            .map(|&b| if b == b's' { b'S' } else { b })
            .collect::<Vec<_>>();
        assert!(proved_copy(&old, &setup, 1, 3).is_err());
    }

    #[test]
    fn crc_matches_another_implementation() {
        // A page written by mutagen, CRC and all.
        let page = [
            0x4f, 0x67, 0x67, 0x53, 0x00, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xab, 0x98, 0x49, 0xa6, 0x01, 0x01,
            0x61,
        ];
        assert_eq!(page_crc(&page), 2789841067);
        assert_eq!(page[22..26], 2789841067u32.to_le_bytes());
    }

    #[test]
    fn a_crc_ignores_its_own_four_bytes() {
        let bytes = page(FIRST, 0, 0, &[b"a"]);
        let mut stored = bytes.clone();
        stored[22] ^= 0xff;
        assert_eq!(page_crc(&bytes), page_crc(&stored));
        let mut changed = bytes.clone();
        changed[28] ^= 0xff;
        assert_ne!(page_crc(&bytes), page_crc(&changed));
    }

    #[test]
    fn padding_pays_for_new_tags() {
        let temp = Temp::new("padding");
        let old = vorbis(&["TITLE=Song"], 2000);
        let new = run(&temp, &old, false);
        assert_eq!(new.len(), old.len());
        assert_eq!(check_pages(&new), [0, 1, 2, 3, 4]);
        assert_eq!(stored_keys(&temp).len(), 4);
        assert_eq!(new[new.len() - audio_pages(2).len()..], audio_pages(2));
    }

    #[test]
    fn no_padding_makes_a_new_file_with_some() {
        let temp = Temp::new("rewrite");
        let old = vorbis(&["TITLE=Song"], 0);
        let new = run(&temp, &old, false);
        assert_eq!(
            check_pages(&new),
            [0, 1, 2, 3, 4],
            "still two pages of headers"
        );
        assert_eq!(new[new.len() - audio_pages(2).len()..], audio_pages(2));
        assert_eq!(stored_keys(&temp).len(), 4);
        let file = OggFile::open(&temp.file()).unwrap();
        assert!(file.packets[1].len() > NEW_PADDING);
        assert_eq!(&file.packets[2][..7], b"\x05vorbis", "the setup header");
    }

    #[test]
    fn a_new_page_renumbers_the_rest_of_the_file() {
        let temp = Temp::new("renumber");
        // That nearly fills a page, and 4 KiB of new padding tips it over.
        let long = format!("NOTES={}", "x".repeat(64_000));
        let old = vorbis(&[&long], 0);
        let new = run(&temp, &old, false);
        let numbers = check_pages(&new);
        assert_eq!(numbers.len(), 6, "a page more than before");
        assert_eq!(numbers, [0, 1, 2, 3, 4, 5]);
        assert_eq!(new[new.len() - audio_pages(3).len()..], audio_pages(3));
        let file = OggFile::open(&temp.file()).unwrap();
        assert_eq!(file.comments.field("NOTES").len(), 64_000);
    }

    #[test]
    fn a_page_only_a_packet_passes_through_has_no_granule() {
        let temp = Temp::new("granule");
        let long = format!("NOTES={}", "x".repeat(64_000));
        let new = run(&temp, &vorbis(&[&long], 0), false);
        let continuing = page_at(&new, page_at(&new, 0).unwrap().end).unwrap();
        assert_eq!(continuing.granule, NO_GRANULE);
        check_pages(&new);
    }

    #[test]
    fn opus_gets_r128_tags_and_keeps_data_after_them() {
        let temp = Temp::new("opus");
        // A set first bit means this isn't padding: it's someone's data, and it stays.
        let data = opus(&["TITLE=Song"], b"\x01someone's data");
        let new = run(&temp, &data, true);
        assert_eq!(stored_keys(&temp), ["R128_ALBUM_GAIN", "R128_TRACK_GAIN"]);
        check_pages(&new);
        let file = OggFile::open(&temp.file()).unwrap();
        assert!(
            file.packets[1]
                .windows(15)
                .any(|w| w == b"\x01someone's data")
        );
    }

    #[test]
    fn opus_padding_is_reused() {
        let temp = Temp::new("opus-padding");
        let old = opus(&["TITLE=Song"], &[0; 2000]);
        let new = run(&temp, &old, true);
        assert_eq!(new.len(), old.len());
        assert_eq!(stored_keys(&temp).len(), 2);
        check_pages(&new);
    }

    #[test]
    fn an_old_replaygain_tag_comes_off_opus() {
        let temp = Temp::new("opus-old");
        let data = opus(&["REPLAYGAIN_TRACK_GAIN=-1.00 dB", "TITLE=Song"], &[0; 500]);
        run(&temp, &data, true);
        assert_eq!(stored_keys(&temp), ["R128_ALBUM_GAIN", "R128_TRACK_GAIN"]);
    }

    #[test]
    fn opus_in_a_file_called_ogg_is_still_opus() {
        let temp = Temp::new("opus-ogg");
        fs::write(temp.file(), opus(&[], &[0; 500])).unwrap();
        assert!(OggFile::open(&temp.file()).unwrap().is_opus());
    }

    fn speex() -> Vec<u8> {
        let mut head = b"Speex   ".to_vec();
        head.resize(80, 0);
        [
            page(FIRST, 0, 0, &[&head]),
            page(0, 1, 0, &[&comments(&["TITLE=Song"])]),
            audio_pages(2),
        ]
        .concat()
    }

    fn flac_in_ogg() -> Vec<u8> {
        let mut first = b"\x7fFLAC\x01\x00\x00\x01fLaC\x80\0\0\x22".to_vec();
        first.resize(first.len() + 34, 0);
        let body = comments(&["TITLE=Song"]);
        let mut block = vec![4 | 0x80, 0, 0, body.len() as u8];
        block.extend_from_slice(&body);
        [
            page(FIRST, 0, 0, &[&first]),
            page(0, 1, 0, &[&block]),
            audio_pages(2),
        ]
        .concat()
    }

    #[test]
    fn speex_has_no_marker_before_its_comments() {
        let temp = Temp::new("speex");
        let new = run(&temp, &speex(), false);
        check_pages(&new);
        assert_eq!(stored_keys(&temp).len(), 4);
    }

    #[test]
    fn flac_in_ogg_keeps_its_block_length_right() {
        let temp = Temp::new("flac");
        let new = run(&temp, &flac_in_ogg(), false);
        check_pages(&new);
        let file = OggFile::open(&temp.file()).unwrap();
        assert_eq!(file.stored().len(), 4);
        let packet = &file.packets[1];
        let length = u32::from_be_bytes([0, packet[1], packet[2], packet[3]]) as usize;
        assert_eq!(
            length,
            packet.len() - 4,
            "no room for padding in a FLAC block"
        );
    }

    #[test]
    fn right_tags_mean_nothing_is_written() {
        let temp = Temp::new("nothing");
        let first = run(&temp, &vorbis(&["TITLE=Song"], 2000), false);
        assert_eq!(
            apply(
                &temp.file(),
                &want(false),
                &Settings::default(),
                &temp.journal()
            )
            .unwrap(),
            []
        );
        assert_eq!(fs::read(temp.file()).unwrap(), first);
    }

    #[test]
    fn identity_comes_from_the_comments() {
        let temp = Temp::new("identity");
        let data = vorbis(
            &[
                "ALBUM=Album",
                "TRACKNUMBER=3",
                "DISCNUMBER=2",
                "MUSICBRAINZ_ALBUMID=release",
            ],
            0,
        );
        fs::write(temp.file(), data).unwrap();
        let identity = OggFile::open(&temp.file()).unwrap().identity();
        assert_eq!(identity.album, "Album");
        assert_eq!(identity.track, "3");
        assert_eq!(identity.disc, "2");
        assert_eq!(identity.albumid, "release");
    }

    #[test]
    fn a_crash_during_an_edit_leaves_the_file_whole() {
        let temp = Temp::new("crash");
        let old = vorbis(&["TITLE=Song"], 2000);
        let new = run(&temp, &old, false);
        let ranges = changed_ranges(&old, &new);
        let edits: Vec<Edit> = ranges
            .iter()
            .map(|range| Edit {
                offset: range.start as u64,
                old: &old[range.clone()],
                new: &new[range.clone()],
            })
            .collect();
        let total: usize = ranges.iter().map(|range| range.len()).sum();
        for written in (0..total).step_by(13) {
            let mut torn = old.clone();
            let mut left = written;
            for range in &ranges {
                let landed = left.min(range.len());
                torn[range.start..range.start + landed]
                    .copy_from_slice(&new[range.start..range.start + landed]);
                left -= landed;
            }
            let journal = temp.journal();
            fs::write(temp.file(), &old).unwrap();
            let len = old.len() as u64;
            journal.record_all(&temp.file(), &edits, len, len).unwrap();
            fs::write(temp.file(), &torn).unwrap();
            journal.recover().unwrap();
            assert!(fs::read(temp.file()).unwrap() == old, "cut at {written}");
        }
    }

    #[test]
    fn files_we_cannot_trust_are_refused_and_left_alone() {
        let temp = Temp::new("refuse");
        let good = vorbis(&["TITLE=Song"], 2000);
        let chained = [good.clone(), good.clone()].concat();
        let mut multiplexed = good.clone();
        let extra = {
            let mut bytes = page(FIRST, 0, 0, &[b"another stream"]);
            bytes[14] = 9;
            let crc = page_crc(&bytes);
            bytes[22..26].copy_from_slice(&crc.to_le_bytes());
            bytes
        };
        multiplexed.extend_from_slice(&extra);
        let unknown = [page(FIRST, 0, 0, &[b"something else"]), audio_pages(1)].concat();
        let short_comments = [
            page(FIRST, 0, 0, &[b"\x01vorbis identification"]),
            page(
                0,
                1,
                0,
                &[b"\x03vorbis\xff\xff\xff\x7f", b"\x05vorbis setup"],
            ),
            audio_pages(2),
        ]
        .concat();
        for (name, data) in [
            ("not Ogg", b"fLaC and something else".to_vec()),
            ("empty", Vec::new()),
            ("chained", chained),
            ("multiplexed", multiplexed),
            ("unknown codec", unknown),
            ("damaged comments", short_comments),
        ] {
            fs::write(temp.file(), &data).unwrap();
            let result = apply(
                &temp.file(),
                &want(false),
                &Settings::default(),
                &temp.journal(),
            );
            assert!(matches!(result, Err(TagError::Invalid(_))), "{name}");
            assert_eq!(fs::read(temp.file()).unwrap(), data, "{name}");
        }
    }
}
