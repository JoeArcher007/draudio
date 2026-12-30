//! A side's audio cut into stretches where the music itself says, so that the same music is cut in
//! the same places in two copies, whatever its offset and wherever their files begin: a stretch
//! ends wherever a rolling hash of the last `WINDOW` frames comes out a multiple of the side's
//! modulus. Each stretch keeps a 128-bit hash of its samples, so a side of any length is held as a
//! few numbers for every fifth of a second.

use std::hash::{DefaultHasher, Hasher};

/// Frames the rolling hash looks back over.
pub const WINDOW: usize = 64;

/// The rolling hash's multiplier: odd, with no pattern in its bits.
const BASE: u64 = 0x9e37_79b9_7f4a_7c15;

/// A stretch of a side's audio, from frame `start`, `len` frames long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chunk {
    pub start: u64,
    pub len: u64,
    pub hash: u128,
    /// Frames of silence in it: every channel's sample zero.
    pub zeros: u64,
}

impl Chunk {
    #[cfg(test)]
    pub fn end(&self) -> u64 {
        self.start + self.len
    }
}

/// How often stretches end, on average, for audio at `rate`: about five times a second.
pub fn modulus(rate: u32) -> u64 {
    u64::from(rate / 5).max(64)
}

fn mix(mut value: u64) -> u64 {
    value ^= value >> 30;
    value = value.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value ^= value >> 27;
    value = value.wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

fn frame_value(frame: &[i32]) -> u64 {
    frame.iter().fold(0u64, |value, &sample| {
        mix(value.rotate_left(32) ^ u64::from(sample as u32))
    })
}

/// Two SipHashes, told apart by a first byte: 128 bits of hash.
#[derive(Clone)]
pub struct Hash128(DefaultHasher, DefaultHasher);

impl Hash128 {
    pub fn new() -> Hash128 {
        let mut second = DefaultHasher::new();
        second.write(&[0x5a]);
        Hash128(DefaultHasher::new(), second)
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.0.write(bytes);
        self.1.write(bytes);
    }

    pub fn finish(&self) -> u128 {
        (u128::from(self.0.finish()) << 64) | u128::from(self.1.finish())
    }
}

/// A chunker as it was, to go back to.
pub struct Mark {
    state: Box<Chunker>,
    chunks: usize,
}

/// Cuts a side's audio into stretches as it's read, one file after another.
#[derive(Clone)]
pub struct Chunker {
    modulus: u64,
    ring: [u64; WINDOW],
    /// Whether each frame in the window is silence.
    silent: [bool; WINDOW],
    at: usize,
    /// Frames seen in all, up to the window's length.
    filled: usize,
    rolling: u64,
    /// BASE to the power of WINDOW, which takes the oldest frame out of the rolling hash.
    outgoing: u64,
    /// Frames in the window that aren't silence.
    sounding: usize,
    position: u64,
    start: u64,
    hash: Hash128,
    zeros: u64,
    chunks: Vec<Chunk>,
    bytes: Vec<u8>,
}

impl Chunker {
    pub fn new(modulus: u64) -> Chunker {
        Chunker {
            modulus: modulus.max(1),
            ring: [0; WINDOW],
            silent: [true; WINDOW],
            at: 0,
            filled: 0,
            rolling: 0,
            outgoing: (0..WINDOW).fold(1u64, |power, _| power.wrapping_mul(BASE)),
            sounding: 0,
            position: 0,
            start: 0,
            hash: Hash128::new(),
            zeros: 0,
            chunks: Vec::new(),
            bytes: Vec::new(),
        }
    }

    /// Frames so far.
    pub fn position(&self) -> u64 {
        self.position
    }

    /// Where it is now, to go back to if a file it's given turns out not to decode whole.
    pub fn mark(&mut self) -> Mark {
        let chunks = std::mem::take(&mut self.chunks);
        let bytes = std::mem::take(&mut self.bytes);
        let state = Box::new(self.clone());
        self.chunks = chunks;
        self.bytes = bytes;
        Mark {
            state,
            chunks: self.chunks.len(),
        }
    }

    /// Goes back to `mark`, as if nothing since had been added.
    pub fn restore(&mut self, mark: Mark) {
        let mut chunks = std::mem::take(&mut self.chunks);
        chunks.truncate(mark.chunks);
        *self = *mark.state;
        self.chunks = chunks;
    }

    /// The next frames of the side, `channels` samples a frame.
    pub fn add(&mut self, samples: &[i32], channels: usize) {
        self.bytes.clear();
        self.bytes
            .extend(samples.iter().flat_map(|sample| sample.to_le_bytes()));
        let frame_bytes = channels * 4;
        let mut from = 0;
        for (index, frame) in samples.chunks_exact(channels).enumerate() {
            let value = frame_value(frame);
            let silent = frame.iter().all(|&sample| sample == 0);
            self.zeros += u64::from(silent);
            let leaving = self.ring[self.at];
            self.sounding =
                self.sounding + usize::from(!silent) - usize::from(!self.silent[self.at]);
            self.ring[self.at] = value;
            self.silent[self.at] = silent;
            self.at = (self.at + 1) % WINDOW;
            self.filled = (self.filled + 1).min(WINDOW);
            self.rolling = self
                .rolling
                .wrapping_mul(BASE)
                .wrapping_add(value)
                .wrapping_sub(leaving.wrapping_mul(self.outgoing));
            self.position += 1;
            // Not in silence, which would match any silence, and not before a whole window, whose
            // missing frames another copy might have.
            if self.filled == WINDOW
                && self.sounding > 0
                && mix(self.rolling).is_multiple_of(self.modulus)
            {
                let to = (index + 1) * frame_bytes;
                self.hash.write(&self.bytes[from..to]);
                from = to;
                self.close();
            }
        }
        self.hash.write(&self.bytes[from..]);
    }

    fn close(&mut self) {
        if self.position > self.start {
            self.chunks.push(Chunk {
                start: self.start,
                len: self.position - self.start,
                hash: self.hash.finish(),
                zeros: self.zeros,
            });
        }
        self.start = self.position;
        self.hash = Hash128::new();
        self.zeros = 0;
    }

    /// Every stretch, the last ending where the side does.
    pub fn finish(mut self) -> Vec<Chunk> {
        self.close();
        self.chunks
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Noise that's the same for the same seed, as music would be.
    pub(crate) fn noise(seed: u64, frames: usize, channels: usize) -> Vec<i32> {
        (0..frames * channels)
            .map(|at| (mix(seed ^ (at as u64)) as i32) & !0xffff)
            .collect()
    }

    pub(crate) fn chunks_of(parts: &[&[i32]], channels: usize, modulus: u64) -> Vec<Chunk> {
        let mut chunker = Chunker::new(modulus);
        for part in parts {
            chunker.add(part, channels);
        }
        chunker.finish()
    }

    #[test]
    fn the_hash_is_the_same_however_the_samples_come() {
        let audio = noise(1, 50_000, 2);
        let whole = chunks_of(&[&audio], 2, 2000);
        let (first, rest) = audio.split_at(2 * 12_345);
        let (second, third) = rest.split_at(2 * 777);
        assert_eq!(chunks_of(&[first, second, third], 2, 2000), whole);
        assert!(whole.len() > 5, "{} stretches", whole.len());
        assert_eq!(whole.iter().map(|chunk| chunk.len).sum::<u64>(), 50_000);
    }

    #[test]
    fn the_same_music_is_cut_in_the_same_places_whatever_comes_before_it() {
        let music = noise(2, 80_000, 2);
        let earlier = [noise(3, 777, 2), music.clone()].concat();
        let a = chunks_of(&[&music], 2, 2000);
        let b = chunks_of(&[&earlier], 2, 2000);
        // After the first stretch of each, every stretch is the same, 777 frames on.
        let a_hashes: Vec<_> = a[1..].iter().map(|c| (c.hash, c.start + 777)).collect();
        let b_hashes: Vec<_> = b[1..].iter().map(|c| (c.hash, c.start)).collect();
        assert_eq!(a_hashes, b_hashes);
    }

    #[test]
    fn going_back_to_a_mark_forgets_what_came_after() {
        let first = noise(5, 30_000, 2);
        let bad = noise(6, 20_000, 2);
        let mut chunker = Chunker::new(2000);
        chunker.add(&first[..2 * 10_000], 2);
        let mark = chunker.mark();
        chunker.add(&bad, 2);
        chunker.restore(mark);
        chunker.add(&first[2 * 10_000..], 2);
        assert_eq!(chunker.finish(), chunks_of(&[&first], 2, 2000));
    }

    #[test]
    fn silence_never_ends_a_stretch_and_is_counted() {
        let silence = vec![0; 2 * 30_000];
        let music = noise(4, 10_000, 2);
        let chunks = chunks_of(&[&music, &silence, &music], 2, 500);
        assert_eq!(chunks.iter().map(|chunk| chunk.zeros).sum::<u64>(), 30_000);
        // A stretch can end while the window still holds music, but never once it's all silence.
        let quiet = chunks
            .iter()
            .find(|chunk| chunk.end() > 10_000 + WINDOW as u64)
            .expect("a stretch holds the silence");
        assert!(quiet.end() > 40_000, "{quiet:?}");
    }
}
