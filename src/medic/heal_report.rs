//! The heal report (`docs/SPEC.md` §10): a text file CUE Medic keeps in each folder whose audio
//! it changes, with an entry for every change, newest last. It says what was wrong, how the new
//! tracks were proved, each track's CRC, where the old audio went, and which run record takes it
//! back.
//!
//! It's for people to read, and nothing takes it as proof. It holds every track's CRC, so a report
//! taken for a rip log would prove its own heal: the rip-log reader refuses it by its first line.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::{Place, Report, TrackLine};
use crate::attributes;
use crate::journal::Journal;
use crate::text::{printable, shown};

/// The report's name in its folder.
pub const NAME: &str = "draudio-heal-report.txt";

/// Its first line, by which the rip-log reader knows it isn't a log.
pub const FIRST_LINE: &str = "Dr. Audiofile heal report";

/// The largest report added to. An entry is about 2 KB.
const LARGEST: u64 = 16 << 20;

/// True if `text` is a heal report, which is never a rip log.
pub fn is_heal_report(text: &str) -> bool {
    text.trim_start_matches('\u{feff}').starts_with(FIRST_LINE)
}

fn header() -> String {
    format!(
        "{FIRST_LINE}\n{}\n\
         Each time CUE Medic changes the audio in this folder, it adds an entry here, newest last,\n\
         and so does each scan or undo after it that changes the files' tags.\n\
         It's a report for people to read, not a rip log: Dr. Audiofile never takes it as proof.\n",
        "=".repeat(FIRST_LINE.len())
    )
}

/// The time now in the local time zone, with its offset from UTC.
fn local_time() -> String {
    let tm = super::aside::local_tm();
    let offset = tm.tm_gmtoff / 60;
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02} {}{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec,
        if offset < 0 { '-' } else { '+' },
        offset.abs() / 60,
        offset.abs() % 60
    )
}

/// A path as a line of the report can hold it: bytes that aren't text spelled out, and nothing
/// that could start a line of its own.
fn named(path: &Path) -> String {
    printable(&shown(path))
}

/// A path's own name, or the path if it has none.
fn file_name(path: &Path) -> String {
    named(path.file_name().map_or(path, Path::new))
}

/// A line of the report's own: a capital first letter, and a full stop.
fn sentence(line: &str) -> String {
    let mut chars = line.chars();
    let mut text: String = match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => return String::new(),
    };
    if !text.ends_with(['.', '!', '?', ':']) {
        text.push('.');
    }
    printable(&text)
}

/// A length or a place in an album, as `m:ss.ff` in CD frames where the rate allows.
pub fn cd_time(frames: u64, rate: u32) -> String {
    if rate == 0 {
        return String::new();
    }
    if rate.is_multiple_of(75) {
        let cd_frames = frames / u64::from(rate / 75);
        let seconds = cd_frames / 75;
        format!("{}:{:02}.{:02}", seconds / 60, seconds % 60, cd_frames % 75)
    } else {
        format!("{:.3} s", frames as f64 / f64::from(rate))
    }
}

/// Where a file taken out of its album went, as the report says it.
fn place_line(place: &Place) -> String {
    match place {
        Place::Trash { file, .. } => format!("into the trash, at {}", named(&file.0)),
        Place::Folder { file } => format!(
            "into {}, at {}",
            super::aside::WOUNDED_FOLDER,
            named(&file.0)
        ),
        Place::Deleted => "deleted".to_string(),
    }
}

/// The name of a run's record, which `draudio undo` takes.
fn record_name(record: &Path) -> String {
    file_name(record)
}

fn section(text: &mut String, title: &str, lines: impl IntoIterator<Item = String>) {
    let lines: Vec<String> = lines.into_iter().collect();
    if lines.is_empty() {
        return;
    }
    text.push_str(&format!("\n{title}\n"));
    for line in lines {
        text.push_str(&format!("    {line}\n"));
    }
}

/// An entry's first lines: when, what was done, and `more` of it, if anything, each a sentence on a
/// line of its own.
fn opening(text: &mut String, heading: &str, what: &str, more: Option<&str>, record: &Path) {
    text.push_str(&format!("\n== {heading}, {} ==\n", local_time()));
    for line in std::iter::once(what).chain(more) {
        text.push_str(&format!("{}\n", sentence(line)));
    }
    text.push_str(&format!(
        "By Dr. Audiofile {}. Run record: {}\n",
        env!("CARGO_PKG_VERSION"),
        record_name(record)
    ));
}

fn tracks_table(tracks: &[TrackLine], silence: bool) -> Vec<String> {
    let mut lines = vec![if silence {
        "CRC32     Length    File".to_string()
    } else {
        "CRC32     Start     Length    File".to_string()
    }];
    for track in tracks {
        let crc = track
            .crc
            .map_or("--------".to_string(), |crc| format!("{crc:08X}"));
        let length = cd_time(track.frames, track.rate);
        lines.push(if silence {
            format!("{crc}  {length:<8}  {}", file_name(&track.path))
        } else {
            format!(
                "{crc}  {:<8}  {length:<8}  {}",
                cd_time(track.start, track.rate),
                file_name(&track.path)
            )
        });
    }
    lines
}

fn out_lines(out: &[(&Path, &Place)]) -> Vec<String> {
    out.iter()
        .map(|(path, place)| format!("{}\n        {}", file_name(path), place_line(place)))
        .collect()
}

/// A log as the report names it: by its own name if it's in the album's folder, or in full.
fn log_line(log: &Path, folder: &Path) -> String {
    if log.parent() == Some(folder) {
        file_name(log)
    } else {
        named(log)
    }
}

/// The entry for an album cut, healed or given its silent tracks again.
pub fn changed(
    report: &Report,
    heading: &str,
    logs: &[&Path],
    out: &[(&Path, &Place)],
    record: &Path,
) -> String {
    let mut text = String::new();
    opening(&mut text, heading, &report.what, None, record);
    section(
        &mut text,
        "Proved:",
        report.proof.iter().map(|line| sentence(line)),
    );
    section(
        &mut text,
        "Notes:",
        report.notes.iter().map(|line| sentence(line)),
    );
    section(
        &mut text,
        "Rip logs its tracks were compared with:",
        logs.iter().map(|log| log_line(log, &report.folder)),
    );
    section(
        &mut text,
        "The new tracks, with the CRC32 of each one's audio, as a ripper's log gives it:",
        tracks_table(&report.tracks, report.silence),
    );
    if out.is_empty() {
        text.push_str("\nNothing was taken out.\n");
    } else {
        section(&mut text, "The old audio:", out_lines(out));
    }
    text.push_str(&format!(
        "\nTo take this back: draudio undo {}\n",
        record_name(record)
    ));
    text
}

/// The entry for an undo, which put the audio of the run `undid` back.
pub fn undone(
    report: &Report,
    undid: &str,
    back: &[&Path],
    out: &[(&Path, &Place)],
    record: &Path,
) -> String {
    let mut text = String::new();
    // Under the headline, what moved, said in full file by file below: an undo of silent tracks
    // made again brings nothing back, and an undo of that takes nothing out.
    let moved = match (back.is_empty(), out.is_empty()) {
        (false, false) => Some(
            "The files that run took out are back in their places, and the files that run put \
             in are taken out",
        ),
        (true, false) => Some(
            "The files that run put in are taken out. That run took nothing out, so nothing \
             comes back",
        ),
        (false, true) => Some(
            "The files that run took out are back in their places. That run put nothing in, so \
             nothing is taken out",
        ),
        (true, true) => None,
    };
    let what = format!(
        "{} by run {}, now taken back by draudio undo",
        report.what,
        printable(undid)
    );
    opening(&mut text, "Undone", &what, moved, record);
    section(
        &mut text,
        "Put back:",
        back.iter().map(|path| file_name(path)),
    );
    if out.is_empty() {
        text.push_str("\nNothing was taken out.\n");
    } else {
        section(&mut text, "Taken out:", out_lines(out));
    }
    section(
        &mut text,
        "Notes:",
        report.notes.iter().map(|line| sentence(line)),
    );
    text.push_str(&format!(
        "\nTo take this back: draudio undo {}\n",
        record_name(record)
    ));
    text
}

/// What a scan, or an undo of one, changed in a file: each tag's name, or the name of a change
/// that isn't a tag's, like `layout`, with what it was and what it is now.
pub struct FileChanges<'a> {
    pub path: &'a Path,
    pub changes: Vec<(&'a str, Option<&'a str>, Option<&'a str>)>,
}

/// True if `folder` has a heal report, which a scan or an undo adds to. Neither begins one: a
/// report is of what CUE Medic did, and what came after.
pub fn is_in(folder: &Path) -> bool {
    fs::symlink_metadata(folder.join(NAME)).is_ok()
}

fn files(count: usize) -> String {
    format!("{count} file{}", if count == 1 { "" } else { "s" })
}

/// Each file, and under it each of its changes, as the scan's own report lists them.
fn changes_lines(changed: &[FileChanges]) -> Vec<String> {
    let width = changed
        .iter()
        .flat_map(|file| file.changes.iter().map(|(name, ..)| name.chars().count()))
        .max()
        .unwrap_or(0);
    let value = |value: &Option<&str>| value.map_or("(none)".to_string(), printable);
    let mut lines = Vec::new();
    for file in changed {
        lines.push(file_name(file.path));
        for (name, old, new) in &file.changes {
            lines.push(format!(
                "    {:<width$}  {} -> {}",
                printable(name),
                value(old),
                value(new)
            ));
        }
    }
    lines
}

/// The entry for a scan that wrote `changed`, the files of an album in a folder with a heal
/// report, after measuring `album_gain`, in dB, over all `album_files` of the album, in
/// `album_folders` folders.
pub fn scanned(
    changed: &[FileChanges],
    album_gain: Option<&str>,
    album_files: usize,
    album_folders: usize,
    record: &Path,
) -> String {
    let mut text = String::new();
    let what = format!(
        "{} here written by a scan: {} ReplayGain, and anything cleaned or tidied",
        files(changed.len()),
        if changed.len() == 1 { "its" } else { "their" }
    );
    let gain = album_gain.map(|gain| {
        let folders = if album_folders > 1 {
            format!(", in {album_folders} folders")
        } else {
            String::new()
        };
        format!(
            "Album gain {} dB, measured over all {} of the album{folders}",
            printable(gain),
            files(album_files)
        )
    });
    opening(&mut text, "Scanned", &what, gain.as_deref(), record);
    section(
        &mut text,
        "What changed in each file:",
        changes_lines(changed),
    );
    text.push_str(&format!(
        "\nTo take this back: draudio undo {}\n",
        record_name(record)
    ));
    text
}

/// The entry for an undo that put `changed` back as they were before the scan `undid`.
pub fn scan_undone(changed: &[FileChanges], undid: &str, record: &Path) -> String {
    let mut text = String::new();
    let what = format!(
        "{} here put back as {} before run {}, by draudio undo",
        files(changed.len()),
        if changed.len() == 1 {
            "it was"
        } else {
            "they were"
        },
        printable(undid)
    );
    opening(&mut text, "Undone", &what, None, record);
    section(
        &mut text,
        "What changed in each file:",
        changes_lines(changed),
    );
    text.push_str(&format!(
        "\nTo take this back: draudio undo {}\n",
        record_name(record)
    ));
    text
}

/// Adds `entry` to the report in `folder`, making the report if it isn't there. The report only
/// takes its name once it's whole, so stopping partway leaves it as it was. Anything at its name
/// that isn't a report Dr. Audiofile made, or that can't be written, is left alone, and the error
/// says why.
pub fn add(journal: &Journal, folder: &Path, entry: &str) -> Result<PathBuf, String> {
    let path = folder.join(NAME);
    let fail = |why: String| format!("{}: {why}", named(&path));
    let _hold = journal
        .hold(&path)
        .map_err(|error| fail(format!("can't be held: {error}")))?;
    // Not followed if it's a link, and not waited on if it's a pipe.
    let opened = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path);
    let old = match opened {
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) if error.raw_os_error() == Some(libc::ELOOP) => {
            return Err(fail("is a link, so it's left alone".to_string()));
        }
        Err(error) => return Err(fail(error.to_string())),
        Ok(mut file) => {
            let metadata = file.metadata().map_err(|error| fail(error.to_string()))?;
            if !metadata.is_file() {
                return Err(fail("isn't a file, so it's left alone".to_string()));
            }
            if metadata.len() > LARGEST {
                return Err(fail(
                    "is too large to be a heal report, so it's left alone".to_string(),
                ));
            }
            if attributes::read_only(&path) {
                return Err(fail("is read-only, so it's left alone".to_string()));
            }
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes)
                .map_err(|error| fail(error.to_string()))?;
            if !bytes.starts_with(FIRST_LINE.as_bytes()) {
                return Err(fail(
                    "isn't a heal report Dr. Audiofile made, so it's left alone".to_string(),
                ));
            }
            Some((file, bytes))
        }
    };
    let mut text = match &old {
        Some((_, bytes)) => bytes.clone(),
        None => header().into_bytes(),
    };
    if !text.ends_with(b"\n") {
        text.push(b'\n');
    }
    text.extend_from_slice(entry.as_bytes());
    let temp = journal
        .temp_beside(&path)
        .map_err(|error| format!("the journal can't be written: {error}"))?;
    let written = (|| -> Result<(), String> {
        let mut file = File::create_new(&temp).map_err(|error| error.to_string())?;
        if let Some((original, _)) = &old {
            attributes::keep(original, &file)?;
        }
        file.write_all(&text)
            .and_then(|()| file.sync_all())
            .map_err(|error| error.to_string())?;
        if let Some((original, _)) = &old {
            attributes::finish(original, &file)?;
        }
        std::fs::rename(&temp, &path).map_err(|error| error.to_string())
    })();
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    let _ = journal.temp_gone(&temp);
    match written {
        Ok(()) => Ok(path),
        Err(why) => Err(fail(why)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::riplog;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir = std::env::temp_dir()
                .join(format!("draudio-heal-report-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(dir.join("album")).unwrap();
            fs::create_dir_all(dir.join("journal")).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn a_scan_and_its_undo_are_entries_too() {
        let changed = [FileChanges {
            path: Path::new("/music/Album/DISC 02/02-01. Song.flac"),
            changes: vec![
                ("replaygain_track_gain", None, Some("-7.03 dB")),
                ("replaygain_album_gain", Some("-6.00 dB\nX"), None),
                (
                    "layout",
                    Some("padding apart from the tags"),
                    Some("padding right after the tags"),
                ),
            ],
        }];
        let record = Path::new("/state/runs/scan.jsonl");
        let text = scanned(&changed, Some("-5.51"), 23, 2, record);
        assert!(text.starts_with("\n== Scanned, "), "{text}");
        assert!(
            text.contains(
                " ==\n1 file here written by a scan: its ReplayGain, and anything cleaned or \
                 tidied.\nAlbum gain -5.51 dB, measured over all 23 files of the album, in 2 \
                 folders.\nBy Dr. Audiofile "
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "Run record: scan.jsonl\n\nWhat changed in each file:\n    02-01. Song.flac\n        \
                 replaygain_track_gain  (none) -> -7.03 dB\n"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "\n        layout                 padding apart from the tags -> padding right \
                 after the tags\n\nTo take this back: draudio undo scan.jsonl\n"
            ),
            "{text}"
        );
        assert!(
            !text.contains("dB\nX"),
            "a value can't start a line: {text}"
        );
        assert!(!scanned(&changed, None, 1, 1, record).contains("Album gain"));
        assert!(!scanned(&changed, Some("-5.51"), 3, 1, record).contains("folders"));
        let undone = scan_undone(&changed, "scan.jsonl", Path::new("/state/runs/undo.jsonl"));
        assert!(
            undone.contains(
                " ==\n1 file here put back as it was before run scan.jsonl, by draudio undo.\n"
            ),
            "{undone}"
        );
        assert!(undone.ends_with("\nTo take this back: draudio undo undo.jsonl\n"));
    }

    fn report(folder: &Path) -> Report {
        Report {
            folder: folder.to_path_buf(),
            what: "8 tracks cut wrongly, healed by the EAC V1.6 log".to_string(),
            silence: false,
            image: false,
            tracks: vec![TrackLine {
                number: 1,
                path: folder.join("01. Night Train Home.flac"),
                start: 0,
                frames: 10_307_640,
                rate: 44_100,
                crc: Some(0xF6B6_9228),
            }],
            proof: vec!["joined, the tracks are the image the log's CRC FE70345A is of".to_string()],
            notes: vec!["the old tracks join into the image once the block doubled at each of 7 cuts is left out".to_string()],
            ending: super::super::Ending::Proved,
            heal_report: None,
        }
    }

    #[test]
    fn an_entry_says_what_was_proved_each_crc_where_the_old_audio_went_and_how_to_undo_it() {
        let folder = Path::new("/music/Album");
        let report = report(folder);
        let place = Place::Trash {
            file: Path::new("/music/.Trash-1000/files/01. Night Train Home.flac").into(),
            info: Path::new("/music/.Trash-1000/info/01. Night Train Home.flac.trashinfo").into(),
        };
        let old = folder.join("01. Night Train Home.flac");
        let entry = changed(
            &report,
            "Healed",
            &[&folder.join("Album.log"), Path::new("/elsewhere/Other.log")],
            &[(&old, &place)],
            Path::new("/state/runs/2026-11-09T18-50-54Z-1.jsonl"),
        );
        for wanted in [
            "== Healed, ",
            "8 tracks cut wrongly, healed by the EAC V1.6 log.\n",
            "Run record: 2026-11-09T18-50-54Z-1.jsonl\n",
            "    Joined, the tracks are the image the log's CRC FE70345A is of.\n",
            "    The old tracks join into the image once the block doubled at each of 7 cuts is left out.\n",
            "    Album.log\n",
            "    /elsewhere/Other.log\n",
            "    F6B69228  0:00.00   3:53.55   01. Night Train Home.flac\n",
            "        into the trash, at /music/.Trash-1000/files/01. Night Train Home.flac\n",
            "To take this back: draudio undo 2026-11-09T18-50-54Z-1.jsonl\n",
        ] {
            assert!(entry.contains(wanted), "{wanted:?} isn't in\n{entry}");
        }
    }

    #[test]
    fn a_name_cant_start_a_line_of_its_own() {
        let folder = Path::new("/music/Album");
        let mut report = report(folder);
        report.tracks[0].path = folder.join("01. Two\nExact Audio Copy V1.0 lines\u{202e}.flac");
        let entry = changed(&report, "Healed", &[], &[], Path::new("run.jsonl"));
        assert!(!entry.contains("\nExact Audio Copy"), "{entry}");
        assert!(
            entry.contains("Two\\u{a}Exact Audio Copy V1.0 lines\\u{202e}.flac"),
            "{entry}"
        );
    }

    #[test]
    fn entries_are_added_newest_last_and_the_report_is_never_a_rip_log() {
        let temp = Temp::new("added");
        let journal = Journal::open(&temp.0.join("journal")).unwrap();
        let folder = temp.0.join("album");
        let report = report(&folder);
        // A log's name that a rip-log reader would take for a log's own first line.
        let log = folder.join("Exact Audio Copy V1.0 beta 3 from 29. August 2011.log");
        let first = changed(&report, "Healed", &[&log], &[], Path::new("first.jsonl"));
        let path = add(&journal, &folder, &first).unwrap();
        assert_eq!(path, folder.join(NAME));
        let second = undone(&report, "first.jsonl", &[], &[], Path::new("second.jsonl"));
        add(&journal, &folder, &second).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.starts_with(FIRST_LINE), "{text}");
        let healed = text.find("== Healed, ").expect("the first entry");
        let undid = text.find("== Undone, ").expect("the second entry");
        assert!(healed < undid, "{text}");
        assert!(
            text.contains(
                "\n8 tracks cut wrongly, healed by the EAC V1.6 log by run first.jsonl, now taken \
                 back by draudio undo.\n"
            ),
            "{text}"
        );
        assert!(
            riplog::parse(&text).is_empty(),
            "a heal report read as a rip log"
        );
        assert!(riplog::read(&path).unwrap().is_empty());
        // Nothing is left beside it.
        let names: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, [NAME]);
        assert!(journal.entries().unwrap().is_empty());
    }

    #[test]
    fn anything_at_its_name_that_isnt_a_report_is_left_alone() {
        let temp = Temp::new("left");
        let journal = Journal::open(&temp.0.join("journal")).unwrap();
        let folder = temp.0.join("album");
        let path = folder.join(NAME);
        let entry = changed(&report(&folder), "Healed", &[], &[], Path::new("run.jsonl"));

        fs::write(&path, "someone's own notes\n").unwrap();
        let why = add(&journal, &folder, &entry).unwrap_err();
        assert!(why.contains("isn't a heal report"), "{why}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "someone's own notes\n");
        fs::remove_file(&path).unwrap();

        let elsewhere = temp.0.join("elsewhere.txt");
        fs::write(&elsewhere, format!("{FIRST_LINE}\n")).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
        let why = add(&journal, &folder, &entry).unwrap_err();
        assert!(why.contains("is a link"), "{why}");
        assert_eq!(
            fs::read_to_string(&elsewhere).unwrap(),
            format!("{FIRST_LINE}\n")
        );
        fs::remove_file(&path).unwrap();

        let pipe = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(pipe.as_ptr(), 0o644) }, 0);
        let why = add(&journal, &folder, &entry).unwrap_err();
        assert!(why.contains("isn't a file"), "{why}");
        fs::remove_file(&path).unwrap();

        if unsafe { libc::geteuid() } != 0 {
            fs::write(&path, format!("{FIRST_LINE}\n")).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
            let why = add(&journal, &folder, &entry).unwrap_err();
            assert!(why.contains("read-only"), "{why}");
            assert_eq!(
                fs::read_to_string(&path).unwrap(),
                format!("{FIRST_LINE}\n")
            );
        }
        let names: Vec<_> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert!(names.len() <= 1, "something was left beside it: {names:?}");
    }

    #[test]
    fn a_report_keeps_the_permissions_it_had() {
        let temp = Temp::new("kept");
        let journal = Journal::open(&temp.0.join("journal")).unwrap();
        let folder = temp.0.join("album");
        let path = folder.join(NAME);
        fs::write(&path, format!("{FIRST_LINE}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let entry = changed(&report(&folder), "Healed", &[], &[], Path::new("run.jsonl"));
        add(&journal, &folder, &entry).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
