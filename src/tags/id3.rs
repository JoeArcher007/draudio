//! ID3v2 tags. Whatever version a tag arrives in, it's read into v2.4 frames and written back as
//! v2.4 (`docs/SPEC.md` §3). Frames we don't manage or upgrade keep their bytes. There's no file
//! I/O here: each container finds the tag and decides where it goes.

use std::borrow::Cow;

use chardetng::{EncodingDetector, Iso2022JpDetection, Utf8Detection};
use encoding_rs::Encoding;

use super::{Change, Entry, Stored, edited, gains_last};
use crate::values::RG_TAGS;

pub const VERSION: u8 = 4;
pub const HEADER_LEN: usize = 10;
pub const V1_LEN: usize = 128;
/// Shows up alongside the tags in `apply`'s changes when `RGAD` or `RVA2` frames came off.
pub const OLD_GAIN_FRAMES: &str = "old_gain_frames";
const MAX_TAG_LEN: usize = (1 << 28) - 1;
const LAST_V1_GENRE: u8 = 191;
const LYRICS3_FIELDS: [&[u8]; 9] = [
    b"IND", b"LYR", b"INF", b"AUT", b"EAL", b"EAR", b"ETT", b"IMG", b"CRC",
];
/// ID3v1 stores a genre as a number from this list, the original 80 plus Winamp's additions.
const V1_GENRES: [&str; 192] = [
    "Blues",
    "Classic Rock",
    "Country",
    "Dance",
    "Disco",
    "Funk",
    "Grunge",
    "Hip-Hop",
    "Jazz",
    "Metal",
    "New Age",
    "Oldies",
    "Other",
    "Pop",
    "R&B",
    "Rap",
    "Reggae",
    "Rock",
    "Techno",
    "Industrial",
    "Alternative",
    "Ska",
    "Death Metal",
    "Pranks",
    "Soundtrack",
    "Euro-Techno",
    "Ambient",
    "Trip-Hop",
    "Vocal",
    "Jazz+Funk",
    "Fusion",
    "Trance",
    "Classical",
    "Instrumental",
    "Acid",
    "House",
    "Game",
    "Sound Clip",
    "Gospel",
    "Noise",
    "Alt. Rock",
    "Bass",
    "Soul",
    "Punk",
    "Space",
    "Meditative",
    "Instrumental Pop",
    "Instrumental Rock",
    "Ethnic",
    "Gothic",
    "Darkwave",
    "Techno-Industrial",
    "Electronic",
    "Pop-Folk",
    "Eurodance",
    "Dream",
    "Southern Rock",
    "Comedy",
    "Cult",
    "Gangsta Rap",
    "Top 40",
    "Christian Rap",
    "Pop/Funk",
    "Jungle",
    "Native American",
    "Cabaret",
    "New Wave",
    "Psychedelic",
    "Rave",
    "Showtunes",
    "Trailer",
    "Lo-Fi",
    "Tribal",
    "Acid Punk",
    "Acid Jazz",
    "Polka",
    "Retro",
    "Musical",
    "Rock & Roll",
    "Hard Rock",
    "Folk",
    "Folk-Rock",
    "National Folk",
    "Swing",
    "Fast-Fusion",
    "Bebop",
    "Latin",
    "Revival",
    "Celtic",
    "Bluegrass",
    "Avantgarde",
    "Gothic Rock",
    "Progressive Rock",
    "Psychedelic Rock",
    "Symphonic Rock",
    "Slow Rock",
    "Big Band",
    "Chorus",
    "Easy Listening",
    "Acoustic",
    "Humour",
    "Speech",
    "Chanson",
    "Opera",
    "Chamber Music",
    "Sonata",
    "Symphony",
    "Booty Bass",
    "Primus",
    "Porn Groove",
    "Satire",
    "Slow Jam",
    "Club",
    "Tango",
    "Samba",
    "Folklore",
    "Ballad",
    "Power Ballad",
    "Rhythmic Soul",
    "Freestyle",
    "Duet",
    "Punk Rock",
    "Drum Solo",
    "A Cappella",
    "Euro-House",
    "Dance Hall",
    "Goa",
    "Drum & Bass",
    "Club-House",
    "Hardcore",
    "Terror",
    "Indie",
    "BritPop",
    "Afro-Punk",
    "Polsk Punk",
    "Beat",
    "Christian Gangsta Rap",
    "Heavy Metal",
    "Black Metal",
    "Crossover",
    "Contemporary Christian",
    "Christian Rock",
    "Merengue",
    "Salsa",
    "Thrash Metal",
    "Anime",
    "JPop",
    "Synthpop",
    "Abstract",
    "Art Rock",
    "Baroque",
    "Bhangra",
    "Big Beat",
    "Breakbeat",
    "Chillout",
    "Downtempo",
    "Dub",
    "EBM",
    "Eclectic",
    "Electro",
    "Electroclash",
    "Emo",
    "Experimental",
    "Garage",
    "Global",
    "IDM",
    "Illbient",
    "Industro-Goth",
    "Jam Band",
    "Krautrock",
    "Leftfield",
    "Lounge",
    "Math Rock",
    "New Romantic",
    "Nu-Breakz",
    "Post-Punk",
    "Post-Rock",
    "Psytrance",
    "Shoegaze",
    "Space Rock",
    "Trop Rock",
    "World Music",
    "Neoclassical",
    "Audiobook",
    "Audio Theatre",
    "Neue Deutsche Welle",
    "Podcast",
    "Indie Rock",
    "G-Funk",
    "Dubstep",
    "Garage Rock",
    "Psybient",
];
const MUSICMATCH_TEXT_START: usize = 268; // an empty image and 256 bytes of version details

const UNSYNCHRONISED: u8 = 0x80;
const EXTENDED_HEADER: u8 = 0x40;
const FOOTER: u8 = 0x10;

// Frame flags, in their v2.4 positions.
const STATUS_FLAGS: u16 = 0x7000;
const AUDIO_CHANGED: u16 = 0x2000; // "discard this frame if the audio changes"
const GROUPED: u16 = 0x0040;
const COMPRESSED: u16 = 0x0008;
const ENCRYPTED: u16 = 0x0004;
const FRAME_UNSYNCHRONISED: u16 = 0x0002;
const HAS_DATA_LENGTH: u16 = 0x0001;

// The same flags in v2.3, where they sit elsewhere.
const V23_COMPRESSED: u16 = 0x0080;
const V23_ENCRYPTED: u16 = 0x0040;
const V23_GROUPED: u16 = 0x0020;

/// v2.2 frames and what they became. `PIC` also changes shape, and anything missing here can't be
/// carried over.
const V22_FRAMES: [(&[u8; 3], &[u8; 4]); 76] = [
    (b"BUF", b"RBUF"),
    (b"CNT", b"PCNT"),
    (b"COM", b"COMM"),
    (b"CRA", b"AENC"),
    (b"EQU", b"EQUA"),
    (b"ETC", b"ETCO"),
    (b"GEO", b"GEOB"),
    (b"GP1", b"GRP1"),
    (b"IPL", b"IPLS"),
    (b"MCI", b"MCDI"),
    (b"MLL", b"MLLT"),
    (b"MVI", b"MVIN"),
    (b"MVN", b"MVNM"),
    (b"PCS", b"PCST"),
    (b"PIC", b"APIC"),
    (b"POP", b"POPM"),
    (b"REV", b"RVRB"),
    (b"RVA", b"RVAD"),
    (b"SLT", b"SYLT"),
    (b"STC", b"SYTC"),
    (b"TAL", b"TALB"),
    (b"TBP", b"TBPM"),
    (b"TCM", b"TCOM"),
    (b"TCO", b"TCON"),
    (b"TCP", b"TCMP"),
    (b"TCR", b"TCOP"),
    (b"TCT", b"TCAT"),
    (b"TDA", b"TDAT"),
    (b"TDR", b"TDRL"),
    (b"TDS", b"TDES"),
    (b"TDY", b"TDLY"),
    (b"TEN", b"TENC"),
    (b"TFT", b"TFLT"),
    (b"TID", b"TGID"),
    (b"TIM", b"TIME"),
    (b"TKE", b"TKEY"),
    (b"TKW", b"TKWD"),
    (b"TLA", b"TLAN"),
    (b"TLE", b"TLEN"),
    (b"TMT", b"TMED"),
    (b"TOA", b"TOPE"),
    (b"TOF", b"TOFN"),
    (b"TOL", b"TOLY"),
    (b"TOR", b"TORY"),
    (b"TOT", b"TOAL"),
    (b"TP1", b"TPE1"),
    (b"TP2", b"TPE2"),
    (b"TP3", b"TPE3"),
    (b"TP4", b"TPE4"),
    (b"TPA", b"TPOS"),
    (b"TPB", b"TPUB"),
    (b"TRC", b"TSRC"),
    (b"TRD", b"TRDA"),
    (b"TRK", b"TRCK"),
    (b"TS2", b"TSO2"),
    (b"TSA", b"TSOA"),
    (b"TSC", b"TSOC"),
    (b"TSI", b"TSIZ"),
    (b"TSP", b"TSOP"),
    (b"TSS", b"TSSE"),
    (b"TST", b"TSOT"),
    (b"TT1", b"TIT1"),
    (b"TT2", b"TIT2"),
    (b"TT3", b"TIT3"),
    (b"TXT", b"TEXT"),
    (b"TXX", b"TXXX"),
    (b"TYE", b"TYER"),
    (b"UFI", b"UFID"),
    (b"ULT", b"USLT"),
    (b"WAF", b"WOAF"),
    (b"WAR", b"WOAR"),
    (b"WAS", b"WOAS"),
    (b"WCM", b"WCOM"),
    (b"WCP", b"WCOP"),
    (b"WPB", b"WPUB"),
    (b"WXX", b"WXXX"),
];

/// An ID3v1 tag. It can't be upgraded and cuts text off at 30 characters, so whatever only it
/// holds moves into the v2.4 tag and the rest goes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V1 {
    title: String,
    artist: String,
    album: String,
    year: String,
    comment: String,
    track: Option<u8>,
    genre: Option<u8>,
}

impl V1 {
    /// What it holds, under APEv2's keys.
    pub fn ape_fields(&self) -> Vec<(&'static str, String)> {
        let keys = [
            "Genre", "Title", "Artist", "Album", "Year", "Track", "Comment",
        ];
        keys.into_iter()
            .zip(self.vorbis_fields().into_iter().map(|(_, value)| value))
            .collect()
    }

    /// What it holds, for a file that has Vorbis comments instead of an ID3v2 tag. Those hold a
    /// genre's name, not its number, and APEv2 tags are the same with different keys.
    pub fn vorbis_fields(&self) -> Vec<(&'static str, String)> {
        let genre = self.genre.map(|n| V1_GENRES[usize::from(n)]);
        vec![
            ("GENRE", genre.unwrap_or_default().to_string()),
            ("TITLE", self.title.clone()),
            ("ARTIST", self.artist.clone()),
            ("ALBUM", self.album.clone()),
            ("DATE", self.year.clone()),
            (
                "TRACKNUMBER",
                self.track.map(|n| n.to_string()).unwrap_or_default(),
            ),
            ("COMMENT", self.comment.clone()),
        ]
    }

    /// None if these bytes aren't one. Audio can end in `TAG` by chance, but not with a year after
    /// it.
    pub fn parse(data: &[u8; V1_LEN]) -> Option<V1> {
        let year = &data[93..97];
        let blank = |byte: &u8| *byte == 0 || *byte == b' ';
        if &data[..3] != b"TAG" || !(year.iter().all(u8::is_ascii_digit) || year.iter().all(blank))
        {
            return None;
        }
        let field = |bytes: &'_ [u8]| -> Vec<u8> {
            bytes.iter().copied().take_while(|&b| b != 0).collect()
        };
        // v1.1 took the end of the comment for a zero byte and a track number.
        let numbered = data[125] == 0 && data[126] != 0;
        let title = field(&data[3..33]);
        let artist = field(&data[33..63]);
        let album = field(&data[63..93]);
        let mut comment = field(&data[97..if numbered { 125 } else { 127 }]);
        // Rippers fill this in with `Track 7`, which says nothing the track number doesn't.
        if comment
            .strip_prefix(b"Track ")
            .is_some_and(|number| number.trim_ascii().iter().all(u8::is_ascii_digit))
        {
            comment.clear();
        }
        let encoding = old_encoding(&[&title[..], &artist, &album, &comment].join(&b' '));
        Some(V1 {
            title: old_text(encoding, &title),
            artist: old_text(encoding, &artist),
            album: old_text(encoding, &album),
            year: old_text(encoding, &field(year)),
            comment: old_text(encoding, &comment),
            track: numbered.then_some(data[126]),
            genre: (data[127] <= LAST_V1_GENRE).then_some(data[127]),
        })
    }
}

/// A Lyrics3 or MusicMatch block. Like ID3v1 these can't be upgraded, so what has a home in the
/// v2.4 tag moves there. The rest, such as `IMG` links to files on someone's disk, goes with them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OldBlock {
    pub name: &'static str,
    lyrics: String,
    information: String,
    author: String,
    title: String,
    artist: String,
    album: String,
}

/// True if a Lyrics3 field starts here: a known ID, then five digits of length.
fn is_lyrics3_field(bytes: &[u8]) -> bool {
    bytes.len() >= 8
        && LYRICS3_FIELDS.contains(&&bytes[..3])
        && bytes[3..8].iter().all(u8::is_ascii_digit)
}

fn next_lyrics3_field(fields: &[u8], from: usize) -> Option<usize> {
    (from..fields.len()).find(|&at| is_lyrics3_field(&fields[at..]))
}

/// (ID, value) of each field in a Lyrics3v2 block. A length can be damaged, so one is only
/// believed if it ends on a field or the end of the block. Otherwise the value runs to the next
/// thing that looks like a field, so that what follows a damaged field isn't lost.
fn lyrics3_fields(fields: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut found = Vec::new();
    let mut next = next_lyrics3_field(fields, 0);
    while let Some(at) = next {
        let start = at + 8;
        let digits = std::str::from_utf8(&fields[at + 3..start]).unwrap_or_default();
        let declared = digits
            .parse::<usize>()
            .map_or(usize::MAX, |len| start + len);
        let trusted =
            declared == fields.len() || fields.get(declared..).is_some_and(is_lyrics3_field);
        next = if trusted && declared < fields.len() {
            Some(declared)
        } else if trusted {
            None
        } else {
            next_lyrics3_field(fields, start)
        };
        let end = if trusted {
            declared
        } else {
            next.unwrap_or(fields.len())
        };
        found.push((&fields[at..at + 3], &fields[start..end]));
    }
    found
}

/// Old tags never say what encoding they use, so it's worked out from all of a tag's text at once:
/// a name on its own says very little.
fn old_encoding(text: &[u8]) -> &'static Encoding {
    let mut detector = EncodingDetector::new(Iso2022JpDetection::Deny);
    detector.feed(text, true);
    detector.guess(None, Utf8Detection::Allow)
}

/// One field of an old tag, or nothing if it isn't really text. Damage that doesn't read as text
/// is garbage, and the tag it was in is about to be deleted.
fn old_text(encoding: &'static Encoding, bytes: &[u8]) -> String {
    let Some(text) = encoding.decode_without_bom_handling_and_without_replacement(bytes) else {
        return String::new();
    };
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.trim();
    let garbage = |c: char| c.is_control() && c != '\n' && c != '\t';
    if text.contains(garbage) {
        String::new()
    } else {
        text.to_string()
    }
}

/// Text from an old tag of any kind, or None if it isn't really text.
pub fn old_tag_text(bytes: &[u8]) -> Option<String> {
    let bytes = bytes.strip_suffix(b"\0").unwrap_or(bytes);
    let text = old_text(old_encoding(bytes), bytes);
    (!text.is_empty()).then_some(text)
}

impl OldBlock {
    /// What it holds, under APEv2's keys.
    pub fn ape_fields(&self) -> [(&'static str, &str); 6] {
        [
            ("Title", &self.title),
            ("Artist", &self.artist),
            ("Album", &self.album),
            ("Lyrics", &self.lyrics),
            ("Lyricist", &self.author),
            ("Comment", &self.information),
        ]
    }

    /// What it holds, for a file that has Vorbis comments instead of an ID3v2 tag.
    pub fn vorbis_fields(&self) -> [(&'static str, &str); 6] {
        [
            ("TITLE", &self.title),
            ("ARTIST", &self.artist),
            ("ALBUM", &self.album),
            ("LYRICS", &self.lyrics),
            ("LYRICIST", &self.author),
            ("COMMENT", &self.information),
        ]
    }

    /// A Lyrics3 v1 block is nothing but lyrics.
    pub fn from_lyrics3_v1(text: &[u8]) -> OldBlock {
        OldBlock {
            name: "Lyrics3",
            lyrics: old_text(old_encoding(text), text),
            ..OldBlock::default()
        }
    }

    /// `fields` is what follows `LYRICSBEGIN` in a v2 block.
    pub fn from_lyrics3(fields: &[u8]) -> OldBlock {
        let fields = lyrics3_fields(fields);
        let text: Vec<u8> = fields
            .iter()
            .filter(|(id, _)| !matches!(*id, b"IND" | b"IMG" | b"CRC"))
            .flat_map(|(_, value)| [*value, b" "].concat())
            .collect();
        let encoding = old_encoding(&text);
        let mut block = OldBlock {
            name: "Lyrics3",
            ..OldBlock::default()
        };
        for (id, value) in fields {
            let slot = match id {
                b"LYR" => &mut block.lyrics,
                b"INF" => &mut block.information,
                b"AUT" => &mut block.author,
                b"ETT" => &mut block.title,
                b"EAR" => &mut block.artist,
                b"EAL" => &mut block.album,
                _ => continue,
            };
            *slot = old_text(encoding, value);
        }
        block
    }

    /// `data` runs from the start of the block. Only the names have a home. The rest is empty or
    /// a play time, a serial number and a path on the PC that made it. There's no public
    /// description of this format, so this is only as good as the 44 files it was read from.
    pub fn from_musicmatch(data: &[u8]) -> OldBlock {
        let mut rest = data.get(MUSICMATCH_TEXT_START..).unwrap_or_default();
        let mut next = || {
            let len = usize::from(u16::from_le_bytes([*rest.first()?, *rest.get(1)?]));
            let value = rest.get(2..2 + len)?;
            rest = &rest[2 + len..];
            Some(value)
        };
        let names: [&[u8]; 3] = std::array::from_fn(|_| next().unwrap_or_default());
        let [title, album, artist] = names;
        let encoding = old_encoding(&[title, b" ", album, b" ", artist].concat());
        OldBlock {
            name: "MusicMatch",
            title: old_text(encoding, title),
            album: old_text(encoding, album),
            artist: old_text(encoding, artist),
            ..OldBlock::default()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Frame {
    id: [u8; 4],
    flags: u16,
    body: Vec<u8>,
}

impl Frame {
    /// True if this is ReplayGain in one of its two legacy forms: `RGAD`, or `RVA2` named for a
    /// track or an album. An `RVA2` with any other name is someone's own volume setting.
    fn is_old_gain(&self) -> bool {
        match &self.id {
            b"RGAD" => true,
            b"RVA2" => {
                let name = self
                    .body
                    .split(|&byte| byte == 0)
                    .next()
                    .unwrap_or_default();
                name.eq_ignore_ascii_case(b"track") || name.eq_ignore_ascii_case(b"album")
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tag {
    /// The version the file holds now. `frames` are always in v2.4 form.
    pub version: u8,
    pub frames: Vec<Frame>,
}

fn syncsafe(bytes: &[u8]) -> Option<usize> {
    bytes.iter().try_fold(0usize, |size, &byte| {
        (byte < 0x80).then_some((size << 7) | usize::from(byte))
    })
}

fn push_syncsafe(out: &mut Vec<u8>, size: usize) {
    out.extend((0..4).rev().map(|byte| (size >> (7 * byte) & 0x7f) as u8));
}

fn remove_unsynchronisation(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    for (index, &byte) in bytes.iter().enumerate() {
        if !(byte == 0 && index > 0 && bytes[index - 1] == 0xff) {
            out.push(byte);
        }
    }
    out
}

/// How many bytes a tag takes up in its file, given its first 10.
pub fn tag_len(header: &[u8; HEADER_LEN]) -> Option<usize> {
    let footer = if header[5] & FOOTER != 0 {
        HEADER_LEN
    } else {
        0
    };
    Some(HEADER_LEN + syncsafe(&header[6..10])? + footer)
}

/// Frames up to the padding, or None if they don't add up.
fn walk(body: &[u8], version: u8, syncsafe_sizes: bool) -> Option<Vec<Frame>> {
    let header_len = if version == 2 { 6 } else { 10 };
    let mut frames = Vec::new();
    let mut at = 0;
    while at < body.len() && body[at] != 0 {
        let header = body.get(at..at.checked_add(header_len)?)?;
        let id_len = if version == 2 { 3 } else { 4 };
        let mut id = [0; 4];
        id[..id_len].copy_from_slice(&header[..id_len]);
        let valid = |&byte: &u8| byte.is_ascii_uppercase() || byte.is_ascii_digit();
        if !id[..id_len].iter().all(valid) {
            return None;
        }
        let (len, flags) = if version == 2 {
            (
                u32::from_be_bytes([0, header[3], header[4], header[5]]) as usize,
                0,
            )
        } else {
            let size = &header[4..8];
            let len = if syncsafe_sizes {
                syncsafe(size)?
            } else {
                u32::from_be_bytes(size.try_into().unwrap()) as usize
            };
            (len, u16::from_be_bytes([header[8], header[9]]))
        };
        let start = at + header_len;
        let end = start.checked_add(len)?;
        frames.push(Frame {
            id,
            flags,
            body: body.get(start..end)?.to_vec(),
        });
        at = end;
    }
    body[at..].iter().all(|&byte| byte == 0).then_some(frames)
}

/// A single string or several, decoded. Later strings of UTF-16 text each carry their own BOM.
fn decode(body: &[u8]) -> Option<String> {
    let (&encoding, text) = body.split_first()?;
    let utf16 = |bytes: &[u8], to_unit: fn([u8; 2]) -> u16| {
        let (pairs, _) = bytes.as_chunks();
        let units: Vec<u16> = pairs.iter().map(|&pair| to_unit(pair)).collect();
        String::from_utf16_lossy(&units)
    };
    let decoded = match encoding {
        0 => text.iter().map(|&byte| char::from(byte)).collect(),
        1 => match text {
            [0xfe, 0xff, rest @ ..] => utf16(rest, u16::from_be_bytes),
            [0xff, 0xfe, rest @ ..] => utf16(rest, u16::from_le_bytes),
            _ => utf16(text, u16::from_le_bytes),
        },
        2 => utf16(text, u16::from_be_bytes),
        3 => String::from_utf8_lossy(text).into_owned(),
        _ => return None,
    };
    Some(decoded.trim_end_matches('\0').replace('\u{feff}', ""))
}

fn text_frame(id: [u8; 4], flags: u16, text: &str) -> Frame {
    let encoding = if text.is_ascii() { 0 } else { 3 };
    let mut body = vec![encoding];
    body.extend_from_slice(text.as_bytes());
    Frame { id, flags, body }
}

/// Add a text frame, if the tag doesn't already have one with this ID.
fn add_text(frames: &mut Vec<Frame>, id: &[u8; 4], text: &str) {
    if !text.is_empty() && position(frames, id).is_none() {
        frames.push(text_frame(*id, 0, text));
    }
}

/// Add a `COMM` or `USLT` frame, unless the tag already says this, or already has a frame by this
/// language and description, which ID3 only allows once. Old tags cut text off, so the start of
/// what's there is enough to count, and line breaks and spacing don't.
fn add_words(
    frames: &mut Vec<Frame>,
    id: &[u8; 4],
    language: &[u8; 3],
    description: &str,
    text: &str,
) {
    let flat = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let wanted = flat(text);
    let mut named = language.to_vec();
    named.extend_from_slice(description.as_bytes());
    named.push(0);

    let same_kind = || frames.iter().filter(|frame| &frame.id == id);
    let said = same_kind()
        .filter_map(Frame::words)
        .any(|words| flat(&words).starts_with(&wanted));
    let named_taken =
        same_kind().any(|frame| frame.body.get(1..).is_some_and(|b| b.starts_with(&named)));
    if text.is_empty() || said || named_taken {
        return;
    }
    let mut body = vec![if text.is_ascii() { 0 } else { 3 }];
    body.extend_from_slice(&named);
    body.extend_from_slice(text.as_bytes());
    frames.push(Frame {
        id: *id,
        flags: 0,
        body,
    });
}

fn gain_frame(key: &str, value: &str) -> Frame {
    let mut body = vec![0];
    body.extend_from_slice(key.as_bytes());
    body.push(0);
    body.extend_from_slice(value.as_bytes());
    Frame {
        id: *b"TXXX",
        flags: AUDIO_CHANGED,
        body,
    }
}

impl Frame {
    /// The frame's content with its v2.4 format flags undone. None if it's compressed or
    /// encrypted, since nothing we manage is.
    fn content(&self) -> Option<Cow<'_, [u8]>> {
        if self.flags & (COMPRESSED | ENCRYPTED) != 0 {
            return None;
        }
        let group = usize::from(self.flags & GROUPED != 0);
        let length = if self.flags & HAS_DATA_LENGTH != 0 {
            4
        } else {
            0
        };
        let body = self.body.get(group + length..)?;
        Some(if self.flags & FRAME_UNSYNCHRONISED != 0 {
            Cow::Owned(remove_unsynchronisation(body))
        } else {
            Cow::Borrowed(body)
        })
    }

    fn text(&self) -> Option<String> {
        decode(&self.content()?)
    }

    /// (description, value) of a `TXXX` frame.
    fn user_text(&self) -> Option<(String, String)> {
        if &self.id != b"TXXX" {
            return None;
        }
        let text = self.text()?;
        let (key, value) = text.split_once('\0').unwrap_or((&text, ""));
        Some((key.to_string(), value.to_string()))
    }

    /// The text of a `COMM` or `USLT` frame, past its language and description.
    fn words(&self) -> Option<String> {
        if &self.id != b"COMM" && &self.id != b"USLT" {
            return None;
        }
        let content = self.content()?;
        let mut without_language = content.get(..1)?.to_vec();
        without_language.extend_from_slice(content.get(4..)?);
        let text = decode(&without_language)?;
        let (_, words) = text.split_once('\0')?;
        Some(words.to_string())
    }

    fn holds(&self, name: &str) -> bool {
        self.user_text()
            .is_some_and(|(key, _)| key.eq_ignore_ascii_case(name))
    }
}

impl Entry for Frame {
    fn key(&self) -> Option<String> {
        self.user_text().map(|(key, _)| key)
    }

    fn size(&self) -> usize {
        self.body.len()
    }
}

fn digits(text: &str) -> bool {
    text.bytes().all(|byte| byte.is_ascii_digit())
}

fn in_range(text: &str, low: u32, high: u32) -> bool {
    text.parse().is_ok_and(|n: u32| (low..=high).contains(&n))
}

/// `2001` or `2001-05-04`, the two shapes a date can take in `TYER`.
fn year_or_date(text: &str) -> bool {
    match text.len() {
        4 => digits(text),
        10 => {
            let parts: Vec<_> = text.split('-').collect();
            matches!(parts[..], [y, m, d] if y.len() == 4 && digits(y)
                && m.len() == 2 && in_range(m, 1, 12) && d.len() == 2 && in_range(d, 1, 31))
        }
        _ => false,
    }
}

/// `TDAT`, as `-05-04` from `0405`.
fn month_and_day(text: &str) -> Option<String> {
    (text.len() == 4 && digits(text)).then_some(())?;
    let (day, month) = text.split_at(2);
    (in_range(day, 1, 31) && in_range(month, 1, 12)).then(|| format!("-{month}-{day}"))
}

/// `TIME`, as `T13:45` from `1345`.
fn hour_and_minute(text: &str) -> Option<String> {
    (text.len() == 4 && digits(text)).then_some(())?;
    let (hour, minute) = text.split_at(2);
    (in_range(hour, 0, 23) && in_range(minute, 0, 59)).then(|| format!("T{hour}:{minute}"))
}

/// A v2.3 genre as v2.4 values: `(18)Techno` is `18` and `Techno`. None if it's fine as it is.
fn upgraded_genre(text: &str) -> Option<Vec<String>> {
    let mut values = Vec::new();
    let mut rest = text;
    while let Some(inner) = rest.strip_prefix('(') {
        if inner.starts_with('(') {
            rest = inner; // `((` stands for one real bracket
            break;
        }
        let Some((code, tail)) = inner.split_once(')') else {
            break;
        };
        if code.is_empty() || !(digits(code) || code == "RX" || code == "CR") {
            break;
        }
        values.push(code.to_string());
        rest = tail;
    }
    if rest.len() == text.len() {
        return None;
    }
    if !rest.is_empty() {
        values.push(rest.to_string());
    }
    Some(values)
}

/// A v2.2 `PIC` body as `APIC`: the three-letter format becomes a MIME type.
fn apic_from_pic(body: &[u8]) -> Option<Vec<u8>> {
    let (&encoding, rest) = body.split_first()?;
    let format = rest.get(..3)?;
    let mime = match format.to_ascii_uppercase().as_slice() {
        b"JPG" => "image/jpeg".to_string(),
        b"PNG" => "image/png".to_string(),
        b"-->" => "-->".to_string(),
        _ => format!(
            "image/{}",
            String::from_utf8_lossy(format).to_ascii_lowercase()
        ),
    };
    let mut apic = vec![encoding];
    apic.extend_from_slice(mime.as_bytes());
    apic.push(0);
    apic.extend_from_slice(&rest[3..]);
    Some(apic)
}

fn upgrade_v22_frame(frame: Frame) -> Result<Frame, String> {
    let short = &frame.id[..3];
    let Some(&(_, &id)) = V22_FRAMES.iter().find(|(old, _)| old[..] == *short) else {
        return Err(format!(
            "ID3v2.2 frame {} has no v2.4 form",
            String::from_utf8_lossy(short)
        ));
    };
    let body = if short == b"PIC" {
        apic_from_pic(&frame.body).ok_or("damaged ID3v2.2 picture")?
    } else {
        frame.body
    };
    Ok(Frame { id, body, flags: 0 })
}

fn upgrade_v23_frame(mut frame: Frame) -> Result<Frame, String> {
    let name = String::from_utf8_lossy(&frame.id).into_owned();
    if frame.flags & (V23_COMPRESSED | V23_ENCRYPTED) != 0 {
        return Err(format!("compressed or encrypted ID3v2.3 frame {name}"));
    }
    if &frame.id == b"CHAP" || &frame.id == b"CTOC" {
        return Err("ID3v2.3 chapters can't be upgraded yet".to_string());
    }
    let status = (frame.flags >> 1) & STATUS_FLAGS;
    let group = if frame.flags & V23_GROUPED != 0 {
        GROUPED
    } else {
        0
    };
    frame.flags = status | group;
    Ok(frame)
}

fn position(frames: &[Frame], id: &[u8; 4]) -> Option<usize> {
    frames.iter().position(|frame| &frame.id == id)
}

fn text_of(frames: &[Frame], id: &[u8; 4]) -> Option<String> {
    frames[position(frames, id)?].text()
}

/// Swap `frames[index]` for a new text frame with the same status flags.
fn replace_with_text(frames: &mut [Frame], index: usize, id: [u8; 4], text: &str) {
    let flags = frames[index].flags & STATUS_FLAGS;
    frames[index] = text_frame(id, flags, text);
}

fn remove(frames: &mut Vec<Frame>, id: &[u8; 4]) {
    frames.retain(|frame| &frame.id != id);
}

/// Dates, people and genres in their v2.4 frames. Each stays as it was if it doesn't fit its old
/// format, or if its replacement is already there, so that nothing is lost.
fn upgrade_content(frames: &mut Vec<Frame>) {
    if position(frames, b"TDRC").is_none() {
        let year = text_of(frames, b"TYER").filter(|year| year_or_date(year));
        if let (Some(mut date), Some(index)) = (year, position(frames, b"TYER")) {
            let month_day = text_of(frames, b"TDAT").and_then(|text| month_and_day(&text));
            if let Some(month_day) = &month_day {
                date.truncate(4);
                date.push_str(month_day);
                remove(frames, b"TDAT");
            }
            let time = text_of(frames, b"TIME").and_then(|text| hour_and_minute(&text));
            if let (Some(time), 10) = (&time, date.len()) {
                date.push_str(time);
                remove(frames, b"TIME");
            }
            // TDAT and TIME may sit before TYER, so find it again.
            let index = position(frames, b"TYER").unwrap_or(index);
            replace_with_text(frames, index, *b"TDRC", &date);
        }
    }
    if position(frames, b"TDOR").is_none()
        && let Some(index) = position(frames, b"TORY")
        && let Some(year) = text_of(frames, b"TORY").filter(|year| year.len() == 4 && digits(year))
    {
        replace_with_text(frames, index, *b"TDOR", &year);
    }
    if position(frames, b"TIPL").is_none()
        && let Some(index) = position(frames, b"IPLS")
    {
        frames[index].id = *b"TIPL";
    }
    // Text that doesn't decode stays as it was: written back, it would have boxes in it for good.
    if let Some(index) = position(frames, b"TCON")
        && let Some(values) = text_of(frames, b"TCON")
            .filter(|text| !text.contains(char::REPLACEMENT_CHARACTER))
            .and_then(|text| upgraded_genre(&text))
    {
        replace_with_text(frames, index, *b"TCON", &values.join("\0"));
    }
}

impl Tag {
    /// For a file with no tag yet.
    pub fn empty() -> Tag {
        Tag {
            version: VERSION,
            frames: Vec::new(),
        }
    }

    /// `data` is the whole tag as it sits in the file, from `ID3` to the end of its padding.
    pub fn parse(data: &[u8]) -> Result<Tag, String> {
        let damaged = || "damaged ID3 tag".to_string();
        let header: &[u8; HEADER_LEN] = data
            .get(..HEADER_LEN)
            .and_then(|header| header.try_into().ok())
            .ok_or_else(damaged)?;
        let (version, flags) = (header[3], header[5]);
        if !(2..=VERSION).contains(&version) {
            return Err(format!("unknown ID3 version 2.{version}"));
        }
        if version == 2 && flags & EXTENDED_HEADER != 0 {
            return Err("compressed ID3v2.2 tag".to_string());
        }
        let size = syncsafe(&header[6..10]).ok_or_else(damaged)?;
        let mut body = Cow::Borrowed(
            data.get(HEADER_LEN..HEADER_LEN + size)
                .ok_or_else(damaged)?,
        );
        if version < VERSION && flags & UNSYNCHRONISED != 0 {
            body = Cow::Owned(remove_unsynchronisation(&body));
        }
        if flags & EXTENDED_HEADER != 0 {
            let len = body.get(..4).ok_or_else(damaged)?;
            let skip = if version == VERSION {
                syncsafe(len).ok_or_else(damaged)?
            } else {
                4 + u32::from_be_bytes(len.try_into().unwrap()) as usize
            };
            body = Cow::Owned(body.get(skip..).ok_or_else(damaged)?.to_vec());
        }

        // iTunes once wrote v2.4 sizes in the v2.3 way, so a tag gets a second chance.
        let frames = walk(&body, version, version == VERSION)
            .or_else(|| (version == VERSION).then(|| walk(&body, version, false))?)
            .ok_or_else(damaged)?;

        let frames = match version {
            2 => {
                let mut frames = frames
                    .into_iter()
                    .map(upgrade_v22_frame)
                    .collect::<Result<Vec<_>, _>>()?;
                upgrade_content(&mut frames);
                frames
            }
            3 => {
                let mut frames = frames
                    .into_iter()
                    .map(upgrade_v23_frame)
                    .collect::<Result<Vec<_>, _>>()?;
                upgrade_content(&mut frames);
                frames
            }
            _ if flags & UNSYNCHRONISED != 0 => frames
                .into_iter()
                .map(|frame| Frame {
                    flags: frame.flags | FRAME_UNSYNCHRONISED,
                    ..frame
                })
                .collect(),
            _ => frames,
        };
        Ok(Tag { version, frames })
    }

    /// Take in whatever only an ID3v1 tag holds. Where both have a field the v2 tag wins, since
    /// ID3v1 may have cut it short.
    pub fn absorb(&mut self, v1: &V1) {
        let frames = &mut self.frames;
        add_text(frames, b"TIT2", &v1.title);
        add_text(frames, b"TPE1", &v1.artist);
        add_text(frames, b"TALB", &v1.album);
        if position(frames, b"TYER").is_none() {
            add_text(frames, b"TDRC", &v1.year);
        }
        let number = |n: Option<u8>| n.map(|n| n.to_string()).unwrap_or_default();
        add_text(frames, b"TRCK", &number(v1.track));
        add_text(frames, b"TCON", &number(v1.genre));
        add_words(frames, b"COMM", b"eng", "ID3v1 Comment", &v1.comment);
    }

    /// Take in whatever has a home in the tag. The v2 tag wins here too.
    pub fn absorb_block(&mut self, block: &OldBlock) {
        let frames = &mut self.frames;
        add_text(frames, b"TIT2", &block.title);
        add_text(frames, b"TPE1", &block.artist);
        add_text(frames, b"TALB", &block.album);
        add_text(frames, b"TEXT", &block.author);
        add_words(frames, b"USLT", b"XXX", "Lyrics3", &block.lyrics);
        add_words(
            frames,
            b"COMM",
            b"XXX",
            "Lyrics3 Information",
            &block.information,
        );
    }

    /// The first text frame with this ID, or nothing.
    pub fn text(&self, id: &[u8; 4]) -> String {
        text_of(&self.frames, id).unwrap_or_default()
    }

    /// The `TXXX` frame with this description, or nothing.
    pub fn user_text(&self, description: &str) -> String {
        self.frames
            .iter()
            .find(|frame| frame.holds(description))
            .and_then(Frame::user_text)
            .map(|(_, value)| value)
            .unwrap_or_default()
    }

    /// The identifier in the `UFID` frame of this owner, or nothing.
    pub fn unique_id(&self, owner: &str) -> String {
        self.frames
            .iter()
            .filter(|frame| &frame.id == b"UFID")
            .find_map(|frame| {
                let content = frame.content()?;
                let end = content.iter().position(|&byte| byte == 0)?;
                let matches = &content[..end] == owner.as_bytes();
                matches.then(|| String::from_utf8_lossy(&content[end + 1..]).into_owned())
            })
            .unwrap_or_default()
    }

    /// Every gain tag in the file, in any letter case.
    pub fn stored(&self) -> Vec<Stored> {
        self.frames
            .iter()
            .filter_map(Frame::user_text)
            .filter(|(key, _)| RG_TAGS.iter().any(|name| key.eq_ignore_ascii_case(name)))
            .map(|(key, value)| Stored { key, value })
            .collect()
    }

    /// A tag, from the bytes of one in a chunk or at the start of a file, and its v2.4 form.
    pub fn from_chunk(data: &[u8]) -> Result<Tag, String> {
        let header: &[u8; HEADER_LEN] = data
            .get(..HEADER_LEN)
            .and_then(|header| header.try_into().ok())
            .ok_or("damaged ID3 tag")?;
        if &header[..3] != b"ID3" {
            return Err("damaged ID3 tag".to_string());
        }
        let len = tag_len(header).ok_or("damaged ID3 tag")?;
        Tag::parse(data.get(..len).ok_or("damaged ID3 tag")?)
    }

    /// The frames once `changes` are made, and without the older forms of gain. With `tidy` the
    /// gain frames go last.
    pub fn edited(&self, changes: &[Change], tidy: bool) -> Vec<Frame> {
        let mut frames = edited(&self.frames, changes, tidy, gain_frame);
        frames.retain(|frame| !frame.is_old_gain());
        frames
    }

    /// True if no other frame comes after a gain frame.
    pub fn gains_last(&self) -> bool {
        gains_last(&self.frames)
    }

    /// How frames in the older forms of gain show up in `apply`'s changes, if there are any.
    pub fn old_gain_change(&self) -> Option<Change> {
        let old: Vec<_> = self
            .frames
            .iter()
            .filter(|frame| frame.is_old_gain())
            .map(|frame| String::from_utf8_lossy(&frame.id).into_owned())
            .collect();
        (!old.is_empty()).then(|| Change {
            name: OLD_GAIN_FRAMES,
            old: Some(old.join(", ")),
            new: None,
        })
    }
}

/// The length of a tag holding `frames` and no padding, or None if ID3 can't hold that much.
pub fn frames_len(frames: &[Frame]) -> Option<usize> {
    let len = HEADER_LEN + frames.iter().map(|f| 10 + f.body.len()).sum::<usize>();
    let fits =
        len - HEADER_LEN <= MAX_TAG_LEN && frames.iter().all(|f| f.body.len() <= MAX_TAG_LEN);
    fits.then_some(len)
}

/// A whole v2.4 tag, padded with zeros to `total` bytes.
pub fn render(frames: &[Frame], total: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(b"ID3");
    out.extend_from_slice(&[VERSION, 0, 0]);
    push_syncsafe(&mut out, total - HEADER_LEN);
    for frame in frames {
        out.extend_from_slice(&frame.id);
        push_syncsafe(&mut out, frame.body.len());
        out.extend_from_slice(&frame.flags.to_be_bytes());
        out.extend_from_slice(&frame.body);
    }
    out.resize(total, 0);
    out
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use encoding_rs::{
        BIG5, EUC_JP, EUC_KR, GBK, KOI8_R, SHIFT_JIS, WINDOWS_874, WINDOWS_1250, WINDOWS_1251,
        WINDOWS_1252, WINDOWS_1253, WINDOWS_1254, WINDOWS_1255, WINDOWS_1256,
    };

    pub(crate) fn frame_v24(id: &[u8; 4], flags: u16, body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        push_syncsafe(&mut out, body.len());
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    pub(crate) fn frame_v23(id: &[u8; 4], flags: u16, body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(body.len() as u32).to_be_bytes());
        out.extend_from_slice(&flags.to_be_bytes());
        out.extend_from_slice(body);
        out
    }

    fn frame_v22(id: &[u8; 3], body: &[u8]) -> Vec<u8> {
        let mut out = id.to_vec();
        out.extend_from_slice(&(body.len() as u32).to_be_bytes()[1..]);
        out.extend_from_slice(body);
        out
    }

    pub(crate) fn tag(version: u8, flags: u8, frames: &[Vec<u8>], padding: usize) -> Vec<u8> {
        let body = frames.concat();
        let mut out = b"ID3".to_vec();
        out.extend_from_slice(&[version, 0, flags]);
        push_syncsafe(&mut out, body.len() + padding);
        out.extend_from_slice(&body);
        out.resize(out.len() + padding, 0);
        out
    }

    pub(crate) fn latin1(text: &str) -> Vec<u8> {
        let mut body = vec![0];
        body.extend_from_slice(text.as_bytes());
        body
    }

    fn utf16(strings: &[&str]) -> Vec<u8> {
        let mut body = vec![1];
        for (index, text) in strings.iter().enumerate() {
            if index > 0 {
                body.extend_from_slice(&[0, 0]);
            }
            body.extend_from_slice(&[0xff, 0xfe]);
            body.extend(text.encode_utf16().flat_map(u16::to_le_bytes));
        }
        body
    }

    pub(crate) fn txxx(key: &str, value: &str) -> Vec<u8> {
        latin1(&format!("{key}\0{value}"))
    }

    fn parse(version: u8, frames: &[Vec<u8>]) -> Tag {
        Tag::parse(&tag(version, 0, frames, 16)).unwrap()
    }

    fn ids(tag: &Tag) -> Vec<String> {
        tag.frames
            .iter()
            .map(|frame| String::from_utf8_lossy(&frame.id).into_owned())
            .collect()
    }

    #[test]
    fn a_v24_tag_round_trips_byte_for_byte() {
        let picture = vec![0xff; 300];
        let data = tag(
            4,
            0,
            &[
                frame_v24(b"TIT2", 0, &latin1("Song")),
                frame_v24(b"TDRC", 0, &latin1("2001-05-04")),
                frame_v24(b"XYZ1", 0x6000, b"a frame nobody knows"),
                frame_v24(b"APIC", 0, &picture),
            ],
            64,
        );
        let parsed = Tag::parse(&data).unwrap();
        assert_eq!(parsed.version, 4);
        assert_eq!(render(&parsed.frames, data.len()), data);
    }

    #[test]
    fn v23_sizes_and_flags_take_their_v24_form() {
        let picture: Vec<u8> = (0..=255).cycle().take(1000).collect();
        let parsed = parse(
            3,
            &[
                frame_v23(b"TIT2", 0x4000, &latin1("Song")), // discard if the audio changes
                frame_v23(b"XYZ1", 0xe000, b"opaque"),
                frame_v23(b"XYZ2", 0x0020, b"\x07grouped"),
                frame_v23(b"APIC", 0, &picture),
            ],
        );
        assert_eq!(parsed.version, 3, "it's what the file holds now");
        assert_eq!(parsed.frames[0].flags, 0x2000);
        assert_eq!(parsed.frames[1].flags, 0x7000);
        assert_eq!(parsed.frames[2].flags, 0x0040);
        assert_eq!(parsed.frames[3].body, picture);

        let rendered = render(&parsed.frames, 2000);
        assert_eq!(&rendered[..4], b"ID3\x04");
        // 1000 bytes is 0x03e8 as a plain number and 07 68 when syncsafe.
        let apic = rendered.windows(4).position(|w| w == b"APIC").unwrap();
        assert_eq!(&rendered[apic + 4..apic + 8], [0, 0, 7, 0x68]);
    }

    #[test]
    fn a_v23_date_becomes_tdrc_where_tyer_was() {
        let parsed = parse(
            3,
            &[
                frame_v23(b"TIT2", 0, &latin1("Song")),
                frame_v23(b"TYER", 0, &latin1("2001")),
                frame_v23(b"TDAT", 0, &latin1("0405")),
                frame_v23(b"TIME", 0, &latin1("1345")),
                frame_v23(b"TPE1", 0, &latin1("Someone")),
            ],
        );
        assert_eq!(ids(&parsed), ["TIT2", "TDRC", "TPE1"]);
        assert_eq!(parsed.text(b"TDRC"), "2001-05-04T13:45");
    }

    #[test]
    fn date_parts_can_come_in_any_order() {
        let parsed = parse(
            3,
            &[
                frame_v23(b"TDAT", 0, &latin1("0405")),
                frame_v23(b"TIT2", 0, &latin1("Song")),
                frame_v23(b"TYER", 0, &latin1("2001")),
            ],
        );
        assert_eq!(ids(&parsed), ["TIT2", "TDRC"]);
        assert_eq!(parsed.text(b"TDRC"), "2001-05-04");
    }

    #[test]
    fn a_year_alone_stays_a_year() {
        let parsed = parse(3, &[frame_v23(b"TYER", 0, &utf16(&["1994"]))]);
        assert_eq!(ids(&parsed), ["TDRC"]);
        assert_eq!(parsed.text(b"TDRC"), "1994");
        assert_eq!(parsed.frames[0].body[0], 0, "dates are plain ASCII");
    }

    #[test]
    fn a_full_date_in_tyer_is_understood() {
        let parsed = parse(3, &[frame_v23(b"TYER", 0, &latin1("2001-05-04"))]);
        assert_eq!(parsed.text(b"TDRC"), "2001-05-04");
    }

    #[test]
    fn dates_that_dont_fit_are_kept_instead_of_lost() {
        for (year, day) in [("unknown", "0405"), ("2001", "3201"), ("2001", "0413")] {
            let parsed = parse(
                3,
                &[
                    frame_v23(b"TYER", 0, &latin1(year)),
                    frame_v23(b"TDAT", 0, &latin1(day)),
                ],
            );
            assert_eq!(parsed.text(b"TDAT"), day, "{year} {day}");
        }
        let parsed = parse(3, &[frame_v23(b"TYER", 0, &latin1("unknown"))]);
        assert_eq!(ids(&parsed), ["TYER"]);
    }

    #[test]
    fn a_time_needs_a_whole_date() {
        let parsed = parse(
            3,
            &[
                frame_v23(b"TYER", 0, &latin1("2001")),
                frame_v23(b"TIME", 0, &latin1("1345")),
            ],
        );
        assert_eq!(ids(&parsed), ["TDRC", "TIME"]);
        assert_eq!(parsed.text(b"TDRC"), "2001");
    }

    #[test]
    fn an_existing_replacement_wins_and_the_old_frame_stays() {
        let parsed = parse(
            3,
            &[
                frame_v23(b"TDRC", 0, &latin1("1999")),
                frame_v23(b"TYER", 0, &latin1("2001")),
                frame_v23(b"TDOR", 0, &latin1("1998")),
                frame_v23(b"TORY", 0, &latin1("1997")),
                frame_v23(b"TIPL", 0, &latin1("mix\0A")),
                frame_v23(b"IPLS", 0, &latin1("mix\0B")),
            ],
        );
        assert_eq!(parsed.text(b"TDRC"), "1999");
        assert_eq!(parsed.text(b"TYER"), "2001");
        assert_eq!(parsed.text(b"TORY"), "1997");
        assert_eq!(parsed.text(b"IPLS"), "mix\0B");
    }

    #[test]
    fn original_year_and_people_change_frame() {
        let people = utf16(&["producer", "Björk"]);
        let parsed = parse(
            3,
            &[
                frame_v23(b"TORY", 0, &latin1("1994")),
                frame_v23(b"IPLS", 0, &people),
            ],
        );
        assert_eq!(ids(&parsed), ["TDOR", "TIPL"]);
        assert_eq!(parsed.text(b"TDOR"), "1994");
        assert_eq!(parsed.frames[1].body, people, "the bytes don't change");
    }

    #[test]
    fn frames_with_no_v24_form_stay() {
        let kept = [b"TRDA", b"TSIZ", b"RVAD", b"EQUA"];
        let frames: Vec<_> = kept
            .iter()
            .map(|id| frame_v23(id, 0, &latin1("x")))
            .collect();
        assert_eq!(ids(&parse(3, &frames)), ["TRDA", "TSIZ", "RVAD", "EQUA"]);
    }

    #[test]
    fn genre_codes_become_values() {
        for (old, new) in [
            ("(18)", "18"),
            ("(18)Techno", "18\0Techno"),
            ("(51)(39)", "51\x0039"),
            ("(RX)", "RX"),
            ("(CR)Cover", "CR\0Cover"),
            ("((Live)", "(Live)"),
            ("Trip-Hop", "Trip-Hop"),
            ("(Live) Rock", "(Live) Rock"),
            ("Rock (Soft)", "Rock (Soft)"),
            ("()", "()"),
            ("(18", "(18"),
        ] {
            let parsed = parse(3, &[frame_v23(b"TCON", 0, &latin1(old))]);
            assert_eq!(parsed.text(b"TCON"), new, "{old}");
        }
    }

    #[test]
    fn a_genre_outside_latin1_survives_the_change() {
        let parsed = parse(3, &[frame_v23(b"TCON", 0, &utf16(&["(18)テクノ"]))]);
        assert_eq!(parsed.text(b"TCON"), "18\0テクノ");
        assert_eq!(parsed.frames[0].body[0], 3, "utf-8");
    }

    #[test]
    fn v2_2_frames_get_their_long_names() {
        let mut pic = vec![0];
        pic.extend_from_slice(b"JPG\x03");
        pic.extend_from_slice(b"cover\0");
        pic.extend_from_slice(&[0xff; 200]);
        let parsed = parse(
            2,
            &[
                frame_v22(b"TT2", &latin1("Song")),
                frame_v22(b"TYE", &latin1("2001")),
                frame_v22(b"TDA", &latin1("0405")),
                frame_v22(b"TOR", &latin1("1994")),
                frame_v22(b"TCO", &latin1("(18)")),
                frame_v22(b"IPL", &latin1("mix\0A")),
                frame_v22(b"TXX", &txxx("MusicBrainz Album Id", "abc")),
                frame_v22(b"UFI", b"http://musicbrainz.org\0xyz"),
                frame_v22(b"PIC", &pic),
            ],
        );
        assert_eq!(
            ids(&parsed),
            [
                "TIT2", "TDRC", "TDOR", "TCON", "TIPL", "TXXX", "UFID", "APIC"
            ]
        );
        assert_eq!(parsed.text(b"TDRC"), "2001-05-04");
        assert_eq!(parsed.text(b"TCON"), "18");
        assert_eq!(parsed.user_text("MusicBrainz Album Id"), "abc");
        assert_eq!(parsed.unique_id("http://musicbrainz.org"), "xyz");
        let apic = &parsed.frames[7].body;
        assert_eq!(&apic[..12], b"\0image/jpeg\0");
        assert_eq!(apic[12], 3, "picture type");
        assert_eq!(&apic[13..19], b"cover\0");
        assert_eq!(apic.len(), 19 + 200);
    }

    #[test]
    fn every_v2_2_name_is_unique_and_well_formed() {
        for (index, (old, new)) in V22_FRAMES.iter().enumerate() {
            assert!(old.iter().chain(new.iter()).all(u8::is_ascii_alphanumeric));
            let later = &V22_FRAMES[index + 1..];
            assert!(later.iter().all(|(o, n)| o != old && n != new), "{old:?}");
        }
    }

    #[test]
    fn whole_tag_unsynchronisation_is_undone() {
        // FF E0 would look like the start of audio, so it's stored as FF 00 E0.
        let frames = frame_v23(b"XYZ1", 0, &[0xff, 0xe0, 0x41]);
        let mut escaped = Vec::new();
        for &byte in &frames {
            escaped.push(byte);
            if byte == 0xff {
                escaped.push(0);
            }
        }
        let data = tag(3, UNSYNCHRONISED, &[escaped], 8);
        let parsed = Tag::parse(&data).unwrap();
        assert_eq!(parsed.frames[0].body, [0xff, 0xe0, 0x41]);
    }

    #[test]
    fn extended_headers_are_dropped() {
        let v23 = [0, 0, 0, 6, 0, 0, 0, 0, 0, 0].to_vec();
        let parsed = Tag::parse(&tag(
            3,
            EXTENDED_HEADER,
            &[v23, frame_v23(b"TIT2", 0, &latin1("Song"))],
            8,
        ))
        .unwrap();
        assert_eq!(ids(&parsed), ["TIT2"]);

        let v24 = [0, 0, 0, 6, 1, 0].to_vec();
        let parsed = Tag::parse(&tag(
            4,
            EXTENDED_HEADER,
            &[v24, frame_v24(b"TIT2", 0, &latin1("Song"))],
            8,
        ))
        .unwrap();
        assert_eq!(ids(&parsed), ["TIT2"]);
    }

    #[test]
    fn itunes_style_v24_sizes_are_understood() {
        let body = vec![0x41; 300];
        let data = tag(4, 0, &[frame_v23(b"XYZ1", 0, &body)], 8);
        assert_eq!(Tag::parse(&data).unwrap().frames[0].body, body);
    }

    #[test]
    fn a_v24_flagged_frame_is_read_through_its_flags() {
        // A group byte, then a data length, then the text.
        let mut body = vec![7, 0, 0, 0, 40];
        let text = latin1("REPLAYGAIN_TRACK_GAIN\0-1.00 dB\u{0}");
        body.extend_from_slice(&text);
        let flags = GROUPED | HAS_DATA_LENGTH | FRAME_UNSYNCHRONISED;
        let parsed = parse(4, &[frame_v24(b"TXXX", flags, &body)]);
        assert_eq!(parsed.user_text("REPLAYGAIN_TRACK_GAIN"), "-1.00 dB");
    }

    #[test]
    fn a_tag_level_v24_flag_moves_onto_each_frame() {
        let parsed = Tag::parse(&tag(
            4,
            UNSYNCHRONISED,
            &[frame_v24(b"XYZ1", 0, &[0xff, 0, 0xe0])],
            8,
        ))
        .unwrap();
        assert_eq!(parsed.frames[0].flags, FRAME_UNSYNCHRONISED);
        assert_eq!(parsed.frames[0].content().unwrap().as_ref(), [0xff, 0xe0]);
    }

    #[test]
    fn what_cant_be_carried_over_is_refused() {
        for (name, data) in [
            ("v2.5", tag(5, 0, &[], 8)),
            ("compressed v2.2", tag(2, EXTENDED_HEADER, &[], 8)),
            (
                "unknown v2.2 frame",
                tag(2, 0, &[frame_v22(b"CRM", b"x")], 8),
            ),
            (
                "v2.2 link to a three-letter frame",
                tag(2, 0, &[frame_v22(b"LNK", b"x")], 8),
            ),
            (
                "compressed v2.3 frame",
                tag(3, 0, &[frame_v23(b"TIT2", 0x0080, &[0; 12])], 8),
            ),
            (
                "encrypted v2.3 frame",
                tag(3, 0, &[frame_v23(b"TIT2", 0x0040, &[0; 12])], 8),
            ),
            (
                "v2.3 chapters",
                tag(3, 0, &[frame_v23(b"CHAP", 0, &[0; 20])], 8),
            ),
            ("frame past the end", {
                let mut frame = frame_v24(b"TIT2", 0, &latin1("Song"));
                frame[7] = 100;
                tag(4, 0, &[frame], 0)
            }),
            ("bad frame ID", tag(4, 0, &[frame_v24(b"ti t", 0, b"x")], 8)),
            ("junk in the padding", {
                let mut data = tag(4, 0, &[frame_v24(b"TIT2", 0, &latin1("Song"))], 8);
                let last = data.len() - 1;
                data[last] = 1;
                data
            }),
        ] {
            assert!(Tag::parse(&data).is_err(), "{name}");
        }
    }

    #[test]
    fn stored_tags_are_read_in_any_encoding_and_case() {
        let parsed = parse(
            4,
            &[
                frame_v24(b"TXXX", 0, &txxx("REPLAYGAIN_TRACK_GAIN", "-1.00 dB\0")),
                frame_v24(b"TXXX", 0, &utf16(&["replaygain_track_peak", "0.500000"])),
                frame_v24(b"TXXX", 0, &txxx("MusicBrainz Album Id", "abc")),
            ],
        );
        assert_eq!(
            parsed.stored(),
            [
                Stored {
                    key: "REPLAYGAIN_TRACK_GAIN".to_string(),
                    value: "-1.00 dB".to_string()
                },
                Stored {
                    key: "replaygain_track_peak".to_string(),
                    value: "0.500000".to_string()
                },
            ]
        );
    }

    fn change(name: &'static str, new: Option<&str>) -> Change {
        Change {
            name,
            old: None,
            new: new.map(str::to_string),
        }
    }

    fn body_of(frame: &Frame) -> String {
        String::from_utf8_lossy(&frame.body).into_owned()
    }

    #[test]
    fn new_gain_frames_follow_the_spec_and_go_last() {
        let parsed = parse(4, &[frame_v24(b"APIC", 0, &[0; 200])]);
        let frames = parsed.edited(&[change("replaygain_track_gain", Some("-6.54 dB"))], false);
        assert_eq!(&frames[0].id, b"APIC");
        assert_eq!(&frames[1].id, b"TXXX");
        assert_eq!(
            frames[1].flags, 0x2000,
            "discard if the audio changes, in v2.4"
        );
        assert_eq!(body_of(&frames[1]), "\0REPLAYGAIN_TRACK_GAIN\0-6.54 dB");
    }

    #[test]
    fn a_same_length_change_stays_put_and_shifts_nothing() {
        let parsed = parse(
            4,
            &[
                frame_v24(b"TXXX", 0, &txxx("replaygain_track_gain", "-1.00 dB")),
                frame_v24(b"TXXX", 0, &txxx("REPLAYGAIN_ALBUM_GAIN", "-2.00 dB")),
                frame_v24(b"APIC", 0, &[0; 200]),
            ],
        );
        let frames = parsed.edited(&[change("replaygain_track_gain", Some("-3.00 dB"))], false);
        assert_eq!(frames.len(), 3);
        assert_eq!(body_of(&frames[0]), "\0REPLAYGAIN_TRACK_GAIN\0-3.00 dB");
        assert_eq!(frames[1], parsed.frames[1]);
        assert_eq!(&frames[2].id, b"APIC");
    }

    #[test]
    fn additions_dont_disturb_same_length_changes() {
        let parsed = parse(
            4,
            &[
                frame_v24(b"TXXX", 0, &txxx("REPLAYGAIN_TRACK_GAIN", "-1.00 dB")),
                frame_v24(b"APIC", 0, &[0; 200]),
            ],
        );
        let frames = parsed.edited(
            &[
                change("replaygain_album_peak", Some("0.500000")),
                change("replaygain_track_gain", Some("-3.00 dB")),
            ],
            false,
        );
        assert_eq!(frames.len(), 3);
        assert_eq!(body_of(&frames[0]), "\0REPLAYGAIN_TRACK_GAIN\0-3.00 dB");
        assert_eq!(&frames[1].id, b"APIC");
        assert_eq!(body_of(&frames[2]), "\0REPLAYGAIN_ALBUM_PEAK\x000.500000");
    }

    #[test]
    fn any_other_change_moves_every_gain_frame_to_the_end() {
        let parsed = parse(
            4,
            &[
                frame_v24(b"TXXX", 0, &txxx("REPLAYGAIN_TRACK_GAIN", "-1.00 dB")),
                frame_v24(b"TXXX", 0, &txxx("REPLAYGAIN_ALBUM_GAIN", "-2.00 dB")),
                frame_v24(b"TXXX", 0, &txxx("REPLAYGAIN_REFERENCE_LOUDNESS", "x")),
                frame_v24(b"TXXX", 0, &txxx("R128_TRACK_GAIN", "-100")),
                frame_v24(b"APIC", 0, &[0; 200]),
            ],
        );
        let frames = parsed.edited(
            &[
                change("replaygain_reference_loudness", None),
                change("replaygain_track_gain", Some("-10.00 dB")),
            ],
            false,
        );
        let bodies: Vec<_> = frames.iter().map(body_of).collect();
        assert_eq!(
            bodies[0], "\0R128_TRACK_GAIN\0-100",
            "not ours outside Opus"
        );
        assert_eq!(&frames[1].id, b"APIC");
        assert_eq!(bodies[2], "\0REPLAYGAIN_ALBUM_GAIN\0-2.00 dB");
        assert_eq!(bodies[3], "\0REPLAYGAIN_TRACK_GAIN\0-10.00 dB");
        assert_eq!(frames.len(), 4);
    }

    #[test]
    fn the_same_tag_twice_ends_up_as_one() {
        let parsed = parse(
            4,
            &[
                frame_v24(b"TXXX", 0, &txxx("REPLAYGAIN_TRACK_GAIN", "-1.00 dB")),
                frame_v24(b"TXXX", 0, &txxx("replaygain_track_gain", "-1.00 dB")),
            ],
        );
        let frames = parsed.edited(&[change("replaygain_track_gain", Some("-1.00 dB"))], false);
        assert_eq!(frames.len(), 1);
    }

    fn v1(comment: &[u8], track: u8, genre: u8) -> [u8; V1_LEN] {
        let mut data = [0; V1_LEN];
        data[..3].copy_from_slice(b"TAG");
        data[3..7].copy_from_slice(b"Song");
        data[33..39].copy_from_slice(b"Artist");
        data[63..68].copy_from_slice(b"Album");
        data[93..97].copy_from_slice(b"1999");
        data[97..97 + comment.len()].copy_from_slice(comment);
        data[126] = track;
        data[127] = genre;
        data
    }

    #[test]
    fn id3v1_fields_are_read_as_they_were_written() {
        let parsed = V1::parse(&v1(b"Ripped  ", 7, 18)).unwrap();
        assert_eq!(parsed.title, "Song");
        assert_eq!(parsed.artist, "Artist");
        assert_eq!(parsed.album, "Album");
        assert_eq!(parsed.year, "1999");
        assert_eq!(parsed.comment, "Ripped");
        assert_eq!(parsed.track, Some(7));
        assert_eq!(parsed.genre, Some(18));
    }

    #[test]
    fn a_full_comment_means_no_track_number() {
        let comment = [b'x'; 30];
        let parsed = V1::parse(&v1(&comment, b'x', 255)).unwrap();
        assert_eq!(parsed.comment, "x".repeat(30));
        assert_eq!(parsed.track, None);
        assert_eq!(parsed.genre, None, "255 means none");
    }

    #[test]
    fn audio_that_happens_to_start_with_tag_isnt_id3v1() {
        let mut data = v1(b"", 0, 255);
        assert!(V1::parse(&data).is_some());
        data[93..97].copy_from_slice(&[0xff, 0xfb, 0x90, 0x44]);
        assert_eq!(V1::parse(&data), None);
        data = v1(b"", 0, 255);
        data[..3].copy_from_slice(b"TAB");
        assert_eq!(V1::parse(&data), None);
    }

    #[test]
    fn a_ripper_filling_in_the_track_number_isnt_a_comment() {
        assert_eq!(V1::parse(&v1(b"Track 7", 7, 255)).unwrap().comment, "");
        assert_eq!(V1::parse(&v1(b"Track 12  ", 12, 255)).unwrap().comment, "");
        let real = V1::parse(&v1(b"Track 7 of the bootleg", 7, 255)).unwrap();
        assert_eq!(real.comment, "Track 7 of the bootleg");
    }

    #[test]
    fn genre_numbers_become_names_for_vorbis_comments() {
        let fields = V1::parse(&v1(b"", 0, 18)).unwrap().vorbis_fields();
        assert_eq!(fields[0], ("GENRE", "Techno".to_string()));
        assert_eq!(V1_GENRES[0], "Blues");
        assert_eq!(V1_GENRES[17], "Rock");
        assert_eq!(V1_GENRES[79], "Hard Rock");
        let none = V1::parse(&v1(b"", 0, 255)).unwrap().vorbis_fields();
        assert_eq!(none[0], ("GENRE", String::new()));
    }

    #[test]
    fn a_blank_year_is_still_a_tag() {
        let mut data = v1(b"", 0, 255);
        data[93..97].copy_from_slice(b"    ");
        assert_eq!(V1::parse(&data).unwrap().year, "");
    }

    #[test]
    fn id3v1_text_outside_ascii_stays_readable() {
        let mut tag = Tag::empty();
        let mut data = v1(b"", 0, 255);
        data[3..9].copy_from_slice(b"Bj\xf6rk\0");
        tag.absorb(&V1::parse(&data).unwrap());
        assert_eq!(tag.text(b"TIT2"), "Björk");
    }

    #[test]
    fn what_only_id3v1_holds_moves_into_the_tag() {
        let mut tag = Tag::empty();
        tag.absorb(&V1::parse(&v1(b"Ripped", 7, 18)).unwrap());
        assert_eq!(
            ids(&tag),
            ["TIT2", "TPE1", "TALB", "TDRC", "TRCK", "TCON", "COMM"]
        );
        assert_eq!(tag.text(b"TIT2"), "Song");
        assert_eq!(tag.text(b"TDRC"), "1999");
        assert_eq!(tag.text(b"TRCK"), "7");
        assert_eq!(tag.text(b"TCON"), "18");
        assert_eq!(tag.frames[6].words().as_deref(), Some("Ripped"));
        assert_eq!(&tag.frames[6].body[..4], b"\0eng");
    }

    #[test]
    fn the_v2_tag_wins_over_id3v1() {
        let mut tag = parse(
            3,
            &[
                frame_v23(b"TIT2", 0, &latin1("Song, in Full")),
                frame_v23(b"TYER", 0, &latin1("unknown")),
                frame_v23(b"TRCK", 0, &latin1("7/12")),
            ],
        );
        tag.absorb(&V1::parse(&v1(b"", 7, 255)).unwrap());
        assert_eq!(tag.text(b"TIT2"), "Song, in Full");
        assert_eq!(tag.text(b"TRCK"), "7/12");
        assert_eq!(ids(&tag), ["TIT2", "TYER", "TRCK", "TPE1", "TALB"]);
    }

    #[test]
    fn a_comment_the_tag_already_holds_isnt_copied() {
        let mut comm = latin1("eng");
        comm.extend_from_slice(b"\0www.example.com/a/long/address/here");
        let mut tag = parse(4, &[frame_v24(b"COMM", 0, &comm)]);
        // ID3v1 cut it off at 28 characters.
        tag.absorb(&V1::parse(&v1(b"www.example.com/a/long/addre", 7, 255)).unwrap());
        assert_eq!(ids(&tag).iter().filter(|id| *id == "COMM").count(), 1);

        tag.absorb(&V1::parse(&v1(b"Something else", 0, 255)).unwrap());
        assert_eq!(ids(&tag).iter().filter(|id| *id == "COMM").count(), 2);
    }

    fn field(id: &str, value: &str) -> Vec<u8> {
        format!("{id}{:05}{value}", value.len()).into_bytes()
    }

    #[test]
    fn lyrics3_fields_are_read_by_their_own_lengths() {
        let fields = [
            field("IND", "10"),
            field("LYR", "First line\r\nSecond line\r\n"),
            field("INF", "Typed in by hand"),
            field("AUT", "A Writer"),
            field("ETT", "A Long Title"),
            field("EAR", "An Artist"),
            field("EAL", "An Album"),
            field("IMG", "cover.jpg||||"),
            field("CRC", "6B0F3A2C"),
        ]
        .concat();
        assert_eq!(
            OldBlock::from_lyrics3(&fields),
            OldBlock {
                name: "Lyrics3",
                lyrics: "First line\nSecond line".to_string(),
                information: "Typed in by hand".to_string(),
                author: "A Writer".to_string(),
                title: "A Long Title".to_string(),
                artist: "An Artist".to_string(),
                album: "An Album".to_string(),
            }
        );
    }

    #[test]
    fn a_wrong_length_doesnt_lose_what_comes_after_it() {
        let fields = [
            field("ETT", "A Long Title"),
            b"LYR00002These are the words".to_vec(), // far too short
            field("EAL", "An Album"),
        ]
        .concat();
        let block = OldBlock::from_lyrics3(&fields);
        assert_eq!(block.title, "A Long Title");
        assert_eq!(block.lyrics, "These are the words");
        assert_eq!(block.album, "An Album");
    }

    #[test]
    fn a_length_past_the_end_runs_to_the_end() {
        let fields = [field("ETT", "Title"), b"LYR99999The last words".to_vec()].concat();
        assert_eq!(OldBlock::from_lyrics3(&fields).lyrics, "The last words");
    }

    #[test]
    fn a_length_that_isnt_a_number_is_skipped_over() {
        let fields = [
            field("ETT", "Title"),
            b"LYR9x999words".to_vec(),
            field("EAL", "An Album"),
        ]
        .concat();
        let block = OldBlock::from_lyrics3(&fields);
        assert_eq!(block.album, "An Album");
    }

    #[test]
    fn damage_at_the_start_doesnt_hide_the_rest() {
        let fields = [b"\xff\x00junk".to_vec(), field("EAL", "An Album")].concat();
        assert_eq!(OldBlock::from_lyrics3(&fields).album, "An Album");
    }

    #[test]
    fn bytes_that_arent_text_are_garbage() {
        let fields = [
            b"LYR00006\x01\x02\x03\x04\x05\x06".to_vec(),
            field("EAL", "An Album"),
        ]
        .concat();
        let block = OldBlock::from_lyrics3(&fields);
        assert_eq!(block.lyrics, "");
        assert_eq!(block.album, "An Album");
    }

    fn musicmatch(names: [&str; 3], filler: &[u8]) -> Vec<u8> {
        let mut block = vec![0; MUSICMATCH_TEXT_START];
        for name in names {
            block.extend_from_slice(&(name.len() as u16).to_le_bytes());
            block.extend_from_slice(name.as_bytes());
        }
        block.extend_from_slice(filler);
        block
    }

    #[test]
    fn musicmatch_names_are_read_and_nothing_else() {
        let block =
            OldBlock::from_musicmatch(&musicmatch(["Track 5", "An Album", "Someone"], b"x"));
        assert_eq!(block.name, "MusicMatch");
        assert_eq!(block.title, "Track 5");
        assert_eq!(block.album, "An Album");
        assert_eq!(block.artist, "Someone");
    }

    #[test]
    fn a_cut_short_musicmatch_block_is_read_as_far_as_it_goes() {
        let mut data = musicmatch(["Track 5", "An Album", "Someone"], b"");
        data.truncate(data.len() - 4);
        let block = OldBlock::from_musicmatch(&data);
        assert_eq!(block.album, "An Album");
        assert_eq!(block.artist, "");
    }

    /// (language, encoding, a few lines of old public-domain verse)
    const LANGUAGES: [(&str, &Encoding, &str); 15] = [
        (
            "Japanese",
            SHIFT_JIS,
            "さくら さくら 野山も里も 見わたすかぎり かすみか雲か 朝日ににおう さくら さくら 花ざかり",
        ),
        (
            "Japanese",
            EUC_JP,
            "さくら さくら やよいの空は 見わたすかぎり かすみか雲か 匂いぞ出ずる いざや いざや 見にゆかん",
        ),
        (
            "Chinese",
            GBK,
            "床前明月光 疑是地上霜 举头望明月 低头思故乡 春眠不觉晓 处处闻啼鸟 夜来风雨声 花落知多少",
        ),
        (
            "Chinese",
            BIG5,
            "床前明月光 疑是地上霜 舉頭望明月 低頭思故鄉 春眠不覺曉 處處聞啼鳥 夜來風雨聲 花落知多少",
        ),
        (
            "Korean",
            EUC_KR,
            "아리랑 아리랑 아라리요 아리랑 고개로 넘어간다 나를 버리고 가시는 님은 십리도 못가서 발병난다",
        ),
        (
            "Russian",
            WINDOWS_1251,
            "Выхожу один я на дорогу Сквозь туман кремнистый путь блестит Ночь тиха пустыня внемлет богу И звезда с звездою говорит",
        ),
        (
            "Russian",
            KOI8_R,
            "Выхожу один я на дорогу Сквозь туман кремнистый путь блестит Ночь тиха пустыня внемлет богу И звезда с звездою говорит",
        ),
        (
            "Greek",
            WINDOWS_1253,
            "Σε γνωρίζω από την κόψη του σπαθιού την τρομερή σε γνωρίζω από την όψη που με βια μετράει τη γη",
        ),
        (
            "Hebrew",
            WINDOWS_1255,
            "כל עוד בלבב פנימה נפש יהודי הומיה ולפאתי מזרח קדימה עין לציון צופיה",
        ),
        (
            "Arabic",
            WINDOWS_1256,
            "قفا نبك من ذكرى حبيب ومنزل بسقط اللوى بين الدخول فحومل فتوضح فالمقراة لم يعف رسمها",
        ),
        (
            "Thai",
            WINDOWS_874,
            "ประเทศไทยรวมเลือดเนื้อชาติเชื้อไทย เป็นประชารัฐ ไผทของไทยทุกส่วน อยู่ดำรงคงไว้ได้ทั้งมวล",
        ),
        (
            "Turkish",
            WINDOWS_1254,
            "Korkma sönmez bu şafaklarda yüzen al sancak sönmeden yurdumun üstünde tüten en son ocak",
        ),
        (
            "Polish",
            WINDOWS_1250,
            "Jeszcze Polska nie zginęła kiedy my żyjemy co nam obca przemoc wzięła szablą odbierzemy",
        ),
        (
            "French",
            WINDOWS_1252,
            "Allons enfants de la Patrie le jour de gloire est arrivé contre nous de la tyrannie l’étendard sanglant est levé",
        ),
        (
            "German",
            WINDOWS_1252,
            "Über allen Gipfeln ist Ruh in allen Wipfeln spürest du kaum einen Hauch die Vögelein schweigen im Walde",
        ),
    ];

    #[test]
    fn lyrics_in_old_encodings_come_out_right() {
        for (language, encoding, text) in LANGUAGES {
            let (bytes, _, lossy) = encoding.encode(text);
            assert!(
                !lossy,
                "{language}: the sample doesn't fit {}",
                encoding.name()
            );
            let block = OldBlock::from_lyrics3_v1(&bytes);
            assert_eq!(block.lyrics, text, "{language} in {}", encoding.name());
        }
    }

    #[test]
    fn utf8_lyrics_are_recognised() {
        for (language, _, text) in LANGUAGES {
            let block = OldBlock::from_lyrics3_v1(text.as_bytes());
            assert_eq!(block.lyrics, text, "{language}");
        }
    }

    #[test]
    fn plain_english_with_curly_quotes_stays_right() {
        let (bytes, _, _) = WINDOWS_1252.encode("Don’t stop – “believing” in the song");
        let block = OldBlock::from_lyrics3_v1(&bytes);
        assert_eq!(block.lyrics, "Don’t stop – “believing” in the song");
    }

    #[test]
    fn lyrics_and_their_details_move_into_the_tag() {
        let mut tag = Tag::empty();
        tag.absorb_block(&OldBlock::from_lyrics3(
            &[
                field("LYR", "Some words"),
                field("INF", "Typed in by hand"),
                field("AUT", "A Writer"),
            ]
            .concat(),
        ));
        assert_eq!(ids(&tag), ["TEXT", "USLT", "COMM"]);
        assert_eq!(tag.text(b"TEXT"), "A Writer");
        assert_eq!(tag.frames[1].body, b"\0XXXLyrics3\0Some words");
        assert_eq!(tag.frames[1].words().as_deref(), Some("Some words"));
        assert_eq!(tag.frames[2].words().as_deref(), Some("Typed in by hand"));
    }

    #[test]
    fn the_tag_wins_over_lyrics3_names() {
        let mut tag = parse(4, &[frame_v24(b"TIT2", 0, &latin1("Song"))]);
        let fields = [field("ETT", "SONG_Original Mix"), field("EAR", "Someone")].concat();
        tag.absorb_block(&OldBlock::from_lyrics3(&fields));
        assert_eq!(tag.text(b"TIT2"), "Song");
        assert_eq!(tag.text(b"TPE1"), "Someone");
    }

    #[test]
    fn lyrics_the_tag_already_holds_arent_copied() {
        let mut uslt = latin1("eng");
        uslt.extend_from_slice(b"\0First line\nSecond line\n");
        let mut tag = parse(4, &[frame_v24(b"USLT", 0, &uslt)]);
        tag.absorb_block(&OldBlock::from_lyrics3_v1(b"First line\r\nSecond  line"));
        assert_eq!(ids(&tag), ["USLT"]);
    }

    #[test]
    fn different_lyrics_get_their_own_frame_but_only_one() {
        let mut uslt = latin1("eng");
        uslt.extend_from_slice(b"\0Other words");
        let mut tag = parse(4, &[frame_v24(b"USLT", 0, &uslt)]);
        tag.absorb_block(&OldBlock::from_lyrics3_v1(b"These words"));
        assert_eq!(ids(&tag), ["USLT", "USLT"]);
        // ID3 allows one frame for each language and description.
        tag.absorb_block(&OldBlock::from_lyrics3_v1(b"Yet more words"));
        assert_eq!(ids(&tag), ["USLT", "USLT"]);
    }

    #[test]
    fn lyrics_outside_ascii_stay_readable() {
        let mut tag = Tag::empty();
        tag.absorb_block(&OldBlock::from_lyrics3_v1(b"Bj\xf6rk"));
        assert_eq!(tag.frames[0].words().as_deref(), Some("Björk"));
        assert_eq!(tag.frames[0].body[0], 3, "utf-8");
    }

    #[test]
    fn a_tag_too_big_for_id3_is_noticed() {
        let huge = Frame {
            id: *b"XYZ1",
            flags: 0,
            body: vec![0; MAX_TAG_LEN + 1],
        };
        assert_eq!(frames_len(&[huge]), None);
    }
}
