//! Ogg. Every page has a CRC-32 and a number, so a changed byte and a missing page both show, and
//! the last page is marked, so a cut-off file shows too.

use super::Problem;
use crate::tags::ogg::{Codec, Page, codec_of, is_last, page_at, page_crc};

/// Samples per second in a stream's granule positions, from its first packet.
fn sample_rate(codec: Codec, packet: &[u8]) -> Option<u32> {
    let le_word = |at: usize| Some(u32::from_le_bytes(packet.get(at..at + 4)?.try_into().ok()?));
    match codec {
        Codec::Vorbis => le_word(12),
        Codec::Opus => Some(48000), // always, whatever rate went in
        Codec::Speex => le_word(36),
        Codec::Flac => {
            let bytes = packet.get(27..30)?;
            Some(u32::from(bytes[0]) << 12 | u32::from(bytes[1]) << 4 | u32::from(bytes[2]) >> 4)
        }
    }
}

fn stored_crc(data: &[u8], page: &Page) -> u32 {
    u32::from_le_bytes(data[page.start + 22..page.start + 26].try_into().unwrap())
}

/// The next whole page with a matching CRC from `from` on, for after damage.
fn next_good_page(data: &[u8], from: usize) -> Option<Page> {
    let mut at = from;
    while let Some(offset) = data
        .get(at..)?
        .windows(4)
        .position(|bytes| bytes == b"OggS")
    {
        at += offset;
        if let Some(page) = page_at(data, at)
            && page_crc(&data[page.start..page.end]) == stored_crc(data, &page)
        {
            return Some(page);
        }
        at += 1;
    }
    None
}

pub fn check(data: &[u8]) -> Vec<Problem> {
    let Some(first) = page_at(data, 0) else {
        return vec![Problem::NoAudio];
    };
    let packet = &data[first.lacing.end..first.end];
    let Some(rate) = codec_of(packet).and_then(|codec| sample_rate(codec, packet)) else {
        return vec![Problem::NoAudio];
    };
    let seconds = |granule: u64| granule as f64 / f64::from(rate.max(1));

    let mut problems = Vec::new();
    let (mut damaged, mut first_damaged) = (0, 0.0);
    let mut granule = 0;
    let mut sequence = first.sequence;
    let mut at = 0;
    let mut ended = false;
    loop {
        let page = match page_at(data, at) {
            Some(page) => page,
            None if at >= data.len() => break,
            None => match next_good_page(data, at) {
                Some(page) => page,
                None => break,
            },
        };
        if page.sequence != sequence {
            problems.push(Problem::Hole {
                at: seconds(granule),
                seconds: seconds(page.granule.saturating_sub(granule)),
            });
        }
        if page_crc(&data[page.start..page.end]) != stored_crc(data, &page) {
            damaged += 1;
            if damaged == 1 {
                first_damaged = seconds(granule);
            }
        }
        if page.granule != u64::MAX {
            granule = page.granule;
        }
        ended = is_last(&page);
        sequence = page.sequence.wrapping_add(1);
        at = page.end;
    }
    if damaged > 0 {
        problems.push(Problem::Damaged {
            frames: damaged,
            at: first_damaged,
        });
    }
    if !ended {
        problems.push(Problem::CutOff {
            at: seconds(granule),
        });
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 44100;

    fn page(flags: u8, sequence: u32, granule: u64, body: &[u8]) -> Vec<u8> {
        let mut bytes = b"OggS\0".to_vec();
        bytes.push(flags);
        bytes.extend_from_slice(&granule.to_le_bytes());
        bytes.extend_from_slice(&7u32.to_le_bytes());
        bytes.extend_from_slice(&sequence.to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.push(1);
        bytes.push(body.len() as u8);
        bytes.extend_from_slice(body);
        let crc = page_crc(&bytes);
        bytes[22..26].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    fn first_page() -> Vec<u8> {
        let mut packet = b"\x01vorbis\0\0\0\0\x02".to_vec();
        packet.extend_from_slice(&RATE.to_le_bytes());
        packet.resize(30, 0);
        page(2, 0, 0, &packet)
    }

    fn pages(count: u32) -> Vec<Vec<u8>> {
        let mut all = vec![first_page()];
        for number in 1..count {
            let flags = if number + 1 == count { 4 } else { 0 };
            all.push(page(
                flags,
                number,
                u64::from(number) * u64::from(RATE),
                &[number as u8; 100],
            ));
        }
        all
    }

    #[test]
    fn whole_audio_has_no_problems() {
        assert_eq!(check(&pages(10).concat()), []);
    }

    #[test]
    fn one_changed_byte_is_a_damaged_page() {
        let all = pages(10);
        let at = all[..5].iter().map(Vec::len).sum::<usize>() + 40;
        let mut data = all.concat();
        data[at] ^= 0x10;
        let [Problem::Damaged { frames: 1, at }] = check(&data)[..] else {
            panic!("{:?}", check(&data));
        };
        assert!((at - 4.0).abs() < 0.001);
    }

    #[test]
    fn a_missing_page_is_a_hole() {
        let mut all = pages(10);
        all.remove(5);
        let data = all.concat();
        let [Problem::Hole { at, seconds }] = check(&data)[..] else {
            panic!("{:?}", check(&data));
        };
        assert!((at - 4.0).abs() < 0.001);
        assert!((seconds - 2.0).abs() < 0.001);
    }

    #[test]
    fn junk_between_pages_is_stepped_over() {
        let mut all = pages(10);
        all.insert(5, vec![0x20; 500]);
        assert_eq!(check(&all.concat()), []);
    }

    #[test]
    fn a_cut_off_file_has_no_last_page() {
        let mut data = pages(10).concat();
        data.truncate(data.len() - 50);
        let [Problem::CutOff { at }] = check(&data)[..] else {
            panic!("{:?}", check(&data));
        };
        assert!((at - 8.0).abs() < 0.001);
    }

    #[test]
    fn something_that_isnt_ogg_has_no_audio() {
        assert_eq!(check(b"not ogg"), [Problem::NoAudio]);
        assert_eq!(check(&page(2, 0, 0, b"unknown codec")), [Problem::NoAudio]);
    }
}
