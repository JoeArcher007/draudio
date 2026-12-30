//! Monkey's Audio, WavPack and TAK: the formats besides FLAC and WAV that disc images come in,
//! mostly from downloads. FFmpeg is what decodes all three, so their headers are read here, to
//! know the audio's format and length before a sample is decoded, and FFmpeg's output is held to
//! them. Each reads its header as FFmpeg's demuxer does (`libavformat/ape.c`, `wvdec.c` and
//! `takdec.c`), which the files from FFmpeg's own samples and from the reference encoders bear out.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use super::pcm::{self, Format};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Codec {
    Ape,
    WavPack,
    Tak,
}

impl Codec {
    /// The codec a file's name says it holds, if it's one of these.
    pub fn of(path: &Path) -> Option<Codec> {
        let extension = path.extension()?.to_ascii_lowercase();
        match extension.to_str()? {
            "ape" => Some(Codec::Ape),
            "wv" => Some(Codec::WavPack),
            "tak" => Some(Codec::Tak),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Codec::Ape => "Monkey's Audio",
            Codec::WavPack => "WavPack",
            Codec::Tak => "TAK",
        }
    }

    /// FFmpeg's name for its decoder.
    pub fn decoder(self) -> &'static str {
        match self {
            Codec::Ape => "ape",
            Codec::WavPack => "wavpack",
            Codec::Tak => "tak",
        }
    }
}

/// What a header says of the audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header {
    pub format: Format,
    /// Its length in frames, if the header says.
    pub frames: Option<u64>,
}

/// Why a file's audio can't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused {
    pub why: String,
    pub kind: Refusal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The file can't be read at all.
    Unreadable,
    /// It's sound, but of a kind FFmpeg can't decode, or with samples that aren't whole numbers.
    Unsupported,
    /// It isn't what its name says, or its header is damaged.
    Damaged,
}

fn damaged(why: impl Into<String>) -> Refused {
    Refused {
        why: why.into(),
        kind: Refusal::Damaged,
    }
}

fn unsupported(why: impl Into<String>) -> Refused {
    Refused {
        why: why.into(),
        kind: Refusal::Unsupported,
    }
}

fn unreadable(error: io::Error) -> Refused {
    Refused {
        why: format!("it can't be read: {error}"),
        kind: Refusal::Unreadable,
    }
}

/// How much of a file is read to find its header: Monkey's Audio's and TAK's come first, and
/// WavPack's own reader looks this far for its first block.
const HEAD: u64 = 1 << 20;

fn read_at(file: &mut File, at: u64, len: u64) -> Result<Vec<u8>, Refused> {
    file.seek(SeekFrom::Start(at)).map_err(unreadable)?;
    let mut bytes = Vec::new();
    file.take(len).read_to_end(&mut bytes).map_err(unreadable)?;
    Ok(bytes)
}

/// Reads `path`'s header, or says why its audio can't be cut.
pub fn header(path: &Path, codec: Codec) -> Result<Header, Refused> {
    let mut file = File::open(path).map_err(unreadable)?;
    let start = pcm::after_id3(&mut file).map_err(unreadable)?;
    let header = match codec {
        Codec::Ape => ape(&read_at(&mut file, start, HEAD)?),
        Codec::Tak => tak(&read_at(&mut file, start, HEAD)?),
        Codec::WavPack => wavpack(&mut file, start),
    }?;
    if header.frames == Some(0) {
        return Err(damaged("it has no audio in it"));
    }
    Ok(header)
}

fn u16_at(bytes: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?))
}

fn u24_at(bytes: &[u8], at: usize) -> Option<u32> {
    let bytes = bytes.get(at..at + 3)?;
    Some(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]))
}

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn cut_short() -> Refused {
    damaged("its header is cut short")
}

/// The versions of Monkey's Audio FFmpeg decodes, as the header gives them: 3.80 to 3.99, which
/// every release since still writes.
const APE_VERSIONS: std::ops::RangeInclusive<u16> = 3800..=3990;
/// From 3.98 a descriptor comes first, saying where everything else is.
const APE_DESCRIPTOR: u16 = 3980;
const APE_8_BIT: u16 = 1;
const APE_24_BIT: u16 = 8;
/// The most channels Monkey's Audio writes (`APE_MAXIMUM_CHANNELS` in its SDK).
const APE_MOST_CHANNELS: u32 = 32;

fn ape(head: &[u8]) -> Result<Header, Refused> {
    match head.get(..4) {
        Some(b"MAC ") => {}
        Some(b"MACF") => return Err(unsupported("its samples are floating point")),
        _ => return Err(damaged("it isn't a Monkey's Audio file inside")),
    }
    let version = u16_at(head, 4).ok_or_else(cut_short)?;
    if !APE_VERSIONS.contains(&version) {
        return Err(unsupported(format!(
            "it's from version {}.{:02} of Monkey's Audio, which FFmpeg can't decode",
            version / 1000,
            version % 1000 / 10
        )));
    }
    let short = |value: Option<u32>| value.ok_or_else(cut_short);
    let (blocks_per_frame, final_blocks, total_frames, bits, channels, rate);
    if version >= APE_DESCRIPTOR {
        let at = short(u32_at(head, 8))? as usize;
        let field16 = |offset| short(u16_at(head, at + offset).map(u32::from));
        let field32 = |offset| short(u32_at(head, at + offset));
        blocks_per_frame = field32(4)?;
        final_blocks = field32(8)?;
        total_frames = field32(12)?;
        bits = field16(16)?;
        channels = field16(18)?;
        rate = field32(20)?;
    } else {
        let compression = short(u16_at(head, 6).map(u32::from))?;
        let flags = short(u16_at(head, 8).map(u32::from))? as u16;
        channels = short(u16_at(head, 10).map(u32::from))?;
        rate = short(u32_at(head, 12))?;
        total_frames = short(u32_at(head, 24))?;
        final_blocks = short(u32_at(head, 28))?;
        bits = if flags & APE_8_BIT != 0 {
            8
        } else if flags & APE_24_BIT != 0 {
            24
        } else {
            16
        };
        blocks_per_frame = if version >= 3950 {
            73_728 * 4
        } else if version >= 3900 || compression >= 4000 {
            73_728
        } else {
            9216
        };
    }
    // Nothing Monkey's Audio writes, which has no checksum over its header: most likely the header
    // was read from the wrong place, because the descriptor's length is damaged.
    if !(1..=APE_MOST_CHANNELS).contains(&channels) || !matches!(bits, 8 | 16 | 24 | 32) {
        return Err(damaged(format!(
            "its header gives it {channels} channels of {bits}-bit samples"
        )));
    }
    // What FFmpeg's decoder takes (`libavcodec/apedec.c`), though Monkey's Audio itself now writes
    // more channels and 32-bit samples. Those decode as nothing but an error, and aren't damage.
    if channels > 2 {
        return Err(unsupported(format!(
            "it has {channels} channels, and FFmpeg decodes Monkey's Audio in mono or stereo only"
        )));
    }
    if bits == 32 {
        return Err(unsupported(
            "its samples are 32-bit, which FFmpeg can't decode in Monkey's Audio",
        ));
    }
    let frames = match total_frames {
        0 => 0,
        frames => u64::from(frames - 1) * u64::from(blocks_per_frame) + u64::from(final_blocks),
    };
    Ok(Header {
        format: Format {
            rate,
            channels,
            bits,
        },
        frames: Some(frames),
    })
}

/// TAK's metadata: a STREAMINFO block comes first, ending in a CRC-24 of the rest.
const TAK_END: u8 = 0;
const TAK_STREAMINFO: u8 = 1;
/// The kinds of TAK FFmpeg decodes: stereo or mono, and more channels. TAK 1.0 wrote another.
const TAK_CODECS: [u128; 2] = [2, 4];

/// OpenPGP's CRC-24, which TAK's metadata blocks end in, low byte first.
fn crc24(bytes: &[u8]) -> u32 {
    let mut crc = 0xB7_04CEu32;
    for &byte in bytes {
        crc ^= u32::from(byte) << 16;
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x100_0000 != 0 {
                crc ^= 0x186_4CFB;
            }
        }
    }
    crc & 0xFF_FFFF
}

fn tak(head: &[u8]) -> Result<Header, Refused> {
    if head.get(..4) != Some(b"tBaK") {
        return Err(damaged("it isn't a TAK file inside"));
    }
    let mut at = 4;
    loop {
        let kind = head.get(at).ok_or_else(cut_short)? & 0x7f;
        let len = u24_at(head, at + 1).ok_or_else(cut_short)? as usize;
        let block = head.get(at + 4..at + 4 + len).ok_or_else(cut_short)?;
        match kind {
            TAK_END => return Err(damaged("it has no STREAMINFO")),
            TAK_STREAMINFO => return tak_streaminfo(block),
            _ => at += 4 + len,
        }
    }
}

fn tak_streaminfo(block: &[u8]) -> Result<Header, Refused> {
    let (body, crc) = block.split_at(block.len().saturating_sub(3));
    if body.len() < 10 {
        return Err(damaged("its STREAMINFO is too short"));
    }
    if u24_at(crc, 0) != Some(crc24(body)) {
        return Err(damaged("its STREAMINFO is damaged"));
    }
    // Ten bytes of fields, read a bit at a time from the low end of each byte.
    let mut bytes = [0u8; 16];
    bytes[..10].copy_from_slice(&body[..10]);
    let bits = u128::from_le_bytes(bytes);
    let field = |from: u32, len: u32| (bits >> from) & ((1 << len) - 1);
    let codec = field(0, 6);
    if !TAK_CODECS.contains(&codec) {
        return Err(unsupported(format!(
            "it's an early kind of TAK, codec {codec}, which FFmpeg can't decode"
        )));
    }
    let bits = field(70, 5) as u32 + 8;
    // All FFmpeg's decoder takes (`libavcodec/takdec.c`), and all TAK writes.
    if !matches!(bits, 8 | 16 | 24) {
        return Err(unsupported(format!(
            "its samples are {bits}-bit, which FFmpeg can't decode in TAK"
        )));
    }
    Ok(Header {
        format: Format {
            rate: field(52, 18) as u32 + 6000,
            channels: field(75, 4) as u32 + 1,
            bits,
        },
        frames: Some(field(14, 35) as u64),
    })
}

const WV_HEADER: usize = 32;
const WV_VERSIONS: std::ops::RangeInclusive<u16> = 0x402..=0x410;
const WV_MONO: u32 = 1 << 2;
const WV_HYBRID: u32 = 1 << 3;
const WV_FLOAT: u32 = 1 << 7;
const WV_FINAL: u32 = 1 << 12;
const WV_FALSE_STEREO: u32 = 1 << 30;
const WV_DSD: u32 = 1 << 31;
const WV_RATES: [u32; 15] = [
    6000, 8000, 9600, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000,
    192000,
];
/// A sub-block of a block's metadata: its id, with a flag for a length too large for one byte and
/// one for a length one byte short of whole words.
const WV_LARGE: u8 = 0x80;
const WV_ODD: u8 = 0x40;
const WV_ID: u8 = 0x3f;
const WV_SAMPLE_RATE: u8 = 0x27;
const WV_UNKNOWN_TOTAL: u32 = u32::MAX;
/// A sanity limit on blocks in one set: one for each channel or pair of them.
const WV_MOST_BLOCKS: usize = 64;

/// A WavPack block's header, if `bytes` starts with one.
struct WvBlock {
    len: u64,
    total: Option<u64>,
    samples: u32,
    flags: u32,
}

fn wv_block(bytes: &[u8]) -> Option<WvBlock> {
    if bytes.get(..4)? != b"wvpk" || !WV_VERSIONS.contains(&u16_at(bytes, 8)?) {
        return None;
    }
    let size = u32_at(bytes, 4)?;
    if (size as usize) < WV_HEADER - 8 {
        return None;
    }
    let total = u32_at(bytes, 12)?;
    Some(WvBlock {
        len: 8 + u64::from(size),
        total: (total != WV_UNKNOWN_TOTAL).then(|| u64::from(bytes[11]) << 32 | u64::from(total)),
        samples: u32_at(bytes, 20)?,
        flags: u32_at(bytes, 24)?,
    })
}

/// A sample rate WavPack's flags have no number for, from a sub-block of the block's metadata.
fn wv_rate(block: &[u8]) -> Option<u32> {
    let mut at = WV_HEADER;
    while at + 2 <= block.len() {
        let id = block[at];
        let (words, data) = if id & WV_LARGE != 0 {
            (u24_at(block, at + 1)? as usize, at + 4)
        } else {
            (usize::from(block[at + 1]), at + 2)
        };
        let len = words * 2 - usize::from(id & WV_ODD != 0 && words > 0);
        if id & WV_ID == WV_SAMPLE_RATE && len >= 3 {
            return u24_at(block, data);
        }
        at = data + words * 2;
    }
    None
}

fn wavpack(file: &mut File, start: u64) -> Result<Header, Refused> {
    let head = read_at(file, start, HEAD)?;
    // The first block with audio in it: one of metadata alone can come before.
    let first = (0..head.len())
        .find(|&at| wv_block(&head[at..]).is_some_and(|block| block.samples > 0))
        .ok_or_else(|| damaged("it isn't a WavPack file inside"))?;
    let mut at = start + first as u64;
    let block = wv_block(&head[first..]).expect("found above");
    let flags = block.flags;
    if flags & WV_DSD != 0 {
        return Err(unsupported(
            "it holds DSD audio, not samples that can be cut",
        ));
    }
    if flags & WV_HYBRID != 0 {
        return Err(unsupported(
            "it's lossy, in WavPack's hybrid mode, whose correction file FFmpeg can't read",
        ));
    }
    if flags & WV_FLOAT != 0 {
        return Err(unsupported("its samples are floating point"));
    }
    let rate = match WV_RATES.get((flags >> 23 & 0xf) as usize) {
        Some(&rate) => rate,
        None => wv_rate(&read_at(file, at, block.len)?)
            .ok_or_else(|| damaged("it doesn't say its sample rate"))?,
    };
    // A block holds one channel or two, and a set of them from the first to the one marked final
    // holds every channel.
    let mut channels = 0;
    let mut set = block;
    for _ in 0..WV_MOST_BLOCKS {
        channels += if set.flags & WV_MONO != 0 && set.flags & WV_FALSE_STEREO == 0 {
            1
        } else {
            2
        };
        if set.flags & WV_FINAL != 0 {
            return Ok(Header {
                format: Format {
                    rate,
                    channels,
                    bits: 8 * ((flags & 3) + 1),
                },
                frames: set.total,
            });
        }
        at += set.len;
        set = wv_block(&read_at(file, at, WV_HEADER as u64)?)
            .ok_or_else(|| damaged("its first block of channels is cut short"))?;
    }
    Err(damaged("its first block of channels never ends"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tak_crc_is_openpgp_crc24() {
        // The STREAMINFO of FFmpeg's sample luckynight-partial.tak, and the CRC it ends in.
        let body = [0x02, 0x8d, 0x21, 0x99, 0x01, 0x00, 0x40, 0x4d, 0x09, 0x0a];
        assert_eq!(crc24(&body), 0xb8_59cd);
        assert_eq!(crc24(b"123456789"), 0x21_cf02);
    }

    #[test]
    fn reads_tak_streaminfo() {
        let mut file = b"tBaK\x01\x0d\x00\x00".to_vec();
        file.extend([0x02, 0x8d, 0x21, 0x99, 0x01, 0x00, 0x40, 0x4d, 0x09, 0x0a]);
        file.extend([0xcd, 0x59, 0xb8, 0x00, 0x00, 0x00, 0x00]);
        let header = tak(&file).unwrap();
        assert_eq!(header.format, pcm::CD);
        assert_eq!(header.frames, Some(418_950));
        // TAK 1.0's codec, from FFmpeg's sample lostchord-tak_1_0.tak, mono.
        let mut old = b"tBaK\x01\x0d\x00\x00".to_vec();
        old.extend([0x80, 0x04, 0x80, 0x52, 0x15, 0x00, 0x40, 0x4d, 0x09, 0x02]);
        old.extend([0xdd, 0x10, 0xf0]);
        let refused = tak(&old).unwrap_err();
        assert!(refused.why.contains("codec 0"), "{}", refused.why);
        assert_eq!(refused.kind, Refusal::Unsupported);
        // A changed bit is caught by the CRC.
        file[12] ^= 1;
        assert_eq!(
            tak(&file).unwrap_err(),
            damaged("its STREAMINFO is damaged")
        );
    }

    fn ape_new(version: u16, bits: u16, total_frames: u32, final_blocks: u32) -> Vec<u8> {
        let mut file = b"MAC ".to_vec();
        file.extend(version.to_le_bytes());
        file.extend([0, 0]);
        file.extend(52u32.to_le_bytes());
        file.resize(52, 0);
        file.extend(2000u16.to_le_bytes());
        file.extend(0u16.to_le_bytes());
        file.extend(73_728u32.to_le_bytes());
        file.extend(final_blocks.to_le_bytes());
        file.extend(total_frames.to_le_bytes());
        file.extend(bits.to_le_bytes());
        file.extend(2u16.to_le_bytes());
        file.extend(44_100u32.to_le_bytes());
        file
    }

    #[test]
    fn reads_monkeys_audio_from_398_on() {
        // As luckynight.ape, from FFmpeg's samples, says.
        let header = ape(&ape_new(3990, 16, 37, 12_960)).unwrap();
        assert_eq!(header.format, pcm::CD);
        assert_eq!(header.frames, Some(2_667_168));
        let header = ape(&ape_new(3990, 24, 1, 5)).unwrap();
        assert_eq!(header.format.bits, 24);
        assert_eq!(header.frames, Some(5));
        assert!(
            ape(&ape_new(4100, 16, 1, 5))
                .unwrap_err()
                .why
                .contains("4.10")
        );
        assert!(ape(&ape_new(3990, 16, 37, 12_960)[..60]).is_err());
    }

    #[test]
    fn monkeys_audio_ffmpeg_cant_decode_is_left_alone_not_damaged() {
        // As `mac` 10 writes a 5.1 or a 32-bit WAV: FFmpeg's decoder says only mono and stereo,
        // and has no 32-bit.
        let mut six = ape_new(3990, 16, 37, 12_960);
        six[52 + 18..52 + 20].copy_from_slice(&6u16.to_le_bytes());
        let refused = ape(&six).unwrap_err();
        assert_eq!(refused.kind, Refusal::Unsupported);
        assert!(refused.why.contains("6 channels"), "{}", refused.why);
        let refused = ape(&ape_new(3990, 32, 37, 12_960)).unwrap_err();
        assert_eq!(refused.kind, Refusal::Unsupported);
        assert!(refused.why.contains("32-bit"), "{}", refused.why);
        // A header no encoder writes is damage: as when the descriptor's length is spoilt, and
        // the header is read from the wrong place.
        for channels in [0u16, 33, 3480] {
            let mut wrong = ape_new(3990, 16, 37, 12_960);
            wrong[52 + 18..52 + 20].copy_from_slice(&channels.to_le_bytes());
            assert_eq!(
                ape(&wrong).unwrap_err().kind,
                Refusal::Damaged,
                "{channels}"
            );
        }
        for bits in [12, 56_863] {
            let refused = ape(&ape_new(3990, bits, 37, 12_960)).unwrap_err();
            assert_eq!(refused.kind, Refusal::Damaged, "{bits}");
        }
    }

    #[test]
    fn reads_monkeys_audio_before_398() {
        let old = |version: u16, compression: u16, flags: u16| {
            let mut file = b"MAC ".to_vec();
            file.extend(version.to_le_bytes());
            file.extend(compression.to_le_bytes());
            file.extend(flags.to_le_bytes());
            file.extend(2u16.to_le_bytes());
            file.extend(44_100u32.to_le_bytes());
            file.extend(44u32.to_le_bytes());
            file.extend(0u32.to_le_bytes());
            file.extend(3u32.to_le_bytes());
            file.extend(100u32.to_le_bytes());
            file
        };
        // 3.97, the most common of them: frames of 4 × 73,728 blocks.
        let header = ape(&old(3970, 2000, 0)).unwrap();
        assert_eq!(header.format, pcm::CD);
        assert_eq!(header.frames, Some(2 * 294_912 + 100));
        assert_eq!(
            ape(&old(3930, 2000, 0)).unwrap().frames,
            Some(2 * 73_728 + 100)
        );
        assert_eq!(
            ape(&old(3810, 4000, 0)).unwrap().frames,
            Some(2 * 73_728 + 100)
        );
        assert_eq!(
            ape(&old(3810, 2000, 0)).unwrap().frames,
            Some(2 * 9216 + 100)
        );
        assert_eq!(ape(&old(3970, 2000, APE_24_BIT)).unwrap().format.bits, 24);
        assert_eq!(ape(&old(3970, 2000, APE_8_BIT)).unwrap().format.bits, 8);
        assert!(ape(&old(3700, 2000, 0)).unwrap_err().why.contains("3.70"));
        assert!(ape(b"MACF").unwrap_err().why.contains("floating point"));
        assert!(ape(b"fLaC").is_err());
    }

    fn wv(flags: u32, total: u32, samples: u32, body: &[u8]) -> Vec<u8> {
        let mut block = b"wvpk".to_vec();
        block.extend((24 + body.len() as u32).to_le_bytes());
        block.extend(0x410u16.to_le_bytes());
        block.extend([0, 0]);
        block.extend(total.to_le_bytes());
        block.extend(0u32.to_le_bytes());
        block.extend(samples.to_le_bytes());
        block.extend(flags.to_le_bytes());
        block.extend(0u32.to_le_bytes());
        block.extend(body);
        block
    }

    fn wv_header(bytes: &[u8]) -> Result<Header, Refused> {
        let path = std::env::temp_dir().join(format!(
            "draudio-packed-{}-{}.wv",
            std::process::id(),
            bytes.len()
        ));
        std::fs::write(&path, bytes).unwrap();
        let header = header(&path, Codec::WavPack);
        std::fs::remove_file(&path).unwrap();
        header
    }

    #[test]
    fn reads_wavpack() {
        const CD_STEREO: u32 = 1 | 9 << 23 | 1 << 11 | WV_FINAL;
        let header = wv_header(&wv(CD_STEREO, 1000, 500, &[0; 8])).unwrap();
        assert_eq!(header.format, pcm::CD);
        assert_eq!(header.frames, Some(1000));
        // Six channels in three blocks, after a block of metadata alone and some junk.
        let mut file = b"junk".to_vec();
        file.extend(wv(CD_STEREO, 1000, 0, &[]));
        file.extend(wv(1 | 9 << 23 | 1 << 11, 1000, 500, &[]));
        file.extend(wv(1 | 9 << 23 | WV_MONO, 1000, 500, &[]));
        file.extend(wv(1 | 9 << 23 | WV_MONO | WV_FALSE_STEREO, 1000, 500, &[]));
        file.extend(wv(1 | 9 << 23 | WV_MONO | WV_FINAL, 1000, 500, &[]));
        assert_eq!(wv_header(&file).unwrap().format.channels, 6);
        // A rate with no number of its own, from its sub-block: 0x27, 2 words, an odd one.
        let rate = [WV_SAMPLE_RATE | WV_ODD, 2, 0x80, 0xbb, 0x00, 0];
        let header = wv_header(&wv(2 | 15 << 23 | WV_FINAL, 7, 7, &rate)).unwrap();
        assert_eq!((header.format.rate, header.format.bits), (48_000, 24));
        assert!(
            wv_header(&wv(CD_STEREO, u32::MAX, 500, &[]))
                .unwrap()
                .frames
                .is_none()
        );
        let refused = |flags| wv_header(&wv(CD_STEREO | flags, 1000, 500, &[])).unwrap_err();
        assert!(refused(WV_HYBRID).why.contains("lossy"));
        assert!(refused(WV_FLOAT).why.contains("floating point"));
        assert!(refused(WV_DSD).why.contains("DSD"));
        assert_eq!(refused(WV_HYBRID).kind, Refusal::Unsupported);
        assert!(wv_header(b"no blocks here").is_err());
    }
}
