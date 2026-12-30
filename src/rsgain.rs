//! Run rsgain in analyze-only mode and read its results.

use std::fmt;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use crate::settings::{Family, Settings};
use crate::tools;
use crate::xdg;

const NAME: &str = "rsgain";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Measurement {
    pub gain: String, // exactly as rsgain prints it, e.g. "-6.54"
    pub peak: String, // e.g. "0.988553"
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scan {
    pub tracks: Vec<Measurement>, // same order as the paths passed in
    pub album: Option<Measurement>,
}

/// An album's results: one scan for each kind of gain tag its files need.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AlbumScans {
    pub replaygain: Option<Scan>,
    pub r128: Option<Scan>,
}

impl AlbumScans {
    pub fn get(&self, family: Family) -> Option<&Scan> {
        match family {
            Family::ReplayGain => self.replaygain.as_ref(),
            Family::R128 => self.r128.as_ref(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RsgainError {
    /// rsgain can't be used at all with these settings.
    Unusable(String),
    /// rsgain was killed by a signal, e.g. Ctrl-C reaching it along with us.
    Interrupted,
    /// This album failed; others may still work.
    Failed(String),
}

impl fmt::Display for RsgainError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RsgainError::Unusable(message) | RsgainError::Failed(message) => f.write_str(message),
            RsgainError::Interrupted => f.write_str("rsgain was interrupted"),
        }
    }
}

impl std::error::Error for RsgainError {}

fn run(command: &str, args: &[&str]) -> Result<Output, RsgainError> {
    Command::new(command)
        .args(args)
        .output()
        .map_err(|e| RsgainError::Unusable(format!("cannot run rsgain ({command}): {e}")))
}

/// Make sure rsgain runs, is new enough (`tools::RSGAIN`), and can do what the settings ask.
/// Returns its version, e.g. "rsgain 3.8".
pub fn check(settings: &Settings) -> Result<String, RsgainError> {
    let command = &settings.rsgain_command;
    let printed = strip_ansi(&String::from_utf8_lossy(
        &run(command, &["--version"])?.stdout,
    ));
    let version = tools::RSGAIN
        .judge(command, &printed)
        .map_err(RsgainError::Unusable)?;
    if settings.album_aes77 {
        // A build without -e, as Fedora's 3.6 was, would fail every album.
        let help = run(command, &["custom", "--help"])?;
        let supported = |text: &[u8]| text.windows(13).any(|w| w == b"--album-aes77");
        if !supported(&help.stdout) && !supported(&help.stderr) {
            return Err(RsgainError::Unusable(format!(
                "{version} ({command}) can't do AES77 album loudness; use a newer rsgain or turn the option off"
            )));
        }
    }
    Ok(version)
}

fn parse_version(stdout: &str) -> String {
    let stripped = strip_ansi(stdout);
    let first = stripped
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty());
    first
        .map_or("rsgain", |line| line.split(" - ").next().unwrap_or(line))
        .to_string()
}

/// Which rsgain to run for the setting `command`. The plain name, which is the default, means the
/// newest copy that can be found, because only newer ones have AES77. Anything else is used as
/// given, and so is the plain name if no copy runs, which leaves `check` to say so.
pub fn choose(command: &str) -> String {
    if command != NAME {
        return command.to_string();
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    // ~/.local/bin is meant to be on $PATH, but a job run by cron or systemd may not have it.
    let mut folders: Vec<PathBuf> = std::env::split_paths(&path).collect();
    folders.extend(xdg::bin_home().filter(|bin| !folders.contains(bin)));
    let mut roots = vec![PathBuf::from("/opt")];
    roots.extend(xdg::home().map(|home| home.join("programs")));
    newest(candidates(folders, &roots)).unwrap_or_else(|| command.to_string())
}

/// Everywhere a copy might be: in `folders`, then in any folder named `rsgain*` in `roots`, which
/// is how the portable builds unpack.
fn candidates(mut folders: Vec<PathBuf>, roots: &[PathBuf]) -> Vec<String> {
    for root in roots {
        let mut unpacked: Vec<PathBuf> = fs::read_dir(root)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name().as_bytes().starts_with(NAME.as_bytes()))
            .map(|entry| entry.path())
            .collect();
        unpacked.sort();
        folders.append(&mut unpacked);
    }
    folders
        .iter()
        .filter_map(|folder| folder.join(NAME).into_os_string().into_string().ok())
        .collect()
}

/// The copy with the highest version. A tie goes to the earliest, so `$PATH`'s order still counts:
/// `max_by` keeps the last of equals, and the list is reversed.
fn newest(candidates: Vec<String>) -> Option<String> {
    candidates
        .into_iter()
        .rev()
        .filter_map(|command| Some((version_numbers(&version_of(&command)?)?, command)))
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, command)| command)
}

/// What a copy says its version is, if it runs.
fn version_of(command: &str) -> Option<String> {
    let output = run(command, &["--version"]).ok()?;
    output
        .status
        .success()
        .then(|| parse_version(&String::from_utf8_lossy(&output.stdout)))
}

/// The numbers in a version like "rsgain 3.8", to compare: 3.10 is newer than 3.8.
fn version_numbers(version: &str) -> Option<Vec<u32>> {
    let number = version.strip_prefix("rsgain ")?;
    let number = number
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()?;
    number.split('.').map(|part| part.parse().ok()).collect()
}

/// Scan an album once per kind of gain tag its files need. `is_opus` lines up with `paths`.
/// Every scan covers all the files, so the album row always describes the whole album.
pub fn scan_album(
    settings: &Settings,
    paths: &[&Path],
    is_opus: &[bool],
) -> Result<AlbumScans, RsgainError> {
    let run = |family| {
        is_opus
            .iter()
            .any(|&opus| settings.families(opus).contains(&family))
            .then(|| scan(settings, family, paths))
            .transpose()
    };
    Ok(AlbumScans {
        replaygain: run(Family::ReplayGain)?,
        r128: run(Family::R128)?,
    })
}

/// Scan files as one album.
pub fn scan(settings: &Settings, family: Family, paths: &[&Path]) -> Result<Scan, RsgainError> {
    let arguments: Vec<PathBuf> = paths.iter().map(|path| as_argument(path)).collect();
    let paths: Vec<&Path> = arguments.iter().map(PathBuf::as_path).collect();
    let output = Command::new(&settings.rsgain_command)
        .args(settings.rsgain_args(family))
        .args(&paths)
        .output()
        .map_err(|e| {
            RsgainError::Unusable(format!(
                "cannot run rsgain ({}): {e}",
                settings.rsgain_command
            ))
        })?;

    if !output.status.success() {
        let Some(code) = output.status.code() else {
            return Err(RsgainError::Interrupted);
        };
        let text = if output.stderr.is_empty() {
            &output.stdout
        } else {
            &output.stderr
        };
        let stripped = strip_ansi(&String::from_utf8_lossy(text));
        let message = stripped.split_whitespace().collect::<Vec<_>>().join(" ");
        return Err(RsgainError::Failed(if message.is_empty() {
            format!("rsgain exited with code {code}")
        } else {
            message
        }));
    }
    parse_output(&output.stdout, &paths, settings.album_tags)
}

/// `path` as rsgain should get it. A relative name could otherwise pass for an option or a URL.
fn as_argument(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        Path::new(".").join(path)
    }
}

fn next_line<'a>(rest: &mut &'a [u8]) -> &'a [u8] {
    let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
    let line = &rest[..end];
    *rest = rest.get(end + 1..).unwrap_or_default();
    line
}

fn is_blank(text: &[u8]) -> bool {
    text.iter().all(u8::is_ascii_whitespace)
}

/// `rest` without the blank lines at its start.
fn past_blank_lines(mut rest: &[u8]) -> &[u8] {
    while let Some(end) = rest.iter().position(|&b| b == b'\n')
        && is_blank(&rest[..end])
    {
        rest = &rest[end + 1..];
    }
    rest
}

/// What follows `name` at the start of a row. Blank lines only count once a row isn't found, since
/// a name can start with a newline itself.
fn after_name<'a>(rest: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    let row = |text: &'a [u8]| text.strip_prefix(name)?.strip_prefix(b"\t");
    row(rest).or_else(|| row(past_blank_lines(rest)))
}

/// Works on bytes because filenames needn't be valid UTF-8, and they must compare exactly. Names
/// can hold tabs and newlines as well, so each row is found by the name it has to start with, and
/// the output is never split up first.
pub fn parse_output(stdout: &[u8], paths: &[&Path], album_tags: bool) -> Result<Scan, RsgainError> {
    let mut rest = past_blank_lines(stdout);
    next_line(&mut rest); // the header
    let expected = 1 + paths.len() + usize::from(album_tags);
    let mut tracks = Vec::with_capacity(paths.len());
    for path in paths {
        // Never risk writing one file's values to another.
        let basename = path.file_name().unwrap_or_default().as_bytes();
        let row =
            after_name(rest, path.as_os_str().as_bytes()).or_else(|| after_name(rest, basename));
        let Some(mut row) = row else {
            if is_blank(rest) && tracks.is_empty() {
                return Err(RsgainError::Failed(
                    "rsgain measured nothing and didn't say why, as it does with audio it can't \
                     read, such as AC-3 in an MP4"
                        .to_string(),
                ));
            }
            if is_blank(rest) {
                return Err(RsgainError::Failed(format!(
                    "unexpected rsgain output ({} lines, expected {expected})",
                    1 + tracks.len()
                )));
            }
            return Err(RsgainError::Failed(format!(
                "rsgain output out of order: expected {:?}, got {:?}",
                path,
                String::from_utf8_lossy(next_line(&mut past_blank_lines(rest)))
            )));
        };
        tracks.push(parse_columns(next_line(&mut row))?);
        rest = row;
    }
    let album = if album_tags {
        let Some(mut row) = after_name(rest, b"Album") else {
            if is_blank(rest) {
                return Err(RsgainError::Failed(format!(
                    "unexpected rsgain output ({} lines, expected {expected})",
                    1 + tracks.len()
                )));
            }
            return Err(RsgainError::Failed(format!(
                "rsgain output has no album row: got {:?}",
                String::from_utf8_lossy(next_line(&mut past_blank_lines(rest)))
            )));
        };
        let measurement = parse_columns(next_line(&mut row))?;
        rest = row;
        Some(measurement)
    } else {
        None
    };
    if !is_blank(rest) {
        return Err(RsgainError::Failed(format!(
            "unexpected rsgain output (more than the {expected} lines expected): {:?}",
            String::from_utf8_lossy(rest)
        )));
    }
    Ok(Scan { tracks, album })
}

/// A row after its name: loudness, gain, peak, peak_db, peak_type, clipping_adjustment.
fn parse_columns(line: &[u8]) -> Result<Measurement, RsgainError> {
    let cannot_parse = || {
        RsgainError::Failed(format!(
            "cannot parse rsgain output: {:?}",
            String::from_utf8_lossy(line)
        ))
    };
    let columns: Vec<&[u8]> = line.split(|&b| b == b'\t').collect();
    if columns.len() != 6 {
        return Err(cannot_parse());
    }
    let text = |column: &[u8]| {
        std::str::from_utf8(column)
            .map(str::to_string)
            .map_err(|_| cannot_parse())
    };
    Ok(Measurement {
        gain: text(columns[1])?,
        peak: text(columns[2])?,
    })
}

pub(crate) fn strip_ansi(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.by_ref().find(|&c| c == 'm');
        } else {
            stripped.push(c);
        }
    }
    stripped
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::sync::{Mutex, MutexGuard, PoisonError};

    // As printed by rsgain 3.6 and 3.8 for a mixed album given by full path.
    const HEADER: &str =
        "Filename\tLoudness (LUFS)\tGain (dB)\tPeak\t Peak (dB)\tPeak Type\tClipping Adjustment?\n";
    const ALBUM_ROW: &str = "Album\t-21.76\t3.76\t0.092316\t-20.69\tSample\tN\n";

    fn measurement(gain: &str, peak: &str) -> Measurement {
        Measurement {
            gain: gain.to_string(),
            peak: peak.to_string(),
        }
    }

    fn output(rows: &[&str]) -> Vec<u8> {
        format!("{HEADER}{}", rows.concat()).into_bytes()
    }

    #[test]
    fn rows_keep_input_order_and_exact_strings() {
        let stdout = output(&[
            "a.wav\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n",
            "a.mp2\t-21.76\t3.76\t0.088623\t-21.05\tSample\tN\n",
            ALBUM_ROW,
        ]);
        let paths = [Path::new("/music/x/a.wav"), Path::new("/music/x/a.mp2")];
        let scan = parse_output(&stdout, &paths, true).unwrap();
        assert_eq!(
            scan.tracks,
            [
                measurement("3.75", "0.088379"),
                measurement("3.76", "0.088623")
            ]
        );
        assert_eq!(scan.album, Some(measurement("3.76", "0.092316")));
    }

    #[test]
    fn full_path_rows_are_accepted_too() {
        let stdout = output(&[
            "/music/a.flac\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n",
            ALBUM_ROW,
        ]);
        assert!(parse_output(&stdout, &[Path::new("/music/a.flac")], true).is_ok());
    }

    #[test]
    fn tab_in_filename_stays_in_the_filename() {
        let stdout = output(&[
            "a\tb.flac\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n",
            ALBUM_ROW,
        ]);
        let scan = parse_output(&stdout, &[Path::new("/m/a\tb.flac")], true).unwrap();
        assert_eq!(scan.tracks, [measurement("3.75", "0.088379")]);
    }

    #[test]
    fn newlines_in_filenames_stay_in_the_filename() {
        let stdout = output(&[
            "new\nline.flac\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n",
            "\nstarts.flac\t-21.76\t3.76\t0.088623\t-21.05\tSample\tN\n",
            "ends\n.flac\t-21.77\t3.77\t0.088623\t-21.05\tSample\tN\n",
            ALBUM_ROW,
        ]);
        let paths = [
            Path::new("/m/new\nline.flac"),
            Path::new("/m/\nstarts.flac"),
            Path::new("/m/ends\n.flac"),
        ];
        let scan = parse_output(&stdout, &paths, true).unwrap();
        let gains: Vec<_> = scan.tracks.iter().map(|t| t.gain.as_str()).collect();
        assert_eq!(gains, ["3.75", "3.76", "3.77"]);
    }

    #[test]
    fn a_name_that_looks_like_a_row_is_only_a_name() {
        let name = "Album\t-1\t2\t3\t4\tSample\tN\na.flac";
        let stdout = output(&[
            &format!("{name}\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n"),
            ALBUM_ROW,
        ]);
        let path = format!("/m/{name}");
        let scan = parse_output(&stdout, &[Path::new(&path)], true).unwrap();
        assert_eq!(scan.tracks[0].gain, "3.75");
        assert_eq!(scan.album.unwrap().gain, "3.76");
    }

    #[test]
    fn extra_rows_are_refused() {
        let stdout = output(&[
            "a.flac\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n",
            ALBUM_ROW,
            "b.flac\t-21.76\t3.76\t0.088623\t-21.05\tSample\tN\n",
        ]);
        let error = parse_output(&stdout, &[Path::new("/m/a.flac")], true).unwrap_err();
        assert!(matches!(error, RsgainError::Failed(m) if m.contains("more than the 3")));
    }

    #[test]
    fn a_relative_path_cant_pass_for_an_option() {
        assert_eq!(as_argument(Path::new("-rf.flac")), Path::new("./-rf.flac"));
        assert_eq!(
            as_argument(Path::new("/m/-rf.flac")),
            Path::new("/m/-rf.flac")
        );
    }

    #[test]
    fn non_utf8_filename_compares_as_bytes() {
        let mut stdout = HEADER.as_bytes().to_vec();
        stdout.extend_from_slice(b"caf\xe9.flac\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n");
        stdout.extend_from_slice(ALBUM_ROW.as_bytes());
        let path = PathBuf::from(OsStr::from_bytes(b"/m/caf\xe9.flac"));
        assert!(parse_output(&stdout, &[&path], true).is_ok());
        let other = PathBuf::from(OsStr::from_bytes(b"/m/caf\xe8.flac"));
        assert!(parse_output(&stdout, &[&other], true).is_err());
    }

    #[test]
    fn mismatch_refuses_the_album() {
        let stdout = output(&[
            "b.flac\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n",
            ALBUM_ROW,
        ]);
        let error = parse_output(&stdout, &[Path::new("/m/a.flac")], true).unwrap_err();
        assert!(matches!(error, RsgainError::Failed(m) if m.contains("out of order")));
    }

    #[test]
    fn missing_album_row_is_refused() {
        let two_tracks = output(&[
            "a.flac\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n",
            "b.flac\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n",
        ]);
        let error = parse_output(&two_tracks, &[Path::new("/m/a.flac")], true).unwrap_err();
        assert!(matches!(error, RsgainError::Failed(m) if m.contains("no album row")));
    }

    #[test]
    fn too_few_rows_are_refused() {
        let paths = [Path::new("/m/a.flac"), Path::new("/m/b.flac")];
        // Only the header, which is what rsgain 3.8 prints for an MP4 of AC-3, and exits 0.
        let error = parse_output(&output(&[]), &paths, true);
        assert!(matches!(error, Err(RsgainError::Failed(m)) if m.contains("measured nothing")));
        let error = parse_output(&output(&[ALBUM_ROW]), &paths, true);
        assert!(matches!(error, Err(RsgainError::Failed(m)) if m.contains("out of order")));
        let row = "a.flac\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n";
        let error = parse_output(&output(&[row]), &paths[..1], true);
        assert!(matches!(error, Err(RsgainError::Failed(m)) if m.contains("2 lines, expected 3")));
    }

    #[test]
    fn no_album_row_without_album_tags() {
        let stdout = output(&["a.flac\t-21.75\t3.75\t0.088379\t-21.07\tSample\tN\n"]);
        let scan = parse_output(&stdout, &[Path::new("/m/a.flac")], false).unwrap();
        assert_eq!(scan.album, None);
    }

    #[test]
    fn silent_album_keeps_inf_as_printed() {
        let stdout = output(&[
            "silence.flac\t-∞\t0.00\t0.000000\t-∞\tSample\tN\n",
            "Album\t-∞\tinf\t0.000000\t-∞\tSample\tN\n",
        ]);
        let scan = parse_output(&stdout, &[Path::new("/m/silence.flac")], true).unwrap();
        assert_eq!(scan.tracks, [measurement("0.00", "0.000000")]);
        assert_eq!(scan.album, Some(measurement("inf", "0.000000")));
    }

    #[test]
    fn version_line_without_colours() {
        let stdout =
            "\x1b[1;32mrsgain\x1b[0m 3.6 - using:\n  \x1b[1;33m libebur128    \x1b[0m 1.2.6\n";
        assert_eq!(parse_version(stdout), "rsgain 3.6");
        assert_eq!(parse_version(""), "rsgain");
    }

    /// Running a script another thread has just written can fail with "Text file busy": a child
    /// forked at that moment briefly inherits the write handle. So these tests take turns.
    static PROCESSES: Mutex<()> = Mutex::new(());

    fn take_turn() -> MutexGuard<'static, ()> {
        PROCESSES.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A stand-in for rsgain: a shell script in a temp folder of its own.
    struct FakeRsgain {
        dir: PathBuf,
        settings: Settings,
        _turn: MutexGuard<'static, ()>,
    }

    impl Drop for FakeRsgain {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn fake_rsgain(name: &str, script: &str) -> FakeRsgain {
        let turn = take_turn();
        let dir = std::env::temp_dir().join(format!("draudio-test-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rsgain");
        std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        let settings = Settings {
            rsgain_command: path.display().to_string(),
            ..Settings::default()
        };
        FakeRsgain {
            dir,
            settings,
            _turn: turn,
        }
    }

    #[test]
    fn nonzero_exit_fails_the_album_with_its_message() {
        let fake = fake_rsgain(
            "fail",
            "printf '\\033[1;31m[x]\\033[0m  File   is bad\\n' >&2; exit 1",
        );
        let error = scan(
            &fake.settings,
            Family::ReplayGain,
            &[Path::new("/m/a.flac")],
        )
        .unwrap_err();
        assert_eq!(error, RsgainError::Failed("[x] File is bad".to_string()));
    }

    #[test]
    fn signal_counts_as_interrupted() {
        let fake = fake_rsgain("signal", "kill -9 $$");
        let error = scan(
            &fake.settings,
            Family::ReplayGain,
            &[Path::new("/m/a.flac")],
        )
        .unwrap_err();
        assert_eq!(error, RsgainError::Interrupted);
    }

    #[test]
    fn missing_executable_is_unusable() {
        let _turn = take_turn();
        let settings = Settings {
            rsgain_command: "/nonexistent/rsgain".to_string(),
            ..Settings::default()
        };
        assert!(matches!(check(&settings), Err(RsgainError::Unusable(_))));
        assert!(matches!(
            scan(&settings, Family::ReplayGain, &[Path::new("/m/a.flac")]),
            Err(RsgainError::Unusable(_))
        ));
    }

    /// Prints one row per /m/ file, with the -l value as the gain, and logs each run's arguments.
    const LOGGING_RSGAIN: &str = r#"echo "$*" >> "$0.calls"
printf 'Filename\tL\tG\tP\tPdB\tT\tC\n'
prev=
for arg; do
  [ "$prev" = -l ] && gain=$arg
  case "$arg" in /m/*) printf '%s\t-20.00\t%s\t0.500000\t-6.02\tSample\tN\n' "${arg##*/}" "$gain";; esac
  prev=$arg
done
printf 'Album\t-20.00\t%s\t0.500000\t-6.02\tSample\tN\n' "$gain""#;

    fn logged_scan(name: &str, paths: &[&Path], is_opus: &[bool]) -> (AlbumScans, Vec<String>) {
        let fake = fake_rsgain(name, LOGGING_RSGAIN);
        let scans = scan_album(&fake.settings, paths, is_opus).unwrap();
        let calls = std::fs::read_to_string(fake.dir.join("rsgain.calls")).unwrap();
        (scans, calls.lines().map(str::to_string).collect())
    }

    #[test]
    fn an_album_without_opus_scans_once_at_the_main_target() {
        let (scans, calls) = logged_scan("flac", &[Path::new("/m/a.flac")], &[false]);
        assert_eq!(calls, ["custom -O -s s -a -l -18 -c p -m 0 /m/a.flac"]);
        assert!(scans.r128.is_none());
        assert_eq!(scans.replaygain.unwrap().tracks[0].gain, "-18");
    }

    #[test]
    fn an_opus_album_scans_once_at_the_r128_target() {
        let (scans, calls) = logged_scan("opus", &[Path::new("/m/a.opus")], &[true]);
        assert_eq!(calls, ["custom -O -s s -a -l -23 -c n -m 0 /m/a.opus"]);
        assert!(scans.replaygain.is_none());
        assert_eq!(scans.r128.unwrap().tracks[0].gain, "-23");
    }

    #[test]
    fn a_mixed_album_scans_all_its_files_for_each_family() {
        let paths = [Path::new("/m/a.opus"), Path::new("/m/b.flac")];
        let (scans, calls) = logged_scan("mixed", &paths, &[true, false]);
        assert_eq!(
            calls,
            [
                "custom -O -s s -a -l -18 -c p -m 0 /m/a.opus /m/b.flac",
                "custom -O -s s -a -l -23 -c n -m 0 /m/a.opus /m/b.flac",
            ]
        );
        assert_eq!(scans.replaygain.unwrap().album.unwrap().gain, "-18");
        assert_eq!(scans.r128.unwrap().album.unwrap().gain, "-23");
    }

    #[test]
    fn an_rsgain_older_than_the_newest_release_wont_do() {
        let old = fake_rsgain("old", "printf '\\033[1;32mrsgain\\033[0m 3.6 - using:\\n'");
        let error = check(&old.settings);
        let command = old.settings.rsgain_command.clone();
        drop(old);
        assert_eq!(
            error,
            Err(RsgainError::Unusable(format!(
                "`{command}` is rsgain 3.6, and Dr. Audiofile needs rsgain 3.8 or newer"
            )))
        );
    }

    #[test]
    fn aes77_needs_an_rsgain_that_has_it() {
        let help = "echo 'rsgain 3.8 - using:'; echo '  -a, --album   Calculate album gain'";
        let mut without = fake_rsgain("without", help);
        assert_eq!(check(&without.settings), Ok("rsgain 3.8".to_string()));
        without.settings.album_aes77 = true;
        let error = check(&without.settings);
        drop(without);
        assert!(matches!(error, Err(RsgainError::Unusable(m)) if m.contains("AES77")));

        let help = "echo 'rsgain 3.8 - using:'; echo '  -e, --album-aes77   Use the loudest track'";
        let mut new = fake_rsgain("new", help);
        new.settings.album_aes77 = true;
        assert_eq!(check(&new.settings), Ok("rsgain 3.8".to_string()));
    }

    /// Stand-ins for several copies of rsgain, each a script in a folder of its own.
    struct Copies {
        dir: PathBuf,
        _turn: MutexGuard<'static, ()>,
    }

    impl Copies {
        fn new(name: &str, scripts: &[(&str, &str)]) -> Copies {
            let turn = take_turn();
            let dir =
                std::env::temp_dir().join(format!("draudio-copies-{}-{name}", std::process::id()));
            for (folder, script) in scripts {
                let path = dir.join(folder).join("rsgain");
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
            Copies { dir, _turn: turn }
        }

        fn path(&self, folder: &str) -> String {
            self.dir.join(folder).join("rsgain").display().to_string()
        }
    }

    impl Drop for Copies {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn the_newest_copy_is_chosen() {
        let copies = Copies::new(
            "newest",
            &[
                ("a", "echo 'rsgain 3.6 - using:'"),
                ("b", "echo 'rsgain 3.8 - using:'"),
                ("c", "echo 'rsgain 3.7 - using:'"),
            ],
        );
        let found = ["a", "b", "c"].map(|folder| copies.path(folder));
        assert_eq!(newest(found.to_vec()), Some(copies.path("b")));
    }

    #[test]
    fn versions_compare_as_numbers() {
        assert!(version_numbers("rsgain 3.10") > version_numbers("rsgain 3.8"));
        assert!(version_numbers("rsgain 3.8.1") > version_numbers("rsgain 3.8"));
        assert!(version_numbers("rsgain 4.0") > version_numbers("rsgain 3.10"));
        assert_eq!(version_numbers("rsgain 3.8-rc1"), Some(vec![3, 8]));
    }

    #[test]
    fn something_else_called_rsgain_has_no_version() {
        assert_eq!(version_numbers("rsgain"), None);
        assert_eq!(version_numbers("rsgain unknown"), None);
        assert_eq!(version_numbers("mp3gain 1.6"), None);
    }

    #[test]
    fn a_tie_goes_to_the_copy_found_first() {
        let copies = Copies::new(
            "tie",
            &[
                ("a", "echo 'rsgain 3.8 - using:'"),
                ("b", "echo 'rsgain 3.8 - using:'"),
            ],
        );
        let found = vec![copies.path("a"), copies.path("b")];
        assert_eq!(newest(found), Some(copies.path("a")));
    }

    #[test]
    fn a_copy_that_doesnt_work_is_passed_over() {
        let copies = Copies::new(
            "broken",
            &[
                ("failing", "echo 'rsgain 9.9 - using:'; exit 1"),
                ("impostor", "echo 'nothing to see here'"),
                ("working", "echo 'rsgain 3.6 - using:'"),
            ],
        );
        let found = ["failing", "impostor", "missing", "working"].map(|folder| copies.path(folder));
        assert_eq!(newest(found.to_vec()), Some(copies.path("working")));
    }

    #[test]
    fn no_working_copy_leaves_nothing_to_choose() {
        assert_eq!(newest(vec!["/nonexistent/rsgain".to_string()]), None);
    }

    #[test]
    fn copies_are_looked_for_on_the_path_and_in_folders_named_for_rsgain() {
        let copies = Copies::new(
            "folders",
            &[("rsgain-3.9", ""), ("rsgain-3.8-Linux", ""), ("senpai", "")],
        );
        let folders = vec![PathBuf::from("/usr/local/bin"), PathBuf::from("/usr/bin")];
        let roots = [PathBuf::from("/nonexistent"), copies.dir.clone()];
        assert_eq!(
            candidates(folders, &roots),
            [
                "/usr/local/bin/rsgain".to_string(),
                "/usr/bin/rsgain".to_string(),
                copies.path("rsgain-3.8-Linux"),
                copies.path("rsgain-3.9"),
            ]
        );
    }

    #[test]
    fn a_command_from_the_settings_is_used_as_given() {
        assert_eq!(choose("/nonexistent/rsgain"), "/nonexistent/rsgain");
        assert_eq!(choose("my-rsgain"), "my-rsgain");
    }
}
