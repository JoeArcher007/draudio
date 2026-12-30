//! The whole pipeline on real music: the `music/` folder of the test data, `$DRAUDIO_TESTDATA`,
//! copied first so it stays clean. Needs that and rsgain, so it only runs with: cargo test --
//! --ignored. rsgain is `$DRAUDIO_RSGAIN`, or else the newest found, as the setting's default.
//! DRAUDIO_KEEP=<dir> leaves the tagged copies there for checking with other tools.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use draudio::grouping::{DiscsApart, group_files};
use draudio::journal::Journal;
use draudio::rsgain::{self, AlbumScans, Measurement, Scan};
use draudio::settings::Settings;
use draudio::tags::LAYOUT;
use draudio::tags::flac::{self, FlacFile};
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

/// The test data folder, which isn't part of the project. The battery sets it.
fn testdata() -> PathBuf {
    PathBuf::from(
        std::env::var_os("DRAUDIO_TESTDATA").expect("set DRAUDIO_TESTDATA to the test data folder"),
    )
}

fn flacs(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            flacs(&path, found);
        } else if path.extension().is_some_and(|ext| ext == "flac") {
            found.push(path);
        }
    }
}

/// Metadata blocks as (kind, body), and the audio after them, read without any draudio code.
fn parts_of(path: &Path) -> (Vec<(u8, Vec<u8>)>, Vec<u8>) {
    let data = fs::read(path).unwrap();
    let mut at = 4;
    let mut blocks = Vec::new();
    loop {
        let head = data[at];
        let len = u32::from_be_bytes([0, data[at + 1], data[at + 2], data[at + 3]]) as usize;
        blocks.push((head & 0x7f, data[at + 4..at + 4 + len].to_vec()));
        at += 4 + len;
        if head & 0x80 != 0 {
            return (blocks, data[at..].to_vec());
        }
    }
}

#[test]
#[ignore = "needs DRAUDIO_TESTDATA and rsgain"]
fn tags_a_real_library_and_changes_nothing_else() {
    let source = testdata().join("music");
    let target = match std::env::var_os("DRAUDIO_KEEP") {
        Some(dir) => PathBuf::from(dir),
        None => Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("real-{}", std::process::id())),
    };
    assert!(
        !target.starts_with("/mnt"),
        "tests never write under /mnt, where shares go"
    );
    let _ = fs::remove_dir_all(&target);
    fs::create_dir_all(target.parent().unwrap()).unwrap();
    let copied = Command::new("cp")
        .args(["-a", "--reflink=auto"])
        .arg(&source)
        .arg(&target)
        .status()
        .unwrap();
    assert!(copied.success());

    let mut paths = Vec::new();
    flacs(&target, &mut paths);
    paths.sort();
    assert_eq!(paths.len(), 65);

    let settings = Settings {
        rsgain_command: std::env::var("DRAUDIO_RSGAIN").unwrap_or_else(|_| "rsgain".to_string()),
        ..defaults()
    };
    println!("{}", rsgain::check(&settings).unwrap());
    let journal = Journal::open(&target.join(".journal")).unwrap();

    let read_started = Instant::now();
    let identities: Vec<_> = paths
        .iter()
        .map(|p| FlacFile::open(p).unwrap().identity())
        .collect();
    println!(
        "read tags of {} files in {:?}",
        paths.len(),
        read_started.elapsed()
    );
    let groups = group_files(identities, &DiscsApart::default());
    println!("{} albums", groups.len());
    assert_eq!(groups.len(), 3);

    let mut changed = 0;
    let (mut scanning, mut writing) = (Duration::ZERO, Duration::ZERO);
    for group in &groups {
        let album: Vec<&Path> = group.files.iter().map(|f| f.path.as_path()).collect();
        let is_opus = vec![false; album.len()];
        let started = Instant::now();
        let scans = rsgain::scan_album(&settings, &album, &is_opus).unwrap();
        scanning += started.elapsed();

        let started = Instant::now();
        for (index, path) in album.iter().enumerate() {
            let want = wanted_tags(&settings, &scans, index, false, group.standalone).unwrap();
            let changes = flac::apply(path, &want, &settings, &journal).unwrap();
            // With DRAUDIO_FORCE_TIDY, a file not laid out tidily says so too.
            changed += changes
                .iter()
                .filter(|change| change.name != LAYOUT)
                .count();
        }
        writing += started.elapsed();
    }
    println!("wrote {changed} tags: rsgain {scanning:?}, writing {writing:?}");
    assert_eq!(changed, 65 * 4);
    assert_eq!(journal.entries().unwrap(), Vec::<PathBuf>::new());

    // A second pass finds nothing left to do, and leaves every file exactly as it was.
    let before: Vec<_> = paths.iter().map(|p| fs::read(p).unwrap()).collect();
    for group in &groups {
        let album: Vec<&Path> = group.files.iter().map(|f| f.path.as_path()).collect();
        let is_opus = vec![false; album.len()];
        let scans = rsgain::scan_album(&settings, &album, &is_opus).unwrap();
        for (index, path) in album.iter().enumerate() {
            let want = wanted_tags(&settings, &scans, index, false, group.standalone).unwrap();
            assert_eq!(flac::apply(path, &want, &settings, &journal).unwrap(), []);
        }
    }
    let after: Vec<_> = paths.iter().map(|p| fs::read(p).unwrap()).collect();
    assert!(before == after, "a second run changed a file");

    for path in &paths {
        let relative = path.strip_prefix(&target).unwrap();
        let original = source.join(relative);
        assert_eq!(
            fs::metadata(path).unwrap().len(),
            fs::metadata(&original).unwrap().len(),
            "{relative:?} changed size"
        );
        let (blocks, audio) = parts_of(path);
        let (original_blocks, original_audio) = parts_of(&original);
        assert!(audio == original_audio, "{relative:?} audio changed");

        let kinds: Vec<u8> = blocks.iter().map(|block| block.0).collect();
        let tags = kinds.iter().position(|&kind| kind == 4).unwrap();
        assert_eq!(
            kinds[tags + 1],
            1,
            "{relative:?} padding isn't right after the tags"
        );

        let content = |blocks: &[(u8, Vec<u8>)]| -> Vec<(u8, Vec<u8>)> {
            let keep = |block: &&(u8, Vec<u8>)| block.0 != 1 && block.0 != 4;
            blocks.iter().filter(keep).cloned().collect()
        };
        assert!(
            content(&blocks) == content(&original_blocks),
            "{relative:?} blocks changed"
        );
    }

    if std::env::var_os("DRAUDIO_KEEP").is_none() {
        fs::remove_dir_all(&target).unwrap();
    }
}

/// For `flac --test` on real files with old tags after their audio. DRAUDIO_FLAC_DIR is the folder to
/// tag in place, and it must be a local copy.
#[test]
#[ignore = "needs DRAUDIO_FLAC_DIR"]
fn tags_flacs_in_a_local_folder() {
    let dir = PathBuf::from(std::env::var_os("DRAUDIO_FLAC_DIR").expect("DRAUDIO_FLAC_DIR"));
    assert!(
        !dir.starts_with("/mnt"),
        "tests never write under /mnt, where shares go"
    );
    let journal = Journal::open(&dir.join(".journal")).unwrap();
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
    flacs(&dir, &mut paths);
    assert!(!paths.is_empty());
    for path in &paths {
        let changes = flac::apply(path, &want, &settings, &journal).unwrap();
        println!("{}: {} changes", path.display(), changes.len());
        assert_eq!(flac::apply(path, &want, &settings, &journal).unwrap(), []);
    }
}
