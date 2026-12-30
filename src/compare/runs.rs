//! Lining two sides up: runs of stretches with the same hash, one after another in both, are the
//! same audio at a shift; then each run is taken on, sample by sample, as far as the audio really
//! is the same, from samples read again around its ends, so every edge is exact.

use std::collections::HashMap;

use super::chunks::Chunk;

/// A stretch of A that's a stretch of B: A's frames `a..a + len` are B's `b..b + len`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Run {
    pub a: u64,
    pub b: u64,
    pub len: u64,
}

impl Run {
    pub fn a_end(&self) -> u64 {
        self.a + self.len
    }

    pub fn b_end(&self) -> u64 {
        self.b + self.len
    }

    /// How far on B is: B's frame for A's frame `x` is `x + shift`.
    pub fn shift(&self) -> i64 {
        self.b as i64 - self.a as i64
    }
}

/// Runs of A's stretches that are B's, in A's order. A stretch whose hash B has several times goes
/// with the one that carries on the run before, or else the one nearest its shift that no run has
/// yet, so that where both have some audio twice, each copy goes with one of the other's, and
/// only what A has more often than B goes with one of B's twice.
pub fn matching(a: &[Chunk], b: &[Chunk]) -> Vec<Run> {
    let mut index: HashMap<(u128, u64), Vec<usize>> = HashMap::new();
    for (at, chunk) in b.iter().enumerate() {
        if chunk.zeros < chunk.len {
            index.entry((chunk.hash, chunk.len)).or_default().push(at);
        }
    }
    let b_len = b.last().map_or(0, |chunk| chunk.start + chunk.len);
    let mut taken = vec![false; b.len()];
    let mut runs: Vec<Run> = Vec::new();
    let mut last: Option<usize> = None;
    for (at, chunk) in a.iter().enumerate() {
        // A run goes on through whatever B has next that's the same, silence too: a side's last
        // stretch can be nothing but silence, where the music stops just after a cut.
        if let Some(next) = last.map(|at| at + 1)
            && b.get(next)
                .is_some_and(|other| (other.hash, other.len) == (chunk.hash, chunk.len))
        {
            runs.last_mut().expect("a run goes on").len += chunk.len;
            last = Some(next);
            taken[next] = true;
            continue;
        }
        // Silence starts no run, since it's the same wherever it is.
        let Some(found) = index.get(&(chunk.hash, chunk.len)) else {
            last = None;
            continue;
        };
        let shift = runs.last().map_or(0, Run::shift);
        let nearest = |free: bool| {
            found
                .iter()
                .copied()
                .filter(|&at| !free || !taken[at])
                .min_by_key(|&at| (b[at].start as i64 - chunk.start as i64 - shift).unsigned_abs())
        };
        let pick = nearest(true)
            .or_else(|| nearest(false))
            .expect("never empty");
        // A's last stretch ends where A does, not where its music would next be cut, so the only
        // stretch of B it can be is B's last. At another shift than the run before, where B has
        // room for it at that run's shift, it's most likely that run going on, as where B has
        // A's audio twice: lining up takes the run on into it, sample by sample, if it is.
        if at + 1 == a.len()
            && !runs.is_empty()
            && b[pick].start as i64 - chunk.start as i64 != shift
            && (chunk.start + chunk.len) as i64 + shift <= b_len as i64
        {
            continue;
        }
        runs.push(Run {
            a: chunk.start,
            b: b[pick].start,
            len: chunk.len,
        });
        last = Some(pick);
        taken[pick] = true;
    }
    runs
}

/// The furthest past each end of a run that it's taken on: far more than any edge needs.
pub const NEAR: u64 = 1 << 18;

/// What's wanted of a side in the second reading: the samples of some stretches, and how many
/// frames aren't silence in others, which are too long to keep.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Wanted {
    pub keep: Vec<(u64, u64)>,
    pub count: Vec<(u64, u64)>,
}

/// What the second reading of a side found.
#[derive(Debug, Clone, Default)]
pub struct Reread {
    pub channels: usize,
    /// Stretches kept, from where each starts, sorted.
    pub kept: Vec<(u64, Vec<i32>)>,
    /// For each stretch counted, the frames that aren't silence.
    pub counted: Vec<((u64, u64), u64)>,
}

impl Reread {
    fn frame(&self, at: u64) -> Option<&[i32]> {
        let index = self.kept.partition_point(|(start, _)| *start <= at);
        let (start, samples) = self.kept.get(index.checked_sub(1)?)?;
        let offset = ((at - start) as usize).checked_mul(self.channels)?;
        samples.get(offset..offset + self.channels)
    }

    /// Frames that aren't silence from `start` to `end`, if everything there was read again.
    fn sounding(&self, start: u64, end: u64) -> Option<u64> {
        let mut sounding = 0;
        let mut at = start;
        while at < end {
            if let Some(&((from, to), count)) = self
                .counted
                .iter()
                .find(|((from, to), _)| *from <= at && at < *to)
            {
                if from < at || to > end {
                    return None;
                }
                sounding += count;
                at = to;
                continue;
            }
            let frame = self.frame(at)?;
            sounding += u64::from(frame.iter().any(|&sample| sample != 0));
            at += 1;
        }
        Some(sounding)
    }
}

/// What's in neither run: a stretch of one side that isn't in the other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stretch {
    pub start: u64,
    pub len: u64,
    /// How many of its frames aren't silence.
    pub sounding: u64,
}

impl Stretch {
    pub fn silent(&self) -> bool {
        self.sounding == 0
    }
}

/// The stretches of a side, `len` frames long, that no run covers on `side`.
fn uncovered(runs: &[Run], len: u64, side: impl Fn(&Run) -> (u64, u64)) -> Vec<(u64, u64)> {
    let mut covered: Vec<(u64, u64)> = runs.iter().map(&side).collect();
    covered.sort_unstable();
    let mut gaps = Vec::new();
    let mut at = 0;
    for (start, end) in covered {
        if start > at {
            gaps.push((at, start));
        }
        at = at.max(end);
    }
    if at < len {
        gaps.push((at, len));
    }
    gaps
}

/// Merges ranges that touch or overlap, in order.
pub fn merged(mut ranges: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    ranges.sort_unstable();
    let mut out: Vec<(u64, u64)> = Vec::new();
    for (start, end) in ranges {
        match out.last_mut() {
            Some(last) if start <= last.1 => last.1 = last.1.max(end),
            _ => out.push((start, end)),
        }
    }
    out
}

/// `ranges`, sorted and apart, less what `cut`, sorted and apart, covers.
fn without(ranges: &[(u64, u64)], cut: &[(u64, u64)]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    for &(start, end) in ranges {
        let mut at = start;
        for &(from, to) in cut {
            if to <= at || from >= end {
                continue;
            }
            if from > at {
                out.push((at, from));
            }
            at = at.max(to);
        }
        if at < end {
            out.push((at, end));
        }
    }
    out
}

/// How far the run at `at`, of runs in A's order, can be taken back and on: back as far as the
/// run before it in A and whatever run ends before it in B, and on as far as the next run in A
/// and whatever run starts after it in B. A run that overlaps it in B doesn't stop it, since A
/// can have B's audio twice.
fn room(runs: &[Run], at: usize, (a_len, b_len): (u64, u64)) -> (u64, u64) {
    let run = runs[at];
    let a_floor = at.checked_sub(1).map_or(0, |before| runs[before].a_end());
    let b_floor = runs
        .iter()
        .enumerate()
        .filter(|&(other, r)| other != at && r.b_end() <= run.b)
        .map(|(_, r)| r.b_end())
        .max()
        .unwrap_or(0);
    let back = (run.a - a_floor.min(run.a)).min(run.b - b_floor.min(run.b));
    let a_ceiling = runs.get(at + 1).map_or(a_len, |after| after.a);
    let b_ceiling = runs
        .iter()
        .enumerate()
        .filter(|&(other, r)| other != at && r.b >= run.b_end())
        .map(|(_, r)| r.b)
        .min()
        .unwrap_or(b_len);
    let on = (a_ceiling.saturating_sub(run.a_end())).min(b_ceiling.saturating_sub(run.b_end()));
    (back, on)
}

/// What to read again of each side, for `runs` between sides `a_len` and `b_len` frames long:
/// the samples as far past each end of each run as it could be taken on, on both sides, up to
/// `NEAR`, or less, the same for every end, if that would be more than `most` frames of a side;
/// and how many frames aren't silence in the rest of what no run covers. And how far past an end
/// each side's samples go at most.
pub fn to_reread(runs: &[Run], (a_len, b_len): (u64, u64), most: u64) -> (Wanted, Wanted, u64) {
    let mut runs = runs.to_vec();
    runs.sort_by_key(|run| (run.a, run.b));
    let rooms: Vec<(u64, u64)> = (0..runs.len())
        .map(|at| room(&runs, at, (a_len, b_len)))
        .collect();
    // Every end can be kept as far as its room goes when that's all there is to it; otherwise
    // the most each end keeps is the most that fits.
    let kept = |most_each: u64| -> u64 {
        rooms
            .iter()
            .map(|&(back, on)| back.min(most_each) + on.min(most_each))
            .sum()
    };
    let (mut low, mut high) = (0, NEAR);
    while low < high {
        let middle = (low + high).div_ceil(2);
        if kept(middle) <= most {
            low = middle;
        } else {
            high = middle - 1;
        }
    }
    let most_each = low;
    let (mut keep_a, mut keep_b) = (Vec::new(), Vec::new());
    for (run, &(back, on)) in runs.iter().zip(&rooms) {
        let (back, on) = (back.min(most_each), on.min(most_each));
        if back > 0 {
            keep_a.push((run.a - back, run.a));
            keep_b.push((run.b - back, run.b));
        }
        if on > 0 {
            keep_a.push((run.a_end(), run.a_end() + on));
            keep_b.push((run.b_end(), run.b_end() + on));
        }
    }
    let side = |keep: Vec<(u64, u64)>, gaps: Vec<(u64, u64)>| {
        let keep = merged(keep);
        Wanted {
            count: without(&gaps, &keep),
            keep,
        }
    };
    (
        side(keep_a, uncovered(&runs, a_len, |run| (run.a, run.a_end()))),
        side(keep_b, uncovered(&runs, b_len, |run| (run.b, run.b_end()))),
        most_each,
    )
}

/// The stretches of A that are audio of B's an earlier run already has: what A has of B's twice,
/// or more often. Of runs in A's order.
pub fn again(runs: &[Run]) -> Vec<(u64, u64)> {
    let mut had: Vec<(u64, u64)> = Vec::new();
    let mut again = Vec::new();
    for run in runs {
        for &(from, to) in &had {
            let (low, high) = (from.max(run.b), to.min(run.b_end()));
            if low < high {
                again.push((low - run.b + run.a, high - run.b + run.a));
            }
        }
        had.push((run.b, run.b_end()));
        had = merged(had);
    }
    merged(again)
}

/// Two sides lined up exactly.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Lined {
    /// In A's order.
    pub runs: Vec<Run>,
    pub a_only: Vec<Stretch>,
    pub b_only: Vec<Stretch>,
    /// Ends that stopped where the samples read again did, with room to go on.
    pub cut_short: usize,
}

/// Takes each run on, sample by sample, as far as the audio is the same, into what no other run
/// has, then joins runs that meet, and says what's left of each side.
pub fn line_up(
    mut runs: Vec<Run>,
    (a_len, b_len): (u64, u64),
    (a, b): (&Reread, &Reread),
) -> Lined {
    runs.sort_by_key(|run| (run.a, run.b));
    let same = |x: u64, y: u64| match (a.frame(x), b.frame(y)) {
        (Some(x), Some(y)) => x == y,
        _ => false,
    };
    // Whether there's no sample read again at a frame of A's, or the frame of B's beside it.
    let unread = |x: u64, y: u64| a.frame(x).is_none() || b.frame(y).is_none();
    let mut cut_short = 0;
    for at in 0..runs.len() {
        let run = runs[at];
        let (back_room, on_room) = room(&runs, at, (a_len, b_len));
        let back = (0..back_room)
            .take_while(|&k| same(run.a - 1 - k, run.b - 1 - k))
            .count() as u64;
        let on = (0..on_room)
            .take_while(|&k| same(run.a_end() + k, run.b_end() + k))
            .count() as u64;
        cut_short += usize::from(back < back_room && unread(run.a - 1 - back, run.b - 1 - back));
        cut_short += usize::from(on < on_room && unread(run.a_end() + on, run.b_end() + on));
        runs[at] = Run {
            a: run.a - back,
            b: run.b - back,
            len: run.len + back + on,
        };
    }
    // Runs that now meet, at the same shift, are one.
    let mut joined: Vec<Run> = Vec::new();
    for run in runs {
        match joined.last_mut() {
            Some(last) if last.a_end() == run.a && last.b_end() == run.b => last.len += run.len,
            _ => joined.push(run),
        }
    }
    // Runs only grow into what was kept, so every frame left was read again, kept or counted.
    // If one somehow wasn't, the stretch is taken as all sound, which never calls it the same.
    let only = |gaps: Vec<(u64, u64)>, reread: &Reread| {
        gaps.into_iter()
            .map(|(start, end)| Stretch {
                start,
                len: end - start,
                sounding: reread.sounding(start, end).unwrap_or(end - start),
            })
            .collect()
    };
    Lined {
        a_only: only(uncovered(&joined, a_len, |run| (run.a, run.a_end())), a),
        b_only: only(uncovered(&joined, b_len, |run| (run.b, run.b_end())), b),
        runs: joined,
        cut_short,
    }
}

#[cfg(test)]
mod tests {
    use super::super::chunks::tests::{chunks_of, noise};
    use super::*;

    const MODULUS: u64 = 1000;

    /// Everything each side wants, read from memory.
    fn reread(samples: &[i32], wanted: &Wanted) -> Reread {
        let frames =
            |(start, end): (u64, u64)| samples[start as usize * 2..end as usize * 2].to_vec();
        let mut kept: Vec<_> = wanted
            .keep
            .iter()
            .map(|&range| (range.0, frames(range)))
            .collect();
        kept.sort_by_key(|(start, _)| *start);
        let counted = wanted
            .count
            .iter()
            .map(|&range| {
                let sounding = frames(range)
                    .chunks(2)
                    .filter(|frame| frame.iter().any(|&sample| sample != 0))
                    .count() as u64;
                (range, sounding)
            })
            .collect();
        Reread {
            channels: 2,
            kept,
            counted,
        }
    }

    fn compare(a: &[i32], b: &[i32]) -> Lined {
        let runs = matching(&chunks_of(&[a], 2, MODULUS), &chunks_of(&[b], 2, MODULUS));
        let (a_len, b_len) = ((a.len() / 2) as u64, (b.len() / 2) as u64);
        let (want_a, want_b, _) = to_reread(&runs, (a_len, b_len), u64::MAX);
        line_up(
            runs,
            (a_len, b_len),
            (&reread(a, &want_a), &reread(b, &want_b)),
        )
    }

    #[test]
    fn the_same_audio_is_one_run_end_to_end() {
        let audio = noise(10, 100_000, 2);
        let lined = compare(&audio, &audio);
        assert_eq!(
            lined.runs,
            [Run {
                a: 0,
                b: 0,
                len: 100_000
            }]
        );
        assert!(lined.a_only.is_empty() && lined.b_only.is_empty());
    }

    #[test]
    fn an_offset_is_found_to_the_sample_with_the_edges_exact() {
        let audio = noise(11, 120_000, 2);
        // B starts 646 frames into the music and goes on 300 frames past where A stops.
        let a = &audio[..2 * 100_000];
        let b = &audio[2 * 646..2 * 100_300];
        let lined = compare(a, b);
        assert_eq!(
            lined.runs,
            [Run {
                a: 646,
                b: 0,
                len: 100_000 - 646
            }]
        );
        assert_eq!(
            lined.a_only,
            [Stretch {
                start: 0,
                len: 646,
                sounding: 646
            }]
        );
        assert_eq!(
            lined.b_only,
            [Stretch {
                start: 100_000 - 646,
                len: 300,
                sounding: 300
            }]
        );
    }

    #[test]
    fn silence_put_between_is_told_from_audio_that_differs() {
        let first = noise(12, 40_000, 2);
        let second = noise(13, 40_000, 2);
        let a = [first.clone(), second.clone()].concat();
        let b = [first, vec![0; 2 * 88_200], second].concat();
        let lined = compare(&a, &b);
        assert_eq!(lined.runs.len(), 2);
        assert!(lined.a_only.is_empty(), "{:?}", lined.a_only);
        assert_eq!(
            lined.b_only,
            [Stretch {
                start: 40_000,
                len: 88_200,
                sounding: 0
            }]
        );
    }

    #[test]
    fn what_only_one_side_has_is_one_stretch_with_its_sound_counted() {
        let first = noise(19, 40_000, 2);
        let second = noise(20, 40_000, 2);
        let a = [first.clone(), second.clone()].concat();
        // B has a second of silence after the first, with a click in it, then 778 frames of
        // something else before the second.
        let mut quiet = vec![0; 2 * 44_100];
        quiet[2 * 20_000 + 1] = 1 << 16;
        let b = [first, quiet, noise(21, 778, 2), second].concat();
        let lined = compare(&a, &b);
        assert!(lined.a_only.is_empty(), "{:?}", lined.a_only);
        assert_eq!(
            lined.b_only,
            [Stretch {
                start: 40_000,
                len: 44_100 + 778,
                sounding: 1 + 778
            }]
        );
        assert!(!lined.b_only[0].silent());
    }

    #[test]
    fn a_stretch_that_differs_is_found_to_the_sample() {
        let mut b = noise(14, 200_000, 2);
        let a = b.clone();
        // A dropout in B, 1,000 frames from frame 50,000, that isn't silence.
        for sample in &mut b[2 * 50_000..2 * 51_000] {
            *sample ^= 0x10000;
        }
        let lined = compare(&a, &b);
        assert_eq!(
            lined.a_only,
            [Stretch {
                start: 50_000,
                len: 1000,
                sounding: 1000
            }]
        );
        assert_eq!(lined.b_only, lined.a_only);
        assert_eq!(lined.runs.len(), 2);
    }

    #[test]
    fn a_long_stretch_only_one_side_has_is_counted_not_kept() {
        let music = noise(15, 50_000, 2);
        let a = music.clone();
        // A minute of silence, then a hidden track.
        let b = [music, vec![0; 2 * 60 * 44_100], noise(16, 60_000, 2)].concat();
        let (want_a, want_b) = {
            let runs = matching(&chunks_of(&[&a], 2, MODULUS), &chunks_of(&[&b], 2, MODULUS));
            let (want_a, want_b, _) = to_reread(&runs, (50_000, (b.len() / 2) as u64), u64::MAX);
            (want_a, want_b)
        };
        assert!(want_a.count.is_empty());
        assert_eq!(want_b.count.len(), 1);
        let lined = compare(&a, &b);
        assert_eq!(lined.b_only.len(), 1);
        assert_eq!(lined.b_only[0].len, 60 * 44_100 + 60_000);
        assert_eq!(
            lined.b_only[0].sounding, 60_000,
            "the hidden track is sound"
        );
    }

    #[test]
    fn tracks_in_another_order_are_all_found() {
        let one = noise(17, 60_000, 2);
        let two = noise(18, 70_000, 2);
        let a = [one.clone(), two.clone()].concat();
        let b = [two, one].concat();
        let lined = compare(&a, &b);
        assert!(
            lined.a_only.is_empty() && lined.b_only.is_empty(),
            "{lined:?}"
        );
        assert_eq!(
            lined.runs,
            [
                Run {
                    a: 0,
                    b: 70_000,
                    len: 60_000
                },
                Run {
                    a: 60_000,
                    b: 0,
                    len: 70_000
                }
            ]
        );
    }

    #[test]
    fn audio_a_has_three_times_is_lined_up_each_time_and_found_again() {
        let music = noise(22, 50_000, 2);
        let a = [music.clone(), music.clone(), music.clone()].concat();
        let lined = compare(&a, &music);
        assert!(
            lined.a_only.is_empty() && lined.b_only.is_empty(),
            "{lined:?}"
        );
        let copy = |at: u64| Run {
            a: at,
            b: 0,
            len: 50_000,
        };
        assert_eq!(lined.runs, [copy(0), copy(50_000), copy(100_000)]);
        assert_eq!(again(&lined.runs), [(50_000, 150_000)]);
    }

    #[test]
    fn audio_b_has_three_times_lines_up_with_its_first_copy() {
        let music = noise(23, 50_000, 2);
        let b = [music.clone(), music.clone(), music.clone()].concat();
        let lined = compare(&music, &b);
        assert_eq!(
            lined.runs,
            [Run {
                a: 0,
                b: 0,
                len: 50_000
            }],
            "not split between the first copy and the last"
        );
        assert!(lined.a_only.is_empty());
        assert_eq!(
            lined.b_only,
            [Stretch {
                start: 50_000,
                len: 100_000,
                sounding: 100_000
            }]
        );
        assert!(again(&lined.runs).is_empty());
    }

    #[test]
    fn a_long_silence_ending_both_sides_goes_on_the_run() {
        // Music whose last cut falls just after it stops, so that the side ends in a stretch of
        // nothing but silence, longer than any end is taken on.
        let silence = vec![0; 2 * (2 * NEAR as usize + 10_000)];
        let side = (0..)
            .map(|seed| [noise(seed, 30_000, 2), silence.clone()].concat())
            .find(|side| {
                let chunks = chunks_of(&[side], 2, MODULUS);
                chunks.last().is_some_and(|last| last.zeros == last.len)
            })
            .expect("some music is cut so");
        let lined = compare(&side, &side);
        let len = (side.len() / 2) as u64;
        assert_eq!(lined.runs, [Run { a: 0, b: 0, len }]);
        assert!(lined.a_only.is_empty() && lined.b_only.is_empty());
    }

    #[test]
    fn what_is_read_again_stays_within_its_budget() {
        // Two sides alike only in a short stretch every so often, as other masters are in the
        // faint ends of their tracks: many runs, each between long stretches that differ.
        let shared = noise(24, 3_000, 2);
        let (mut a, mut b) = (Vec::new(), Vec::new());
        for seed in 0..20 {
            a.extend(noise(100 + seed, 40_000, 2));
            b.extend(noise(200 + seed, 45_000, 2));
            a.extend(&shared);
            b.extend(&shared);
        }
        let runs = matching(&chunks_of(&[&a], 2, MODULUS), &chunks_of(&[&b], 2, MODULUS));
        assert!(runs.len() >= 10, "{runs:?}");
        let lens = ((a.len() / 2) as u64, (b.len() / 2) as u64);
        let most = 40_000;
        let (want_a, want_b, most_each) = to_reread(&runs, lens, most);
        assert!(most_each < NEAR, "the budget binds");
        for (want, len, side) in [(&want_a, lens.0, 0), (&want_b, lens.1, 1)] {
            let kept: u64 = want.keep.iter().map(|(from, to)| to - from).sum();
            assert!(kept <= most, "{kept} kept");
            // What isn't kept of what no run covers is counted, all of it, once.
            let gaps = uncovered(&runs, len, |run| {
                if side == 0 {
                    (run.a, run.a_end())
                } else {
                    (run.b, run.b_end())
                }
            });
            let read: u64 = want.count.iter().map(|(from, to)| to - from).sum::<u64>()
                + without(&want.keep, &without(&want.keep, &gaps))
                    .iter()
                    .map(|(from, to)| to - from)
                    .sum::<u64>();
            assert_eq!(read, gaps.iter().map(|(from, to)| to - from).sum::<u64>());
        }
        // Lined up from what was kept, every stretch left is counted, none guessed, and the
        // shared stretches are found whole, the music around them differing at once.
        let lined = line_up(runs, lens, (&reread(&a, &want_a), &reread(&b, &want_b)));
        for stretch in lined.a_only.iter().chain(&lined.b_only) {
            assert_eq!(stretch.sounding, stretch.len, "{stretch:?}");
        }
        assert_eq!(lined.cut_short, 0);
        assert_eq!(lined.runs.len(), 20);
        assert!(
            lined.runs.iter().all(|run| run.len == 3_000),
            "{:?}",
            lined.runs
        );
    }

    #[test]
    fn an_end_the_budget_stops_short_is_counted() {
        let first = noise(25, 40_000, 2);
        let second = noise(26, 40_000, 2);
        let a = [first.clone(), second.clone()].concat();
        let b = [first, vec![0; 2 * 88_200], second].concat();
        let runs = matching(&chunks_of(&[&a], 2, MODULUS), &chunks_of(&[&b], 2, MODULUS));
        let lens = ((a.len() / 2) as u64, (b.len() / 2) as u64);
        // Room for 40 frames a side, shared by the two ends that have anywhere to go: the first
        // run's last, and the second's first.
        let (want_a, want_b, most_each) = to_reread(&runs, lens, 40);
        assert_eq!(most_each, 20);
        let lined = line_up(runs, lens, (&reread(&a, &want_a), &reread(&b, &want_b)));
        assert!(lined.cut_short > 0, "{lined:?}");
        // What it couldn't follow is left as differing, counted, never called silence.
        assert!(
            lined
                .a_only
                .iter()
                .all(|stretch| stretch.sounding == stretch.len)
        );
    }
}
