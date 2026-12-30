//! Group files into the albums that album gain is computed over.

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use unicode_normalization::UnicodeNormalization;

/// Standalone tracks are independent, so they're scanned in batches.
pub const STANDALONE_BATCH: usize = 50;

/// What grouping needs to know about a file, read from its tags.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Identity {
    pub path: PathBuf,
    pub albumid: String,
    pub recordingid: String,
    pub releasetrackid: String,
    pub album: String,
    /// The album artist, or the track's own artist without one: what the TUI lists albums under.
    pub artist: String,
    pub disc: String,
    /// How many discs its release has, where a tag gives that apart from `disc`: a Vorbis comment's
    /// `DISCTOTAL` or `TOTALDISCS`, or the total in MP4's `disk`. ID3 and APE give it in `disc`,
    /// as `1/2`.
    pub discs: String,
    pub track: String,
}

impl Identity {
    /// The number of its disc, 1 if it doesn't say.
    pub fn disc_number(&self) -> u32 {
        let number = self.disc.split('/').next().unwrap_or("").trim();
        number.parse().ok().filter(|&n| n > 0).unwrap_or(1)
    }

    /// How many discs its release has, if it says.
    pub fn disc_count(&self) -> Option<u32> {
        let total = if self.discs.trim().is_empty() {
            self.disc.split('/').nth(1).unwrap_or("")
        } else {
            &self.discs
        };
        total.trim().parse().ok().filter(|&n| n > 0)
    }
}

/// `first`, or `then` if it's empty, the way an album artist falls back to the track's artist.
pub fn or_else(first: String, then: impl FnOnce() -> String) -> String {
    if first.trim().is_empty() {
        then()
    } else {
        first
    }
}

/// A release some files are of, as `discs_apart` takes it: its ID, and what the files say of it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Its ID, as releases are compared.
    pub id: String,
    /// Its album name, from the first of its files that has one.
    pub album: String,
    /// The discs its files are of.
    pub discs: BTreeSet<u32>,
    /// The most discs any of its files says it has.
    pub count: Option<u32>,
}

impl Release {
    /// Whether its files are all of disc 1, and none says there's more than one, so that taking
    /// its discs apart would change nothing.
    pub fn one_disc(&self) -> bool {
        self.discs.iter().all(|&disc| disc == 1) && self.count.is_none_or(|count| count <= 1)
    }

    /// Its name and ID, to say which it is.
    pub fn named(&self) -> String {
        if self.album.trim().is_empty() {
            format!("release {}", self.id)
        } else {
            format!("{} ({})", self.album.trim(), self.id)
        }
    }
}

/// The releases `files` are of, each once, in the order they come, and how many files have no
/// release ID.
pub fn releases_of<'a>(files: impl IntoIterator<Item = &'a Identity>) -> (Vec<Release>, usize) {
    let mut releases: Vec<Release> = Vec::new();
    let mut without = 0;
    for file in files {
        let id = release_key(&file.albumid);
        if id.is_empty() {
            without += 1;
            continue;
        }
        let at = match releases.iter().position(|release| release.id == id) {
            Some(at) => at,
            None => {
                releases.push(Release {
                    id,
                    album: String::new(),
                    discs: BTreeSet::new(),
                    count: None,
                });
                releases.len() - 1
            }
        };
        let release = &mut releases[at];
        if release.album.trim().is_empty() {
            release.album = file.album.clone();
        }
        release.discs.insert(file.disc_number());
        release.count = release.count.max(file.disc_count());
    }
    (releases, without)
}

impl AsRef<Identity> for Identity {
    fn as_ref(&self) -> &Identity {
        self
    }
}

/// Identifies a track within its release, to tell multi-disc sets from duplicate copies.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum TrackKey {
    ReleaseTrack(String),
    Position { disc: String, track: String },
}

impl Identity {
    fn track_key(&self) -> Option<TrackKey> {
        if !self.releasetrackid.is_empty() {
            return Some(TrackKey::ReleaseTrack(self.releasetrackid.clone()));
        }
        if self.track.is_empty() {
            return None;
        }
        let number = |value: &str| value.split('/').next().unwrap_or("").trim().to_string();
        let disc = number(&self.disc);
        let disc = if disc.is_empty() {
            "1".to_string()
        } else {
            disc
        };
        Some(TrackKey::Position {
            disc,
            track: number(&self.track),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group<T> {
    pub label: PathBuf, // directory to show in progress output
    pub files: Vec<T>,
    pub standalone: bool, // album values = track values
    /// The disc it is, when it's one disc of a release whose discs are albums of their own.
    /// Discs that share a folder share a label, so this tells them apart.
    pub disc: Option<u32>,
}

/// A release's ID as releases are compared: an ID is hex digits and hyphens, so only its case
/// and the space around it can differ between tags.
pub fn release_key(id: &str) -> String {
    id.trim().to_lowercase()
}

/// Releases whose discs are each an album of their own, such as a box set of albums first put
/// out apart (`docs/SPEC.md` §4). A release's tags can't say that, so the user does, by release ID.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DiscsApart(BTreeSet<String>);

impl DiscsApart {
    pub fn new<S: AsRef<str>>(ids: impl IntoIterator<Item = S>) -> DiscsApart {
        DiscsApart(
            ids.into_iter()
                .map(|id| release_key(id.as_ref()))
                .filter(|id| !id.is_empty())
                .collect(),
        )
    }

    pub fn contains(&self, release: &str) -> bool {
        self.0.contains(&release_key(release))
    }
}

/// What makes two album names the same to a reader: `é` can be one character or two, and tags
/// from different programs often differ that way.
pub(crate) fn album_key(album: &str) -> String {
    album.trim().nfc().collect::<String>().to_lowercase()
}

/// - Files tagged with a MusicBrainz release ID form one album per release. That spans all
///   discs, even when they live in separate folders, except in a release `apart` names, where
///   each disc is an album.
/// - Non-album tracks (recording ID, no release ID) are standalone.
/// - Untagged files are grouped by folder and album name; without an album name they are
///   standalone.
pub fn group_files<T: AsRef<Identity>>(files: Vec<T>, apart: &DiscsApart) -> Vec<Group<T>> {
    let mut releases: BTreeMap<(String, Option<u32>), Vec<T>> = BTreeMap::new();
    let mut clusters: BTreeMap<(PathBuf, String), Vec<T>> = BTreeMap::new();
    let mut standalone: BTreeMap<PathBuf, Vec<T>> = BTreeMap::new();
    for file in files {
        let id = file.as_ref();
        let directory = parent(&id.path);
        if !id.albumid.is_empty() {
            let release = release_key(&id.albumid);
            let disc = apart.contains(&release).then(|| id.disc_number());
            releases.entry((release, disc)).or_default().push(file);
        } else if !id.album.trim().is_empty() && id.recordingid.is_empty() {
            clusters
                .entry((directory, album_key(&id.album)))
                .or_default()
                .push(file);
        } else {
            standalone.entry(directory).or_default().push(file);
        }
    }

    let mut groups = Vec::new();
    for ((_, disc), release_files) in releases {
        for copy in split_copies(release_files) {
            groups.push(Group {
                label: common_dir(&copy.dirs),
                files: sorted(copy.files),
                standalone: false,
                disc,
            });
        }
    }
    for ((directory, _), cluster) in clusters {
        groups.push(Group {
            label: directory,
            files: sorted(cluster),
            standalone: false,
            disc: None,
        });
    }
    for (directory, loose) in standalone {
        let mut loose = sorted(loose).into_iter().peekable();
        while loose.peek().is_some() {
            let files = loose.by_ref().take(STANDALONE_BATCH).collect();
            groups.push(Group {
                label: directory.clone(),
                files,
                standalone: true,
                disc: None,
            });
        }
    }
    groups.sort_by(|a, b| {
        let first = |g: &Group<T>| bytes(&g.files[0].as_ref().path).to_vec();
        (bytes(&a.label), a.disc, first(a)).cmp(&(bytes(&b.label), b.disc, first(b)))
    });
    groups
}

struct Copy<T> {
    dirs: Vec<PathBuf>,
    files: Vec<T>,
    keys: BTreeSet<TrackKey>,
}

/// Split a release's files into separate copies of it (e.g. a FLAC and an MP3 rip).
///
/// Folders are merged as long as no track appears twice, preferring the copy with the closest
/// folder, so "Album/DISC 01" and "Album/DISC 02" end up together.
fn split_copies<T: AsRef<Identity>>(files: Vec<T>) -> Vec<Copy<T>> {
    let mut by_dir: BTreeMap<Vec<u8>, (PathBuf, Vec<T>)> = BTreeMap::new();
    for file in files {
        let directory = parent(&file.as_ref().path);
        by_dir
            .entry(bytes(&directory).to_vec())
            .or_insert_with(|| (directory, Vec::new()))
            .1
            .push(file);
    }

    let mut copies: Vec<Copy<T>> = Vec::new();
    for (directory, dir_files) in by_dir.into_values() {
        let keys: BTreeSet<TrackKey> = dir_files
            .iter()
            .filter_map(|f| f.as_ref().track_key())
            .collect();
        // The earliest copy wins a tie (`max_by_key` would take the latest).
        let mut target = None;
        let mut closest = 0;
        for (index, copy) in copies.iter().enumerate() {
            if copy.keys.is_disjoint(&keys) {
                let depth = copy
                    .dirs
                    .iter()
                    .map(|d| shared_depth(&directory, d))
                    .max()
                    .unwrap_or(0);
                if target.is_none() || depth > closest {
                    target = Some(index);
                    closest = depth;
                }
            }
        }
        let index = target.unwrap_or_else(|| {
            copies.push(Copy {
                dirs: Vec::new(),
                files: Vec::new(),
                keys: BTreeSet::new(),
            });
            copies.len() - 1
        });
        let copy = &mut copies[index];
        copy.dirs.push(directory);
        copy.files.extend(dir_files);
        copy.keys.extend(keys);
    }
    copies
}

fn shared_depth(a: &Path, b: &Path) -> usize {
    a.components()
        .zip(b.components())
        .take_while(|(x, y)| x == y)
        .count()
}

fn common_dir(dirs: &[PathBuf]) -> PathBuf {
    let mut common = dirs[0].clone();
    for dir in &dirs[1..] {
        common = common
            .components()
            .zip(dir.components())
            .take_while(|(x, y)| x == y)
            .map(|(x, _)| x)
            .collect();
    }
    common
}

fn parent(path: &Path) -> PathBuf {
    path.parent().map(Path::to_path_buf).unwrap_or_default()
}

/// Paths order as plain strings here. `Path`'s own ordering compares components, which puts
/// "a/b" before "a b".
fn bytes(path: &Path) -> &[u8] {
    path.as_os_str().as_bytes()
}

fn sorted<T: AsRef<Identity>>(mut files: Vec<T>) -> Vec<T> {
    files.sort_by(|a, b| bytes(&a.as_ref().path).cmp(bytes(&b.as_ref().path)));
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake(path: &str) -> Identity {
        Identity {
            path: PathBuf::from(path),
            ..Identity::default()
        }
    }

    fn in_release(path: &str, track: &str) -> Identity {
        Identity {
            albumid: "rel".to_string(),
            releasetrackid: track.to_string(),
            ..fake(path)
        }
    }

    /// Grouped with no release's discs apart, as every release was before there could be.
    fn group_files<T: AsRef<Identity>>(files: Vec<T>) -> Vec<Group<T>> {
        super::group_files(files, &DiscsApart::default())
    }

    /// A track of a release, on a disc, with no track ID: two discs' track 1s are told apart by
    /// disc and number, as most taggers leave them.
    fn on_disc(path: &str, release: &str, disc: &str, track: &str) -> Identity {
        Identity {
            albumid: release.to_string(),
            disc: disc.to_string(),
            track: track.to_string(),
            ..fake(path)
        }
    }

    fn sizes<T>(groups: &[Group<T>]) -> Vec<(usize, Option<u32>)> {
        groups.iter().map(|g| (g.files.len(), g.disc)).collect()
    }

    #[test]
    fn a_release_whose_discs_are_apart_is_an_album_a_disc() {
        let box_set = || {
            vec![
                on_disc("/m/Box/DISC 01/01-01.flac", "BOX", "1/3", "1"),
                on_disc("/m/Box/DISC 01/01-02.flac", "BOX", "1/3", "2"),
                on_disc("/m/Box/DISC 02/02-01.flac", "BOX", "2/3", "1"),
                on_disc("/m/Box/DISC 03/03-01.flac", "BOX", "3/3", "1"),
                on_disc("/m/Box/DISC 03/03-02.flac", "BOX", "3/3", "2"),
                on_disc("/m/Double/CD1/1.flac", "double", "1", "1"),
                on_disc("/m/Double/CD2/1.flac", "double", "2", "1"),
            ]
        };
        let together = group_files(box_set());
        assert_eq!(labels(&together), ["/m/Box", "/m/Double"]);
        assert_eq!(sizes(&together), [(5, None), (2, None)]);

        // Named in any case, with space around it, as a person might type it.
        let apart = DiscsApart::new([" box "]);
        let groups = super::group_files(box_set(), &apart);
        assert_eq!(
            labels(&groups),
            [
                "/m/Box/DISC 01",
                "/m/Box/DISC 02",
                "/m/Box/DISC 03",
                "/m/Double"
            ]
        );
        assert_eq!(
            sizes(&groups),
            [(2, Some(1)), (1, Some(2)), (2, Some(3)), (2, None)],
            "only the release named is taken apart"
        );
    }

    #[test]
    fn discs_apart_in_one_folder_share_its_label_and_keep_their_numbers() {
        let files = vec![
            on_disc("/m/Box/01-01.flac", "box", "1", "1"),
            on_disc("/m/Box/01-02.flac", "box", "1", "2"),
            on_disc("/m/Box/02-01.flac", "box", "2", "1"),
            on_disc("/m/Box/10-01.flac", "box", "10", "1"),
            // No disc number is disc 1, as it is everywhere else.
            on_disc("/m/Box/bonus.flac", "box", "", "3"),
        ];
        let groups = super::group_files(files, &DiscsApart::new(["box"]));
        assert_eq!(labels(&groups), ["/m/Box", "/m/Box", "/m/Box"]);
        assert_eq!(sizes(&groups), [(3, Some(1)), (1, Some(2)), (1, Some(10))]);
    }

    #[test]
    fn the_releases_files_are_of_say_how_many_discs_they_have() {
        let mut files = vec![
            on_disc("/m/Box/1.flac", "BOX", "1", "1"),
            on_disc("/m/Box/2.flac", "box ", "2/60", "1"),
            on_disc("/m/Single/1.flac", "single", "1/1", "1"),
            on_disc("/m/Single/2.flac", "single", "", "2"),
            fake("/m/Loose/1.flac"),
        ];
        files[0].album = "Box Set".to_string();
        let (releases, without) = releases_of(&files);
        assert_eq!(without, 1);
        let ids: Vec<&str> = releases.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["box", "single"], "one each, in lower case");
        assert_eq!(releases[0].discs, BTreeSet::from([1, 2]));
        assert_eq!(releases[0].count, Some(60));
        assert!(!releases[0].one_disc());
        assert_eq!(releases[0].named(), "Box Set (box)");
        assert!(releases[1].one_disc());
        assert_eq!(releases[1].named(), "release single");

        // Disc 1 of two, read on its own, has more discs, though only one is here.
        let (releases, _) = releases_of(&[on_disc("/m/D1/1.flac", "two", "1/2", "1")]);
        assert!(!releases[0].one_disc());
    }

    #[test]
    fn a_second_copy_of_a_disc_apart_is_still_a_copy() {
        let files = vec![
            on_disc("/m/flac/Box/DISC 01/1.flac", "box", "1", "1"),
            on_disc("/m/flac/Box/DISC 02/1.flac", "box", "2", "1"),
            on_disc("/m/mp3/Box/DISC 01/1.mp3", "box", "1", "1"),
        ];
        let groups = super::group_files(files, &DiscsApart::new(["box"]));
        assert_eq!(
            labels(&groups),
            [
                "/m/flac/Box/DISC 01",
                "/m/flac/Box/DISC 02",
                "/m/mp3/Box/DISC 01"
            ]
        );
        assert_eq!(sizes(&groups), [(1, Some(1)), (1, Some(2)), (1, Some(1))]);
    }

    #[test]
    fn discs_are_counted_from_either_tag() {
        let at = |disc: &str, discs: &str| Identity {
            disc: disc.to_string(),
            discs: discs.to_string(),
            ..fake("a.flac")
        };
        let read = |id: Identity| (id.disc_number(), id.disc_count());
        assert_eq!(read(at("", "")), (1, None));
        assert_eq!(read(at("2", "3")), (2, Some(3)));
        assert_eq!(
            read(at("2/3", "")),
            (2, Some(3)),
            "ID3 and APE: both in one"
        );
        assert_eq!(read(at(" 1 / 2 ", "")), (1, Some(2)));
        assert_eq!(
            read(at("1/2", "4")),
            (1, Some(4)),
            "a total of its own comes first"
        );
        assert_eq!(read(at("0", "0")), (1, None), "0 means it doesn't say");
        assert_eq!(read(at("A", "two")), (1, None));
    }

    fn labels<T>(groups: &[Group<T>]) -> Vec<&str> {
        groups.iter().map(|g| g.label.to_str().unwrap()).collect()
    }

    #[test]
    fn release_spanning_disc_folders_and_duplicate_copy() {
        let groups = group_files(vec![
            in_release("/m/flac/A/Album/DISC 01/01.flac", "t1"),
            in_release("/m/flac/A/Album/DISC 01/02.flac", "t2"),
            in_release("/m/flac/A/Album/DISC 02/01.flac", "t3"),
            in_release("/m/mp3/A/Album/DISC 01/01.mp3", "t1"),
            in_release("/m/mp3/A/Album/DISC 01/02.mp3", "t2"),
            in_release("/m/mp3/A/Album/DISC 02/01.mp3", "t3"),
        ]);
        assert_eq!(labels(&groups), ["/m/flac/A/Album", "/m/mp3/A/Album"]);
        assert_eq!(
            groups.iter().map(|g| g.files.len()).collect::<Vec<_>>(),
            [3, 3]
        );
        assert!(
            groups[1]
                .files
                .iter()
                .all(|f| f.path.extension().unwrap() == "mp3")
        );
    }

    #[test]
    fn non_album_and_untagged() {
        let recording = |path, id: &str, album: &str| Identity {
            recordingid: id.to_string(),
            album: album.to_string(),
            ..fake(path)
        };
        let named = |path, album: &str| Identity {
            album: album.to_string(),
            ..fake(path)
        };
        let groups = group_files(vec![
            recording("/m/A/[standalone]/x.flac", "r1", "[standalone recordings]"),
            recording("/m/A/[standalone]/y.flac", "r2", "[standalone recordings]"),
            named("/m/B/Demo/1.mp3", "Demo"),
            named("/m/B/Demo/2.mp3", "demo"),
            fake("/m/C/loose.mp3"),
        ]);
        assert_eq!(labels(&groups), ["/m/A/[standalone]", "/m/B/Demo", "/m/C"]);
        assert_eq!(
            groups.iter().map(|g| g.standalone).collect::<Vec<_>>(),
            [true, false, true]
        );
        assert_eq!(
            groups.iter().map(|g| g.files.len()).collect::<Vec<_>>(),
            [2, 2, 1]
        );
    }

    #[test]
    fn release_id_ignores_case_and_surrounding_space() {
        let mixed = |path, id: &str| Identity {
            albumid: id.to_string(),
            ..fake(path)
        };
        let groups = group_files(vec![
            mixed("/m/a/1.flac", "ABC-1"),
            mixed("/m/a/2.flac", " abc-1 "),
        ]);
        assert_eq!(groups.len(), 1);
    }

    #[test]
    fn standalone_tracks_are_batched() {
        let files: Vec<_> = (0..120)
            .map(|n| fake(&format!("/m/a/{n:03}.mp3")))
            .collect();
        let groups = group_files(files);
        assert_eq!(
            groups.iter().map(|g| g.files.len()).collect::<Vec<_>>(),
            [50, 50, 20]
        );
        assert!(groups.iter().all(|g| g.standalone));
        assert_eq!(groups[1].files[0].path, Path::new("/m/a/050.mp3"));
    }

    #[test]
    fn track_key_falls_back_to_disc_and_track_number() {
        let at = |path, disc: &str, track: &str| Identity {
            albumid: "rel".to_string(),
            disc: disc.to_string(),
            track: track.to_string(),
            ..fake(path)
        };
        // "1/2" and an empty disc both mean disc 1, so these two folders hold the same track.
        let groups = group_files(vec![
            at("/m/a/1.flac", "1/2", "3/12"),
            at("/m/b/1.flac", "", "3"),
        ]);
        assert_eq!(labels(&groups), ["/m/a", "/m/b"]);
    }

    #[test]
    fn closest_copy_wins_and_the_earliest_wins_a_tie() {
        // /m/x and /m/y both hold t1. /m/z is free to join either and is equally close to both,
        // so it joins the earliest copy.
        let groups = group_files(vec![
            in_release("/m/x/1.flac", "t1"),
            in_release("/m/y/1.flac", "t1"),
            in_release("/m/z/2.flac", "t2"),
        ]);
        assert_eq!(labels(&groups), ["/m", "/m/y"]);
        assert_eq!(groups[0].files.len(), 2);
        assert_eq!(groups[0].files[1].path, Path::new("/m/z/2.flac"));

        // /m/y/disc2 is closer to /m/y than to /m/x, so it joins the later copy.
        let groups = group_files(vec![
            in_release("/m/x/1.flac", "t1"),
            in_release("/m/y/1.flac", "t1"),
            in_release("/m/y/disc2/2.flac", "t2"),
        ]);
        assert_eq!(labels(&groups), ["/m/x", "/m/y"]);
        assert_eq!(groups[1].files.len(), 2);
    }

    #[test]
    fn paths_sort_as_strings_not_components() {
        // A space sorts before "/", so as strings "b c" comes first. Component-wise order
        // would put "b/d.flac" first.
        let groups = group_files(vec![
            in_release("/m/b/d.flac", "t1"),
            in_release("/m/b c/d.flac", "t2"),
        ]);
        assert_eq!(groups.len(), 1);
        let paths: Vec<_> = groups[0]
            .files
            .iter()
            .map(|f| f.path.to_str().unwrap())
            .collect();
        assert_eq!(paths, ["/m/b c/d.flac", "/m/b/d.flac"]);
    }
}
