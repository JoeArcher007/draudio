//! MP3 and MP2. A frame header gives the frame's length, so the audio can be followed from end to
//! end. Nothing in a frame checks its bytes, but LAME and FFmpeg leave a CRC-16 of all the audio in
//! the header frame, so most files can still be compared with what their encoder wrote.

use std::ops::Range;

use super::{Depth, Problem, after_id3v2};

/// Frames in a row before something counts as audio, because `FF` bytes turn up by chance.
const RUN: usize = 3;
/// The largest volume edit to look for, in steps of 1.5 dB, which is 60 dB either way.
const LARGEST_EDIT: i16 = 40;

const BITRATES: [[u32; 15]; 5] = [
    [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ],
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ],
    [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ],
    [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ],
    [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160],
];
const SAMPLE_RATES: [[u32; 3]; 3] = [
    [44100, 48000, 32000], // MPEG-1
    [22050, 24000, 16000], // MPEG-2
    [11025, 12000, 8000],  // MPEG-2.5
];

/// What has to stay the same from frame to frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Kind {
    version: u8, // 1, 2 or 25
    layer: u8,
    sample_rate: u32,
}

impl Kind {
    fn samples_per_frame(self) -> u32 {
        match (self.layer, self.version) {
            (1, _) => 384,
            (2, _) | (3, 1) => 1152,
            _ => 576,
        }
    }

    fn seconds(self, frames: u64) -> f64 {
        frames as f64 * f64::from(self.samples_per_frame()) / f64::from(self.sample_rate)
    }
}

/// (length, kind) of the frame at `at`. Free-format frames don't say how long they are.
fn frame(data: &[u8], at: usize) -> Option<(usize, Kind)> {
    let &[0xff, second, third, _] = data.get(at..at + 4)? else {
        return None;
    };
    if second & 0xe0 != 0xe0 {
        return None;
    }
    let (version, rates) = match (second >> 3) & 3 {
        3 => (1, 0),
        2 => (2, 1),
        0 => (25, 2),
        _ => return None,
    };
    let layer = 4 - ((second >> 1) & 3);
    let (bitrate, rate) = (usize::from(third >> 4), usize::from((third >> 2) & 3));
    if layer == 4 || bitrate == 0 || bitrate == 15 || rate == 3 {
        return None;
    }
    let table = match (version, layer) {
        (1, layer) => usize::from(layer) - 1,
        (_, 1) => 3,
        _ => 4,
    };
    let sample_rate = SAMPLE_RATES[rates][rate];
    let bits = BITRATES[table][bitrate] * 1000;
    let padding = u32::from((third >> 1) & 1);
    let len = match (layer, version) {
        (1, _) => (12 * bits / sample_rate + padding) * 4,
        (2, _) | (3, 1) => 144 * bits / sample_rate + padding,
        _ => 72 * bits / sample_rate + padding,
    };
    let kind = Kind {
        version,
        layer,
        sample_rate,
    };
    Some((len as usize, kind))
}

/// The kind of audio at `at`, if `RUN` frames of it follow one another.
fn audio_at(data: &[u8], mut at: usize, wanted: Option<Kind>) -> Option<Kind> {
    let mut kind = wanted;
    for _ in 0..RUN {
        let (len, found) = frame(data, at)?;
        if *kind.get_or_insert(found) != found {
            return None;
        }
        at += len;
    }
    kind
}

fn next_audio(data: &[u8], from: usize, wanted: Option<Kind>) -> Option<(usize, Kind)> {
    let mut at = from;
    while let Some(offset) = data.get(at..)?.iter().position(|&byte| byte == 0xff) {
        at += offset;
        if let Some(kind) = audio_at(data, at, wanted) {
            return Some((at, kind));
        }
        at += 1;
    }
    None
}

/// Where the first frame's Xing or Info header is. It sits where the side information would be,
/// which depends on the MPEG version and on whether the frame is mono.
fn info_header(data: &[u8], first: usize, kind: Kind) -> Option<usize> {
    let mono = data.get(first + 3)? >> 6 == 3;
    let offset = match (kind.version, mono) {
        (1, false) => 36,
        (1, true) | (_, false) => 21,
        (_, true) => 13,
    };
    let at = first + offset;
    let marker = data.get(at..at + 4)?;
    (marker == b"Xing" || marker == b"Info").then_some(at)
}

fn word(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn declared_frames(data: &[u8], first: usize, kind: Kind) -> Option<u64> {
    let at = info_header(data, first, kind)?;
    (word(data, at + 4)? & 1 != 0).then(|| word(data, at + 8).map(u64::from))?
}

const fn crc_table() -> [u16; 256] {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = byte as u16;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & 1 != 0 {
                (crc >> 1) ^ 0xa001
            } else {
                crc >> 1
            };
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
}

static CRC16: [u16; 256] = crc_table();

fn crc16(bytes: &[u8]) -> u16 {
    bytes.iter().fold(0, |crc, &byte| {
        (crc >> 8) ^ CRC16[usize::from(crc as u8 ^ byte)]
    })
}

/// What the LAME tag after the Xing fields says about the audio: its length and CRC-16. The tag
/// has a CRC of its own, and only that shows there's a real tag there. Encoders that don't fill
/// the audio's CRC in leave it zero.
fn lame_tag(data: &[u8], first: usize, kind: Kind) -> Option<(usize, u16)> {
    let info = info_header(data, first, kind)?;
    let flags = word(data, info + 4)?;
    let tag = [(1, 4), (2, 4), (4, 100), (8, 4)]
        .iter()
        .filter(|(flag, _)| flags & flag != 0)
        .fold(info + 8, |at, (_, len)| at + len);
    let crc_at = |at: usize| Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?));
    let audio_crc = crc_at(tag + 32).filter(|&crc| crc != 0)?;
    (crc16(data.get(first..tag + 34)?) == crc_at(tag + 34)?)
        .then_some((word(data, tag + 28)? as usize, audio_crc))
}

/// Where `global_gain` is in every granule of `audio`, in bits from its start.
fn gain_fields(audio: &[u8], kind: Kind) -> Vec<usize> {
    let mut fields = Vec::new();
    let mut at = 0;
    while let Some((len, _)) = frame(audio, at) {
        let (protected, mono) = (audio[at + 1] & 1 == 0, audio[at + 3] >> 6 == 3);
        let channels = if mono { 1 } else { 2 };
        let (granules, before, block) = if kind.version == 1 {
            (2, 9 + if mono { 5 } else { 3 } + 4 * channels, 59)
        } else {
            (1, 8 + if mono { 1 } else { 2 }, 63)
        };
        let header = if protected { 48 } else { 32 };
        let first = at * 8 + header + before + 21;
        fields.extend((0..granules * channels).map(|index| first + index * block));
        at += len;
    }
    fields.retain(|bit| bit / 8 + 1 < audio.len());
    fields
}

fn gain_at(audio: &[u8], bit: usize) -> u8 {
    let word = u16::from_be_bytes([audio[bit / 8], audio[bit / 8 + 1]]);
    (word >> (8 - bit % 8)) as u8
}

fn set_gain(audio: &mut [u8], bit: usize, gain: u8) {
    let word = u16::from_be_bytes([audio[bit / 8], audio[bit / 8 + 1]]);
    let shift = 8 - bit % 8;
    let word = word & !(0xff << shift) | u16::from(gain) << shift;
    audio[bit / 8..bit / 8 + 2].copy_from_slice(&word.to_be_bytes());
}

/// True if `audio` matches `crc` once every `global_gain` has moved by the same amount, which is
/// the one edit MP3Gain and its kind make. They leave a gain of zero alone, and so does this.
fn volume_was_edited(audio: &[u8], kind: Kind, crc: u16) -> bool {
    if kind.layer != 3 {
        return false;
    }
    let mut fields = gain_fields(audio, kind);
    fields.retain(|&bit| gain_at(audio, bit) != 0);
    let gains: Vec<u8> = fields.iter().map(|&bit| gain_at(audio, bit)).collect();
    let mut undone = audio.to_vec();
    (1..=LARGEST_EDIT)
        .flat_map(|steps| [steps, -steps])
        .any(|edit| {
            for (&bit, &gain) in fields.iter().zip(&gains) {
                let gain = (i16::from(gain) + edit).clamp(0, 255) as u8;
                set_gain(&mut undone, bit, gain);
            }
            crc16(&undone) == crc
        })
}

/// How the audio from `first` to `end` compares with what the encoder wrote, as what a clean decode
/// would be worth. The CRC runs to the end of the audio. Some LAME alphas give a length 128 short.
fn compared_with_encoder(
    data: &[u8],
    first: usize,
    end: usize,
    kind: Kind,
) -> Result<Depth, Problem> {
    let Some((len, crc)) = lame_tag(data, first, kind) else {
        return Ok(Depth::Decoded);
    };
    let Some((info_len, _)) = frame(data, first) else {
        return Ok(Depth::Decoded);
    };
    // A file shorter than that has lost the end of what the CRC covers.
    if first + len > end + 128 || first + info_len > end {
        return Ok(Depth::Decoded);
    }
    let audio = &data[first + info_len..end];
    if crc16(audio) == crc {
        Ok(Depth::Checksums)
    } else if volume_was_edited(audio, kind, crc) {
        Ok(Depth::VolumeEdited)
    } else {
        Err(Problem::WrongAudio {
            proof: "encoder's checksum",
        })
    }
}

/// The problems with an MP3, where its audio is, and what a clean decode would be worth.
pub fn check(data: &[u8]) -> (Vec<Problem>, Range<usize>, Depth) {
    let Some((first, kind)) = next_audio(data, after_id3v2(data), None) else {
        return (vec![Problem::NoAudio], 0..0, Depth::Decoded);
    };
    let mut problems = Vec::new();
    let (mut at, mut frames) = (first, 0u64);
    loop {
        while let Some((len, found)) = frame(data, at) {
            if found != kind || at + len > data.len() {
                break;
            }
            at += len;
            frames += 1;
        }
        let Some((resume, _)) = next_audio(data, at, Some(kind)) else {
            break;
        };
        let so_far = kind.seconds(frames);
        let bytes_per_second = (at - first) as f64 / so_far.max(f64::EPSILON);
        problems.push(Problem::Hole {
            at: so_far,
            seconds: (resume - at) as f64 / bytes_per_second,
        });
        at = resume;
    }
    // Encoders count differently by a frame or two, so that much isn't damage.
    if let Some(declared) = declared_frames(data, first, kind)
        && declared > frames + 2
    {
        problems.push(Problem::EndsEarly {
            seconds: kind.seconds(declared - frames),
        });
    }
    if !problems.is_empty() {
        return (problems, first..at, Depth::Decoded);
    }
    match compared_with_encoder(data, first, at, kind) {
        Ok(clean) => (problems, first..at, clean),
        Err(problem) => (vec![problem], first..at, Depth::Decoded),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME_LEN: usize = 417; // 128 kbps at 44.1 kHz
    const FRAME_SECONDS: f64 = 1152.0 / 44100.0;
    /// Where the LAME tag is in `with_lame`'s first frame: after the Info marker, flags and count.
    const TAG: usize = 48;

    fn problems(data: &[u8]) -> Vec<Problem> {
        check(data).0
    }

    fn depth(data: &[u8]) -> Depth {
        check(data).2
    }

    fn audio(frames: usize) -> Vec<u8> {
        let mut one = vec![0x11; FRAME_LEN];
        one[..4].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        one.repeat(frames)
    }

    fn with_xing(frames: usize, declared: u32) -> Vec<u8> {
        let mut data = audio(frames);
        data[36..40].copy_from_slice(b"Info");
        data[40..44].copy_from_slice(&1u32.to_be_bytes());
        data[44..48].copy_from_slice(&declared.to_be_bytes());
        data
    }

    /// Audio after an Info frame with a LAME tag whose checksums are all right.
    fn with_lame(frames: usize) -> Vec<u8> {
        let mut data = with_xing(frames, frames as u32);
        let len = data.len() as u32;
        data[TAG + 28..TAG + 32].copy_from_slice(&len.to_be_bytes());
        let audio_crc = crc16(&data[FRAME_LEN..]);
        data[TAG + 32..TAG + 34].copy_from_slice(&audio_crc.to_be_bytes());
        seal_tag(&mut data);
        data
    }

    fn seal_tag(data: &mut [u8]) {
        let tag_crc = crc16(&data[..TAG + 34]);
        data[TAG + 34..TAG + 36].copy_from_slice(&tag_crc.to_be_bytes());
    }

    fn edit_volume(data: &mut [u8], edit: u8) {
        let audio = &mut data[FRAME_LEN..];
        let kind = frame(audio, 0).unwrap().1;
        for bit in gain_fields(audio, kind) {
            set_gain(audio, bit, gain_at(audio, bit) + edit);
        }
    }

    #[test]
    fn whole_audio_has_no_problems() {
        assert_eq!(problems(&audio(100)), []);
    }

    #[test]
    fn tags_around_the_audio_are_fine() {
        let mut tag = b"ID3\x04\0\0\0\0\x01\0".to_vec();
        tag.resize(10 + 128, 0);
        let data = [tag, audio(100), b"TAG".to_vec(), vec![0x20; 125]].concat();
        assert_eq!(problems(&data), []);
    }

    #[test]
    fn junk_before_the_first_frame_is_fine() {
        assert_eq!(problems(&[vec![0xff; 300], audio(100)].concat()), []);
    }

    #[test]
    fn a_partial_last_frame_isnt_reported() {
        let mut data = audio(100);
        data.truncate(data.len() - 200);
        assert_eq!(problems(&data), []);
    }

    #[test]
    fn a_stretch_that_isnt_audio_is_a_hole() {
        let data = [audio(50), vec![0x20; FRAME_LEN * 10], audio(50)].concat();
        let [Problem::Hole { at, seconds }] = problems(&data)[..] else {
            panic!("{:?}", problems(&data));
        };
        assert!((at - 50.0 * FRAME_SECONDS).abs() < 0.001);
        assert!((seconds - 10.0 * FRAME_SECONDS).abs() < 0.001);
    }

    #[test]
    fn audio_that_stops_for_good_isnt_a_hole() {
        let data = [audio(50), b"a web page, say, and nothing after it".to_vec()].concat();
        assert_eq!(problems(&data), []);
    }

    #[test]
    fn every_hole_is_found() {
        let junk = vec![0x20; 1000];
        let data = [audio(20), junk.clone(), audio(20), junk, audio(20)].concat();
        assert_eq!(problems(&data).len(), 2);
    }

    #[test]
    fn stray_ff_bytes_in_a_hole_dont_end_it() {
        let mut junk = vec![0x20; 2000];
        junk[100..104].copy_from_slice(&[0xff, 0xfb, 0x90, 0x00]);
        let data = [audio(20), junk, audio(20)].concat();
        assert_eq!(problems(&data).len(), 1);
    }

    #[test]
    fn a_header_that_counts_more_frames_than_there_are_means_a_cut() {
        let data = with_xing(100, 1000);
        let [Problem::EndsEarly { seconds }] = problems(&data)[..] else {
            panic!("{:?}", problems(&data));
        };
        assert!((seconds - 900.0 * FRAME_SECONDS).abs() < 0.001);
    }

    #[test]
    fn a_frame_or_two_either_way_is_how_encoders_count() {
        assert_eq!(problems(&with_xing(100, 102)), []);
        assert_eq!(problems(&with_xing(100, 99)), []);
    }

    #[test]
    fn something_that_isnt_audio_has_none() {
        assert_eq!(problems(&[0, 0, 1, 0xba, 0x44, 0]), [Problem::NoAudio]);
        assert_eq!(problems(b""), [Problem::NoAudio]);
        assert_eq!(problems(&[0x20; 5000]), [Problem::NoAudio]);
    }

    #[test]
    fn other_mpeg_flavours_have_the_right_frame_lengths() {
        // MPEG-2 layer 3 at 64 kbps and 22.05 kHz.
        assert_eq!(frame(&[0xff, 0xf3, 0x80, 0], 0).unwrap().0, 208);
        // MPEG-1 layer 2 at 192 kbps and 44.1 kHz.
        assert_eq!(frame(&[0xff, 0xfd, 0xa0, 0], 0).unwrap().0, 626);
        // MPEG-1 layer 1 at 448 kbps and 48 kHz.
        assert_eq!(frame(&[0xff, 0xff, 0xe4, 0], 0).unwrap().0, 448);
    }

    #[test]
    fn the_checksum_is_the_one_lame_uses() {
        assert_eq!(crc16(b"123456789"), 0xbb3d); // CRC-16/ARC's check value
    }

    #[test]
    fn audio_that_matches_its_encoder_is_proved() {
        assert_eq!(problems(&with_lame(100)), []);
        assert_eq!(depth(&with_lame(100)), Depth::Checksums);
    }

    #[test]
    fn one_changed_bit_is_found() {
        let mut data = with_lame(100);
        data[FRAME_LEN * 50 + 200] ^= 0x10;
        assert_eq!(
            problems(&data),
            [Problem::WrongAudio {
                proof: "encoder's checksum"
            }]
        );
    }

    #[test]
    fn what_follows_the_audio_is_not_in_the_checksum() {
        let mut data = with_lame(100);
        let audio_end = data.len();
        data.extend_from_slice(b"TAG");
        data.resize(audio_end + 128, b' ');
        assert_eq!(depth(&data), Depth::Checksums);
        assert_eq!(check(&data).1, 0..audio_end);
    }

    #[test]
    fn a_length_128_bytes_short_is_a_lame_alpha_and_not_damage() {
        let mut data = with_lame(100);
        let len = data.len() as u32 - 128;
        data[TAG + 28..TAG + 32].copy_from_slice(&len.to_be_bytes());
        seal_tag(&mut data);
        assert_eq!(depth(&data), Depth::Checksums);
    }

    #[test]
    fn a_volume_edit_is_seen_through_either_way() {
        for edit in [3, 40] {
            let mut data = with_lame(100);
            edit_volume(&mut data, edit);
            assert_eq!(problems(&data), []);
            assert_eq!(depth(&data), Depth::VolumeEdited);
        }
    }

    #[test]
    fn a_volume_edit_does_not_hide_damage() {
        let mut data = with_lame(100);
        edit_volume(&mut data, 3);
        data[FRAME_LEN * 50 + 200] ^= 0x10;
        assert_eq!(problems(&data).len(), 1);
    }

    #[test]
    fn a_tag_that_fails_its_own_checksum_proves_nothing() {
        let mut data = with_lame(100);
        data[TAG + 34] ^= 0xff;
        data[FRAME_LEN * 50 + 200] ^= 0x10;
        assert_eq!(problems(&data), []);
        assert_eq!(depth(&data), Depth::Decoded);
    }

    #[test]
    fn a_blank_checksum_proves_nothing() {
        let mut data = with_lame(100);
        data[TAG + 32..TAG + 34].fill(0);
        seal_tag(&mut data);
        assert_eq!(depth(&data), Depth::Decoded);
    }

    #[test]
    fn a_file_shorter_than_its_tag_says_cannot_be_compared() {
        let mut data = with_lame(100);
        data.truncate(FRAME_LEN * 99);
        assert_eq!(problems(&data), []);
        assert_eq!(depth(&data), Depth::Decoded);
    }

    #[test]
    fn no_info_header_means_nothing_to_compare() {
        assert_eq!(depth(&audio(100)), Depth::Decoded);
    }

    #[test]
    fn gain_fields_are_where_the_standard_puts_them() {
        // MPEG-1 stereo: header, 20 bits to the first granule, 21 to the field, 59 to the next.
        let one_frame = audio(1);
        let kind = frame(&one_frame, 0).unwrap().1;
        assert_eq!(
            gain_fields(&one_frame, kind),
            [73, 132, 191, 250].map(|bit| bit as usize)
        );
    }

    #[test]
    fn gains_can_be_read_and_written_at_any_bit() {
        let mut bytes = [0xaa; 4];
        for bit in 0..16 {
            set_gain(&mut bytes, bit, 0x5c);
            assert_eq!(gain_at(&bytes, bit), 0x5c);
            bytes = [0xaa; 4];
        }
    }
}
