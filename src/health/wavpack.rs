//! WavPack. Each block says which samples it holds and the first says how many there are, so
//! missing blocks and a cut-off file both show. Its checksums cover the decoded audio, so a
//! changed byte can't be found without decoding.

use super::{Problem, after_id3v2};

const HEADER_LEN: usize = 32;
const INITIAL: u32 = 0x800;
const RATES: [u32; 15] = [
    6000, 8000, 9600, 11025, 12000, 16000, 22050, 24000, 32000, 44100, 48000, 64000, 88200, 96000,
    192000,
];
/// The way a block says the total wasn't known.
const UNKNOWN_TOTAL: u64 = 0xffff_ffff;

struct Block {
    end: usize,
    index: u64,
    samples: u64,
    /// True for the first block of a set: a stereo pair at most is one block, surround is several.
    initial: bool,
    total: u64,
    rate: Option<u32>,
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn block_at(data: &[u8], at: usize) -> Option<Block> {
    let header = data.get(at..at + HEADER_LEN)?;
    if &header[..4] != b"wvpk" {
        return None;
    }
    let end = at + 8 + word(header, 4) as usize;
    if end > data.len() || end < at + HEADER_LEN {
        return None;
    }
    let flags = word(header, 24);
    let total = u64::from(word(header, 12));
    Some(Block {
        end,
        index: u64::from(header[10]) << 32 | u64::from(word(header, 16)),
        samples: u64::from(word(header, 20)),
        initial: flags & INITIAL != 0,
        total: if total == UNKNOWN_TOTAL {
            0
        } else {
            u64::from(header[11]) << 32 | total
        },
        rate: RATES.get((flags >> 23 & 15) as usize).copied(),
    })
}

fn next_block(data: &[u8], from: usize) -> Option<usize> {
    let mut at = from;
    while let Some(offset) = data
        .get(at..)?
        .windows(4)
        .position(|bytes| bytes == b"wvpk")
    {
        at += offset;
        if block_at(data, at).is_some() {
            return Some(at);
        }
        at += 1;
    }
    None
}

pub fn check(data: &[u8]) -> Vec<Problem> {
    let Some(mut at) = next_block(data, after_id3v2(data)) else {
        return vec![Problem::NoAudio];
    };
    let mut problems = Vec::new();
    let (mut expected, mut total, mut rate) = (0, 0, 44100);
    loop {
        let found =
            block_at(data, at).or_else(|| next_block(data, at).and_then(|at| block_at(data, at)));
        let Some(block) = found else {
            break;
        };
        rate = block.rate.unwrap_or(rate);
        let seconds = |samples: u64| samples as f64 / f64::from(rate);
        if block.samples > 0 && block.initial {
            if block.total != 0 {
                total = block.total;
            }
            if block.index > expected {
                problems.push(Problem::Hole {
                    at: seconds(expected),
                    seconds: seconds(block.index - expected),
                });
            }
            expected = block.index + block.samples;
        }
        at = block.end;
    }
    if expected < total {
        problems.push(Problem::EndsEarly {
            seconds: (total - expected) as f64 / f64::from(rate),
        });
    }
    problems
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLES: u32 = 44100; // a second a block

    fn block(index: u32, total: u32) -> Vec<u8> {
        let mut bytes = b"wvpk".to_vec();
        bytes.extend_from_slice(&(24u32 + 100).to_le_bytes());
        bytes.extend_from_slice(&[0x10, 0x04, 0, 0]);
        bytes.extend_from_slice(&total.to_le_bytes());
        bytes.extend_from_slice(&index.to_le_bytes());
        bytes.extend_from_slice(&SAMPLES.to_le_bytes());
        let flags = INITIAL | 0x1000 | 9 << 23; // 44.1 kHz
        bytes.extend_from_slice(&flags.to_le_bytes());
        bytes.extend_from_slice(&[0; 4]);
        bytes.resize(bytes.len() + 100, 0x11);
        bytes
    }

    fn blocks(count: u32) -> Vec<Vec<u8>> {
        (0..count)
            .map(|n| block(n * SAMPLES, count * SAMPLES))
            .collect()
    }

    #[test]
    fn whole_audio_has_no_problems() {
        assert_eq!(check(&blocks(10).concat()), []);
    }

    #[test]
    fn an_ape_tag_after_the_audio_is_fine() {
        let data = [blocks(10).concat(), b"APETAGEX and so on".to_vec()].concat();
        assert_eq!(check(&data), []);
    }

    #[test]
    fn a_missing_block_is_a_hole() {
        let mut all = blocks(10);
        all.remove(4);
        let data = all.concat();
        let [Problem::Hole { at, seconds }] = check(&data)[..] else {
            panic!("{:?}", check(&data));
        };
        assert!((at - 4.0).abs() < 0.001);
        assert!((seconds - 1.0).abs() < 0.001);
    }

    #[test]
    fn a_cut_off_file_ends_early() {
        let mut data = blocks(10).concat();
        data.truncate(data.len() - 200);
        let [Problem::EndsEarly { seconds }] = check(&data)[..] else {
            panic!("{:?}", check(&data));
        };
        assert!((seconds - 2.0).abs() < 0.001, "{seconds}");
    }

    #[test]
    fn something_that_isnt_wavpack_has_no_audio() {
        assert_eq!(check(b"not wavpack"), [Problem::NoAudio]);
    }
}
