//! An image's cover art in its APEv2 tag, as FLAC pictures for the tracks cut from it (docs/SPEC.md
//! §10). APEv2 keeps a picture as a file name and its bytes, with nothing said of what kind of
//! picture it is or its size, which a FLAC picture says, so both are read from the picture itself,
//! by the rules `metaflac --import-picture-from` reads them by.

use std::path::Path;

use super::cut::LARGEST_BLOCK;
use crate::tags::ape;

/// Each picture of a file's APEv2 tag as the body of a FLAC picture block, in the tag's order, and
/// what was left behind, and why.
pub fn from_ape(path: &Path) -> Result<(Vec<Vec<u8>>, Vec<String>), String> {
    let items = ape::binary_items(path).map_err(|error| error.to_string())?;
    let mut pictures = Vec::new();
    let mut left = Vec::new();
    for (key, value) in &items {
        let Some(kind) = picture_type(key) else {
            continue;
        };
        let data = image_of(value);
        match describe(data) {
            Some(about) => {
                // A file icon has to be a 32x32 PNG (RFC 9639), or it's just another picture.
                let kind = if kind == 1 && !(about.mime == "image/png" && about.size == (32, 32)) {
                    0
                } else {
                    kind
                };
                let body = block(kind, &about, data);
                if body.len() > LARGEST_BLOCK {
                    left.push(format!(
                        "its APEv2 tag's {} is larger than the 16 MiB a FLAC picture can hold, so \
                         the tracks are without it",
                        crate::text::printable(key)
                    ));
                } else {
                    pictures.push(body);
                }
            }
            None => left.push(format!(
                "its APEv2 tag's {} isn't a JPEG, PNG or GIF, whose size a FLAC picture could \
                 say, so the tracks are without it",
                crate::text::printable(key)
            )),
        }
    }
    Ok((pictures, left))
}

/// The FLAC picture type of an APEv2 item's key, as foobar2000 and Mp3tag name them, or None if
/// it's no cover art.
fn picture_type(key: &str) -> Option<u32> {
    let lower = key.to_ascii_lowercase();
    let what = lower.strip_prefix("cover art (")?.strip_suffix(')')?;
    const NAMES: [&str; 21] = [
        "other",
        "png icon",
        "icon",
        "front",
        "back",
        "leaflet",
        "media",
        "lead artist",
        "artist",
        "conductor",
        "band",
        "composer",
        "lyricist",
        "recording location",
        "during recording",
        "during performance",
        "video capture",
        "fish",
        "illustration",
        "band logotype",
        "publisher logotype",
    ];
    Some(NAMES.iter().position(|name| *name == what).unwrap_or(0) as u32)
}

/// The picture in a cover art item: after the file name and its zero byte, as APEv2 keeps it, or
/// the whole value if a writer left the name out.
fn image_of(value: &[u8]) -> &[u8] {
    match value.iter().position(|&byte| byte == 0) {
        Some(at) if describe(&value[at + 1..]).is_some() || describe(value).is_none() => {
            &value[at + 1..]
        }
        _ => value,
    }
}

/// What a FLAC picture says of a picture.
#[derive(Debug, Clone, PartialEq, Eq)]
struct About {
    mime: &'static str,
    size: (u32, u32),
    /// Bits a pixel.
    depth: u32,
    /// Colours in its palette, if it has one.
    colors: u32,
}

/// What kind of picture `data` is, and its size, or None if it's no JPEG, PNG or GIF whose size
/// can be read.
fn describe(data: &[u8]) -> Option<About> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        png(data)
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        gif(data)
    } else if data.starts_with(&[0xff, 0xd8]) {
        jpeg(data)
    } else {
        None
    }
}

fn png(data: &[u8]) -> Option<About> {
    let word = |at: usize| Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?));
    let mut at = 8;
    let mut indexed: Option<(u32, u32)> = None;
    while at + 12 <= data.len() {
        let length = word(at)? as usize;
        let kind = data.get(at + 4..at + 8)?;
        if kind == b"IHDR" && length == 13 && indexed.is_none() {
            let size = (word(at + 8)?, word(at + 12)?);
            let bits = u32::from(*data.get(at + 16)?);
            let samples = match data.get(at + 17)? {
                // A palette's samples are 8 bits whatever its indexes are (PNG 11.2.2), and how
                // many colours it has is in its PLTE.
                3 => {
                    indexed = Some(size);
                    at += 12 + length;
                    continue;
                }
                0 => 1,
                2 => 3,
                4 => 2,
                6 => 4,
                _ => return None,
            };
            return Some(About {
                mime: "image/png",
                size,
                depth: bits * samples,
                colors: 0,
            });
        }
        if kind == b"PLTE"
            && let Some(size) = indexed
        {
            return Some(About {
                mime: "image/png",
                size,
                depth: 24,
                colors: length as u32 / 3,
            });
        }
        at = at.checked_add(12)?.checked_add(length)?;
    }
    None
}

fn gif(data: &[u8]) -> Option<About> {
    if data.len() < 14 {
        return None;
    }
    let packed = data[10];
    let half = |at: usize| {
        Some(u32::from(u16::from_le_bytes(
            data.get(at..at + 2)?.try_into().ok()?,
        )))
    };
    Some(About {
        mime: "image/gif",
        size: (half(6)?, half(8)?),
        depth: 24,
        colors: 1 << ((u32::from(packed) & 7) + 1),
    })
}

fn jpeg(data: &[u8]) -> Option<About> {
    let mut at = 2;
    loop {
        // To the next marker, past any fill bytes before it.
        while *data.get(at)? != 0xff {
            at += 1;
        }
        while *data.get(at)? == 0xff {
            at += 1;
        }
        let marker = *data.get(at)?;
        at += 1;
        match marker {
            // The start of the scan, or the end of the picture, before any frame.
            0xda | 0xd9 => return None,
            0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf => {
                let frame = data.get(at..at + 8)?;
                if u16::from_be_bytes([frame[0], frame[1]]) < 8 {
                    return None;
                }
                return Some(About {
                    mime: "image/jpeg",
                    size: (
                        u32::from(u16::from_be_bytes([frame[5], frame[6]])),
                        u32::from(u16::from_be_bytes([frame[3], frame[4]])),
                    ),
                    depth: u32::from(frame[2]) * u32::from(frame[7]),
                    colors: 0,
                });
            }
            _ => {
                let length =
                    usize::from(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?));
                if length < 2 {
                    return None;
                }
                at += length;
            }
        }
    }
}

/// A FLAC picture block's body: its type, MIME type, an empty description, size, depth, colours
/// and the picture.
fn block(kind: u32, about: &About, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::with_capacity(32 + about.mime.len() + data.len());
    body.extend(kind.to_be_bytes());
    body.extend((about.mime.len() as u32).to_be_bytes());
    body.extend(about.mime.as_bytes());
    body.extend(0u32.to_be_bytes());
    for value in [about.size.0, about.size.1, about.depth, about.colors] {
        body.extend(value.to_be_bytes());
    }
    body.extend((data.len() as u32).to_be_bytes());
    body.extend(data);
    body
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png_of(width: u32, height: u32, bits: u8, colour: u8, palette: Option<usize>) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        let mut chunk = |kind: &[u8], body: &[u8]| {
            data.extend((body.len() as u32).to_be_bytes());
            data.extend(kind);
            data.extend(body);
            data.extend([0u8; 4]);
        };
        let mut header = width.to_be_bytes().to_vec();
        header.extend(height.to_be_bytes());
        header.extend([bits, colour, 0, 0, 0]);
        chunk(b"IHDR", &header);
        if let Some(colours) = palette {
            chunk(b"PLTE", &vec![9; colours * 3]);
        }
        chunk(b"IEND", &[]);
        data
    }

    #[test]
    fn reads_what_a_picture_is_from_its_own_bytes() {
        let about = describe(&png_of(600, 400, 8, 6, None)).unwrap();
        assert_eq!(
            about,
            About {
                mime: "image/png",
                size: (600, 400),
                depth: 32,
                colors: 0
            }
        );
        let indexed = describe(&png_of(10, 20, 4, 3, Some(16))).unwrap();
        assert_eq!((indexed.depth, indexed.colors), (24, 16));
        let mut jpeg = vec![
            0xff, 0xd8, 0xff, 0xe0, 0, 4, 1, 2, 0xff, 0xff, 0xc0, 0, 17, 8,
        ];
        jpeg.extend([1, 44, 2, 88, 3]);
        let about = describe(&jpeg).unwrap();
        assert_eq!(
            (about.mime, about.size, about.depth),
            ("image/jpeg", (600, 300), 24)
        );
        let gif = b"GIF89a\x20\x03\x58\x02\xf6\x00\x00,".to_vec();
        let about = describe(&gif).unwrap();
        assert_eq!((about.size, about.colors), ((800, 600), 128));
        assert!(describe(b"BM not a picture we read").is_none());
        assert!(
            describe(&[0xff, 0xd8, 0xff, 0xda]).is_none(),
            "a scan before any frame"
        );
        assert!(describe(&jpeg[..12]).is_none(), "cut short");
    }

    #[test]
    fn names_each_picture_as_its_key_does() {
        assert_eq!(picture_type("Cover Art (Front)"), Some(3));
        assert_eq!(picture_type("COVER ART (BACK)"), Some(4));
        assert_eq!(picture_type("Cover Art (Something Else)"), Some(0));
        assert_eq!(picture_type("Cuesheet"), None);
    }

    #[test]
    fn the_picture_is_after_its_file_name() {
        let png = png_of(1, 1, 8, 2, None);
        let mut value = b"cover.png\0".to_vec();
        value.extend(&png);
        assert_eq!(image_of(&value), &png[..]);
        assert_eq!(image_of(&png), &png[..], "no name");
        let body = block(3, &describe(&png).unwrap(), &png);
        assert_eq!(&body[..4], &[0, 0, 0, 3]);
        assert_eq!(&body[8..17], b"image/png");
        assert_eq!(body.len(), 32 + 9 + png.len());
    }

    #[test]
    fn a_picture_too_large_for_a_flac_is_left_behind() {
        let item = |key: &str, value: &[u8]| {
            let mut item = (value.len() as u32).to_le_bytes().to_vec();
            item.extend(2u32.to_le_bytes());
            item.extend(key.as_bytes());
            item.push(0);
            item.extend(value);
            item
        };
        let png = png_of(1, 1, 8, 2, None);
        let mut large = png.clone();
        large.resize(LARGEST_BLOCK, 0);
        let items = [
            item("Cover Art (Front)", &large),
            item("Cover Art (Back)", &png),
        ]
        .concat();
        let mut footer = b"APETAGEX".to_vec();
        for word in [2000, items.len() as u32 + 32, 2, 0, 0, 0] {
            footer.extend(word.to_le_bytes());
        }
        let path = std::env::temp_dir().join(format!("draudio-cover-{}.ape", std::process::id()));
        std::fs::write(&path, [b"MAC \0\0\0\0", &items[..], &footer].concat()).unwrap();
        let found = from_ape(&path);
        std::fs::remove_file(&path).unwrap();
        let (pictures, left) = found.unwrap();
        assert_eq!(pictures.len(), 1, "the back cover still goes");
        assert_eq!(left.len(), 1);
        assert!(
            left[0].contains("Cover Art (Front) is larger than"),
            "{left:?}"
        );
    }
}
