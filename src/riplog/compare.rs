//! Matching a folder's files to the tracks its logs record, by their audio.
//!
//! A file is a track if its CRC is the one the log gives, which proves it bit for bit, or failing
//! that if its AccurateRip checksum is, which is all a disc ripped as one image has per track.
//! An image's own CRC then proves the tracks bit for bit too, if the files played in order give it.
//! Only once every file that matches has been placed are the tracks left over paired with the
//! files left over, by length or by the number in the name: that file is the track, but isn't the
//! audio that was ripped. A disc ripped as one image and never cut is its file left over whose CRC
//! is the image's, or failing that the one as long as the image, which then isn't it, but only if
//! no track has a file of its own by then: tracks are judged by their files, and an image kept
//! beside them is never one of them.
//!
//! A file is only ever one track of a disc, so tracks with the same audio, like an album's
//! dozens of silent ones, each get a file of their own: the one whose name has the track's number, or
//! else the first. A track the log proves was nothing but silence, with no file, has lost nothing:
//! it's `Silence`, not missing, and CUE Medic can make it again.

use std::path::{Path, PathBuf};

use super::audio::{Stretch, silence_crc};
use super::{AccurateRip, FRAMES_PER_SECTOR, Fingerprint, NotCompared, Rip, Track, Verdict};

/// What became of one track a log records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// This file is bit for bit the audio that was ripped.
    Ripped(PathBuf),
    /// This file's AccurateRip checksum is the rip's, which leaves out a few sectors at the ends
    /// of a disc, and can't tell every change apart the way a CRC does.
    AccurateRip(PathBuf),
    /// This file is the track, by its length or the number in its name, but its audio isn't the
    /// rip's. Its length in frames, and the rip's if the log gives it.
    Differs {
        path: PathBuf,
        frames: u64,
        ripped: Option<u64>,
    },
    /// This file is the track, by its length or number, but the log has nothing to prove it with.
    Unproven(PathBuf),
    /// This file is the whole disc, an image not cut into tracks, and holds this track. Whether
    /// it's the image the log's CRC is of is the disc's `whole`.
    Uncut(PathBuf),
    /// No file here is this track, but the log proves it was nothing but silence, this many frames
    /// of it if the log says how long. Nothing is lost, and it can be made again bit for bit.
    Silence { frames: Option<u64> },
    /// No file here is this track.
    Missing,
}

impl Outcome {
    pub fn path(&self) -> Option<&Path> {
        match self {
            Outcome::Ripped(path)
            | Outcome::AccurateRip(path)
            | Outcome::Differs { path, .. }
            | Outcome::Unproven(path)
            | Outcome::Uncut(path) => Some(path),
            Outcome::Silence { .. } | Outcome::Missing => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackReport {
    pub number: u32,
    /// The name its ripper gave it.
    pub filename: Option<String>,
    pub outcome: Outcome,
    /// What AccurateRip said of the rip itself, and how many agreed, if a log says.
    pub accuraterip: Option<(Verdict, Option<u32>)>,
}

/// One disc, as one log or more recorded it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disc {
    /// The logs of it: a disc ripped twice, or a log kept as it came beside a cleaned one.
    pub logs: Vec<PathBuf>,
    /// The ripper and its version, like `EAC V1.3`.
    pub ripper: String,
    /// True if it was ripped as one file, an image, and split into tracks after.
    pub image: bool,
    /// For an image, whether the files in order are the image the log's CRC is of: its tracks, or
    /// the one file of it uncut.
    pub whole: Option<bool>,
    pub tracks: Vec<TrackReport>,
    /// True if the log has the hidden track before track 1, as track 0, and no file here is it.
    /// Most people leave it out, so it isn't counted as missing.
    pub hidden_left_out: bool,
    /// For an image that starts before track 1, what its CRC needed there that no track holds.
    pub pregap: Option<Pregap>,
    /// True if no log of it has a table of contents, as EAC 0.95 wrote none for a range it was
    /// given to rip. An image's tracks are then its files, if they join into it.
    pub no_toc: bool,
    /// True if its log is of a range of the disc that isn't all of it, as EAC can be given: its
    /// tracks are only those the range holds, and the hidden track before track 1 if it's the
    /// pregap.
    pub range: bool,
}

impl Disc {
    /// True for an image whose files, played in order, are the image its log's CRC is of, but
    /// whose tracks aren't all cut where the log's table of contents puts them, as by a split
    /// that put each gap at the start of the track after it. Its files are then paired as
    /// leftovers, and with no checksum of their own are only `Unproven`, but the join and the
    /// table of contents together prove the cuts wrong.
    pub fn cut_elsewhere(&self) -> bool {
        self.whole == Some(true)
            && !self.tracks.iter().all(|track| {
                matches!(
                    track.outcome,
                    Outcome::Ripped(_)
                        | Outcome::AccurateRip(_)
                        | Outcome::Silence { .. }
                        | Outcome::Uncut(_)
                )
            })
    }

    /// The file this disc is in whole, an image not cut into tracks, if it is.
    pub fn uncut(&self) -> Option<&Path> {
        self.tracks.iter().find_map(|track| match &track.outcome {
            Outcome::Uncut(path) => Some(path.as_path()),
            _ => None,
        })
    }
}

/// The start of a disc before track 1, which an image has and its CRC counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Pregap {
    /// Silence, this many frames of it, which the split left out, as most do.
    Silence(u64),
    /// A file of its own, the hidden track.
    File(PathBuf),
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FolderReport {
    pub folder: PathBuf,
    pub discs: Vec<Disc>,
    /// Files that are no track of any log here.
    pub strays: Vec<PathBuf>,
    /// Files that couldn't be compared, and why: lossy copies, other formats, damaged files.
    pub uncompared: Vec<(PathBuf, NotCompared)>,
}

/// The rips in a group, which have one table of contents: a disc ripped twice.
struct Group<'a> {
    rips: Vec<(&'a Path, &'a Rip)>,
}

impl Group<'_> {
    fn numbers(&self) -> Vec<u32> {
        let mut numbers: Vec<u32> = self
            .rips
            .iter()
            .flat_map(|(_, rip)| rip.tracks.iter().map(|track| track.number))
            .collect();
        numbers.sort_unstable();
        numbers.dedup();
        numbers
    }

    fn tracks(&self, number: u32) -> impl Iterator<Item = &Track> {
        self.rips
            .iter()
            .flat_map(move |(_, rip)| rip.tracks.iter().filter(move |t| t.number == number))
    }

    fn sectors(&self, number: u32) -> Option<u32> {
        self.rips.iter().find_map(|(_, rip)| rip.sectors(number))
    }

    /// Where track `number` is on the disc, by the table of contents: its first frame, counted from
    /// the disc's first sector, and its length in frames.
    fn place(&self, number: u32) -> Option<(u64, u64)> {
        let toc = self
            .rips
            .iter()
            .find_map(|(_, rip)| rip.toc.iter().find(|toc| toc.number == number))?;
        Some((
            u64::from(toc.start) * FRAMES_PER_SECTOR,
            u64::from(toc.sectors) * FRAMES_PER_SECTOR,
        ))
    }

    fn frames(&self, number: u32) -> Option<u64> {
        self.sectors(number)
            .map(|sectors| u64::from(sectors) * FRAMES_PER_SECTOR)
    }

    /// True if `number` is the first or last track logged, where AccurateRip leaves out sectors at
    /// the ends of the disc.
    fn at_an_end(&self, number: u32) -> bool {
        let numbers: Vec<u32> = self.numbers().into_iter().filter(|&n| n > 0).collect();
        numbers.first() == Some(&number) || numbers.last() == Some(&number)
    }

    /// If the logs prove track `number` was nothing but silence: its length, if they give it. A
    /// CRC of every sample proves the length too, since every length of silence has its own; one
    /// of only the samples that aren't zero is of nothing at all, `00000000`. AccurateRip's
    /// checksums of silence are 0 as well, but not at the ends of a disc, where they leave sectors
    /// out that could have held sound. A CRC is never taken for silence of a length the log doesn't
    /// give: one of the thousands of lengths' CRCs would sooner or later be some real track's.
    fn proven_silence(&self, number: u32) -> Option<Option<u64>> {
        let frames = self.frames(number);
        let logged: Vec<&Track> = self.tracks(number).collect();
        let written = |track: &&Track| [track.copy.or(track.test), track.skip_zero];
        let crcs: Vec<u32> = logged.iter().flat_map(written).flatten().collect();
        if let Some(frames) = frames
            && crcs.contains(&silence_crc(frames))
        {
            return Some(Some(frames));
        }
        if crcs.contains(&0) {
            return Some(frames);
        }
        let silent = logged
            .iter()
            .filter_map(|track| track.accuraterip.as_ref())
            .any(is_silent_claim);
        (silent && !self.at_an_end(number)).then_some(frames)
    }

    /// The length of silence track `number` may be with no file: proven, or at an end of the disc
    /// with an AccurateRip checksum of 0, which only the image's CRC can settle.
    fn maybe_silence(&self, number: u32) -> Option<u64> {
        if let Some(proven) = self.proven_silence(number) {
            return proven;
        }
        let silent = self
            .tracks(number)
            .filter_map(|track| track.accuraterip.as_ref())
            .any(is_silent_claim);
        silent.then(|| self.frames(number)).flatten()
    }

    /// Frames on the disc before its first track, which an image starts with.
    fn pregap(&self) -> u64 {
        self.rips
            .iter()
            .flat_map(|(_, rip)| rip.toc.iter().map(|toc| toc.start))
            .min()
            .map_or(0, |start| u64::from(start) * FRAMES_PER_SECTOR)
    }

    /// Frames from the disc's first sector to the end of its last audio track, which an image of it
    /// holds, if the logs have a table of contents.
    fn image_frames(&self) -> Option<u64> {
        self.rips
            .iter()
            .flat_map(|(_, rip)| &rip.toc)
            .map(|toc| u64::from(toc.start) + u64::from(toc.sectors))
            .max()
            .map(|sectors| sectors * FRAMES_PER_SECTOR)
    }

    fn image_crcs(&self) -> Vec<u32> {
        self.rips
            .iter()
            .filter_map(|(_, rip)| rip.image.as_ref())
            .flat_map(|image| [image.copy, image.test])
            .flatten()
            .collect()
    }

    /// How one file is this disc's image, by the image's CRC: as it is, or after the silence before
    /// track 1, which a join of a split's tracks leaves out. A CRC of `00000000` is passed over,
    /// since silence of any length can give it. The file has to be as long as the table of
    /// contents says, too: a CRC of only the samples that aren't zero, as EAC gives with null
    /// samples left out, says nothing of how much silence there is, and a log doesn't always say
    /// which kind its CRC is. Of a file with no zero samples, both kinds are the same.
    fn image_proof(&self, print: &Fingerprint) -> Option<Option<Pregap>> {
        if self.gives_image((print.crc(), print.crc_skip_zero()), print.frames) {
            return Some(None);
        }
        let pregap = self.pregap();
        let after = [Stretch::Silence(pregap), Stretch::Audio(print)];
        (pregap > 0 && self.gives_image(Fingerprint::played(&after), print.frames + pregap))
            .then_some(Some(Pregap::Silence(pregap)))
    }

    /// True if `hidden`, the hidden track before track 1 in a file of its own, as long as the
    /// pregap, and then `print`, an image from track 1 on, played in turn are this disc's image.
    fn image_after(&self, hidden: &Fingerprint, print: &Fingerprint) -> bool {
        let pregap = self.pregap();
        let frames = pregap + print.frames;
        pregap > 0
            && hidden.frames == pregap
            && self.image_frames().is_none_or(|image| frames == image)
            && self.gives_image(
                Fingerprint::played(&[Stretch::Audio(hidden), Stretch::Audio(print)]),
                frames,
            )
    }

    /// True if audio `frames` long whose CRCs are `(all, nonzero)` is this disc's image, as
    /// `image_proof` says.
    fn gives_image(&self, (all, nonzero): (u32, u32), frames: u64) -> bool {
        self.image_frames().is_none_or(|image| frames == image)
            && self
                .image_crcs()
                .into_iter()
                .filter(|&crc| crc != 0)
                .any(|crc| crc == all || crc == nonzero)
    }

    /// True if a file is as long as an image of this disc, with or without the silence before
    /// track 1.
    fn as_long_as_image(&self, frames: u64) -> bool {
        let pregap = self.pregap();
        self.image_frames()
            .is_some_and(|image| frames == image || (pregap > 0 && frames + pregap == image))
    }

    /// True if a file is the whole of this disc, never cut, by the image's CRC or its length. Of a
    /// disc of more than one track, such a file is no track.
    fn whole_disc(&self, print: &Fingerprint) -> bool {
        self.image_proof(print).is_some() || self.as_long_as_image(print.frames)
    }
}

/// True if an AccurateRip claim is silence's: every checksum it gives is 0.
fn is_silent_claim(claim: &AccurateRip) -> bool {
    (claim.v1.is_some() || claim.v2.is_some())
        && claim.v1.unwrap_or(0) == 0
        && claim.v2.unwrap_or(0) == 0
}

/// The logs in groups, one for each disc, as `compare` takes them.
fn groups(logs: &[(PathBuf, Vec<Rip>)]) -> Vec<Group<'_>> {
    let mut groups: Vec<Group> = Vec::new();
    for (log, rips) in logs {
        for rip in rips {
            let same = groups
                .iter_mut()
                .find(|group| group.rips.iter().any(|(_, other)| same_disc(other, rip)));
            match same {
                Some(group) => group.rips.push((log, rip)),
                None => groups.push(Group {
                    rips: vec![(log, rip)],
                }),
            }
        }
    }
    groups
}

/// True if any track of these logs could have been nothing but silence, so that a file for it
/// might be missing and could be made again. It reads no audio.
pub fn may_have_silence(logs: &[(PathBuf, Vec<Rip>)]) -> bool {
    groups(logs).iter().any(|group| {
        group
            .numbers()
            .into_iter()
            .any(|number| number > 0 && group.maybe_silence(number).is_some())
    })
}

/// True if two rips are of one disc: the tracks both have are in the same places, as a second
/// rip of some of its tracks has them.
fn same_disc(one: &Rip, other: &Rip) -> bool {
    let mut shared = false;
    for toc in &one.toc {
        if let Some(theirs) = other.toc.iter().find(|theirs| theirs.number == toc.number) {
            if theirs != toc {
                return false;
            }
            shared = true;
        }
    }
    shared
}

/// The disc number before the track's at the start of a file's name: the 2 of `02-03. Title`.
pub(crate) fn disc_in_name(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_string_lossy();
    let disc: String = name.chars().take_while(char::is_ascii_digit).collect();
    let after = name[disc.len()..].strip_prefix('-')?;
    let starts_track = after.chars().next().is_some_and(|c| c.is_ascii_digit());
    (!disc.is_empty() && disc.len() <= 2 && starts_track)
        .then(|| disc.parse().ok())
        .flatten()
        .filter(|&disc| disc > 0)
}

/// For each disc of several, which files are its own, where they can be told apart: by the disc
/// number in each one's name, `02-03.`, and by the folder each is in, as Picard gives each disc a
/// folder. A disc's are those the tracks it matched by their audio are among, or failing that, the
/// only files left that are as many as its tracks, or one more, a hidden track's. Only which file a
/// track is paired with, to be said to differ, hangs on this: nothing is proved by it.
fn discs_files(
    discs: &[Disc],
    files: &[(PathBuf, Result<Fingerprint, NotCompared>)],
) -> Vec<Option<Vec<bool>>> {
    let unknown = vec![None; discs.len()];
    let keys: Vec<(Option<&Path>, Option<u32>)> = files
        .iter()
        .map(|(path, _)| (path.parent(), disc_in_name(path)))
        .collect();
    let mut sets = keys.clone();
    sets.sort();
    sets.dedup();
    if discs.len() < 2 || sets.len() < 2 {
        return unknown;
    }
    let set_of = |index: usize| sets.iter().position(|set| *set == keys[index]);
    let mut own: Vec<Option<usize>> = discs
        .iter()
        .map(|disc| {
            let matched: Vec<Option<usize>> = disc
                .tracks
                .iter()
                .filter_map(|track| track.outcome.path())
                .filter_map(|path| files.iter().position(|(file, _)| file == path))
                .map(set_of)
                .collect();
            let first = *matched.first()?;
            matched
                .iter()
                .all(|set| *set == first)
                .then_some(first)
                .flatten()
        })
        .collect();
    loop {
        let mut changed = false;
        for slot in 0..discs.len() {
            if own[slot].is_some() {
                continue;
            }
            let tracks = discs[slot].tracks.iter().filter(|t| t.number > 0).count();
            let fitting: Vec<usize> = (0..sets.len())
                .filter(|set| !own.contains(&Some(*set)))
                .filter(|&set| {
                    let count = keys.iter().filter(|key| **key == sets[set]).count();
                    count == tracks || count == tracks + 1
                })
                .collect();
            if let [set] = fitting[..] {
                own[slot] = Some(set);
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    own.into_iter()
        .map(|set| set.map(|set| keys.iter().map(|key| *key == sets[set]).collect()))
        .collect()
}

/// The track number at the start of a file's name: `05` of `05. Song.flac`, or of `1-05 Song`.
pub(crate) fn number_in_name(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_string_lossy();
    let digits: String = name.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        return None;
    }
    if digits.len() <= 2
        && let Some(after) = name[digits.len()..].strip_prefix('-')
    {
        let track: String = after.chars().take_while(char::is_ascii_digit).collect();
        if !track.is_empty() {
            return track.parse().ok();
        }
    }
    digits.parse().ok()
}

/// What the logs in `folder` make of its files, each with its fingerprint or why it has none.
pub fn compare(
    folder: &Path,
    logs: &[(PathBuf, Vec<super::Rip>)],
    files: &[(PathBuf, Result<Fingerprint, NotCompared>)],
) -> FolderReport {
    let groups = groups(logs);
    let prints: Vec<Option<&Fingerprint>> =
        files.iter().map(|(_, print)| print.as_ref().ok()).collect();
    let mut used = vec![false; files.len()];
    let mut discs: Vec<Disc> = groups
        .iter()
        .map(|group| matched(group, files, &prints, &mut used))
        .collect();

    let theirs = discs_files(&discs, files);
    for ((group, disc), theirs) in groups.iter().zip(&mut discs).zip(&theirs) {
        if disc.image {
            whole_image(group, disc, files, &prints, &mut used, theirs.as_deref());
        }
    }
    // An image never cut is looked for only where whole_image lined up no files, and taken only if
    // no file left over is then paired with a track: tracks with files of their own are judged by
    // them, however good an image beside them is. Until then it's held back from the pairing.
    let uncut: Vec<Option<Uncut>> = groups
        .iter()
        .zip(&discs)
        .zip(&theirs)
        .map(|((group, disc), theirs)| {
            uncut_image(group, disc, files, &prints, &used, theirs.as_deref())
        })
        .collect();
    let held = |found: &Uncut| [Some(found.file), found.hidden].into_iter().flatten();
    for index in uncut.iter().flatten().flat_map(held) {
        used[index] = true;
    }
    for ((group, disc), theirs) in groups.iter().zip(&mut discs).zip(&theirs) {
        pair_the_rest(group, disc, files, &prints, &mut used, theirs.as_deref());
    }
    let mut taken = vec![false; files.len()];
    for (disc, found) in discs.iter_mut().zip(&uncut) {
        let Some(found) = found else {
            continue;
        };
        let untouched = disc.tracks.iter().all(|t| t.outcome == Outcome::Missing);
        if !untouched || held(found).any(|index| taken[index]) {
            continue;
        }
        for index in held(found) {
            taken[index] = true;
        }
        disc.whole = Some(found.whole);
        disc.pregap.clone_from(&found.pregap);
        for track in &mut disc.tracks {
            // The hidden track, if the log has it as track 0, is in the image only if the file
            // holds the pregap: in its own file it's that file, and left out it's left out.
            track.outcome = match found.hidden {
                _ if track.number > 0 || found.holds_pregap => {
                    Outcome::Uncut(files[found.file].0.clone())
                }
                Some(hidden) => Outcome::Ripped(files[hidden].0.clone()),
                None => continue,
            };
        }
    }
    // One held back but not taken is left over, as it was.
    for index in uncut.iter().flatten().flat_map(held) {
        used[index] = taken[index];
    }
    for (group, disc) in groups.iter().zip(&mut discs) {
        // What's still missing may be silence, which loses nothing. The hidden track before track 1
        // goes by its own rule, below.
        for track in &mut disc.tracks {
            if track.number > 0
                && track.outcome == Outcome::Missing
                && let Some(frames) = group.proven_silence(track.number)
            {
                track.outcome = Outcome::Silence { frames };
            }
        }
        // Unless it's all the log has, as of a range of the pregap alone: then it's missing.
        let others = disc.tracks.iter().any(|track| track.number > 0);
        let hidden =
            |track: &TrackReport| others && track.number == 0 && track.outcome == Outcome::Missing;
        disc.hidden_left_out = disc.tracks.iter().any(hidden);
        disc.tracks.retain(|track| !hidden(track));
    }

    let mut report = FolderReport {
        folder: folder.to_path_buf(),
        discs,
        ..FolderReport::default()
    };
    for ((path, print), used) in files.iter().zip(used) {
        match print {
            Err(why) => report.uncompared.push((path.clone(), why.clone())),
            Ok(_) if !used => report.strays.push(path.clone()),
            Ok(_) => {}
        }
    }
    report
}

/// Which track a file is wanted for, and from which files.
struct Want<'a> {
    number: u32,
    /// Only a file with the track's number at the start of its name.
    named: bool,
    /// The files the disc has taken, which it can't take again.
    mine: &'a [bool],
}

/// The file for a track among those whose audio passes `test`, leaving out any its disc has taken.
/// Of files with the same audio, as silent tracks often are, one no disc has taken comes first, the
/// one with the track's number at the start of its name first of those, then the first by name.
/// Only failing that is a file another disc took shared, as two discs can share a track.
fn pick(
    files: &[(PathBuf, Result<Fingerprint, NotCompared>)],
    prints: &[Option<&Fingerprint>],
    used: &[bool],
    want: &Want,
    test: &dyn Fn(&Fingerprint) -> bool,
) -> Option<usize> {
    let numbered = |index: usize| number_in_name(&files[index].0) == Some(want.number);
    let fits: Vec<usize> = (0..prints.len())
        .filter(|&index| !want.mine[index] && (!want.named || numbered(index)))
        .filter(|&index| prints[index].is_some_and(test))
        .collect();
    fits.iter()
        .copied()
        .filter(|&index| !used[index])
        .min_by_key(|&index| (!numbered(index), index))
        .or_else(|| fits.first().copied())
}

/// A disc with each track matched to a file by its audio, where one is.
fn matched(
    group: &Group,
    files: &[(PathBuf, Result<Fingerprint, NotCompared>)],
    prints: &[Option<&Fingerprint>],
    used: &mut [bool],
) -> Disc {
    let (_, first) = group.rips[0];
    let numbers = group.numbers();
    let mut outcomes: Vec<Option<Outcome>> = vec![None; numbers.len()];
    // The files this disc has taken: one file is never two of its tracks.
    let mut mine = vec![false; files.len()];
    // First each track takes a file with its own number in its name, then the rest share out what's
    // left: with silent tracks alike and one deleted, the next one's file isn't the gap's.
    for named in [true, false] {
        for (slot, &number) in numbers.iter().enumerate() {
            if outcomes[slot].is_some() {
                continue;
            }
            let logged: Vec<&Track> = group.tracks(number).collect();
            // A claim that's silence's fits silence of any length, so the length has to be right.
            let length = group.frames(number);
            let as_long = |print: &Fingerprint| length.is_none_or(|frames| print.frames == frames);
            let by = |test: &dyn Fn(&Fingerprint) -> bool| {
                let wanted = Want {
                    number,
                    named,
                    mine: &mine,
                };
                pick(files, prints, used, &wanted, test)
            };
            let crc = by(&|print| {
                logged.iter().any(|track| {
                    track
                        .crcs()
                        .any(|crc| print.has_crc(crc) && (crc != 0 || as_long(print)))
                })
            });
            let found = if let Some(index) = crc {
                Some((index, Outcome::Ripped(files[index].0.clone())))
            } else {
                by(&|print| {
                    logged
                        .iter()
                        .filter_map(|track| track.accuraterip.as_ref())
                        .any(|claim| {
                            print.has_accuraterip(claim)
                                && (!is_silent_claim(claim) || as_long(print))
                        })
                })
                .map(|index| (index, Outcome::AccurateRip(files[index].0.clone())))
            };
            if let Some((index, outcome)) = found {
                used[index] = true;
                mine[index] = true;
                outcomes[slot] = Some(outcome);
            }
        }
    }
    let mut tracks = Vec::new();
    for (number, outcome) in numbers.into_iter().zip(outcomes) {
        let logged: Vec<&Track> = group.tracks(number).collect();
        let verdict = logged
            .iter()
            .filter_map(|track| track.accuraterip)
            .min_by_key(|claim| match claim.verdict {
                Verdict::Accurate => 0,
                Verdict::NotAccurate => 1,
                Verdict::NotInDatabase => 2,
                Verdict::Unknown => 3,
            })
            .map(|claim| (claim.verdict, claim.confidence));
        tracks.push(TrackReport {
            number,
            filename: logged.iter().find_map(|track| track.filename.clone()),
            outcome: outcome.unwrap_or(Outcome::Missing),
            accuraterip: verdict,
        });
    }
    Disc {
        logs: {
            let mut logs: Vec<PathBuf> = group
                .rips
                .iter()
                .map(|(log, _)| log.to_path_buf())
                .collect();
            logs.dedup();
            logs
        },
        ripper: first.describe(),
        image: group.rips.iter().any(|(_, rip)| rip.image.is_some()),
        whole: None,
        tracks,
        hidden_left_out: false,
        pregap: None,
        no_toc: group.rips.iter().all(|(_, rip)| rip.toc.is_empty()),
        range: group.rips.iter().any(|(_, rip)| {
            rip.image
                .as_ref()
                .is_some_and(|image| image.range.is_some())
        }),
    }
}

/// Checks an image's CRC against its tracks played in order: the files its tracks matched, or if
/// some had no AccurateRip checksum to match by, the files no other disc took, in name order. An
/// image starts at the disc's first sector, so if track 1 starts later, its CRC can count a pregap
/// no track holds: a file of its own as long as the pregap, the hidden track, or failing that the
/// silence a split leaves out.
fn whole_image(
    group: &Group,
    disc: &mut Disc,
    files: &[(PathBuf, Result<Fingerprint, NotCompared>)],
    prints: &[Option<&Fingerprint>],
    used: &mut [bool],
    theirs: Option<&[bool]>,
) {
    let crcs = group.image_crcs();
    if crcs.is_empty() {
        return;
    }
    if disc.tracks.is_empty() {
        image_without_toc(disc, files, prints, used, theirs, &crcs);
        return;
    }
    // First with a file for every track; then, if there's a track that may be silence with no
    // file, with its silence where it was, which only the image's CRC can prove.
    let none = vec![None; disc.tracks.len()];
    let quiet: Vec<Option<u64>> = disc
        .tracks
        .iter()
        .map(|track| {
            let missing = track.outcome == Outcome::Missing && track.number > 0;
            missing.then(|| group.maybe_silence(track.number)).flatten()
        })
        .collect();
    let mut attempts = vec![&none];
    if quiet.iter().any(Option::is_some) {
        attempts.push(&quiet);
    }
    let mut lined_up = false;
    for silences in attempts {
        let Some((order, found)) =
            line_up(group, disc, files, prints, used, silences, &crcs, theirs)
        else {
            continue;
        };
        lined_up = true;
        let Some(pregap) = found else {
            continue;
        };
        disc.whole = Some(true);
        disc.pregap = pregap;
        if let Some(Pregap::File(path)) = &disc.pregap
            && let Some(index) = files.iter().position(|(file, _)| file == path)
        {
            used[index] = true;
        }
        let fits = in_place(
            group,
            disc,
            &order,
            silences,
            prints,
            disc.pregap.as_ref(),
            files,
        );
        for (((track, slot), silence), fits) in
            disc.tracks.iter_mut().zip(order).zip(silences).zip(fits)
        {
            track.outcome = match slot {
                // The join proves every sample is there, but a track is only its file if the file
                // is where the table of contents puts the track. One cut elsewhere, as by a split
                // that put each gap at the start of the next track, is paired with the rest.
                Some(_) if !fits => continue,
                Some(index) => {
                    used[index] = true;
                    Outcome::Ripped(files[index].0.clone())
                }
                None => Outcome::Silence { frames: *silence },
            };
        }
        return;
    }
    if lined_up {
        disc.whole = Some(false);
    }
}

/// An image whose log has no table of contents, as EAC 0.95 wrote for a range it was given to rip:
/// nothing says how many tracks it had or where each starts, so they're the files no other disc
/// took, in name order with its numbers by their value, if their join gives its CRC. Each is then bit for bit its stretch of the
/// rip, cut wherever its split cut it, which nothing here can check. If they don't give it they
/// aren't the rip, and with no file left the rip isn't here.
///
/// Files of more than one disc, by the folder each is in and the disc number in its name, as
/// Picard gives each disc a folder, are tried a disc at a time first, the log's own folder's
/// first, and only then all together: a disc beside with no log of its own isn't this rip, and
/// its files in the join used to make it fail. A join that gives the CRC proves its files however
/// they were picked.
fn image_without_toc(
    disc: &mut Disc,
    files: &[(PathBuf, Result<Fingerprint, NotCompared>)],
    prints: &[Option<&Fingerprint>],
    used: &mut [bool],
    theirs: Option<&[bool]>,
    crcs: &[u32],
) {
    let mut left: Vec<usize> = (0..files.len())
        .filter(|&index| {
            !used[index] && prints[index].is_some() && theirs.is_none_or(|theirs| theirs[index])
        })
        .collect();
    if left.is_empty() {
        return;
    }
    left.sort_by(|&a, &b| crate::compare::natural(&files[a].0, &files[b].0));
    let disc_of = |index: usize| (files[index].0.parent(), disc_in_name(&files[index].0));
    let mut sets: Vec<(Option<&Path>, Option<u32>)> =
        left.iter().map(|&index| disc_of(index)).collect();
    sets.sort();
    sets.dedup();
    let beside_log = |folder: Option<&Path>| disc.logs.iter().any(|log| log.parent() == folder);
    sets.sort_by_key(|(folder, _)| !beside_log(*folder));
    let mut tries: Vec<Vec<usize>> = Vec::new();
    if sets.len() > 1 {
        for set in &sets {
            tries.push(
                left.iter()
                    .copied()
                    .filter(|&index| disc_of(index) == *set)
                    .collect(),
            );
        }
    }
    tries.push(left);
    let gives = |run: &[usize]| {
        let stretches: Vec<Stretch> = run
            .iter()
            .filter_map(|&index| prints[index].map(Stretch::Audio))
            .collect();
        let (all, nonzero) = Fingerprint::played(&stretches);
        crcs.iter().any(|&crc| crc == all || crc == nonzero)
    };
    let found = tries.into_iter().find(|run| gives(run));
    disc.whole = Some(found.is_some());
    let Some(run) = found else {
        return;
    };
    disc.tracks = run
        .iter()
        .zip(1..)
        .map(|(&index, number)| {
            used[index] = true;
            TrackReport {
                number,
                filename: None,
                outcome: Outcome::Ripped(files[index].0.clone()),
                accuraterip: None,
            }
        })
        .collect();
}

/// The one file of a whole disc, an image never cut into tracks: which file, whether it's the image
/// the log's CRC is of, and how it kept the silence before track 1.
struct Uncut {
    file: usize,
    whole: bool,
    pregap: Option<Pregap>,
    /// The hidden track's own file, before the image, if that's how the pregap was kept.
    hidden: Option<usize>,
    /// True if the file holds the pregap before track 1, and so the hidden track, if the log has
    /// one as track 0.
    holds_pregap: bool,
}

/// Looks for an image of several tracks, none of which matched a file or lined up with others
/// into an image, in one file never cut into tracks, as a rip with its CUE sheet is kept: a file
/// left over whose CRC is the image's, as it is or after the silence before track 1; or failing
/// that, one as long as the image, with or without that silence, which then isn't the image: of
/// two copies, the first by name. Of several discs, one whose files are known looks only among
/// those. Of a disc of one track, the file is the track, and `whole_image` has it.
fn uncut_image(
    group: &Group,
    disc: &Disc,
    files: &[(PathBuf, Result<Fingerprint, NotCompared>)],
    prints: &[Option<&Fingerprint>],
    used: &[bool],
    theirs: Option<&[bool]>,
) -> Option<Uncut> {
    let several = disc.tracks.iter().filter(|track| track.number > 0).count() > 1;
    let untouched = disc.tracks.iter().all(|t| t.outcome == Outcome::Missing);
    if !disc.image || disc.whole.is_some() || !several || !untouched {
        return None;
    }
    let mut left: Vec<usize> = (0..files.len())
        .filter(|&index| {
            !used[index] && prints[index].is_some() && theirs.is_none_or(|theirs| theirs[index])
        })
        .collect();
    left.sort_by(|&a, &b| files[a].0.cmp(&files[b].0));
    let proved = left
        .iter()
        .find_map(|&index| Some((index, group.image_proof(prints[index]?)?)));
    if let Some((file, pregap)) = proved {
        return Some(Uncut {
            file,
            whole: true,
            holds_pregap: pregap.is_none(),
            pregap,
            hidden: None,
        });
    }
    // The hidden track in a file of its own, and the image from track 1 on, as a split's tracks
    // can keep it: played in turn, they're the image. The image alone used to be taken for one
    // that isn't the rip, by its length without the pregap.
    let after_hidden = left.iter().find_map(|&hidden| {
        let before = prints[hidden]?;
        let file = left.iter().copied().find(|&file| {
            file != hidden && prints[file].is_some_and(|print| group.image_after(before, print))
        })?;
        Some((hidden, file))
    });
    if let Some((hidden, file)) = after_hidden {
        return Some(Uncut {
            file,
            whole: true,
            pregap: Some(Pregap::File(files[hidden].0.clone())),
            hidden: Some(hidden),
            holds_pregap: false,
        });
    }
    // A second copy as long, as a WAV beside its FLAC is, can't hide that the first isn't the rip.
    let file = left
        .into_iter()
        .find(|&index| prints[index].is_some_and(|print| group.as_long_as_image(print.frames)))?;
    Some(Uncut {
        file,
        whole: false,
        pregap: None,
        hidden: None,
        holds_pregap: prints[file].is_some_and(|print| Some(print.frames) == group.image_frames()),
    })
}

/// For each of an image's tracks, lined up as `slots` with `silences` where there's no file,
/// whether its file is exactly where the table of contents puts its track: no sample early or
/// late, and none too many or too few. The first track's file can start at the disc's first
/// sector, with the pregap before it, if the pregap had no file and no silence of its own. Every
/// one fits if the logs have no table of contents to say.
fn in_place(
    group: &Group,
    disc: &Disc,
    slots: &[Option<usize>],
    silences: &[Option<u64>],
    prints: &[Option<&Fingerprint>],
    pregap: Option<&Pregap>,
    files: &[(PathBuf, Result<Fingerprint, NotCompared>)],
) -> Vec<bool> {
    let all = vec![true; slots.len()];
    let places: Option<Vec<(u64, u64)>> = disc
        .tracks
        .iter()
        .map(|track| group.place(track.number))
        .collect();
    let Some(places) = places else {
        return all;
    };
    let Some(&(first, _)) = places.first() else {
        return all;
    };
    // Where the first track starts in the files played in turn, after a pregap's file or silence,
    // or within the first file, which then holds the pregap too.
    let pregap_frames = match pregap {
        Some(Pregap::File(path)) => files
            .iter()
            .position(|(file, _)| file == path)
            .and_then(|index| prints[index])
            .map_or(0, |print| print.frames),
        Some(Pregap::Silence(frames)) => *frames,
        None => 0,
    };
    let starts_at = if pregap.is_some() {
        pregap_frames
    } else {
        group.pregap()
    };
    let mut at = pregap_frames;
    slots
        .iter()
        .zip(silences)
        .zip(&places)
        .enumerate()
        .map(|(index, ((slot, silence), &(start, length)))| {
            let frames = match slot {
                Some(file) => prints[*file].map_or(0, |print| print.frames),
                None => silence.unwrap_or(length),
            };
            let (begins, ends) = (at, at + frames);
            at = ends;
            let wanted = starts_at + (start - first.min(start));
            let whole_first = index == 0 && pregap.is_none() && begins == 0;
            (begins == wanted || whole_first) && ends == wanted + length
        })
        .collect()
}

/// The files for an image's tracks in order, `None` where `silences` has silence with no file,
/// and whether, played in turn, they give one of `crcs`: with a hidden track's file before them,
/// as they are, or after the pregap's silence. `None` if the files can't be lined up at all. Of a
/// disc of several tracks, a file that's the whole disc is no track, so an image kept beside the
/// tracks cut from it is never lined up as one of them, and can't hide that they don't join.
#[allow(clippy::type_complexity)]
#[allow(clippy::too_many_arguments)]
fn line_up(
    group: &Group,
    disc: &Disc,
    files: &[(PathBuf, Result<Fingerprint, NotCompared>)],
    prints: &[Option<&Fingerprint>],
    used: &[bool],
    silences: &[Option<u64>],
    crcs: &[u32],
    theirs: Option<&[bool]>,
) -> Option<(Vec<Option<usize>>, Option<Option<Pregap>>)> {
    // Of several discs, one whose files are known is lined up from those alone.
    let its_own = |index: usize| theirs.is_none_or(|theirs| theirs[index]);
    let pregap = group.pregap();
    let is_pregap = |index: usize| pregap > 0 && prints[index].is_some_and(|p| p.frames == pregap);
    let index_of = |path: &Path| files.iter().position(|(file, _)| file == path);
    let needs_file: Vec<bool> = silences.iter().map(Option::is_none).collect();
    let wanted = needs_file.iter().filter(|&&needs| needs).count();
    let all_matched = disc
        .tracks
        .iter()
        .zip(&needs_file)
        .all(|(track, &needs)| !needs || track.outcome.path().is_some());
    let mut by_name: Vec<usize> = (0..files.len()).collect();
    by_name.sort_by(|&a, &b| crate::compare::natural(&files[a].0, &files[b].0));
    let (order, hidden): (Vec<usize>, Vec<usize>) = if all_matched {
        let order: Vec<usize> = disc
            .tracks
            .iter()
            .zip(&needs_file)
            .filter(|(_, needs)| **needs)
            .filter_map(|(track, _)| index_of(track.outcome.path()?))
            .collect();
        let hidden = by_name
            .iter()
            .copied()
            .filter(|&index| {
                !used[index] && !order.contains(&index) && is_pregap(index) && its_own(index)
            })
            .collect();
        (order, hidden)
    } else {
        let mine: Vec<usize> = disc
            .tracks
            .iter()
            .filter_map(|track| index_of(track.outcome.path()?))
            .collect();
        let several = disc.tracks.iter().filter(|track| track.number > 0).count() > 1;
        let mut free: Vec<usize> = by_name
            .iter()
            .copied()
            .filter(|&index| {
                prints[index].is_some_and(|print| !(several && group.whole_disc(print)))
                    && (!used[index] || mine.contains(&index))
                    && its_own(index)
            })
            .collect();
        // One file more than the tracks, first by name and as long as the pregap: its own file.
        let hidden = if free.len() == wanted + 1 && is_pregap(free[0]) {
            vec![free.remove(0)]
        } else {
            Vec::new()
        };
        (free, hidden)
    };
    // The join of the files in `order`, after one of `hidden` as the pregap's own file if it gives
    // the CRC: their slots, and the pregap the CRC was found with, if it was.
    let join = |order: &[usize], hidden: &[usize]| {
        let mut files_in_turn = order.iter();
        let slots: Vec<Option<usize>> = needs_file
            .iter()
            .map(|&needs| {
                if needs {
                    files_in_turn.next().copied()
                } else {
                    None
                }
            })
            .collect();
        let stretches: Vec<Stretch> = slots
            .iter()
            .zip(silences)
            .filter_map(|(slot, silence)| match (slot, silence) {
                (Some(index), _) => prints[*index].map(Stretch::Audio),
                (None, Some(frames)) => Some(Stretch::Silence(*frames)),
                (None, None) => None,
            })
            .collect();
        let gives =
            |(all, nonzero): (u32, u32)| crcs.iter().any(|&crc| crc == all || crc == nonzero);
        let after = |first: Stretch<'_>| -> (u32, u32) {
            let mut all = vec![first];
            all.extend(stretches.iter().copied());
            Fingerprint::played(&all)
        };
        let found = hidden
            .iter()
            .find_map(|&index| {
                let print = prints[index]?;
                gives(after(Stretch::Audio(print)))
                    .then(|| Some(Pregap::File(files[index].0.clone())))
            })
            .or_else(|| gives(Fingerprint::played(&stretches)).then_some(None))
            .or_else(|| {
                (pregap > 0 && gives(after(Stretch::Silence(pregap))))
                    .then_some(Some(Pregap::Silence(pregap)))
            });
        (slots, found)
    };
    if order.len() == wanted {
        return Some(join(&order, &hidden));
    }
    if all_matched || order.len() < wanted || wanted == 0 {
        return None;
    }
    // More files than tracks, as in a folder of several discs' tracks whose logs have nothing to
    // place them by: the tracks are the one run of that many files, in name order, whose join is
    // the image, with the file before it as the pregap's if it's that long. Two runs that both
    // give it are no answer.
    let mut proved = None;
    for start in 0..=order.len() - wanted {
        let before: Vec<usize> = start
            .checked_sub(1)
            .map(|index| order[index])
            .filter(|&index| is_pregap(index))
            .into_iter()
            .collect();
        let (slots, found) = join(&order[start..start + wanted], &before);
        if found.is_some() {
            if proved.is_some() {
                return None;
            }
            proved = Some((slots, found));
        }
    }
    proved
}

/// Pairs each track nothing matched with the file left over that has its length, or failing
/// that its number, if only one does.
fn pair_the_rest(
    group: &Group,
    disc: &mut Disc,
    files: &[(PathBuf, Result<Fingerprint, NotCompared>)],
    prints: &[Option<&Fingerprint>],
    used: &mut [bool],
    theirs: Option<&[bool]>,
) {
    for track in &mut disc.tracks {
        if track.outcome != Outcome::Missing {
            continue;
        }
        let free = |index: &usize| {
            !used[*index] && prints[*index].is_some() && theirs.is_none_or(|theirs| theirs[*index])
        };
        let length = group
            .sectors(track.number)
            .map(|sectors| u64::from(sectors) * FRAMES_PER_SECTOR);
        let by_length: Vec<usize> = (0..files.len())
            .filter(free)
            .filter(|&index| {
                length.is_some_and(|frames| prints[index].is_some_and(|p| p.frames == frames))
            })
            .collect();
        let by_number: Vec<usize> = (0..files.len())
            .filter(free)
            .filter(|&index| number_in_name(&files[index].0) == Some(track.number))
            .collect();
        let index = match (by_length.as_slice(), by_number.as_slice()) {
            ([one], _) | (_, [one]) => *one,
            _ => continue,
        };
        used[index] = true;
        let path = files[index].0.clone();
        let proof = group.tracks(track.number).any(|logged| {
            logged.crcs().next().is_some()
                || logged
                    .accuraterip
                    .is_some_and(|ar| ar.v1.is_some() || ar.v2.is_some())
        });
        // Without a checksum of its own, a track of an image that isn't whole could be any of them.
        track.outcome = if proof {
            Outcome::Differs {
                path,
                frames: prints[index].map_or(0, |print| print.frames),
                ripped: length,
            }
        } else {
            Outcome::Unproven(path)
        };
    }
}

#[cfg(test)]
mod tests {
    use super::super::audio::of_samples;
    use super::super::{AccurateRip, Image, Ripper, Toc};
    use super::*;

    fn samples(frames: usize, seed: u8) -> Vec<u8> {
        (0..frames * 4)
            .map(|i| (i as u8).wrapping_mul(seed).wrapping_add(seed))
            .collect()
    }

    fn file(name: &str, bytes: &[u8]) -> (PathBuf, Result<Fingerprint, NotCompared>) {
        (PathBuf::from(name), Ok(of_samples(bytes)))
    }

    fn track(number: u32, copy: Option<u32>) -> Track {
        Track {
            number,
            copy,
            ..Track::default()
        }
    }

    fn rip(tracks: Vec<Track>) -> Rip {
        Rip {
            ripper: Some(Ripper::Eac),
            version: Some("V1.3".to_string()),
            tracks,
            ..Rip::default()
        }
    }

    fn compared(log: Rip, files: &[(PathBuf, Result<Fingerprint, NotCompared>)]) -> FolderReport {
        compare(
            Path::new("album"),
            &[(PathBuf::from("rip.log"), vec![log])],
            files,
        )
    }

    fn with_sectors(track: Track, sectors: u32) -> Track {
        Track {
            sectors: Some(sectors),
            ..track
        }
    }

    #[test]
    fn tracks_with_the_same_audio_each_get_a_file_of_their_own() {
        // An album's silent tracks: one second each, every one the same audio. One file was every
        // track, and the rest were in no log.
        let silence = vec![0u8; 588 * 75 * 4];
        let crc = crc32fast::hash(&silence);
        let music = samples(3000, 3);
        let log = rip(vec![
            track(1, Some(crc32fast::hash(&music))),
            with_sectors(track(2, Some(crc)), 75),
            with_sectors(track(3, Some(crc)), 75),
            with_sectors(track(4, Some(crc)), 75),
        ]);
        let files = [
            file("01. Music.flac", &music),
            file("02. [silence].flac", &silence),
            file("04. [silence].flac", &silence),
            file("03. [silence].flac", &silence),
        ];
        let report = compared(log, &files);
        let paths: Vec<Option<&Path>> = report.discs[0]
            .tracks
            .iter()
            .map(|track| track.outcome.path())
            .collect();
        assert_eq!(
            paths,
            [
                Some(Path::new("01. Music.flac")),
                Some(Path::new("02. [silence].flac")),
                Some(Path::new("03. [silence].flac")),
                Some(Path::new("04. [silence].flac")),
            ]
        );
        assert!(report.strays.is_empty(), "{:?}", report.strays);
        // With one in the middle gone, the next one's file is still the next one's.
        let report = compared(
            rip(vec![
                track(1, Some(crc32fast::hash(&music))),
                with_sectors(track(2, Some(crc)), 75),
                with_sectors(track(3, Some(crc)), 75),
                with_sectors(track(4, Some(crc)), 75),
            ]),
            &[
                file("01. Music.flac", &music),
                file("02. [silence].flac", &silence),
                file("04. [silence].flac", &silence),
            ],
        );
        let outcomes: Vec<&Outcome> = report.discs[0].tracks.iter().map(|t| &t.outcome).collect();
        assert_eq!(
            outcomes[1..],
            [
                &Outcome::Ripped(PathBuf::from("02. [silence].flac")),
                &Outcome::Silence {
                    frames: Some(75 * FRAMES_PER_SECTOR)
                },
                &Outcome::Ripped(PathBuf::from("04. [silence].flac")),
            ]
        );
    }

    #[test]
    fn a_missing_track_its_log_proves_silent_has_lost_nothing() {
        let music = samples(3000, 3);
        let frames = 31 * FRAMES_PER_SECTOR;
        // A real Enhanced CD's track 16: 31 sectors after the data session, CRC 66A7698D.
        assert_eq!(silence_crc(frames), 0x66A7_698D);
        let log = rip(vec![
            track(1, Some(crc32fast::hash(&music))),
            with_sectors(track(16, Some(0x66A7_698D)), 31),
        ]);
        let report = compared(log, &[file("01.flac", &music)]);
        assert_eq!(
            report.discs[0].tracks[1].outcome,
            Outcome::Silence {
                frames: Some(frames)
            }
        );
        // A CRC of nothing but zeros that the log gives no length for isn't taken for silence:
        // some length's would sooner or later be a real track's.
        let log = rip(vec![
            track(1, Some(crc32fast::hash(&music))),
            track(2, Some(0x66A7_698D)),
        ]);
        let report = compared(log, &[file("01.flac", &music)]);
        assert_eq!(report.discs[0].tracks[1].outcome, Outcome::Missing);
    }

    #[test]
    fn a_crc_of_no_samples_but_zeros_is_silence_of_the_logged_length() {
        // EAC with null samples left out of its CRCs: silence's is 00000000, at any length.
        let music = samples(3000, 3);
        let log = rip(vec![
            track(1, Some(crc32fast::hash(&music))),
            with_sectors(track(2, Some(0)), 40),
            track(3, Some(0)),
        ]);
        let report = compared(log, &[file("01.flac", &music)]);
        assert_eq!(
            report.discs[0].tracks[1].outcome,
            Outcome::Silence {
                frames: Some(40 * FRAMES_PER_SECTOR)
            }
        );
        assert_eq!(
            report.discs[0].tracks[2].outcome,
            Outcome::Silence { frames: None }
        );
        // A silent file of another length isn't the track, though its zeros give 00000000 too.
        let wrong = vec![0u8; 41 * 588 * 4];
        let log = rip(vec![
            track(1, Some(crc32fast::hash(&music))),
            with_sectors(track(2, Some(0)), 40),
        ]);
        let report = compared(log, &[file("01.flac", &music), file("02.flac", &wrong)]);
        assert!(!matches!(
            report.discs[0].tracks[1].outcome,
            Outcome::Ripped(_)
        ));
    }

    #[test]
    fn accuraterip_of_zero_is_silence_only_away_from_the_ends() {
        let silent = AccurateRip {
            v1: Some(0),
            v2: Some(0),
            verdict: Verdict::Accurate,
            confidence: Some(3),
        };
        let ar_only = |number: u32| Track {
            accuraterip: Some(silent),
            ..with_sectors(track(number, None), 20)
        };
        let music = samples(3000, 3);
        let log = rip(vec![
            track(1, Some(crc32fast::hash(&music))),
            ar_only(2),
            track(3, Some(crc32fast::hash(&music) ^ 1)),
            ar_only(4),
        ]);
        let report = compared(log, &[file("01.flac", &music)]);
        let outcomes: Vec<&Outcome> = report.discs[0].tracks.iter().map(|t| &t.outcome).collect();
        // Track 4 is the last, where AccurateRip leaves sectors out that could hold sound.
        assert_eq!(
            outcomes[1],
            &Outcome::Silence {
                frames: Some(20 * FRAMES_PER_SECTOR)
            }
        );
        assert_eq!(outcomes[3], &Outcome::Missing);
        // And a silent file has to be the length to be the track by AccurateRip.
        let log = rip(vec![
            track(1, Some(crc32fast::hash(&music))),
            ar_only(2),
            track(3, Some(crc32fast::hash(&music) ^ 1)),
        ]);
        let short = vec![0u8; 19 * 588 * 4];
        let right = vec![0u8; 20 * 588 * 4];
        let report = compared(
            log.clone(),
            &[file("01.flac", &music), file("02.flac", &short)],
        );
        assert!(!matches!(
            report.discs[0].tracks[1].outcome,
            Outcome::AccurateRip(_)
        ));
        let report = compared(log, &[file("01.flac", &music), file("02.flac", &right)]);
        assert_eq!(
            report.discs[0].tracks[1].outcome,
            Outcome::AccurateRip(PathBuf::from("02.flac"))
        );
    }

    #[test]
    fn an_image_missing_a_silent_track_is_whole_with_its_silence_put_back() {
        // A track at either end of an image has only AccurateRip's 0 to say it's silent, which
        // only the image's CRC can settle.
        let (one, two) = (samples(588 * 9, 3), samples(588 * 8, 5));
        let silence = vec![0u8; 588 * 4 * 4];
        let image: Vec<u8> = [one.clone(), two.clone(), silence].concat();
        let ar = |bytes: &[u8], at: usize| AccurateRip {
            v2: Some(of_samples(bytes).accuraterip[at].1),
            verdict: Verdict::Accurate,
            confidence: Some(4),
            ..AccurateRip::default()
        };
        let toc = vec![
            Toc {
                number: 1,
                start: 0,
                sectors: 9,
            },
            Toc {
                number: 2,
                start: 9,
                sectors: 8,
            },
            Toc {
                number: 3,
                start: 17,
                sectors: 4,
            },
        ];
        let log = Rip {
            toc,
            tracks: vec![
                Track {
                    accuraterip: Some(ar(&one, 1)),
                    ..track(1, None)
                },
                Track {
                    accuraterip: Some(ar(&two, 0)),
                    ..track(2, None)
                },
                Track {
                    accuraterip: Some(AccurateRip {
                        v1: Some(0),
                        v2: Some(0),
                        ..AccurateRip::default()
                    }),
                    ..track(3, None)
                },
            ],
            image: Some(Image {
                copy: Some(crc32fast::hash(&image)),
                ..Image::default()
            }),
            ..rip(Vec::new())
        };
        let report = compared(log.clone(), &[file("01.flac", &one), file("02.flac", &two)]);
        let disc = &report.discs[0];
        assert_eq!(disc.whole, Some(true));
        assert_eq!(
            disc.tracks[0].outcome,
            Outcome::Ripped(PathBuf::from("01.flac"))
        );
        assert_eq!(
            disc.tracks[1].outcome,
            Outcome::Ripped(PathBuf::from("02.flac"))
        );
        assert_eq!(
            disc.tracks[2].outcome,
            Outcome::Silence {
                frames: Some(4 * FRAMES_PER_SECTOR)
            }
        );
        // Had it been sound, the image's CRC would say so.
        let report = compared(log, &[file("01.flac", &one), file("02.flac", &one)]);
        assert_ne!(report.discs[0].whole, Some(true));
    }

    #[test]
    fn matches_files_by_their_audio_whatever_their_names() {
        let (one, two, three) = (samples(3000, 3), samples(4000, 5), samples(588 * 7, 7));
        let log = rip(vec![
            track(1, Some(crc32fast::hash(&one))),
            track(2, Some(crc32fast::hash(&two))),
            Track {
                sectors: Some(7),
                ..track(3, Some(0xDEAD_BEEF))
            },
            track(4, Some(0x1234_5678)),
        ]);
        let files = [
            file("Zed - renamed.flac", &two),
            file("03 changed.flac", &three),
            file("a.flac", &one),
            file("bonus.flac", &samples(100, 9)),
            (
                PathBuf::from("01.mp3"),
                Err(NotCompared {
                    why: "it's lossy".to_string(),
                    broken: false,
                }),
            ),
        ];
        let report = compare(
            Path::new("album"),
            &[(PathBuf::from("rip.log"), vec![log])],
            &files,
        );
        let outcomes: Vec<&Outcome> = report.discs[0].tracks.iter().map(|t| &t.outcome).collect();
        assert_eq!(
            outcomes,
            [
                &Outcome::Ripped(PathBuf::from("a.flac")),
                &Outcome::Ripped(PathBuf::from("Zed - renamed.flac")),
                &Outcome::Differs {
                    path: PathBuf::from("03 changed.flac"),
                    frames: 588 * 7,
                    ripped: Some(588 * 7),
                },
                &Outcome::Missing,
            ]
        );
        assert_eq!(report.strays, [PathBuf::from("bonus.flac")]);
        assert_eq!(report.uncompared.len(), 1);
    }

    /// An image rip of tracks `lengths` long in sectors, with nothing but the image's CRC, as
    /// some real logs have.
    fn bare_image(tracks: &[Vec<u8>]) -> Rip {
        let mut start = 0;
        let toc = tracks
            .iter()
            .enumerate()
            .map(|(index, bytes)| {
                let sectors = (bytes.len() / 4 / 588) as u32;
                start += sectors;
                Toc {
                    number: index as u32 + 1,
                    start: start - sectors,
                    sectors,
                }
            })
            .collect();
        Rip {
            toc,
            image: Some(Image {
                copy: Some(crc32fast::hash(&tracks.concat())),
                ..Image::default()
            }),
            ..rip((1..=tracks.len() as u32).map(|n| track(n, None)).collect())
        }
    }

    #[test]
    fn several_discs_in_one_folder_are_each_the_run_of_files_their_crc_is_of() {
        let one = [samples(588 * 9, 3), samples(588 * 11, 5)];
        let two = [
            samples(588 * 7, 7),
            samples(588 * 5, 9),
            samples(588 * 6, 11),
        ];
        let logs = [
            (PathBuf::from("CD1.log"), vec![bare_image(&one)]),
            (PathBuf::from("CD2.log"), vec![bare_image(&two)]),
        ];
        let files = [
            file("01-01.flac", &one[0]),
            file("01-02.flac", &one[1]),
            file("02-01.flac", &two[0]),
            file("02-02.flac", &two[1]),
            file("02-03.flac", &two[2]),
        ];
        let report = compare(Path::new("album"), &logs, &files);
        for (disc, names) in report.discs.iter().zip([&files[..2], &files[2..]]) {
            assert_eq!(disc.whole, Some(true));
            let outcomes: Vec<_> = disc.tracks.iter().map(|track| &track.outcome).collect();
            let ripped: Vec<_> = names
                .iter()
                .map(|(path, _)| Outcome::Ripped(path.clone()))
                .collect();
            assert_eq!(outcomes, ripped.iter().collect::<Vec<_>>());
        }

        // With a file of disc 2 spoilt, disc 1 is still proved, and disc 2's files, all that's
        // left, are no image, as a folder of one disc's would be.
        let mut spoilt = two[1].clone();
        spoilt[100] ^= 1;
        let files = [
            files[0].clone(),
            files[1].clone(),
            files[2].clone(),
            file("02-02.flac", &spoilt),
            files[4].clone(),
        ];
        let report = compare(Path::new("album"), &logs, &files);
        assert_eq!(report.discs[0].whole, Some(true));
        assert_eq!(report.discs[1].whole, Some(false));
    }

    #[test]
    fn an_image_is_proved_by_its_crc_once_its_tracks_are_in_order() {
        // As long as the table of contents says: 9 and 11 sectors.
        let (one, two) = (samples(588 * 9, 3), samples(588 * 11, 5));
        let image: Vec<u8> = [one.clone(), two.clone()].concat();
        let ar = |bytes: &[u8], at: usize| AccurateRip {
            v2: Some(of_samples(bytes).accuraterip[at].1),
            verdict: Verdict::Accurate,
            confidence: Some(4),
            ..AccurateRip::default()
        };
        let toc = vec![
            Toc {
                number: 1,
                start: 0,
                sectors: 9,
            },
            Toc {
                number: 2,
                start: 9,
                sectors: 11,
            },
        ];
        let log = Rip {
            toc: toc.clone(),
            image: Some(Image {
                copy: Some(crc32fast::hash(&image)),
                ..Image::default()
            }),
            ..rip(vec![
                Track {
                    accuraterip: Some(ar(&one, 1)),
                    ..track(1, None)
                },
                Track {
                    accuraterip: Some(ar(&two, 2)),
                    ..track(2, None)
                },
            ])
        };
        let files = [file("2.flac", &two), file("1.flac", &one)];
        let logs = [(PathBuf::from("image.log"), vec![log])];
        let report = compare(Path::new("album"), &logs, &files);
        let disc = &report.discs[0];
        assert_eq!(disc.whole, Some(true));
        assert_eq!(
            disc.tracks[0].outcome,
            Outcome::Ripped(PathBuf::from("1.flac"))
        );
        assert_eq!(
            disc.tracks[1].outcome,
            Outcome::Ripped(PathBuf::from("2.flac"))
        );

        // With nothing in AccurateRip, the files in name order still give the image's CRC.
        let bare = Rip {
            toc,
            image: Some(Image {
                copy: Some(crc32fast::hash(&image)),
                ..Image::default()
            }),
            ..rip(vec![track(1, None), track(2, None)])
        };
        let report = compare(
            Path::new("album"),
            &[(PathBuf::from("image.log"), vec![bare.clone()])],
            &files,
        );
        assert_eq!(report.discs[0].whole, Some(true));
        assert!(
            report.discs[0]
                .tracks
                .iter()
                .all(|t| matches!(t.outcome, Outcome::Ripped(_)))
        );

        // And one changed sample shows.
        let mut changed = two.clone();
        changed[100] ^= 1;
        let files = [file("1.flac", &one), file("2.flac", &changed)];
        let report = compare(
            Path::new("album"),
            &[(PathBuf::from("image.log"), vec![bare])],
            &files,
        );
        assert_eq!(report.discs[0].whole, Some(false));
        assert!(
            report.discs[0]
                .tracks
                .iter()
                .all(|t| matches!(t.outcome, Outcome::Unproven(_)))
        );
    }

    #[test]
    fn tracks_cut_elsewhere_are_the_image_but_not_its_tracks() {
        // Three tracks with a 2-sector gap before each of the last two, split so that each gap
        // starts the track after it, where EAC's log has it end the track before.
        let (one, two, three) = (
            samples(588 * 9, 3),
            samples(588 * 11, 5),
            samples(588 * 7, 7),
        );
        let image: Vec<u8> = [one.clone(), two.clone(), three.clone()].concat();
        let toc = vec![
            Toc {
                number: 1,
                start: 0,
                sectors: 9,
            },
            Toc {
                number: 2,
                start: 9,
                sectors: 11,
            },
            Toc {
                number: 3,
                start: 20,
                sectors: 7,
            },
        ];
        let log = Rip {
            toc,
            image: Some(Image {
                copy: Some(crc32fast::hash(&image)),
                ..Image::default()
            }),
            ..rip(vec![track(1, None), track(2, None), track(3, None)])
        };
        let gap = 588 * 2 * 4;
        let (cut_one, cut_two) = (one.len() - gap, one.len() + two.len() - gap);
        let files = [
            file("01.flac", &image[..cut_one]),
            file("02.flac", &image[cut_one..cut_two]),
            file("03.flac", &image[cut_two..]),
        ];
        let report = compared(log.clone(), &files);
        let disc = &report.discs[0];
        assert_eq!(disc.whole, Some(true), "every sample is there");
        assert!(
            disc.tracks
                .iter()
                .all(|t| !matches!(t.outcome, Outcome::Ripped(_))),
            "but none of them is its track: {:?}",
            disc.tracks
        );
        assert!(
            disc.tracks
                .iter()
                .all(|t| matches!(t.outcome, Outcome::Unproven(_))),
            "{:?}",
            disc.tracks
        );
        // With no checksum of their own the tracks are only unproven, but the disc isn't: its
        // join and its table of contents prove the cuts wrong.
        assert!(disc.cut_elsewhere());

        // Cut where the log's tracks are, they are.
        let files = [
            file("01.flac", &one),
            file("02.flac", &two),
            file("03.flac", &three),
        ];
        let report = compared(log.clone(), &files);
        assert!(
            report.discs[0]
                .tracks
                .iter()
                .all(|t| matches!(t.outcome, Outcome::Ripped(_)))
        );
        assert!(!report.discs[0].cut_elsewhere());

        // An image that isn't whole isn't said to be cut elsewhere: nothing proves where it was.
        let mut wrong = three.clone();
        wrong[0] ^= 1;
        let files = [
            file("01.flac", &image[..cut_one]),
            file("02.flac", &image[cut_one..cut_two]),
            file("03.flac", &wrong),
        ];
        let report = compared(log, &files);
        assert_eq!(report.discs[0].whole, Some(false));
        assert!(!report.discs[0].cut_elsewhere());
    }

    #[test]
    fn an_image_never_cut_is_proved_whole_by_its_crc() {
        // Three tracks after a 4-sector pregap, ripped as one image.
        let pregap = vec![0u8; 588 * 4 * 4];
        let tracks = [
            samples(588 * 9, 3),
            samples(588 * 11, 5),
            samples(588 * 7, 7),
        ];
        let image: Vec<u8> = [pregap.clone(), tracks.concat()].concat();
        let toc = [(1, 4, 9), (2, 13, 11), (3, 24, 7)]
            .map(|(number, start, sectors)| Toc {
                number,
                start,
                sectors,
            })
            .to_vec();
        let log = Rip {
            toc,
            image: Some(Image {
                copy: Some(crc32fast::hash(&image)),
                ..Image::default()
            }),
            ..rip(vec![track(1, None), track(2, None), track(3, None)])
        };
        let uncut = |report: &FolderReport| {
            let disc = &report.discs[0];
            (
                disc.whole,
                disc.uncut().map(Path::to_path_buf),
                disc.tracks
                    .iter()
                    .all(|t| matches!(t.outcome, Outcome::Uncut(_))),
                disc.cut_elsewhere(),
            )
        };
        let whole = Some(PathBuf::from("Image.flac"));

        // As ripped, and kept beside its log with nothing else.
        let report = compared(log.clone(), &[file("Image.flac", &image)]);
        assert_eq!(uncut(&report), (Some(true), whole.clone(), true, false));
        assert!(report.strays.is_empty() && report.discs[0].pregap.is_none());

        // Without its pregap, as a join of a split's tracks would be.
        let report = compared(log.clone(), &[file("Image.flac", &tracks.concat())]);
        assert_eq!(uncut(&report), (Some(true), whole.clone(), true, false));
        assert_eq!(report.discs[0].pregap, Some(Pregap::Silence(588 * 4)));

        // One sample off: as long as the image, so it's the image, but not the one ripped.
        let mut spoilt = image.clone();
        spoilt[pregap.len() + 100] ^= 1;
        let report = compared(log.clone(), &[file("Image.flac", &spoilt)]);
        assert_eq!(uncut(&report), (Some(false), whole, true, false));

        // A file neither the image's CRC nor its length is no image of it.
        let report = compared(log.clone(), &[file("Other.flac", &spoilt[4..])]);
        assert_eq!(report.discs[0].whole, None);
        assert!(
            report.discs[0]
                .tracks
                .iter()
                .all(|t| t.outcome == Outcome::Missing)
        );
        assert_eq!(report.strays, [PathBuf::from("Other.flac")]);

        // Beside its own tracks, the tracks are the disc, and the image is left as it was.
        let mut files: Vec<_> = tracks
            .iter()
            .enumerate()
            .map(|(n, audio)| file(&format!("0{}.flac", n + 1), audio))
            .collect();
        files.push(file("Image.flac", &image));
        let report = compared(log.clone(), &files);
        assert!(
            report.discs[0]
                .tracks
                .iter()
                .all(|t| matches!(t.outcome, Outcome::Ripped(_)))
        );
        assert_eq!(report.discs[0].uncut(), None);

        // Beside its tracks cut elsewhere, each gap at the start of the track after it, the tracks
        // are judged as they are: every sample is there, but not where the log puts it. The image
        // used to be taken for the disc, and the tracks left in no log.
        let gap = 588 * 2 * 4;
        let audio = tracks.concat();
        let cut_one = tracks[0].len() - gap;
        let cut_two = tracks[0].len() + tracks[1].len() - gap;
        let elsewhere = [
            file("01.flac", &audio[..cut_one]),
            file("02.flac", &audio[cut_one..cut_two]),
            file("03.flac", &audio[cut_two..]),
            file("Image.flac", &image),
        ];
        let report = compared(log.clone(), &elsewhere);
        assert_eq!(uncut(&report), (Some(true), None, false, true));
        assert_eq!(report.strays, [PathBuf::from("Image.flac")]);

        // Beside a bad split, the tracks don't join into the image, and it says so.
        let mut bad = tracks.clone();
        bad[1][100] ^= 1;
        let mut split: Vec<_> = bad
            .iter()
            .enumerate()
            .map(|(n, audio)| file(&format!("0{}.flac", n + 1), audio))
            .collect();
        split.push(file("Image.flac", &image));
        let report = compared(log.clone(), &split);
        assert_eq!(uncut(&report), (Some(false), None, false, false));
        assert!(
            report.discs[0]
                .tracks
                .iter()
                .all(|t| matches!(t.outcome, Outcome::Unproven(_)))
        );
        assert_eq!(report.strays, [PathBuf::from("Image.flac")]);

        // Beside only some of them, those it has are still theirs.
        let report = compared(log, &split[1..]);
        assert_eq!(uncut(&report), (None, None, false, false));
        let outcomes: Vec<&Outcome> = report.discs[0].tracks.iter().map(|t| &t.outcome).collect();
        assert_eq!(
            outcomes,
            [
                &Outcome::Missing,
                &Outcome::Unproven(PathBuf::from("02.flac")),
                &Outcome::Unproven(PathBuf::from("03.flac")),
            ]
        );
        assert_eq!(report.strays, [PathBuf::from("Image.flac")]);
    }

    #[test]
    fn an_image_with_no_table_of_contents_is_the_files_that_join_into_it() {
        // EAC 0.95's rip of a range: an image CRC, and nothing of its tracks.
        let tracks = [
            samples(588 * 9, 3),
            samples(588 * 11, 5),
            samples(588 * 7, 7),
        ];
        let log = Rip {
            image: Some(Image {
                copy: Some(crc32fast::hash(&tracks.concat())),
                ..Image::default()
            }),
            version: None,
            ..rip(Vec::new())
        };
        let files: Vec<_> = tracks
            .iter()
            .enumerate()
            .map(|(at, audio)| file(&format!("0{}. Song.flac", at + 1), audio))
            .collect();
        let report = compared(log.clone(), &files);
        let disc = &report.discs[0];
        assert!(disc.image && disc.no_toc);
        assert_eq!(disc.whole, Some(true));
        let proved: Vec<_> = disc.tracks.iter().map(|t| t.outcome.clone()).collect();
        let named = |at: usize| Outcome::Ripped(files[at].0.clone());
        assert_eq!(proved, vec![named(0), named(1), named(2)]);
        assert!(report.strays.is_empty() && !disc.cut_elsewhere());

        // Numbers in names go by their value, however they're padded.
        let unpadded: Vec<_> = [(2, 0), (10, 1), (11, 2)]
            .map(|(number, at)| file(&format!("{number} Song.flac"), &tracks[at]))
            .to_vec();
        assert_eq!(compared(log.clone(), &unpadded).discs[0].whole, Some(true));

        // Out of order by name, or with a track gone, they aren't it.
        for files in [
            vec![
                file("01.flac", &tracks[1]),
                file("02.flac", &tracks[0]),
                file("03.flac", &tracks[2]),
            ],
            vec![file("01.flac", &tracks[0]), file("03.flac", &tracks[2])],
        ] {
            let report = compared(log.clone(), &files);
            let disc = &report.discs[0];
            assert_eq!((disc.whole, disc.tracks.len()), (Some(false), 0));
            assert_eq!(report.strays.len(), files.len());
        }

        // Beside the log of the tracks, the image log of another rip has no file left, and fails
        // nothing: its rip isn't here.
        let theirs = Rip {
            toc: [(1, 0, 9), (2, 9, 11), (3, 20, 7)]
                .map(|(number, start, sectors)| Toc {
                    number,
                    start,
                    sectors,
                })
                .to_vec(),
            ..rip(tracks
                .iter()
                .zip(1..)
                .map(|(audio, number)| track(number, Some(crc32fast::hash(audio))))
                .collect())
        };
        let other = Rip {
            image: Some(Image {
                copy: Some(0x0BAD_F00D),
                ..Image::default()
            }),
            ..log
        };
        let report = compare(
            Path::new("album"),
            &[
                (PathBuf::from("other.log"), vec![other]),
                (PathBuf::from("rip.log"), vec![theirs]),
            ],
            &files,
        );
        let image = report.discs.iter().find(|disc| disc.image).unwrap();
        assert_eq!((image.whole, image.tracks.len()), (None, 0));
        let tracks = report.discs.iter().find(|disc| !disc.image).unwrap();
        assert!(
            tracks
                .tracks
                .iter()
                .all(|t| matches!(t.outcome, Outcome::Ripped(_)))
        );
    }

    #[test]
    fn a_disc_of_one_track_is_its_file_not_an_image_uncut() {
        // Its one file is as long as its image, but it's the track: one that isn't the rip differs
        // as a track, where it used to be called a file of the whole disc.
        let song = samples(588 * 9, 3);
        let log = Rip {
            toc: vec![Toc {
                number: 1,
                start: 0,
                sectors: 9,
            }],
            image: Some(Image {
                copy: Some(crc32fast::hash(&song)),
                ..Image::default()
            }),
            ..rip(vec![track(1, None)])
        };
        let name = PathBuf::from("01. Song.flac");
        let report = compared(log.clone(), &[file("01. Song.flac", &song)]);
        assert_eq!(report.discs[0].whole, Some(true));
        assert_eq!(
            report.discs[0].tracks[0].outcome,
            Outcome::Ripped(name.clone())
        );
        let mut spoilt = song.clone();
        spoilt[100] ^= 1;
        let report = compared(log, &[file("01. Song.flac", &spoilt)]);
        assert_eq!(report.discs[0].whole, Some(false));
        assert_eq!(report.discs[0].tracks[0].outcome, Outcome::Unproven(name));
        assert_eq!(report.discs[0].uncut(), None);
    }

    /// Three tracks, the last ending in two sectors of silence, ripped as one image with a CRC of
    /// only the samples that aren't zero, as EAC gives with null samples left out: the image, and
    /// its log.
    fn image_ending_in_silence() -> (Vec<u8>, Rip) {
        let tracks = [
            samples(588 * 9, 3),
            samples(588 * 11, 5),
            [samples(588 * 5, 7), vec![0u8; 588 * 2 * 4]].concat(),
        ];
        let image = tracks.concat();
        let toc = [(1, 0, 9), (2, 9, 11), (3, 20, 7)]
            .map(|(number, start, sectors)| Toc {
                number,
                start,
                sectors,
            })
            .to_vec();
        let log = Rip {
            toc,
            image: Some(Image {
                copy: Some(of_samples(&image).crc_skip_zero()),
                ..Image::default()
            }),
            ..rip(vec![track(1, None), track(2, None), track(3, None)])
        };
        (image, log)
    }

    #[test]
    fn an_image_never_cut_has_to_be_as_long_as_its_log_says() {
        let (image, log) = image_ending_in_silence();
        let report = compared(log.clone(), &[file("Image.flac", &image)]);
        assert_eq!(report.discs[0].whole, Some(true));
        assert_eq!(report.discs[0].uncut(), Some(Path::new("Image.flac")));

        // With its silence at the end cut off, it still gives that CRC, but it isn't the rip: it
        // used to be called bit for bit.
        let trimmed = &image[..image.len() - 588 * 2 * 4];
        let report = compared(log, &[file("Image.flac", trimmed)]);
        assert_ne!(report.discs[0].whole, Some(true));
        assert_eq!(report.discs[0].uncut(), None);
    }

    /// Three tracks after a hidden track of 4 sectors, ripped as one image: the hidden track, the
    /// tracks after it, and an image log of them, with track 0 too if `with_zero`, as dBpoweramp
    /// logs a hidden track it ripped.
    fn image_after_a_hidden_track(with_zero: bool) -> (Vec<u8>, Vec<u8>, Rip) {
        let hidden = samples(588 * 4, 9);
        let tracks = [
            samples(588 * 9, 3),
            samples(588 * 11, 5),
            samples(588 * 7, 7),
        ]
        .concat();
        let toc = [(1, 4, 9), (2, 13, 11), (3, 24, 7)]
            .map(|(number, start, sectors)| Toc {
                number,
                start,
                sectors,
            })
            .to_vec();
        let numbers = if with_zero { 0..=3 } else { 1..=3 };
        let log = Rip {
            toc,
            image: Some(Image {
                copy: Some(crc32fast::hash(&[hidden.as_slice(), &tracks].concat())),
                ..Image::default()
            }),
            ..rip(numbers.map(|number| track(number, None)).collect())
        };
        (hidden, tracks, log)
    }

    #[test]
    fn an_image_never_cut_after_its_hidden_track_in_a_file_of_its_own() {
        // Played in turn, the hidden track's file and the image from track 1 on are the image. The
        // image alone used to be taken for one that isn't the rip, by its length.
        let (hidden, tracks, log) = image_after_a_hidden_track(false);
        let files = [
            file("00. Hidden track.flac", &hidden),
            file("Image.flac", &tracks),
        ];
        let report = compared(log, &files);
        let disc = &report.discs[0];
        assert_eq!(disc.whole, Some(true));
        assert_eq!(disc.uncut(), Some(Path::new("Image.flac")));
        assert_eq!(
            disc.pregap,
            Some(Pregap::File(PathBuf::from("00. Hidden track.flac")))
        );
        assert!(report.strays.is_empty(), "{:?}", report.strays);
    }

    #[test]
    fn a_hidden_track_logged_as_track_0_is_in_an_image_never_cut_only_if_its_file_holds_it() {
        let (hidden, tracks, log) = image_after_a_hidden_track(true);
        let outcomes = |report: &FolderReport| -> Vec<(u32, Outcome)> {
            let disc = &report.discs[0];
            disc.tracks
                .iter()
                .map(|t| (t.number, t.outcome.clone()))
                .collect()
        };
        let uncut = |numbers: std::ops::RangeInclusive<u32>| -> Vec<(u32, Outcome)> {
            numbers
                .map(|n| (n, Outcome::Uncut(PathBuf::from("Image.flac"))))
                .collect()
        };
        // Kept in the image, it's in the image.
        let image = [hidden.as_slice(), &tracks].concat();
        let report = compared(log.clone(), &[file("Image.flac", &image)]);
        assert_eq!(report.discs[0].whole, Some(true));
        assert_eq!(outcomes(&report), uncut(0..=3));

        // In a file of its own, it's that file, bit for bit.
        let files = [
            file("00. Hidden track.flac", &hidden),
            file("Image.flac", &tracks),
        ];
        let report = compared(log.clone(), &files);
        assert_eq!(report.discs[0].whole, Some(true));
        let mut wanted = vec![(0, Outcome::Ripped(PathBuf::from("00. Hidden track.flac")))];
        wanted.extend(uncut(1..=3));
        assert_eq!(outcomes(&report), wanted);

        // Left out, as most leave it, it's left out, not in the image: it used to be counted as
        // a track the image held.
        let silent = Rip {
            image: Some(Image {
                copy: Some(crc32fast::hash(
                    &[vec![0u8; hidden.len()].as_slice(), &tracks].concat(),
                )),
                ..Image::default()
            }),
            ..log
        };
        let report = compared(silent, &[file("Image.flac", &tracks)]);
        let disc = &report.discs[0];
        assert_eq!(disc.whole, Some(true));
        assert_eq!(outcomes(&report), uncut(1..=3));
        assert!(disc.hidden_left_out);
        assert_eq!(disc.pregap, Some(Pregap::Silence(588 * 4)));
    }

    #[test]
    fn two_copies_of_an_image_never_cut_that_isnt_the_rip_still_fail() {
        // The first by name is the image, and fails. The second used to leave both in no log, and
        // the report passed.
        let (mut spoilt, log) = image_ending_in_silence();
        spoilt[100] ^= 1;
        let copies = [file("Image.wav", &spoilt), file("Image.flac", &spoilt)];
        let report = compared(log, &copies);
        assert_eq!(report.discs[0].whole, Some(false));
        assert_eq!(report.discs[0].uncut(), Some(Path::new("Image.flac")));
        assert_eq!(report.strays, [PathBuf::from("Image.wav")]);
    }

    #[test]
    fn an_image_never_cut_is_only_looked_for_among_its_own_discs_files() {
        // Of two discs whose files are told apart by folder, one never takes the other's file: a
        // stray as long as its image in the other disc's folder isn't its image.
        let (mut spoilt, log) = image_ending_in_silence();
        spoilt[100] ^= 1;
        let (one, two) = (samples(588 * 4, 11), samples(588 * 6, 13));
        let other = rip(vec![
            track(1, Some(crc32fast::hash(&one))),
            track(2, Some(crc32fast::hash(&two))),
        ]);
        let junk: Vec<_> = (1..=4)
            .map(|n| file(&format!("a/x{n}.flac"), &samples(588 * 3, n)))
            .collect();
        let files = [
            junk,
            vec![
                file("b/01.flac", &one),
                file("b/02.flac", &two),
                file("b/zz.flac", &spoilt),
            ],
        ]
        .concat();
        let logs = [
            (PathBuf::from("a/image.log"), vec![log]),
            (PathBuf::from("b/rip.log"), vec![other]),
        ];
        let report = compare(Path::new("album"), &logs, &files);
        assert_eq!(report.discs[0].whole, None);
        assert_eq!(report.discs[0].uncut(), None);
        assert!(report.strays.contains(&PathBuf::from("b/zz.flac")));
    }

    #[test]
    fn silence_before_files_counts_as_zeros() {
        let one = samples(3000, 3);
        for frames in [0, 1, 300, 588 * 31, 20_000, 1_234_567] {
            let image = [vec![0u8; frames * 4], one.clone()].concat();
            let (all, nonzero) =
                Fingerprint::joined_after_silence(frames as u64, &[&of_samples(&one)]);
            assert_eq!(all, crc32fast::hash(&image));
            assert_eq!(nonzero, of_samples(&one).crc_skip_zero());
        }
    }

    #[test]
    fn an_image_with_a_pregap_is_whole_however_the_pregap_was_kept() {
        let pregap = 588 * 2;
        let (one, two) = (samples(588 * 9, 3), samples(588 * 11, 5));
        let silence = vec![0u8; pregap * 4];
        let music = samples(pregap, 9);
        let toc = vec![
            Toc {
                number: 1,
                start: 2,
                sectors: 9,
            },
            Toc {
                number: 2,
                start: 11,
                sectors: 11,
            },
        ];
        let ar = |bytes: &[u8], at: usize| AccurateRip {
            v2: Some(of_samples(bytes).accuraterip[at].1),
            verdict: Verdict::Accurate,
            confidence: Some(4),
            ..AccurateRip::default()
        };
        let check = |before: &[u8],
                     with_ar: bool,
                     files: &[(PathBuf, Result<Fingerprint, NotCompared>)]| {
            let tracks = if with_ar {
                vec![
                    Track {
                        accuraterip: Some(ar(&one, 1)),
                        ..track(1, None)
                    },
                    Track {
                        accuraterip: Some(ar(&two, 2)),
                        ..track(2, None)
                    },
                ]
            } else {
                vec![track(1, None), track(2, None)]
            };
            let log = Rip {
                toc: toc.clone(),
                image: Some(Image {
                    copy: Some(crc32fast::hash(&[before, &one, &two].concat())),
                    ..Image::default()
                }),
                ..rip(tracks)
            };
            compare(
                Path::new("album"),
                &[(PathBuf::from("image.log"), vec![log])],
                files,
            )
        };
        let ripped = |report: &FolderReport| {
            report.discs[0]
                .tracks
                .iter()
                .all(|t| matches!(t.outcome, Outcome::Ripped(_)))
        };
        for with_ar in [false, true] {
            // Left out, as most splits leave it.
            let report = check(
                &silence,
                with_ar,
                &[file("01.flac", &one), file("02.flac", &two)],
            );
            assert_eq!(report.discs[0].whole, Some(true));
            assert_eq!(report.discs[0].pregap, Some(Pregap::Silence(pregap as u64)));
            assert!(ripped(&report));
            // In a file of its own, silent or not, which is then no stray.
            for before in [&silence, &music] {
                let files = [
                    file("02.flac", &two),
                    file("00.flac", before),
                    file("01.flac", &one),
                ];
                let report = check(before, with_ar, &files);
                assert_eq!(report.discs[0].whole, Some(true));
                assert_eq!(
                    report.discs[0].pregap,
                    Some(Pregap::File(PathBuf::from("00.flac")))
                );
                assert!(ripped(&report) && report.strays.is_empty());
            }
            // Music before track 1 that the split left out can't be made up.
            let report = check(
                &music,
                with_ar,
                &[file("01.flac", &one), file("02.flac", &two)],
            );
            assert_eq!(report.discs[0].whole, Some(false));
        }
        // At the start of track 1, the image is just the files in order.
        let first = [silence.clone(), one.clone()].concat();
        let report = check(
            &silence,
            false,
            &[file("01.flac", &first), file("02.flac", &two)],
        );
        assert_eq!(report.discs[0].whole, Some(true));
        assert_eq!(report.discs[0].pregap, None);
    }

    #[test]
    fn two_logs_of_one_disc_are_one_disc() {
        let one = samples(3000, 3);
        let toc = vec![Toc {
            number: 1,
            start: 0,
            sectors: 6,
        }];
        let first = Rip {
            toc: toc.clone(),
            ..rip(vec![track(1, Some(0x1111_1111))])
        };
        let again = Rip {
            toc,
            ..rip(vec![track(1, Some(crc32fast::hash(&one)))])
        };
        let logs = [
            (PathBuf::from("a.log"), vec![first]),
            (PathBuf::from("a_orig.log"), vec![again]),
        ];
        let report = compare(Path::new("album"), &logs, &[file("01.flac", &one)]);
        assert_eq!(report.discs.len(), 1);
        assert_eq!(report.discs[0].logs.len(), 2);
        assert!(matches!(
            report.discs[0].tracks[0].outcome,
            Outcome::Ripped(_)
        ));
    }

    #[test]
    fn reads_track_numbers_from_names() {
        assert_eq!(number_in_name(Path::new("05. Song.flac")), Some(5));
        assert_eq!(number_in_name(Path::new("1-05 Song.flac")), Some(5));
        assert_eq!(number_in_name(Path::new("12 - Song.flac")), Some(12));
        assert_eq!(number_in_name(Path::new("Song.flac")), None);
        assert_eq!(number_in_name(Path::new("1999-2001 Live.flac")), Some(1999));
    }

    #[test]
    fn an_image_with_no_table_of_contents_is_one_disc_s_files() {
        // Picard's folders, a log of disc 1 with no TOC in its own, and disc 2's tracks beside with
        // no log: disc 2's used to be joined in too, and the rip failed.
        let one = [
            samples(588 * 9, 3),
            samples(588 * 11, 5),
            samples(588 * 7, 7),
        ];
        let two = [samples(588 * 5, 9), samples(588 * 6, 11)];
        let image = |audio: &[Vec<u8>]| Rip {
            image: Some(Image {
                copy: Some(crc32fast::hash(&audio.concat())),
                ..Image::default()
            }),
            version: None,
            ..rip(Vec::new())
        };
        let mut files: Vec<_> = one
            .iter()
            .zip(1..)
            .map(|(audio, n)| file(&format!("Album/DISC 01/01-0{n}. Song.flac"), audio))
            .collect();
        files.extend(
            two.iter()
                .zip(1..)
                .map(|(audio, n)| file(&format!("Album/DISC 02/02-0{n}. Song.flac"), audio)),
        );
        let log = PathBuf::from("Album/DISC 01/rip.log");
        let report = |rip: Rip, files: &[(PathBuf, Result<Fingerprint, NotCompared>)]| {
            compare(Path::new("Album"), &[(log.clone(), vec![rip])], files)
        };
        let ripped = |report: &FolderReport| -> Vec<PathBuf> {
            report.discs[0]
                .tracks
                .iter()
                .filter_map(|track| match &track.outcome {
                    Outcome::Ripped(path) => Some(path.clone()),
                    _ => None,
                })
                .collect()
        };
        let names = |files: &[(PathBuf, Result<Fingerprint, NotCompared>)]| -> Vec<PathBuf> {
            files.iter().map(|(path, _)| path.clone()).collect()
        };

        let found = report(image(&one), &files);
        assert_eq!(found.discs[0].whole, Some(true));
        assert_eq!(ripped(&found), names(&files[..3]));
        assert_eq!(found.strays, names(&files[3..]));

        // The log in the other disc's folder, as Picard puts every log in the first: still found.
        let found = report(image(&two), &files);
        assert_eq!(ripped(&found), names(&files[3..]));
        assert_eq!(found.strays, names(&files[..3]));

        // All of them together, as before, when that's the rip.
        let all: Vec<Vec<u8>> = one.iter().chain(&two).cloned().collect();
        let found = report(image(&all), &files);
        assert_eq!(ripped(&found), names(&files));

        // In one folder, told apart by the disc numbers in their names.
        let flat: Vec<_> = files
            .iter()
            .map(|(path, print)| {
                let name = path.file_name().unwrap();
                (Path::new("Album").join(name), print.clone())
            })
            .collect();
        let found = compare(
            Path::new("Album"),
            &[(PathBuf::from("Album/rip.log"), vec![image(&one)])],
            &flat,
        );
        assert_eq!(ripped(&found), names(&flat[..3]));

        // And one that's no disc's is no disc's: nothing is taken.
        let found = report(image(&[one[0].clone(), two[0].clone()]), &files);
        assert_eq!(found.discs[0].whole, Some(false));
        assert!(ripped(&found).is_empty());
        assert_eq!(found.strays.len(), files.len());
    }

    #[test]
    fn a_range_of_the_pregap_is_the_hidden_track_alone() {
        // EAC given the sectors before track 1 to rip: its log's CRC is of the hidden track, and
        // the disc's tracks, beside it, are no part of this rip.
        let hidden = samples(588 * 10, 13);
        let song = samples(588 * 12, 17);
        let log = Rip {
            toc: vec![Toc {
                number: 0,
                start: 0,
                sectors: 10,
            }],
            image: Some(Image {
                copy: Some(crc32fast::hash(&hidden)),
                range: Some((0, 9)),
                ..Image::default()
            }),
            ..rip(vec![track(0, None)])
        };
        let files = [
            file("00. Hidden.flac", &hidden),
            file("01. Song.flac", &song),
        ];
        let report = compared(log.clone(), &files);
        let disc = &report.discs[0];
        assert!(disc.range && disc.image && !disc.no_toc && !disc.hidden_left_out);
        assert_eq!(disc.whole, Some(true));
        assert_eq!(disc.tracks.len(), 1);
        assert_eq!(disc.tracks[0].number, 0);
        assert_eq!(
            disc.tracks[0].outcome,
            Outcome::Ripped(PathBuf::from("00. Hidden.flac"))
        );
        assert_eq!(report.strays, [PathBuf::from("01. Song.flac")]);

        // With no file of it, it's missing: it's all the log has, so it isn't a hidden track left
        // out, as most people leave one out.
        let report = compared(log, &files[1..]);
        let disc = &report.discs[0];
        assert!(!disc.hidden_left_out);
        assert_eq!(disc.tracks.len(), 1);
        assert_eq!(disc.tracks[0].outcome, Outcome::Missing);
    }
}
