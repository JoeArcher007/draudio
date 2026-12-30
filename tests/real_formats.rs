//! Every writer through its one entry point. `tests/oracle/format_check.py` makes the files and
//! judges the result: run that, not this. DRAUDIO_FORMATS_DIR is the folder to tag in place, and it
//! must be local. DRAUDIO_GAIN is the track gain to write, which tests can change between runs.

use std::fs;
use std::path::PathBuf;

use draudio::journal::Journal;
use draudio::rsgain::{AlbumScans, Measurement, Scan};
use draudio::settings::Settings;
use draudio::tags;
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

#[test]
#[ignore = "run through tests/oracle/format_check.py"]
fn tags_every_file_in_a_local_folder() {
    let dir = PathBuf::from(std::env::var_os("DRAUDIO_FORMATS_DIR").expect("DRAUDIO_FORMATS_DIR"));
    assert!(
        !dir.starts_with("/mnt"),
        "tests never write under /mnt, where shares go"
    );
    let gain = std::env::var("DRAUDIO_GAIN").unwrap_or_else(|_| "-6.54".to_string());
    let journal_dir = dir.join(".journal");
    let journal = Journal::open(&journal_dir).unwrap();
    let settings = defaults();
    let measurement = |gain: &str, peak: &str| Measurement {
        gain: gain.to_string(),
        peak: peak.to_string(),
    };
    let scan = |gain: &str, album: &str| Scan {
        tracks: vec![measurement(gain, "0.988553")],
        album: Some(measurement(album, "1.020000")),
    };
    let scans = AlbumScans {
        replaygain: Some(scan(&gain, "-7.10")),
        r128: Some(scan(&gain, "-7.10")),
    };

    let mut paths: Vec<PathBuf> = fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.is_file())
        .collect();
    paths.sort();
    for path in &paths {
        let is_opus = tags::is_opus(path).unwrap_or_else(|error| panic!("{error}"));
        let want = wanted_tags(&settings, &scans, 0, is_opus, false).unwrap();

        // A dry run has to say exactly what a real run does, and leave the file alone doing it.
        let before = fs::read(path).unwrap();
        let planned = tags::plan(path, &want, tags::Tidy::of(&settings)).unwrap();
        assert!(fs::read(path).unwrap() == before, "{}", path.display());

        let changes = tags::apply(path, &want, &settings, &journal)
            .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
        assert_eq!(changes, planned, "{}", path.display());
        println!("{}: {} changes", path.display(), changes.len());
        let again = tags::apply(path, &want, &settings, &journal).unwrap();
        assert_eq!(again, [], "{}", path.display());
    }
    assert_eq!(journal.entries().unwrap(), Vec::<std::path::PathBuf>::new());
}
