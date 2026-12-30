//! The MP4 writer on real files. `tests/oracle/mp4_check.py` picks the files and judges the
//! result: run that, not this. DRAUDIO_MP4_DIR is the folder to tag in place, and it must be a local
//! copy. With a real album in it, DRAUDIO_MP4_ALBUMS measures it with rsgain first.

use std::fs;
use std::path::{Path, PathBuf};

use draudio::grouping::{DiscsApart, group_files};
use draudio::journal::Journal;
use draudio::rsgain::{self, AlbumScans, Measurement, Scan};
use draudio::settings::Settings;
use draudio::tags::mp4::{self, Mp4File};
use draudio::values::wanted_tags;

/// The defaults, with `force_tidy` on if DRAUDIO_FORCE_TIDY is set, and `tidy_moves_audio` if
/// DRAUDIO_TIDY_MOVES_AUDIO is, to check tidying on real files.
fn defaults() -> Settings {
    Settings {
        force_tidy: std::env::var_os("DRAUDIO_FORCE_TIDY").is_some(),
        tidy_moves_audio: std::env::var_os("DRAUDIO_TIDY_MOVES_AUDIO").is_some(),
        ..Settings::default()
    }
}

fn files(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            files(&path, found);
        } else if path
            .extension()
            .is_some_and(|ext| ext == "m4a" || ext == "mp4")
        {
            found.push(path);
        }
    }
}

#[test]
#[ignore = "run through tests/oracle/mp4_check.py"]
fn tags_real_mp4s_in_a_local_folder() {
    let dir = PathBuf::from(std::env::var_os("DRAUDIO_MP4_DIR").expect("DRAUDIO_MP4_DIR"));
    assert!(
        !dir.starts_with("/mnt"),
        "tests never write under /mnt, where shares go"
    );
    let journal_dir = dir.join(".journal");
    let journal = Journal::open(&journal_dir).unwrap();
    let settings = defaults();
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
    let want = wanted_tags(&settings, &scans, 0, false, false).unwrap();

    let mut paths = Vec::new();
    files(&dir, &mut paths);
    paths.sort();
    assert!(!paths.is_empty());

    let mut rewritten = 0;
    for path in &paths {
        let before = fs::metadata(path).unwrap().len();
        mp4::apply(path, &want, &settings, &journal)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        rewritten += usize::from(fs::metadata(path).unwrap().len() != before);
        let again = mp4::apply(path, &want, &settings, &journal).unwrap();
        assert_eq!(again, [], "{}", path.display());
    }
    assert_eq!(journal.entries().unwrap(), Vec::<std::path::PathBuf>::new());
    println!("{} files, {rewritten} rewritten", paths.len());
}

#[test]
#[ignore = "run through tests/oracle/mp4_check.py"]
fn pipeline_tags_whole_albums() {
    let dir = PathBuf::from(std::env::var_os("DRAUDIO_MP4_ALBUMS").expect("DRAUDIO_MP4_ALBUMS"));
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
    files(&dir, &mut paths);
    paths.sort();
    let identities: Vec<_> = paths
        .iter()
        .map(|path| Mp4File::open(path).unwrap().identity())
        .collect();
    for pass in 0..2 {
        for group in group_files(identities.clone(), &DiscsApart::default()) {
            let album: Vec<&Path> = group.files.iter().map(|f| f.path.as_path()).collect();
            let scans = rsgain::scan_album(&settings, &album, &vec![false; album.len()]).unwrap();
            for (index, path) in album.iter().enumerate() {
                let want = wanted_tags(&settings, &scans, index, false, group.standalone).unwrap();
                let changes = mp4::apply(path, &want, &settings, &journal).unwrap();
                if pass == 1 {
                    assert_eq!(changes, [], "{}", path.display());
                }
            }
        }
    }
    println!("{} files in albums", paths.len());
}
