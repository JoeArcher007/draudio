//! Reads every rip log in a folder of real ones, as copied from a library, and checks each one
//! the parsers know is read whole. Point `DRAUDIO_RIPLOGS` at the folder. Only reads.

use std::path::{Path, PathBuf};

use draudio::riplog::{self, Ripper};

fn every_file(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            every_file(&path, found);
        } else {
            found.push(path);
        }
    }
}

#[test]
#[ignore = "needs DRAUDIO_RIPLOGS, a folder of real logs"]
fn reads_every_real_log() {
    let Ok(dir) = std::env::var("DRAUDIO_RIPLOGS") else {
        panic!("set DRAUDIO_RIPLOGS");
    };
    let mut files = Vec::new();
    every_file(Path::new(&dir), &mut files);
    files.sort();
    let (mut logs, mut rips, mut tracks, mut images) = (0, 0, 0, 0);
    let mut by_ripper = std::collections::BTreeMap::new();
    let mut unread = Vec::new();
    let mut no_crc = Vec::new();
    let mut verdicts = std::collections::BTreeMap::new();
    let mut absent_unread = Vec::new();
    for path in &files {
        let text = riplog::text_of(&std::fs::read(path).unwrap());
        let known = text.contains("Exact Audio Copy V")
            || text.contains("EAC extraction logfile")
            || text.contains("X Lossless Decoder")
            || text.contains("Ripped LBA ")
            || text.contains("CUERipper v")
            || text.contains("Log created by: whipper")
            || text.contains("Rubyripper");
        let found = riplog::parse(&text);
        if known && found.is_empty() {
            unread.push(path.clone());
        }
        if !found.is_empty() {
            logs += 1;
        }
        for rip in &found {
            rips += 1;
            *by_ripper
                .entry(rip.ripper.map_or("?", Ripper::name))
                .or_insert(0) += 1;
            tracks += rip.tracks.len();
            for track in &rip.tracks {
                *verdicts
                    .entry((
                        rip.ripper.map_or("?", Ripper::name),
                        format!("{:?}", track.accuraterip.map(|ar| ar.verdict)),
                    ))
                    .or_insert(0) += 1;
            }
            if rip.image.is_some() {
                images += 1;
            } else if rip.tracks.iter().any(|track| track.copy.is_none()) {
                no_crc.push(path.clone());
            }
        }
    }
    // A log read that says, in English or Russian, that AccurateRip didn't have a track, but has
    // no track read so. The CUETools database's plug-in says the same of its own database, which
    // isn't AccurateRip's.
    for path in &files {
        let text = riplog::text_of(&std::fs::read(path).unwrap());
        let says = text.lines().any(|line| {
            !line.contains("CTDB")
                && [
                    "not present in AccurateRip database",
                    "not present in database",
                    "не обнаружен в базе AccurateRip",
                    "отсутствует в базе данных",
                ]
                .iter()
                .any(|words| line.contains(words))
        });
        let rips = riplog::parse(&text);
        let read = rips.iter().any(|rip| {
            rip.tracks.iter().any(|track| {
                track
                    .accuraterip
                    .is_some_and(|ar| ar.verdict == riplog::Verdict::NotInDatabase)
            })
        });
        if says && !rips.is_empty() && !read {
            absent_unread.push(path.clone());
        }
    }
    println!(
        "{} files, {logs} logs, {rips} rips ({images} images), {tracks} tracks",
        files.len()
    );
    println!("by ripper: {by_ripper:?}");
    println!("known but not read: {}", unread.len());
    for path in unread.iter().take(15) {
        println!("    {}", path.display());
    }
    println!("rips with a track that has no CRC: {}", no_crc.len());
    for path in no_crc.iter().take(15) {
        println!("    {}", path.display());
    }
    println!("tracks by AccurateRip's verdict:");
    for ((ripper, verdict), count) in &verdicts {
        println!("    {ripper:11} {verdict:22} {count}");
    }
    println!(
        "logs saying AccurateRip didn't have a track, with none read so: {}",
        absent_unread.len()
    );
    for path in absent_unread.iter().take(15) {
        println!("    {}", path.display());
    }
    assert!(unread.is_empty());
}
