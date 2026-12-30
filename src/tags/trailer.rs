//! Old tags that sit after the audio: ID3v1, Lyrics3 and MusicMatch. None can be upgraded, so they
//! come off once what's worth keeping has moved into the file's real tags (`docs/SPEC.md` §3).

use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;
use std::path::Path;

use super::Change;
use super::id3::{OldBlock, V1, V1_LEN};
use crate::journal::{Edit, Journal};

/// Shows up alongside the tags in `apply`'s changes when old tags were removed.
pub const LEGACY_TAGS: &str = "legacy_tags";

const LYRICS3_BEGIN: &[u8] = b"LYRICSBEGIN";
const LYRICS3_V2_FOOTER_LEN: u64 = 15; // six digits of size, then `LYRICS200`
const LYRICS3_V2_MAX_LEN: u64 = 999_999;
const LYRICS3_V1_FOOTER_LEN: u64 = 9; // `LYRICSEND`
const LYRICS3_V1_MAX_LEN: u64 = 5100 + LYRICS3_BEGIN.len() as u64;
const MUSICMATCH_FOOTER: &[u8] = b"Brava Software Inc.";
const MUSICMATCH_FOOTER_LEN: u64 = 48;
const MUSICMATCH_HEADER: &[u8] = b"    \0\0\0\0\0\0\0\x0018273645\0\0"; // and no image
const MUSICMATCH_MAX_LEN: u64 = 64 * 1024;
const TAG_PLUS_LEN: u64 = 227;

/// The last `len` bytes before `end`, or as many as there are after `start`.
fn read_back(file: &File, start: u64, end: u64, len: u64) -> io::Result<Vec<u8>> {
    let len = (end - start).min(len);
    let mut data = vec![0; len as usize];
    file.read_exact_at(&mut data, end - len)?;
    Ok(data)
}

fn find_last(data: &[u8], marker: &[u8]) -> Option<usize> {
    data.windows(marker.len())
        .rposition(|bytes| bytes == marker)
}

/// The Lyrics3 and MusicMatch blocks right before `end`, top one first, and how many bytes they
/// take up. Each is found by its own start marker, so a damaged size doesn't matter. None if a
/// marker is missing, since then there's no telling the block from the audio. Nothing before
/// `start` counts.
fn old_blocks_before(
    file: &File,
    start: u64,
    end: u64,
) -> io::Result<Option<(Vec<OldBlock>, u64)>> {
    let mut blocks = Vec::new();
    let mut at = end;
    loop {
        let footer = read_back(file, start, at, MUSICMATCH_FOOTER_LEN)?;
        if footer.starts_with(MUSICMATCH_FOOTER) {
            let data = read_back(file, start, at, MUSICMATCH_MAX_LEN)?;
            let Some(begin) = find_last(&data, MUSICMATCH_HEADER) else {
                return Ok(None);
            };
            blocks.push(OldBlock::from_musicmatch(&data[begin..]));
            at -= (data.len() - begin) as u64;
        } else if footer.ends_with(b"LYRICS200") || footer.ends_with(b"LYRICSEND") {
            let v2 = footer.ends_with(b"LYRICS200");
            let (footer_len, max_len) = if v2 {
                (LYRICS3_V2_FOOTER_LEN, LYRICS3_V2_MAX_LEN)
            } else {
                (LYRICS3_V1_FOOTER_LEN, LYRICS3_V1_MAX_LEN)
            };
            let data = read_back(file, start, at - footer_len, max_len)?;
            let Some(begin) = find_last(&data, LYRICS3_BEGIN) else {
                return Ok(None);
            };
            let text = &data[begin + LYRICS3_BEGIN.len()..];
            blocks.push(if v2 {
                OldBlock::from_lyrics3(text)
            } else {
                OldBlock::from_lyrics3_v1(text)
            });
            at -= footer_len + (data.len() - begin) as u64;
        } else {
            return Ok(Some((blocks, end - at)));
        }
    }
}

/// What comes off the end of the file. `v1` is missing if only orphaned blocks do.
pub struct Trailer {
    pub v1: Option<V1>,
    pub blocks: Vec<OldBlock>,
    pub len: u64,
    /// True if anything in it had to move into the file's tags.
    pub moved: bool,
}

impl Trailer {
    fn label(&self) -> String {
        let mut names: Vec<&str> = self.v1.iter().map(|_| "ID3v1").collect();
        for block in &self.blocks {
            if !names.contains(&block.name) {
                names.push(block.name);
            }
        }
        names.join(", ")
    }

    /// How this shows up alongside the tags in `apply`'s changes.
    pub fn change(&self) -> Change {
        Change {
            name: LEGACY_TAGS,
            old: Some(self.label()),
            new: self.moved.then(|| "moved into the file's tags".to_string()),
        }
    }
}

/// Makes `edit`, and takes `trailer` off the end of the file, which is `file_len` long. Both are
/// one edit: what the trailer holds moves into the tags in `edit`, so neither can happen alone.
pub fn edit_and_cut(
    path: &Path,
    journal: &Journal,
    edit: Option<Edit>,
    trailer: Option<&Trailer>,
    file_len: u64,
) -> io::Result<()> {
    let Some(trailer) = trailer else {
        return match edit {
            Some(edit) => journal.replace_all(path, &[edit]),
            None => Ok(()),
        };
    };
    let offset = file_len - trailer.len;
    let mut old = vec![0; trailer.len as usize];
    File::open(path)?.read_exact_at(&mut old, offset)?;
    let cut = Edit {
        offset,
        old: &old,
        new: &[],
    };
    let edits: Vec<Edit> = edit.into_iter().chain([cut]).collect();
    journal.replace_tail(path, &edits)
}

/// What can come off the end of the file. `after_tag` is how far into the file the audio starts.
pub fn find(file: &File, file_len: u64, after_tag: u64) -> io::Result<Option<Trailer>> {
    let v1_len = V1_LEN as u64;
    if file_len >= after_tag + v1_len {
        let mut data = [0; V1_LEN];
        let end = file_len - v1_len;
        file.read_exact_at(&mut data, end)?;
        let v1 = (!data[V1_LEN - 32..].starts_with(b"APETAGEX"))
            .then(|| V1::parse(&data))
            .flatten();
        if let Some(v1) = v1 {
            if end - after_tag >= TAG_PLUS_LEN {
                let mut marker = [0; 4];
                file.read_exact_at(&mut marker, end - TAG_PLUS_LEN)?;
                if &marker == b"TAG+" {
                    return Ok(None);
                }
            }
            let found = old_blocks_before(file, after_tag, end)?;
            return Ok(found.map(|(blocks, len)| Trailer {
                v1: Some(v1),
                blocks,
                len: v1_len + len,
                moved: false,
            }));
        }
    }
    // A block can outlive its ID3v1 tag, if another tool took the tag off.
    let Some((blocks, len)) = old_blocks_before(file, after_tag, file_len)? else {
        return Ok(None);
    };
    Ok((len > 0).then_some(Trailer {
        v1: None,
        blocks,
        len,
        moved: false,
    }))
}
