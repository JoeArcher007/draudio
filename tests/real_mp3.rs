//! The MP3 writer on real tags. `tests/oracle/id3_check.py` makes the sample and judges the
//! result, because a tag upgrade needs a second opinion: run that, not this.
//! DRAUDIO_MP3_DIR is the folder to tag in place, and it must be a local copy.

use std::fs;
use std::path::{Path, PathBuf};

use draudio::grouping::{DiscsApart, group_files};
use draudio::journal::Journal;
use draudio::rsgain::{self, AlbumScans, Measurement, Scan};
use draudio::settings::Settings;
use draudio::tags::mp3::{self, ID3_VERSION, Mp3File};
use draudio::tags::trailer::LEGACY_TAGS;
use draudio::values::{Wanted, wanted_tags};

/// The defaults, with `force_tidy` on if DRAUDIO_FORCE_TIDY is set, and `tidy_moves_audio` if
/// DRAUDIO_TIDY_MOVES_AUDIO is, to check tidying on real files.
fn defaults() -> Settings {
    Settings {
        force_tidy: std::env::var_os("DRAUDIO_FORCE_TIDY").is_some(),
        tidy_moves_audio: std::env::var_os("DRAUDIO_TIDY_MOVES_AUDIO").is_some(),
        ..Settings::default()
    }
}

fn mp3s(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            mp3s(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "mp3") {
            found.push(path);
        }
    }
}

fn want() -> Wanted {
    let measurement = |gain: &str, peak: &str| Measurement {
        gain: gain.to_string(),
        peak: peak.to_string(),
    };
    let scans = AlbumScans {
        replaygain: Some(Scan {
            tracks: vec![measurement("-6.54", "0.988553")],
            album: Some(measurement("-7.10", "1.020000")),
        }),
        r128: None,
    };
    wanted_tags(&Settings::default(), &scans, 0, false, false).unwrap()
}

#[test]
#[ignore = "run through tests/oracle/id3_check.py"]
fn tags_real_mp3s_in_a_local_folder() {
    let dir = PathBuf::from(std::env::var_os("DRAUDIO_MP3_DIR").expect("DRAUDIO_MP3_DIR"));
    assert!(
        !dir.starts_with("/mnt"),
        "tests never write under /mnt, where shares go"
    );
    let journal_dir = dir.join(".journal");
    let journal = Journal::open(&journal_dir).unwrap();
    let (settings, want) = (defaults(), want());

    let mut paths = Vec::new();
    mp3s(&dir, &mut paths);
    paths.sort();
    assert!(!paths.is_empty());

    let (mut upgraded, mut removed, mut grew) = (0, 0, 0);
    for path in &paths {
        let before = fs::metadata(path).unwrap().len();
        let changes = mp3::apply(path, &want, &settings, &journal)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        upgraded += changes.iter().filter(|c| c.name == ID3_VERSION).count();
        removed += changes.iter().filter(|c| c.name == LEGACY_TAGS).count();
        grew += usize::from(fs::metadata(path).unwrap().len() > before);
        let again = mp3::apply(path, &want, &settings, &journal).unwrap();
        assert_eq!(again, [], "{}", path.display());
    }
    assert_eq!(journal.entries().unwrap(), Vec::<std::path::PathBuf>::new());
    println!(
        "{} files, {upgraded} upgraded, {removed} lost old tags, {grew} rewritten",
        paths.len()
    );
}

#[test]
#[ignore = "run through tests/oracle/id3_check.py"]
fn pipeline_tags_whole_albums() {
    let dir = PathBuf::from(std::env::var_os("DRAUDIO_MP3_ALBUMS").expect("DRAUDIO_MP3_ALBUMS"));
    assert!(
        !dir.starts_with("/mnt"),
        "tests never write under /mnt, where shares go"
    );
    // $DRAUDIO_RSGAIN, or else the newest rsgain found, as the setting's default finds it.
    let settings = Settings {
        rsgain_command: std::env::var("DRAUDIO_RSGAIN").unwrap_or_else(|_| "rsgain".to_string()),
        ..defaults()
    };
    let journal = Journal::open(&dir.join(".journal")).unwrap();

    let mut paths = Vec::new();
    mp3s(&dir, &mut paths);
    paths.sort();
    let identities: Vec<_> = paths
        .iter()
        .map(|path| Mp3File::open(path).unwrap().identity())
        .collect();
    for pass in 0..2 {
        for group in group_files(identities.clone(), &DiscsApart::default()) {
            let album: Vec<&Path> = group.files.iter().map(|f| f.path.as_path()).collect();
            let scans = rsgain::scan_album(&settings, &album, &vec![false; album.len()]).unwrap();
            for (index, path) in album.iter().enumerate() {
                let want = wanted_tags(&settings, &scans, index, false, group.standalone).unwrap();
                let changes = mp3::apply(path, &want, &settings, &journal).unwrap();
                if pass == 1 {
                    assert_eq!(changes, [], "{}", path.display());
                }
            }
        }
    }
}
