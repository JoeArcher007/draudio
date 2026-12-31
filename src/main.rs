//! The `draudio` command.

#![deny(clippy::print_stdout, clippy::print_stderr)]

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{self, ExitCode};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Instant;

use clap::{CommandFactory, Parser, Subcommand};
use clap_complete::Shell;
use toml::Value;

use draudio::content;
use draudio::grouping::{Identity, Release, release_key, releases_of};
use draudio::health::{self, Decoders, Depth, Examined, Problem};
use draudio::journal::{self, Journal, Recovery};
use draudio::library;
use draudio::record::{self, Basis, Earlier, Past, RunRecord};
use draudio::riplog::{self, Outcome, Pregap, Verdict};
use draudio::rsgain;
use draudio::scan::{self, AlbumReport, Left, Mode, Summary, kind_of};
use draudio::settings::{self, HardLinks, Layers, Settings, written};
use draudio::sound::graph;
use draudio::sound::{Finding, decibels};
use draudio::tags::{self, Change};
use draudio::text::shown;
use draudio::tools::{self, Tool};
use draudio::undo::{self, AlbumUndo, Undone};

/// Prints a line. Everything goes out through here and `complain!`, because a name can hold
/// anything, and a reader that stops listening isn't worth stopping a run for.
macro_rules! say {
    ($($line:tt)*) => {{
        use std::io::Write as _;
        let line = ::draudio::text::printable(&format!($($line)*));
        let _ = writeln!(std::io::stdout(), "{line}");
    }};
}

/// Where a helper shared with the TUI sends what it has to say, which the command line prints.
type Note<'a> = &'a mut dyn FnMut(String);

fn print_note(line: String) {
    say!("{line}");
}

/// Prints a line to stderr, like `say!`.
macro_rules! complain {
    ($($line:tt)*) => {{
        use std::io::Write as _;
        let line = ::draudio::text::printable(&format!($($line)*));
        let _ = writeln!(std::io::stderr(), "{line}");
    }};
}

mod compare_command;
mod medic_command;
mod tui;

#[derive(Parser)]
#[command(
    version,
    about = "Dr. Audiofile: checks that music files are whole and genuine, and writes their \
             ReplayGain tags by each format's standard. The audio itself is never changed, but \
             for cue-medic's cutting of disc images into tracks",
    long_about = "Dr. Audiofile: checks that music files are whole and genuine, and writes their \
                  ReplayGain tags by each format's standard. The audio itself is never changed, \
                  but for cue-medic's cutting of disc images into tracks.\n\n\
                  With no command it opens the TUI, on the folders named or on your Music folder. \
                  A folder named like a command needs a ./ in front.",
    args_conflicts_with_subcommands = true
)]
struct Cli {
    /// Use only this settings file, and have `settings` change it. Otherwise settings come from
    /// $XDG_CONFIG_HOME/draudio/config.toml (~/.config), then the same in each of
    /// $XDG_CONFIG_DIRS (/etc/xdg)
    #[arg(long, global = true, value_name = "FILE")]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Command>,
    /// Folders or files to open in the TUI. Your Music folder if none are named
    paths: Vec<PathBuf>,
}

/// What packaging asks for, if it is: `draudio --generate-man FOLDER` writes the man pages there,
/// and `draudio --generate-completions SHELL` prints a shell's completions. Options rather than
/// commands, so that no folder's name is taken, and read before clap so that neither `--help`, nor
/// the man pages, nor the completions offer them.
fn packaging() -> Option<ExitCode> {
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [option, folder] if option == "--generate-man" => Some(generate_man(Path::new(folder))),
        [option, shell] if option == "--generate-completions" => {
            match shell.to_str().and_then(|shell| shell.parse::<Shell>().ok()) {
                Some(shell) => {
                    clap_complete::generate(
                        shell,
                        &mut Cli::command(),
                        "draudio",
                        &mut io::stdout(),
                    );
                    Some(ExitCode::SUCCESS)
                }
                None => {
                    complain!("draudio: completions are for bash, elvish, fish, powershell or zsh");
                    Some(ExitCode::FAILURE)
                }
            }
        }
        _ => None,
    }
}

/// The man pages, `draudio.1` and one for each command, as `draudio-scan.1` and
/// `draudio-settings-set.1`, from the same text as `--help`.
fn generate_man(folder: &Path) -> ExitCode {
    fn write(command: &clap::Command, name: &str, folder: &Path) -> io::Result<()> {
        let mut page = Vec::new();
        clap_mangen::Man::new(command.clone())
            .title(name)
            .render(&mut page)?;
        fs::write(folder.join(format!("{name}.1")), page)?;
        for inner in command.get_subcommands() {
            if inner.get_name() != "help" && !inner.is_hide_set() {
                write(inner, &format!("{name}-{}", inner.get_name()), folder)?;
            }
        }
        Ok(())
    }
    let mut command = Cli::command();
    command.build();
    match fs::create_dir_all(folder).and_then(|()| write(&command, "draudio", folder)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            complain!(
                "draudio: can't write man pages into {}: {error}",
                shown(folder)
            );
            ExitCode::FAILURE
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Check that the audio in files is whole. Only reads, so it's safe anywhere
    Check {
        /// Only check structure and checksums, without decoding
        #[arg(long)]
        fast: bool,
        /// Files to read at once. Defaults to one per CPU
        #[arg(long)]
        jobs: Option<usize>,
        /// Files, or folders to search
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Listen to files: what's in them, how far their frequencies reach. Only reads music, so it's
    /// safe anywhere
    Inspect {
        /// Draw a spectrogram of each file into this folder. Each goes up to half the file's sample
        /// rate, the highest frequency it can hold: 22.05 kHz for a 44.1 kHz file, so nothing is
        /// cut off there. The [graphs] settings choose their size
        #[arg(long)]
        graphs: Option<PathBuf>,
        /// Files to read at once. Defaults to one per CPU
        #[arg(long)]
        jobs: Option<usize>,
        /// Files, or folders to search
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Compare tracks with the rip logs beside them, from EAC, dBpoweramp, XLD, CUERipper, whipper
    /// or Rubyripper, to prove each is still the audio that came off its CD. Only reads, so it's
    /// safe anywhere
    Logs {
        /// Folders to read at once. Defaults to one per CPU
        #[arg(long)]
        jobs: Option<usize>,
        /// Name every track that matched, as well as those that didn't
        #[arg(short, long)]
        verbose: bool,
        /// Prove by this rip log, and no other: none are searched for. Give it once for each log
        /// of the album. PATHS are then the audio it's of
        #[arg(long = "log", value_name = "FILE")]
        logs: Vec<PathBuf>,
        /// Folders to search for logs. With --log, the audio instead: files, or folders of them,
        /// whose own audio is taken but not the folders under them
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Say whether two copies of lossless audio hold the same samples, and how they differ if
    /// they don't: an ALAC download and a FLAC rip, two pressings, a copy and its backup. Only
    /// reads, so it's safe anywhere. Exits 0 if each holds every sample of the other, 1 if not,
    /// and 2 if a file couldn't be compared
    Compare {
        /// Say where each file of A is in B
        #[arg(short, long)]
        verbose: bool,
        /// A file, or a folder whose audio files play one after another, as a disc's tracks do
        a: PathBuf,
        /// The copy to compare it with, the same way
        b: PathBuf,
    },
    /// Cut disc images into tracks by their CUE sheets, and heal tracks a splitter cut wrongly,
    /// proving every track against the image and its rip log before it takes its place. The one
    /// command that encodes audio. The old audio goes where cue_medic.replaced says: the trash, by
    /// default
    CueMedic {
        /// Read, cut and prove everything, and write nothing
        #[arg(long)]
        dry_run: bool,
        /// Albums to treat at once. Defaults to the setting, or one per CPU
        #[arg(long)]
        jobs: Option<usize>,
        /// List every track, and the folders that needed nothing
        #[arg(short, long)]
        verbose: bool,
        /// Only cut. Otherwise each album cut then gets the whole kit, as `draudio scan` gives
        /// it: checked, measured, tagged and tidied
        #[arg(long)]
        no_scan: bool,
        /// Have the scan after draw a graph beside each track, as `scan --graphs` does
        #[arg(long)]
        graphs: bool,
        /// Have the scan after report what `inspect` finds, as `scan --inspect` does
        #[arg(long)]
        inspect: bool,
        /// Prove by this rip log, and no other: none are searched for. Give it once for each log
        /// of the album. PATHS are then the audio it's of
        #[arg(long = "log", value_name = "FILE")]
        logs: Vec<PathBuf>,
        /// Heal the tracks named from the disc image they were cut from, which is only read. It's
        /// cut by its log's table of contents, and each new track keeps the name, tags and
        /// pictures of the old track it replaces, which has to be found in the image where its
        /// track is. Needs --log, and PATHS are then every track of the disc
        #[arg(long, value_name = "IMAGE", requires = "logs")]
        from: Option<PathBuf>,
        /// Where each track starts, for tracks cut wrongly beside a log with no table of
        /// contents: a CUE sheet of the image, or the numbers MusicBrainz shows for a disc ID,
        /// `1 12 251982 150 17565 ...`. It's used only if each track starts inside the block the
        /// split doubled at its cut, or AccurateRip agrees with every track
        #[arg(long, value_name = "TOC")]
        toc: Option<std::ffi::OsString>,
        /// Ask MusicBrainz for the disc IDs of the release the tracks' tags name, for tracks cut
        /// wrongly beside a log with no table of contents, held to the split's cuts as --toc is.
        /// If none fits, MusicBrainz's search by the tracks' lengths is asked too, and the report
        /// names the release of the disc that fits when the tags name another. Nothing else is
        /// asked, and nothing goes online without it
        #[arg(long)]
        musicbrainz: bool,
        /// Ask AccurateRip about each table of contents --toc or --musicbrainz gives, and use one
        /// it agrees with for every track, as it does for the cut tracks after
        #[arg(long)]
        accuraterip: bool,
        /// Folders to search for disc images and tracks cut wrongly. With --log, the audio
        /// instead: files, or folders of them, whose own audio is taken but not the folders under
        /// them
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Measure albums and write their tags
    Scan {
        /// Report what would change, and write nothing
        #[arg(long)]
        dry_run: bool,
        /// Skip albums where every file already has every tag
        #[arg(long)]
        missing_only: bool,
        /// Skip albums an earlier run finished, unless a file or setting has changed since
        #[arg(long)]
        resume: bool,
        /// Draw a graph beside each file as <name>-spectrograph.png, replacing the last one.
        /// Each goes up to half the file's sample rate, the highest frequency it can hold: 22.05
        /// kHz for a 44.1 kHz file, so nothing is cut off there. Albums that get skipped don't get
        /// any, and neither does a dry run. The [graphs] settings choose their size
        #[arg(long)]
        graphs: bool,
        /// Also report what `inspect` finds in each file: its sound, how far it's proved whole,
        /// and anything that stands out. With --graphs and -v, one run does everything
        #[arg(long)]
        inspect: bool,
        /// Albums to measure at once. Defaults to the setting, or one per CPU
        #[arg(long)]
        jobs: Option<usize>,
        /// List every change, file by file
        #[arg(short, long)]
        verbose: bool,
        /// Files, or folders to search
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Put back what a run changed, from its record: the tags a scan wrote, or the audio CUE Medic
    /// swapped. A file changed since is left alone
    Undo {
        /// The run: its record, or the record's name in the runs folder. Unset, it's the newest run
        /// that wrote anything and hasn't been undone. --list shows them
        run: Option<PathBuf>,
        /// List the runs on record, newest first, and change nothing
        #[arg(long)]
        list: bool,
        /// Report what would be put back, and write nothing
        #[arg(long)]
        dry_run: bool,
        /// Albums to put back at once. Defaults to the setting, or one per CPU
        #[arg(long)]
        jobs: Option<usize>,
        /// List every change, file by file
        #[arg(short, long)]
        verbose: bool,
    },
    /// Show the settings in effect and where each comes from, or change them
    Settings {
        #[command(subcommand)]
        action: Option<SettingsAction>,
    },
}

#[derive(Subcommand)]
enum SettingsAction {
    /// Show the settings in effect, and which file each comes from. This is the default
    Show,
    /// Make a settings file with every setting explained, all at their defaults
    New,
    /// Change one setting, like `set clip_mode disabled` or `set opus.mode both`
    Set {
        /// The setting's name. `draudio settings` lists them
        name: String,
        /// Its new value
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Put one setting back to its default
    Reset {
        /// The setting's name
        name: String,
    },
    /// Copy the settings of Picard's ReplayGain 2.0 plugin, and Picard's own "preserve
    /// timestamps"
    ImportPicard {
        /// Picard's settings file. Found by itself, Flatpak and Snap included, if left out
        ini: Option<PathBuf>,
    },
    /// Give each disc of the releases in these folders an album gain of its own
    ///
    /// For a box set of albums that first came out on their own. Each release is saved in
    /// discs_apart by its MusicBrainz release ID, read from the files' tags, so it holds wherever
    /// the files move. No file is changed: the next scan writes the new album gains
    DiscsApart {
        /// Audio files, or folders of them. Their MusicBrainz release IDs say which releases
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
    /// Make all the discs of the releases in these folders one album again
    ///
    /// As every release is unless it's in discs_apart. No file is changed: the next scan writes
    /// the new album gains
    DiscsTogether {
        /// Audio files, or folders of them
        #[arg(required = true)]
        paths: Vec<PathBuf>,
    },
}

#[derive(Default)]
struct Totals {
    damaged: usize,
    unreadable: usize,
    /// Pictures and videos with an audio file's name, which are left alone.
    not_audio: usize,
    not_covered: usize,
    md5: usize,
    checksums: usize,
    volume_edited: usize,
    decoded: usize,
    structure: usize,
    silent: usize,
    titled_silent: usize,
    suspect: usize,
}

/// What's on hand to decode with, after saying so, or saying what will go unchecked.
fn find_decoders(settings: &Settings, fast: bool, note: Note) -> Decoders {
    if fast {
        note(
            "Nothing gets decoded, so only the structure and checksums in files are checked"
                .to_string(),
        );
        return Decoders::default();
    }
    let flac = find_decoder(&tools::FLAC, &settings.flac_command, "FLACs", note);
    let ffmpeg = find_decoder(
        &tools::FFMPEG,
        &settings.ffmpeg_command,
        "MP3, M4A, Ogg, WavPack, Monkey's Audio and TAK files",
        note,
    );
    if ffmpeg.is_none() {
        note(
            "WARNING: nothing gets listened to, so silence and lossy audio won't be found"
                .to_string(),
        );
    }
    Decoders { flac, ffmpeg }
}

/// `command` if it runs and is new enough to decode `files` with, after saying so.
fn find_decoder(tool: &Tool, command: &str, files: &str, note: Note) -> Option<String> {
    match tool.version(command) {
        Ok(version) => {
            note(format!("Decoding {files} with {version}"));
            Some(command.to_string())
        }
        Err(why) => {
            note(format!(
                "WARNING: {why}, so {files} aren't decoded, and audio that won't decode can't be \
                 found in them"
            ));
            None
        }
    }
}

fn check(paths: &[PathBuf], jobs: Option<usize>, fast: bool, config: Option<&Path>) -> ExitCode {
    let settings = match load_settings(config) {
        Ok(settings) => settings,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    let decoders = find_decoders(&settings, fast, &mut print_note);
    let files = match audio_files(paths) {
        Ok(files) => files,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    let jobs = jobs
        .or_else(|| thread::available_parallelism().ok().map(Into::into))
        .unwrap_or(1)
        .max(1);

    let next = AtomicUsize::new(0);
    let totals = Mutex::new(Totals::default());
    thread::scope(|scope| {
        for _ in 0..jobs.min(files.len().max(1)) {
            scope.spawn(|| {
                while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let result = match content::not_audio(path) {
                        Ok(Some(kind)) => {
                            totals.lock().unwrap().not_audio += 1;
                            say!("not audio: {}: {kind}", shown(path));
                            continue;
                        }
                        Ok(None) => health::examine(path, &decoders, None),
                        Err(error) => Err(error),
                    };
                    let mut totals = totals.lock().unwrap();
                    match result {
                        Ok(None) => totals.not_covered += 1,
                        Ok(Some(examined)) => {
                            let (problems, depth) = &examined.health;
                            report(path, problems, &mut totals);
                            report_findings(path, &examined.findings(path), &mut totals);
                            if problems.is_empty() {
                                match depth {
                                    Depth::Md5 => totals.md5 += 1,
                                    Depth::Checksums => totals.checksums += 1,
                                    Depth::VolumeEdited => totals.volume_edited += 1,
                                    Depth::Decoded => totals.decoded += 1,
                                    Depth::Structure => totals.structure += 1,
                                }
                            }
                        }
                        Err(error) => {
                            totals.unreadable += 1;
                            say!("unreadable: {}: {error}", shown(path));
                        }
                    }
                }
            });
        }
    });

    let totals = totals.into_inner().unwrap();
    say!(
        "{} files: {} damaged, {} silent, {} unreadable, {} not audio, {} in formats not covered yet",
        files.len(),
        totals.damaged,
        totals.silent,
        totals.unreadable,
        totals.not_audio,
        totals.not_covered
    );
    if totals.md5 > 0 {
        say!("    {:>6} proved bit-perfect by their MD5", totals.md5);
    }
    if totals.checksums > 0 {
        say!(
            "    {:>6} decode cleanly, and match the checksums in the file",
            totals.checksums
        );
    }
    if totals.volume_edited > 0 {
        say!(
            "    {:>6} decode cleanly, and match their encoder's checksum once a volume edit is undone",
            totals.volume_edited
        );
    }
    if totals.decoded > 0 {
        say!(
            "    {:>6} decode cleanly, with nothing in the file to prove it against",
            totals.decoded
        );
    }
    if totals.structure > 0 {
        say!("    {:>6} checked without decoding", totals.structure);
    }
    if totals.titled_silent > 0 {
        say!("{} silent, as their titles say", totals.titled_silent);
    }
    if totals.suspect > 0 {
        say!(
            "{} with the marks of a lossy encoder or a lower sample rate",
            totals.suspect
        );
    }
    if totals.damaged + totals.silent + totals.unreadable > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// What `draudio logs` found, over every folder.
#[derive(Default)]
struct LogTotals {
    folders: usize,
    discs: usize,
    tracks: usize,
    ripped: usize,
    /// Tracks in an image of their disc never cut into tracks, which is the image ripped.
    uncut: usize,
    accuraterip: usize,
    differs: usize,
    unproven: usize,
    /// Tracks that were nothing but silence, with no file: nothing lost.
    silent: usize,
    missing: usize,
    /// Images whose tracks, in order, aren't the image their log's CRC is of.
    not_whole: usize,
    /// Images never cut into tracks, kept whole in one file that isn't the image their log's CRC
    /// is of.
    uncut_not_rip: usize,
    /// Images whose tracks, in order, are the image, but aren't cut where its log's are.
    cut_elsewhere: usize,
    strays: usize,
    not_compared: usize,
    damaged: usize,
    /// What AccurateRip said of the rips themselves.
    accurate: usize,
    not_accurate: usize,
    not_in_database: usize,
}

impl LogTotals {
    fn add(&mut self, report: &riplog::FolderReport) {
        self.folders += 1;
        self.discs += report.discs.len();
        for disc in &report.discs {
            let uncut = disc.uncut().is_some();
            self.not_whole += usize::from(disc.whole == Some(false) && !uncut);
            self.uncut_not_rip += usize::from(disc.whole == Some(false) && uncut);
            self.cut_elsewhere += usize::from(disc.cut_elsewhere());
            for track in &disc.tracks {
                self.tracks += 1;
                match track.outcome {
                    Outcome::Ripped(_) => self.ripped += 1,
                    Outcome::AccurateRip(_) => self.accuraterip += 1,
                    Outcome::Differs { .. } => self.differs += 1,
                    Outcome::Unproven(_) => self.unproven += 1,
                    // An uncut image that isn't the rip fails as an image, below.
                    Outcome::Uncut(_) if disc.whole == Some(true) => self.uncut += 1,
                    Outcome::Uncut(_) => self.differs += 1,
                    Outcome::Silence { .. } => self.silent += 1,
                    Outcome::Missing => self.missing += 1,
                }
                match track.accuraterip.map(|(verdict, _)| verdict) {
                    Some(Verdict::Accurate) => self.accurate += 1,
                    Some(Verdict::NotAccurate) => self.not_accurate += 1,
                    Some(Verdict::NotInDatabase) => self.not_in_database += 1,
                    _ => {}
                }
            }
        }
        self.strays += report.strays.len();
        for (_, why) in &report.uncompared {
            if why.broken {
                self.damaged += 1;
            } else {
                self.not_compared += 1;
            }
        }
    }
}

/// "1 differs", "2 differ": a count and a verb that agrees with it.
fn counted(count: usize, one: &str, more: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { more })
}

/// A disc's line: what it is, how its tracks came out, and what AccurateRip said of the rip.
fn disc_summary(disc: &riplog::Disc) -> String {
    let total = disc.tracks.len();
    let count = |test: &dyn Fn(&Outcome) -> bool| {
        disc.tracks
            .iter()
            .filter(|track| test(&track.outcome))
            .count()
    };
    let ripped = count(&|outcome| matches!(outcome, Outcome::Ripped(_)));
    let uncut = count(&|outcome| matches!(outcome, Outcome::Uncut(_)));
    let matched = count(&|outcome| matches!(outcome, Outcome::AccurateRip(_)));
    let differs = count(&|outcome| matches!(outcome, Outcome::Differs { .. }));
    let unproven = count(&|outcome| matches!(outcome, Outcome::Unproven(_)));
    let silent = count(&|outcome| matches!(outcome, Outcome::Silence { .. }));
    let missing = count(&|outcome| *outcome == Outcome::Missing);
    let tracks = if total == 1 { "track" } else { "tracks" };
    let hidden_alone = total > 0 && disc.tracks.iter().all(|track| track.number == 0);
    let what = if disc.range && hidden_alone {
        format!(
            "{}, the hidden track before track 1, ripped as a range of its own",
            disc.ripper
        )
    } else if disc.range && !disc.no_toc {
        format!("{}, a range of {total} {tracks} of the disc", disc.ripper)
    } else if disc.range {
        // Judged as an image with no table of contents, by its files.
        let files = if total == 1 { "file" } else { "files" };
        let what = format!(
            "{}, a range of the disc that doesn't start and end where its tracks do",
            disc.ripper
        );
        match total {
            0 => what,
            _ => format!("{what}, in {total} {files}"),
        }
    } else if disc.image && disc.no_toc {
        // Its tracks are its files, if they're the image: nothing says how many the disc had.
        let files = if total == 1 { "file" } else { "files" };
        match total {
            0 => format!("{}, an image with no table of contents", disc.ripper),
            _ => format!(
                "{}, an image with no table of contents, in {total} {files}",
                disc.ripper
            ),
        }
    } else if disc.image {
        format!("{}, an image of {total} {tracks}", disc.ripper)
    } else {
        format!("{}, {total} {tracks}", disc.ripper)
    };
    let outcome = if disc.image && disc.no_toc && total == 0 {
        match disc.whole {
            Some(false) => "the files no other log has aren't its rip".to_string(),
            _ => "no file is left that another log hasn't, so its rip isn't here".to_string(),
        }
    } else if ripped == total {
        "all bit for bit as ripped".to_string()
    } else if let Some(path) = disc.uncut().filter(|_| uncut + ripped == total) {
        // The one track that can be ripped beside an image never cut is the hidden track, in a
        // file of its own.
        let name = shown(Path::new(path.file_name().unwrap_or_default()));
        if disc.whole == Some(true) && ripped > 0 {
            format!(
                "all bit for bit as ripped, in one file of the whole disc, {name}, but for the \
                 hidden track before track 1, in a file of its own"
            )
        } else if disc.whole == Some(true) {
            format!("all bit for bit as ripped, in one file of the whole disc, {name}")
        } else {
            format!("all in one file of the whole disc, {name}, which isn't the rip")
        }
    } else {
        let parts = [
            (ripped > 0).then(|| format!("{ripped} bit for bit as ripped")),
            (matched > 0).then(|| counted(matched, "matches AccurateRip", "match AccurateRip")),
            (differs > 0).then(|| counted(differs, "differs", "differ")),
            (unproven > 0).then(|| format!("{unproven} can't be proved")),
            (silent > 0).then(|| format!("{silent} silent with no file, which loses nothing")),
            (missing > 0).then(|| format!("{missing} missing")),
        ];
        parts.into_iter().flatten().collect::<Vec<_>>().join(", ")
    };
    let verdict = |wanted: Verdict| {
        disc.tracks
            .iter()
            .filter(|track| {
                track
                    .accuraterip
                    .is_some_and(|(verdict, _)| verdict == wanted)
            })
            .count()
    };
    let (accurate, not, absent) = (
        verdict(Verdict::Accurate),
        verdict(Verdict::NotAccurate),
        verdict(Verdict::NotInDatabase),
    );
    let accuraterip = if total == 0 {
        String::new()
    } else if accurate == total {
        format!(". AccurateRip: all {total} accurate")
    } else if accurate + not + absent == 0 {
        String::new()
    } else {
        let parts = [
            (accurate > 0).then(|| format!("{accurate} accurate")),
            (not > 0).then(|| format!("{not} not")),
            (absent > 0).then(|| format!("{absent} not in its database")),
        ];
        let parts: Vec<String> = parts.into_iter().flatten().collect();
        format!(". AccurateRip: {}", parts.join(", "))
    };
    format!("{what}: {outcome}{accuraterip}")
}

fn print_rip_report(report: &riplog::FolderReport, verbose: bool) {
    let folder = shown(&report.folder);
    let title = |path: &Path| shown(Path::new(path.file_name().unwrap_or_default()));
    for disc in &report.discs {
        let name = match (report.discs.len(), disc.logs.first()) {
            (2.., Some(log)) => format!("{folder}, {}", title(log)),
            _ => folder.clone(),
        };
        say!("{name}: {}", disc_summary(disc));
        if disc.hidden_left_out && verbose {
            say!("    hidden: the track before track 1 wasn't kept, as it often isn't");
        }
        match &disc.pregap {
            Some(Pregap::Silence(frames)) if verbose => say!(
                "    pregap: the {:.2} s of silence before track 1 was left out, as it often is",
                *frames as f64 / 44_100.0
            ),
            Some(Pregap::File(path)) if verbose => {
                say!("    pregap: {}: what comes before track 1", title(path));
            }
            _ => {}
        }
        match disc.uncut() {
            Some(path) if disc.whole == Some(false) => say!(
                "    image: {}, the whole disc in one file, is as long as the log's image, but \
                 doesn't give the CRC the log has for it",
                title(path)
            ),
            None if disc.whole == Some(false) && disc.no_toc => say!(
                "    image: the files no other log has, played in order, don't give the CRC the \
                 log has for the whole disc"
            ),
            None if disc.whole == Some(false) => say!(
                "    image: its tracks, played in order, don't give the CRC the log has for the \
                 whole disc"
            ),
            // Its tracks are in it, each as the others, so it's said once, not for each.
            Some(path) if verbose => {
                say!(
                    "    uncut: {}: every track, the whole disc in one file",
                    title(path)
                );
            }
            _ => {}
        }
        if disc.cut_elsewhere() {
            say!(
                "    image: every sample of the disc is here, but its tracks aren't cut where the \
                 log's are. `draudio cue-medic` can cut them again"
            );
        }
        for track in &disc.tracks {
            let number = track.number;
            match &track.outcome {
                Outcome::Ripped(path) if verbose => {
                    say!("    ripped: {}: track {number}", title(path));
                }
                Outcome::AccurateRip(path) if verbose => {
                    say!("    accuraterip: {}: track {number}", title(path));
                }
                Outcome::Differs {
                    path,
                    frames,
                    ripped,
                } => {
                    let how = differs_how(*frames, *ripped);
                    say!("    differs: {}: track {number}, {how}", title(path));
                }
                Outcome::Unproven(path) => say!(
                    "    unproven: {}: track {number}, which the log has no checksum for",
                    title(path)
                ),
                Outcome::Silence { frames } => {
                    let logged = track
                        .filename
                        .as_ref()
                        .map(|name| format!(" ({name} in the log)"))
                        .unwrap_or_default();
                    match frames {
                        Some(frames) => say!(
                            "    silent: track {number}{logged}: {:.2} s of silence, by its log, \
                             which no file here keeps. Nothing is lost, and `draudio cue-medic` \
                             can make it again",
                            *frames as f64 / 44_100.0
                        ),
                        None => say!(
                            "    silent: track {number}{logged}: silence, by its log, which no \
                             file here keeps. Nothing is lost, but the log doesn't say how long \
                             it was"
                        ),
                    }
                }
                Outcome::Missing => {
                    let logged = track
                        .filename
                        .as_ref()
                        .map(|name| format!(" ({name} in the log)"))
                        .unwrap_or_default();
                    say!("    missing: track {number}{logged}: no file here has its audio");
                }
                _ => {}
            }
        }
    }
    for path in &report.strays {
        say!("    in no log: {}", title(path));
    }
    for (path, why) in &report.uncompared {
        let label = if why.broken {
            "damaged"
        } else {
            "not compared"
        };
        say!("    {label}: {}: {}", title(path), why.why);
    }
}

/// How a file paired with a track by its length or name isn't the rip.
fn differs_how(frames: u64, ripped: Option<u64>) -> String {
    match ripped {
        Some(ripped) if ripped == frames => "the same length, but not the same audio".to_string(),
        Some(ripped) => {
            let seconds = (frames as f64 - ripped as f64) / 44_100.0;
            let longer = if seconds > 0.0 { "longer" } else { "shorter" };
            format!(
                "by its name, but {:.2} s {longer} than the rip, so not its audio",
                seconds.abs()
            )
        }
        None => "by its name, but not the audio that was ripped".to_string(),
    }
}

/// How a line of inspect's report on what a rip log says starts.
const RIP_LOG: &str = "Rip log: ";

/// What the rip logs beside a folder's files say of each, in inspect's words.
fn rip_lines_of(report: &riplog::FolderReport) -> Vec<(PathBuf, (Said, String))> {
    let mut lines: Vec<(PathBuf, (Said, String))> = Vec::new();
    let mut add = |path: &Path, said: Said, line: String| {
        if !lines.iter().any(|(known, _)| known == path) {
            lines.push((path.to_path_buf(), (said, format!("{RIP_LOG}{line}"))));
        }
    };
    for disc in &report.discs {
        let ripper = &disc.ripper;
        for track in &disc.tracks {
            let number = track.number;
            match &track.outcome {
                Outcome::Ripped(path) => add(
                    path,
                    Said::Whole,
                    format!("bit for bit as ripped, track {number} of {ripper}'s rip"),
                ),
                Outcome::AccurateRip(path) => add(
                    path,
                    Said::Whole,
                    format!("matches the AccurateRip checksum of track {number} of {ripper}'s rip"),
                ),
                Outcome::Uncut(path) if disc.whole == Some(true) => add(
                    path,
                    Said::Whole,
                    format!(
                        "bit for bit {ripper}'s image of the whole disc, never cut into tracks"
                    ),
                ),
                Outcome::Uncut(path) => add(
                    path,
                    Said::Finding,
                    format!("as long as {ripper}'s image of the whole disc, but not its audio"),
                ),
                Outcome::Differs {
                    path,
                    frames,
                    ripped,
                } => add(
                    path,
                    Said::Finding,
                    format!(
                        "not the rip: track {number} of {ripper}'s, {}",
                        differs_how(*frames, *ripped)
                    ),
                ),
                Outcome::Unproven(path) if disc.cut_elsewhere() => add(
                    path,
                    Said::Finding,
                    format!(
                        "track {number} of {ripper}'s image, which its tracks join into, but cut \
                         somewhere else. `draudio cue-medic` can cut them again"
                    ),
                ),
                Outcome::Unproven(path) => add(
                    path,
                    Said::Measured,
                    format!("track {number} of {ripper}'s rip, which its log has no checksum for"),
                ),
                Outcome::Silence { .. } | Outcome::Missing => {}
            }
        }
    }
    for path in &report.strays {
        add(
            path,
            Said::Measured,
            "in none of the logs beside it".to_string(),
        );
    }
    for (path, why) in &report.uncompared {
        add(path, Said::Measured, format!("not compared: {}", why.why));
    }
    lines
}

/// What the rip logs beside `files` say of each one they cover, in inspect's words, keyed by the
/// path given: each folder's files compared as `draudio logs` compares them, `jobs` folders at a
/// time, until `stop`.
fn rip_lines(
    files: &[PathBuf],
    decoders: &Decoders,
    jobs: usize,
    stop: &AtomicBool,
) -> io::Result<HashMap<PathBuf, (Said, String)>> {
    let folders = riplog::covering(files)?;
    let given: HashMap<(u64, u64), &PathBuf> = files
        .iter()
        .filter_map(|file| riplog::identity(file).map(|id| (id, file)))
        .collect();
    let next = AtomicUsize::new(0);
    let found = Mutex::new(HashMap::new());
    thread::scope(|scope| {
        for _ in 0..jobs.clamp(1, folders.len().max(1)) {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed)
                    && let Some(folder) = folders.get(next.fetch_add(1, Ordering::Relaxed))
                {
                    let prints: Vec<_> = folder
                        .files
                        .iter()
                        .take_while(|_| !stop.load(Ordering::Relaxed))
                        .map(|path| (path.clone(), riplog::fingerprint(path, decoders)))
                        .collect();
                    if prints.len() < folder.files.len() {
                        break;
                    }
                    let report = riplog::compare(&folder.path, &folder.logs, &prints);
                    let mut found = found.lock().unwrap();
                    for (path, line) in rip_lines_of(&report) {
                        if let Some(given) = riplog::identity(&path).and_then(|id| given.get(&id)) {
                            found.insert((*given).clone(), line);
                        }
                    }
                }
            });
        }
    });
    Ok(found.into_inner().unwrap())
}

/// Says which logs were named with `--log`, and which a search would have found that aren't used.
pub(crate) fn print_named(named: &riplog::Named) {
    for (log, _) in &named.folder.logs {
        say!("Proving by the log named: {}", shown(log));
    }
    for log in &named.unused {
        say!("Not used, since logs were named: {}", shown(log));
    }
}

fn logs(
    paths: &[PathBuf],
    named: &[PathBuf],
    jobs: Option<usize>,
    verbose: bool,
    config: Option<&Path>,
) -> ExitCode {
    let settings = match load_settings(config) {
        Ok(settings) => settings,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    let flac = tools::FLAC.version(&settings.flac_command);
    match &flac {
        Ok(version) => say!("Decoding FLACs with {version}"),
        Err(why) => say!("WARNING: {why}, so FLACs can't be compared with their logs"),
    }
    let mut decoders = Decoders {
        flac: flac.ok().map(|_| settings.flac_command.clone()),
        ffmpeg: None,
    };
    let folders = if named.is_empty() {
        match riplog::folders(paths) {
            Ok(folders) => folders,
            Err(error) => {
                complain!("draudio: {error}");
                return ExitCode::FAILURE;
            }
        }
    } else {
        match riplog::named(named, paths) {
            Ok(named) => {
                print_named(&named);
                say!(
                    "{} named to compare",
                    counted(named.folder.files.len(), "file", "files")
                );
                vec![named.folder]
            }
            Err(error) => {
                complain!("draudio: {error}");
                return ExitCode::FAILURE;
            }
        }
    };
    if folders.is_empty() {
        say!("No rip logs from EAC, dBpoweramp, XLD, CUERipper, whipper or Rubyripper were found");
        return ExitCode::SUCCESS;
    }
    // FFmpeg is only looked for when a folder has audio that needs it.
    let needs_ffmpeg = folders
        .iter()
        .flat_map(|folder| &folder.files)
        .any(|path| riplog::needs_ffmpeg(path));
    if needs_ffmpeg {
        let files = "ALAC, AIFF, WavPack, Monkey's Audio and TAK files";
        match tools::FFMPEG.version(&settings.ffmpeg_command) {
            Ok(version) => {
                say!("Decoding {files} with {version}");
                decoders.ffmpeg = Some(settings.ffmpeg_command.clone());
            }
            Err(why) => say!("WARNING: {why}, so {files} can't be compared with their logs"),
        }
    }
    if named.is_empty() {
        let files: usize = folders.iter().map(|folder| folder.files.len()).sum();
        say!(
            "{} with rip logs, and {} in them to compare",
            counted(folders.len(), "folder", "folders"),
            counted(files, "file", "files")
        );
    }
    let jobs = jobs
        .or_else(|| thread::available_parallelism().ok().map(Into::into))
        .unwrap_or(1)
        .max(1);
    let next = AtomicUsize::new(0);
    let totals = Mutex::new(LogTotals::default());
    thread::scope(|scope| {
        for _ in 0..jobs.min(folders.len()) {
            scope.spawn(|| {
                while let Some(folder) = folders.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let prints: Vec<_> = folder
                        .files
                        .iter()
                        .map(|path| (path.clone(), riplog::fingerprint(path, &decoders)))
                        .collect();
                    let report = riplog::compare(&folder.path, &folder.logs, &prints);
                    let mut totals = totals.lock().unwrap();
                    print_rip_report(&report, verbose);
                    totals.add(&report);
                }
            });
        }
    });

    let totals = totals.into_inner().unwrap();
    say!(
        "{}, {}, {}:",
        counted(totals.folders, "folder", "folders"),
        counted(totals.discs, "disc", "discs"),
        counted(totals.tracks, "track", "tracks")
    );
    let lines = [
        (totals.ripped, "bit for bit the audio that was ripped"),
        (
            totals.uncut,
            "bit for bit as ripped, in an image of their disc never cut into tracks",
        ),
        (
            totals.accuraterip,
            "match the rip's AccurateRip checksum, which is all an image's tracks have",
        ),
        (totals.differs, "differ from the rip"),
        (
            totals.unproven,
            "can't be proved: the log has no checksum for them",
        ),
        (
            totals.silent,
            "were silence, which no file keeps: nothing is lost, and `draudio cue-medic` can make \
             them again",
        ),
        (totals.missing, "have no file with their audio"),
    ];
    for (count, what) in lines {
        if count > 0 {
            say!("    {count:>6} {what}");
        }
    }
    if totals.not_whole > 0 {
        say!(
            "{} whose tracks, played in order, aren't the disc their log's CRC is of",
            counted(totals.not_whole, "image", "images")
        );
    }
    if totals.uncut_not_rip > 0 {
        say!(
            "{} kept whole in one file, never cut into tracks, but not the disc {} log's CRC is of",
            counted(totals.uncut_not_rip, "image", "images"),
            if totals.uncut_not_rip == 1 {
                "its"
            } else {
                "their"
            }
        );
    }
    if totals.cut_elsewhere > 0 {
        say!(
            "{} whose every sample is here, but whose tracks aren't cut where their log's are: \
             `draudio cue-medic` can cut them again",
            counted(totals.cut_elsewhere, "image", "images")
        );
    }
    if totals.strays + totals.not_compared > 0 {
        say!(
            "{} in no log, and {} not compared: lossy copies, or not CD audio",
            counted(totals.strays, "file", "files"),
            totals.not_compared
        );
    }
    if totals.damaged > 0 {
        say!(
            "{} that can't be read or decoded whole",
            counted(totals.damaged, "file", "files")
        );
    }
    if totals.accurate + totals.not_accurate + totals.not_in_database > 0 {
        say!(
            "Of the rips themselves, AccurateRip found {} accurate, {} not, and didn't have {}",
            counted(totals.accurate, "track", "tracks"),
            totals.not_accurate,
            totals.not_in_database
        );
    }
    let failed = totals.not_whole + totals.uncut_not_rip + totals.cut_elsewhere;
    if totals.differs + failed + totals.damaged > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// What a pass of the audio check is worth, in a few words.
fn proved_by(depth: Depth) -> &'static str {
    match depth {
        Depth::Md5 => "every sample matches the file's MD5",
        Depth::Checksums => "it decodes, and matches the checksums in the file",
        Depth::VolumeEdited => "it decodes, and matches its checksum once a volume edit is undone",
        Depth::Decoded => "it decodes, with nothing in the file to prove it against",
        Depth::Structure => "its structure is sound, but it wasn't decoded",
    }
}

fn clock(seconds: f64) -> String {
    let whole = seconds as u64;
    format!("{}:{:02}", whole / 60, whole % 60)
}

/// Everything there is to say about a file, ready to print.
fn describe(
    path: &Path,
    examined: &Examined,
    graph: Option<&Path>,
    rip: Option<&(Said, String)>,
) -> Vec<String> {
    inspect_report(path, examined, graph, rip)
        .into_iter()
        .map(|(_, line)| line)
        .collect()
}

/// What a line of inspect's report is about, so that the TUI can show it in the right colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Said {
    /// Something measured, like the sample rate or where the frequencies stop.
    Measured,
    /// The file is whole, and how far that's proved.
    Whole,
    Damaged,
    /// Silence, the marks of a lossy encoder, or upsampling.
    Finding,
}

/// Inspect's report on a file, a line at a time, each with what it's about, and last what the rip
/// log beside it says of it, if one does.
fn inspect_report(
    path: &Path,
    examined: &Examined,
    graph: Option<&Path>,
    rip: Option<&(Said, String)>,
) -> Vec<(Said, String)> {
    const MOST_QUIET_STRETCHES: usize = 5;
    let (problems, depth) = &examined.health;
    let findings = examined.findings(path);
    let mut lines = Vec::new();
    let mut measured = |line: String| lines.push((Said::Measured, line));
    if let Some(sound) = &examined.sound {
        measured(format!(
            "{:.1} kHz, {} channels, {} of audio",
            f64::from(sound.sample_rate) / 1000.0,
            sound.channels,
            clock(sound.seconds)
        ));
        if sound.peak > 0.0 {
            measured(format!(
                "Peak {:.1} dB, average {:.1} dB",
                decibels(sound.peak),
                decibels(sound.rms)
            ));
        }
        for span in sound.quiet.iter().take(MOST_QUIET_STRETCHES) {
            measured(format!(
                "Quiet for {} from {}",
                clock(span.seconds),
                clock(span.start)
            ));
        }
        if sound.quiet.len() > MOST_QUIET_STRETCHES {
            let more = sound.quiet.len() - MOST_QUIET_STRETCHES;
            measured(format!("Quiet {more} more times"));
        }
        match sound.cutoff {
            Some(cutoff) => measured(format!(
                "Frequencies stop at {:.1} kHz, falling {:.0} dB",
                cutoff.hz / 1000.0,
                cutoff.drop_db
            )),
            None if sound.peak > 0.0 => {
                measured("Frequencies fade out, with no sudden stop".to_string());
            }
            None => {}
        }
        if let Some(dropouts) = sound.dropouts {
            measured(format!(
                "The top frequencies drop out {dropouts:.1} times in 1,000"
            ));
        }
    }
    if problems.is_empty() {
        lines.push((Said::Whole, format!("Whole: {}", proved_by(*depth))));
    }
    for problem in problems {
        lines.push((Said::Damaged, format!("damaged: {problem}")));
    }
    for finding in &findings {
        match finding.label() {
            Some(label) => lines.push((Said::Finding, format!("{label}: {finding}"))),
            None => lines.push((Said::Measured, finding.to_string())),
        }
    }
    if let Some(graph) = graph {
        lines.push((Said::Measured, format!("Graph: {}", shown(graph))));
    }
    lines.extend(rip.cloned());
    lines
}

/// Every audio file in `paths`, after saying what was left out, since an album's name can look
/// just like a hidden folder's.
fn audio_files(paths: &[PathBuf]) -> io::Result<Vec<PathBuf>> {
    let found = library::audio_files(paths)?;
    if let Some(first) = found.hidden.first() {
        say!(
            "Left out {} hidden folders, such as {}. Name one to include it",
            found.hidden.len(),
            shown(first)
        );
    }
    if let Some(first) = found.special.first() {
        say!(
            "Left out {} with a music file's name, such as {}",
            library::special_count(found.special.len()),
            shown(first)
        );
    }
    Ok(found.files)
}

/// Makes the folder for graphs. Inspecting only reads music, so this is the one thing it writes.
fn ready_graphs(folder: &Path) -> Result<(), String> {
    fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", shown(folder)))
}

/// Draws a file's graph, and says where it went.
fn draw_graph(
    folder: &Path,
    path: &Path,
    examined: &Examined,
    size: graph::Size,
) -> Result<PathBuf, String> {
    let picture = examined.graph(path, size);
    loop {
        let saved = graph::free_name(folder, path);
        match picture.save(&saved) {
            Ok(()) => return Ok(saved),
            // Another job took that name between finding it free and saving.
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(format!("{}: {error}", shown(&saved))),
        }
    }
}

fn inspect(
    paths: &[PathBuf],
    graphs: Option<&Path>,
    jobs: Option<usize>,
    config: Option<&Path>,
) -> ExitCode {
    let settings = match load_settings(config) {
        Ok(settings) => settings,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    let files = match audio_files(paths) {
        Ok(files) => files,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(Err(error)) = graphs.map(ready_graphs) {
        complain!("draudio: {error}");
        return ExitCode::FAILURE;
    }
    let decoders = find_decoders(&settings, false, &mut print_note);
    let jobs = jobs
        .or_else(|| thread::available_parallelism().ok().map(Into::into))
        .unwrap_or(1)
        .max(1);
    // The rip logs beside the files, compared first, as `draudio logs` would.
    let rips = match rip_lines(&files, &decoders, jobs, &AtomicBool::new(false)) {
        Ok(rips) => rips,
        Err(error) => {
            say!("Rip logs not read: {error}");
            HashMap::new()
        }
    };

    let next = AtomicUsize::new(0);
    let printing = Mutex::new(false);
    thread::scope(|scope| {
        for _ in 0..jobs.min(files.len().max(1)) {
            scope.spawn(|| {
                while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let result = match content::not_audio(path) {
                        Ok(Some(kind)) => {
                            say!("not audio: {}: {kind}", shown(path));
                            continue;
                        }
                        Ok(None) => health::examine(
                            path,
                            &decoders,
                            graphs.map(|_| settings.graphs.drawing()),
                        ),
                        Err(error) => Err(error),
                    };
                    // Before the lock, so that a big picture doesn't hold up every other job.
                    let saved = match (&result, graphs) {
                        (Ok(Some(examined)), Some(folder)) => {
                            Some(draw_graph(folder, path, examined, settings.graphs))
                        }
                        _ => None,
                    };
                    let mut failed = printing.lock().unwrap();
                    match result {
                        Ok(None) => say!("not covered yet: {}", shown(path)),
                        Ok(Some(examined)) => {
                            let graph = match &saved {
                                Some(Ok(saved)) => Some(saved.as_path()),
                                _ => None,
                            };
                            say!("{}", shown(path));
                            for line in describe(path, &examined, graph, rips.get(path)) {
                                say!("    {line}");
                            }
                            if let Some(Err(error)) = saved {
                                say!("    no graph: {error}");
                                *failed = true;
                            }
                        }
                        Err(error) => {
                            say!("unreadable: {}: {error}", shown(path));
                            *failed = true;
                        }
                    }
                }
            });
        }
    });
    if printing.into_inner().unwrap() {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

fn report(path: &Path, problems: &[Problem], totals: &mut Totals) {
    if problems.is_empty() {
        return;
    }
    totals.damaged += 1;
    say!("damaged: {}", shown(path));
    for problem in problems {
        say!("    {problem}");
    }
}

fn report_findings(path: &Path, findings: &[Finding], totals: &mut Totals) {
    for finding in findings {
        match finding.label() {
            Some(label) => {
                say!("{label}: {}", shown(path));
                say!("    {finding}");
            }
            None => totals.titled_silent += 1,
        }
    }
    let is_suspect = |finding: &Finding| finding.label().is_some() && !finding.is_problem();
    totals.silent += usize::from(findings.iter().any(Finding::is_problem));
    totals.suspect += usize::from(findings.iter().any(is_suspect));
}

/// The settings in effect: from the file named with --config alone, or else from every file the
/// XDG spec says to look in. Files that can't be opened are skipped, and said so.
fn load_layers(config: Option<&Path>) -> Result<Layers, String> {
    load_layers_noting(config, &mut |line| complain!("draudio: {line}"))
}

/// The settings files' layers, with any that can't be read told to `note`.
pub(crate) fn load_layers_noting(config: Option<&Path>, note: Note) -> Result<Layers, String> {
    let layers = match config {
        Some(path) => Layers::load_named(path)?,
        None => Layers::load(&settings::config_paths())?,
    };
    for (path, error) in &layers.skipped {
        note(format!(
            "skipped {}, which can't be read: {error}",
            shown(path)
        ));
    }
    Ok(layers)
}

fn load_settings(config: Option<&Path>) -> Result<Settings, String> {
    load_layers(config).map(|layers| layers.settings)
}

fn duration(seconds: u64) -> String {
    format!("{}m {:02}s", seconds / 60, seconds % 60)
}

fn print_album(report: &AlbumReport, verbose: bool, dry_run: bool) {
    let verb = if dry_run { "would change" } else { "changed" };
    // Discs of a release kept apart may share a folder, so each is named by its number too.
    let name = match report.disc {
        Some(disc) => format!("{}, disc {disc}", shown(&report.label)),
        None => shown(&report.label),
    };
    if let Some(error) = &report.error {
        say!("failed: {name}: {error}");
        return;
    }
    if let Some(error) = &report.unrecorded {
        say!("not recorded: {name}: {error}");
    }
    let changing = report
        .files
        .iter()
        .filter(|file| !file.changes.is_empty())
        .count();
    let gain = match (&report.album_gain, report.standalone) {
        (Some(gain), false) => format!(", album gain {gain} dB"),
        _ => String::new(),
    };
    let total = report.files.len();
    let left = report
        .files
        .iter()
        .filter(|file| file.left.is_some())
        .count();
    if left > 0
        && report
            .files
            .iter()
            .all(|file| file.left == Some(Left::Links))
    {
        let linked = report
            .files
            .iter()
            .filter(|file| file.links.is_some())
            .count();
        let have = if linked == 1 { "has" } else { "have" };
        say!("{name}: {total} files, left alone, because {linked} {have} other names (hard links)");
    } else if left > 0
        && report
            .files
            .iter()
            .all(|file| file.left == Some(Left::ReadOnly))
    {
        let locked = report.files.iter().filter(|file| file.read_only).count();
        let are = if locked == 1 { "is" } else { "are" };
        say!("{name}: {total} files, left alone, because {locked} {are} read-only");
    } else if left > 0 && left == total {
        let damaged = report
            .files
            .iter()
            .filter(|file| !file.problems.is_empty())
            .count();
        let have = if damaged == 1 { "has" } else { "have" };
        say!("{name}: {total} files, left alone, because {damaged} {have} damaged audio");
    } else if left > 0 {
        say!("{name}: {total} files{gain}, {changing} {verb}, {left} left alone");
    } else {
        say!("{name}: {total} files{gain}, {changing} {verb}");
    }
    for added in &report.heal_reports {
        match added {
            Ok(path) => say!("    heal report: {}", shown(path)),
            Err(why) => say!("    heal report not added to: {why}"),
        }
    }
    for file in &report.files {
        let title = shown(Path::new(file.path.file_name().unwrap_or_default()));
        if let Some(examined) = &file.examined {
            // What inspect would say, which takes in the damage and anything that stands out.
            let graph = match &file.graph {
                Some(Ok(graph)) => Some(graph.as_path()),
                _ => None,
            };
            say!("    {title}");
            for line in describe(&file.path, examined, graph, None) {
                say!("        {line}");
            }
            match (file.left, file.problems.is_empty(), file.links) {
                (Some(Left::Damage), false, _) => say!("        Left alone, for its damaged audio"),
                (Some(Left::Damage), true, _) => {
                    say!("        Left alone, for damaged audio in its album")
                }
                (Some(Left::Links), _, Some(links)) => say!(
                    "        Left alone, for its {} (hard links)",
                    links.others()
                ),
                (Some(Left::Links), _, None) => {
                    say!("        Left alone, for hard links in its album")
                }
                (Some(Left::ReadOnly), _, _) if file.read_only => {
                    say!("        Left alone, with its album, because it's read-only")
                }
                (Some(Left::ReadOnly), _, _) => {
                    say!("        Left alone, for a read-only file in its album")
                }
                (None, _, _) => {}
            }
            // What happened to it goes under its name too, so each file is one block.
            if let Some(error) = &file.error {
                say!("        failed: {error}");
            }
            if let Some(Err(error)) = &file.graph {
                say!("        no graph: {error}");
            }
            if verbose {
                print_changes(&file.changes);
            }
            continue;
        }
        let damaged = if file.left.is_some() {
            "damaged, left alone"
        } else {
            "damaged"
        };
        for problem in &file.problems {
            say!("    {damaged}: {title}: {problem}");
        }
        for finding in &file.findings {
            if let Some(label) = finding.label() {
                say!("    {label}: {title}: {finding}");
            }
        }
        if let Some(error) = &file.error {
            say!("    failed: {title}: {error}");
        }
        if let Some(Err(error)) = &file.graph {
            say!("    no graph: {title}: {error}");
        }
        if file.read_only {
            say!("    read-only: {title}: left alone, with its album");
        }
        if let Some(links) = file.links {
            let others = links.others();
            let written = file.error.is_none() && !file.changes.is_empty();
            match (file.left, report.hard_links) {
                (Some(Left::Links), _) => {
                    say!("    hard links: {title}: left alone, for its {others}")
                }
                (None, HardLinks::Split) if written && dry_run => {
                    say!("    hard links: {title}: would be split from its {others}")
                }
                (None, HardLinks::Split) if written => say!(
                    "    hard links: {title}: split from its {others}, which {} the old file \
                     (inode {})",
                    links.others_keep(),
                    links.inode
                ),
                (None, HardLinks::Keep) if written && verbose => {
                    say!("    hard links: {title}: kept as one file with its {others}")
                }
                _ => {}
            }
        }
        if verbose && !file.changes.is_empty() {
            say!("    {title}");
            print_changes(&file.changes);
        }
    }
}

fn print_changes(changes: &[Change]) {
    for change in changes {
        let old = change.old.as_deref().unwrap_or("(none)");
        let new = change.new.as_deref().unwrap_or("(removed)");
        say!(
            "        {:32} {old} -> {new} [{:?}]",
            change.name,
            kind_of(change)
        );
    }
}

fn print_rows(heading: &str, rows: &[(&str, usize)]) {
    if rows.iter().any(|(_, count)| *count > 0) {
        say!("{heading}");
    }
    for (label, count) in rows.iter().filter(|(_, count)| *count > 0) {
        say!("    {count:>6} {label}");
    }
}

fn print_summary(
    summary: &Summary,
    library: &scan::Library,
    seconds: u64,
    dry_run: bool,
    hard_links: HardLinks,
) {
    say!("");
    say!(
        "{} files in {} albums, in {}",
        summary.files,
        summary.albums,
        duration(seconds)
    );
    let left = summary.files - summary.files_changing;
    if dry_run {
        say!(
            "Would change {} files and leave {left} alone",
            summary.files_changing
        );
    } else {
        say!(
            "Changed {} files and left {left} alone",
            summary.files_changing
        );
    }
    let (written, cleaned) = if dry_run {
        ("Would write:", "Would clean:")
    } else {
        ("Written:", "Cleaned:")
    };
    print_rows(
        written,
        &[
            ("new tags", summary.added),
            ("tags with a new value", summary.changed),
        ],
    );
    print_rows(
        cleaned,
        &[
            ("tags with the same value, reformatted", summary.reformatted),
            ("tags respelled or merged", summary.tidied),
            ("stale tags removed", summary.removed),
            ("old tags upgraded", summary.upgraded),
            (
                "old ID3v1, Lyrics3 or MusicMatch tags removed",
                summary.old_tags,
            ),
            (
                "files tidied: padding right after the tags, or gain tags last",
                summary.laid_out,
            ),
        ],
    );
    print_rows(
        "Proved:",
        &[
            ("files as healthy after writing as before", summary.proved),
            ("files put back after failing that", summary.undone),
        ],
    );
    if let Some((typical, lowest, highest)) = summary.gain_range() {
        say!(
            "{} gains really moved: typically {typical:+.2} dB, from {lowest:+.2} to {highest:+.2} dB",
            summary.gain_moves.len()
        );
    }
    let skipped = summary.skipped_albums;
    if skipped > 0 {
        say!("{skipped} albums skipped, with every tag already there");
    }
    let resumed = summary.resumed_albums;
    if resumed > 0 {
        say!("{resumed} albums skipped, finished by an earlier run");
    }
    if summary.linked_albums > 0 {
        say!(
            "{} albums left alone, because {} files in them have more than one name (hard links). \
             hard_links in the settings can keep them as one file or split them",
            summary.linked_albums,
            summary.linked_left
        );
    }
    if summary.read_only_albums > 0 {
        say!(
            "{} albums left alone, because {} files in them are read-only. Make them writable to \
             tag them, and --resume tries them again",
            summary.read_only_albums,
            summary.read_only
        );
    }
    let linked = summary.linked_written;
    match hard_links {
        HardLinks::Split if linked > 0 => {
            let (be, which) = if dry_run {
                ("would be", "would keep")
            } else {
                ("were", "keep")
            };
            let listed = if dry_run {
                ""
            } else {
                ". The run's record has each old file's inode, to find them with find -inum"
            };
            say!(
                "{linked} files with other names (hard links) {be} split from them, which {which} \
                 the old files{listed}"
            );
        }
        HardLinks::Keep if linked > 0 => {
            let be = if dry_run { "would be" } else { "were" };
            say!("{linked} files with other names (hard links) {be} written as one file with them");
        }
        _ => {}
    }
    if summary.graphs + summary.no_graphs > 0 {
        say!("{} graphs drawn beside their files", summary.graphs);
    }
    if summary.no_graphs > 0 {
        say!("{} files got no graph", summary.no_graphs);
    }
    say!("{} files with damaged audio", summary.damaged);
    if summary.left_alone > 0 {
        say!(
            "    {} left alone, and their albums measured without them",
            summary.left_alone
        );
    }
    if summary.albums_left_alone > 0 {
        let others = match summary.left_with_album {
            0 => String::new(),
            others => format!(", and {others} other files"),
        };
        say!(
            "    {} albums left alone, holding {} of them{others}",
            summary.albums_left_alone,
            summary.damaged_in_albums_left
        );
    }
    let tagged = summary.damaged - summary.left_alone - summary.damaged_in_albums_left;
    if tagged > 0 {
        say!("    {tagged} tagged anyway, from the audio they have left");
    }
    if summary.damaged > 0 {
        let listed = if dry_run {
            ""
        } else {
            ", and the run's record lists them"
        };
        say!("    The fix is a better copy of each{listed}");
    }
    if summary.silent > 0 {
        say!("{} files with no sound in them", summary.silent);
    }
    if summary.suspect > 0 {
        say!(
            "{} files with the marks of a lossy encoder or a lower sample rate",
            summary.suspect
        );
    }
    if !library.unsupported.is_empty() {
        say!(
            "{} files in formats Dr. Audiofile can't tag",
            library.unsupported.len()
        );
    }
    for (path, kind) in &library.not_audio {
        say!("not audio: {}: {kind}", shown(path));
    }
    for (path, error) in &library.unreadable {
        say!("unreadable: {}: {error}", shown(path));
    }
    if summary.no_heal_reports > 0 {
        say!(
            "{} {} what was written couldn't be added to",
            summary.no_heal_reports,
            if summary.no_heal_reports == 1 {
                "heal report"
            } else {
                "heal reports"
            }
        );
    }
    let ending = if dry_run {
        ", and nothing was written"
    } else {
        ""
    };
    say!(
        "{} albums and {} files failed{ending}",
        summary.failed_albums,
        summary.failed_files + library.unreadable.len()
    );
}

struct ScanOptions {
    dry_run: bool,
    missing_only: bool,
    resume: bool,
    graphs: bool,
    inspect: bool,
    jobs: Option<usize>,
    config: Option<PathBuf>,
    verbose: bool,
}

/// Set by Ctrl-C or a failed proof: no new albums start, and any being written are finished.
static STOP: AtomicBool = AtomicBool::new(false);

fn catch_interrupts() {
    // Once a process: CUE Medic's run and the scan after it both ask.
    static CAUGHT: std::sync::Once = std::sync::Once::new();
    CAUGHT.call_once(catch_interrupts_now);
}

fn catch_interrupts_now() {
    let result = ctrlc::set_handler(|| {
        if STOP.swap(true, Ordering::Relaxed) {
            process::exit(130); // a second press, and the journal covers the rest
        }
        complain!("Stopping: finishing the albums already being written");
    });
    if let Err(error) = result {
        complain!("draudio: Ctrl-C won't stop cleanly: {error}");
    }
}

/// The journal for a real run, with anything a crash left behind put right.
fn ready_journal(note: Note) -> Result<Journal, String> {
    let dir = journal::default_dir().ok_or("no folder for the undo journal")?;
    let journal = Journal::open(&dir).map_err(|error| format!("{}: {error}", shown(&dir)))?;
    let results = journal
        .recover()
        .map_err(|error| format!("undo journal: {error}"))?;
    let mut pending = Vec::new();
    for result in results {
        match result {
            Recovery::Clean(_) => {}
            Recovery::Restored(path) => note(format!("Restored after a crash: {}", shown(&path))),
            Recovery::Removed(path) => note(format!(
                "Removed a copy a crash left half made: {}",
                shown(&path)
            )),
            Recovery::Pending(path) => pending.push(path),
        }
    }
    if let Some(path) = pending.first() {
        return Err(format!(
            "{} unfinished edits can't be undone yet, starting with {}. Writing to those files now \
             would be lost when they're undone, so make them reachable and run this again",
            pending.len(),
            shown(path)
        ));
    }
    Ok(journal)
}

/// What this run has to go by: its basis, what earlier runs finished if it's resuming, and its
/// own record. Nothing is written without a record to hold the old values.
fn ready_records(
    version: &str,
    settings: &Settings,
    options: &ScanOptions,
    paths: &[PathBuf],
) -> Result<(Basis, Earlier, Option<RunRecord>), String> {
    let basis = Basis::new(version, settings).map_err(|error| error.to_string())?;
    let dir = record::default_dir().ok_or("no folder for run records")?;
    let earlier = if options.resume {
        Earlier::load(&dir).map_err(|error| format!("can't read {}: {error}", shown(&dir)))?
    } else {
        Earlier::default()
    };
    let record = (!options.dry_run)
        .then(|| RunRecord::create(&dir, &basis, paths))
        .transpose()
        .map_err(|error| format!("can't start a record in {}: {error}", shown(&dir)))?;
    Ok((basis, earlier, record))
}

fn run_scan(options: ScanOptions, paths: &[PathBuf]) -> ExitCode {
    let settings = match load_settings(options.config.as_deref()) {
        Ok(settings) => settings,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    let settings = Settings {
        rsgain_command: rsgain::choose(&settings.rsgain_command),
        ..settings
    };
    let version = match rsgain::check(&settings) {
        Ok(version) => version,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::from(2);
        }
    };
    say!("Using {version} ({})", settings.rsgain_command);
    let journal = if options.dry_run {
        None
    } else {
        match ready_journal(&mut print_note) {
            Ok(journal) => Some(journal),
            Err(error) => {
                complain!("draudio: {error}");
                return ExitCode::FAILURE;
            }
        }
    };
    if options.graphs && options.dry_run {
        say!("A dry run writes nothing, so it draws no graphs");
    }
    let drawing = options.graphs && !options.dry_run;
    if drawing {
        let size = settings.graphs;
        say!("Drawing graphs at {}x{}", size.width, size.height);
    }
    let decoders = if settings.check_health || drawing || options.inspect {
        find_decoders(&settings, false, &mut print_note)
    } else {
        Decoders::default()
    };
    if drawing && decoders.ffmpeg.is_none() {
        complain!("draudio: --graphs needs ffmpeg to hear each file");
        return ExitCode::FAILURE;
    }
    catch_interrupts();

    let files = match audio_files(paths) {
        Ok(files) => files,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    let (basis, earlier, record) = match ready_records(&version, &settings, &options, paths) {
        Ok(records) => records,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    let mode = match (&journal, &record) {
        (Some(journal), Some(record)) => Mode::Write {
            journal,
            record,
            graphs: drawing,
        },
        _ => Mode::DryRun,
    };

    let started = Instant::now();
    say!("Reading the tags of {} files", files.len());
    let library = scan::read_library(files, &settings.discs_apart());

    let mut summary = Summary::default();
    let albums: Vec<_> = library
        .albums
        .iter()
        .filter(|album| {
            if options.missing_only && scan::is_album_complete(&settings, album) {
                summary.skipped_albums += 1;
                return false;
            }
            let finished = options.resume && scan::was_finished(&earlier, &basis, album);
            summary.resumed_albums += usize::from(finished);
            !finished
        })
        .collect();
    say!("Measuring {} albums", albums.len());

    let jobs = options
        .jobs
        .or(settings.jobs)
        .or_else(|| thread::available_parallelism().ok().map(Into::into))
        .unwrap_or(1)
        .max(1);
    let next = AtomicUsize::new(0);
    let summary = Mutex::new(summary);
    thread::scope(|scope| {
        for _ in 0..jobs.min(albums.len().max(1)) {
            scope.spawn(|| {
                while !STOP.load(Ordering::Relaxed) {
                    let Some(album) = albums.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        break;
                    };
                    let report =
                        scan::analyze(&settings, album, &mode, &decoders, options.inspect, &STOP);
                    if let Some(report) = report {
                        let mut summary = summary.lock().unwrap();
                        print_album(&report, options.verbose, options.dry_run);
                        summary.add(&report);
                    }
                }
            });
        }
    });

    let summary = summary.into_inner().unwrap();
    print_summary(
        &summary,
        &library,
        started.elapsed().as_secs(),
        options.dry_run,
        settings.hard_links,
    );
    if let Some(record) = &record {
        say!("Record of this run: {}", shown(record.path()));
    }
    let failed = summary.failed_albums
        + summary.failed_files
        + summary.no_graphs
        + summary.no_heal_reports
        + library.unreadable.len();
    if summary.undone > 0 {
        say!(
            "Stopped, because a write made a file less healthy. It was put back, and no new \
             albums were started"
        );
        ExitCode::FAILURE
    } else if summary.unfinished > 0 {
        say!(
            "Stopped, because a write couldn't be finished or put back. The file's undo entry is \
             kept, and no new albums were started"
        );
        ExitCode::FAILURE
    } else if summary.unrecorded > 0 {
        say!("Stopped, because the run record can't be added to");
        ExitCode::FAILURE
    } else if STOP.load(Ordering::Relaxed) {
        say!("Stopped early. Albums not reached weren't touched, so this can be run again");
        if !options.dry_run {
            say!("With --resume, it skips the albums that finished");
        }
        ExitCode::from(130)
    } else if failed > 0 {
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

struct UndoOptions {
    run: Option<PathBuf>,
    list: bool,
    dry_run: bool,
    jobs: Option<usize>,
    verbose: bool,
    config: Option<PathBuf>,
}

/// How an undo went, for its summary.
#[derive(Default)]
pub(crate) struct UndoTotals {
    albums: usize,
    files: usize,
    put_back: usize,
    as_before: usize,
    changed_since: usize,
    gone: usize,
    /// Files left as the run left them, for hard links in their albums.
    left: usize,
    /// Files left as the run left them, for a read-only file in their albums.
    left_read_only: usize,
    failed: usize,
    first_only: usize,
    proved: usize,
    unproved: usize,
    unrecorded: usize,
    /// Heal reports what was put back couldn't be added to.
    no_heal_reports: usize,
    /// Changes a record can't reverse, by name, and how many files had each.
    kept: Vec<(String, usize)>,
}

impl UndoTotals {
    pub(crate) fn add(&mut self, album: &AlbumUndo) {
        self.albums += 1;
        self.unrecorded += usize::from(album.unrecorded.is_some());
        self.no_heal_reports += album
            .heal_reports
            .iter()
            .filter(|added| added.is_err())
            .count();
        for file in &album.files {
            self.files += 1;
            match &file.undone {
                Undone::PutBack(_) => self.put_back += 1,
                Undone::AsBefore => self.as_before += 1,
                Undone::ChangedSince => self.changed_since += 1,
                Undone::Gone => self.gone += 1,
                Undone::Left(Left::ReadOnly, _) => self.left_read_only += 1,
                Undone::Left(..) => self.left += 1,
                Undone::Failed(_) => self.failed += 1,
            }
            self.first_only += usize::from(file.first_only);
            self.proved += usize::from(file.proved);
            self.unproved += usize::from(file.unproved);
            for name in &file.kept {
                match self.kept.iter_mut().find(|(kept, _)| kept == name) {
                    Some((_, count)) => *count += 1,
                    None => self.kept.push((name.clone(), 1)),
                }
            }
        }
    }
}

/// What a change a record can't reverse is, in words.
fn kept_change(name: &str) -> String {
    match name {
        "id3_version" => "upgraded to ID3v2.4".to_string(),
        "ape_version" => "upgraded to APEv2".to_string(),
        "legacy_tags" => {
            "without their ID3v1, Lyrics3 or MusicMatch tags, whose contents are in the new tag"
                .to_string()
        }
        "old_gain_frames" => "without their old RVA2 or RGAD frames".to_string(),
        "layout" => "tidied, which changes no tag".to_string(),
        other => format!("changed by {other}"),
    }
}

/// What an undo did to one album, a line each, as `draudio undo` prints it and the TUI logs it.
pub(crate) fn undo_album_lines(album: &AlbumUndo, verbose: bool, dry_run: bool) -> Vec<String> {
    let name = shown(Path::new(&album.label));
    if let Some(error) = &album.unrecorded {
        return vec![format!("not recorded: {name}: {error}")];
    }
    let back = album
        .files
        .iter()
        .filter(|file| matches!(file.undone, Undone::PutBack(_)))
        .count();
    let verb = if dry_run {
        "would be put back"
    } else {
        "put back"
    };
    let mut lines = vec![format!(
        "{name}: {} files, {back} {verb}",
        album.files.len()
    )];
    for added in &album.heal_reports {
        lines.push(match added {
            Ok(path) => format!("    heal report: {}", shown(path)),
            Err(why) => format!("    heal report not added to: {why}"),
        });
    }
    for file in &album.files {
        let title = shown(Path::new(file.path.file_name().unwrap_or_default()));
        match &file.undone {
            Undone::ChangedSince => lines.push(format!("    changed since: {title}")),
            Undone::Gone => lines.push(format!("    gone: {title}")),
            Undone::Left(_, reason) => lines.push(format!("    left alone: {title}: {reason}")),
            Undone::Failed(error) => lines.push(format!("    failed: {title}: {error}")),
            Undone::PutBack(changes) if verbose => {
                lines.push(format!("    {title}"));
                for change in changes {
                    let old = change.old.as_deref().unwrap_or("(none)");
                    let new = change.new.as_deref().unwrap_or("(removed)");
                    lines.push(format!("        {:32} {old} -> {new}", change.name));
                }
            }
            Undone::PutBack(_) | Undone::AsBefore => {}
        }
    }
    lines
}

/// An undo's summary, a line each, as `draudio undo` prints it and the TUI logs it.
pub(crate) fn undo_summary_lines(totals: &UndoTotals, seconds: u64, dry_run: bool) -> Vec<String> {
    let mut lines = Vec::new();
    lines.push(String::new());
    lines.push(format!(
        "{} files in {} albums, in {}",
        totals.files,
        totals.albums,
        duration(seconds)
    ));
    let verb = if dry_run {
        "Would put back"
    } else {
        "Put back"
    };
    lines.push(format!(
        "{verb} {} files, and {} were already as they were",
        totals.put_back, totals.as_before
    ));
    if totals.changed_since > 0 {
        lines.push(format!(
            "    {} changed since that run, so they're left as they are. Undo any later run first",
            totals.changed_since
        ));
    }
    if totals.gone > 0 {
        lines.push(format!("    {} aren't there any more", totals.gone));
    }
    if totals.left > 0 {
        lines.push(format!(
            "    {} left as the run left them, because files in their albums have more than one \
             name (hard links). hard_links in the settings can keep them as one file or split them",
            totals.left
        ));
    }
    if totals.left_read_only > 0 {
        lines.push(format!(
            "    {} left as the run left them, because files in their albums are read-only. Make \
             them writable, and undo puts them back",
            totals.left_read_only
        ));
    }
    if totals.failed > 0 {
        lines.push(format!("    {} failed", totals.failed));
    }
    if totals.first_only > 0 {
        lines.push(format!(
            "    {} held a tag more than once before, and got only its first value back",
            totals.first_only
        ));
    }
    if !totals.kept.is_empty() {
        lines.push("Kept as the run left them, since a record can't reverse it:".to_string());
        for (name, count) in &totals.kept {
            lines.push(format!("    {count:>6} files {}", kept_change(name)));
        }
    }
    if totals.proved > 0 {
        lines.push("Proved:".to_string());
        lines.push(format!(
            "    {:>6} files as healthy after writing as before",
            totals.proved
        ));
    }
    lines
}

fn list_runs(dir: &Path, runs: &[Past]) {
    if runs.is_empty() {
        say!("No runs on record in {}", shown(dir));
        return;
    }
    say!("Runs on record in {}, newest first:", shown(dir));
    for past in runs.iter().rev() {
        let name = past.name();
        say!("{name}: {}", what_run_did(past));
        for undo in undone_by(past, runs) {
            say!("    undone by {undo}");
        }
    }
}

/// What a run did, in the words `draudio undo --list` gives after its name, as the TUI's list of
/// runs does too.
pub(crate) fn what_run_did(past: &Past) -> String {
    let swapped = past.swaps.iter().filter(|swap| swap.done).count();
    match &past.undoes {
        Some(of) if !past.swaps.is_empty() => {
            format!(
                "undid {of}, putting back {}",
                counted(swapped, "album", "albums")
            )
        }
        None if !past.swaps.is_empty() => {
            let made = past
                .swaps
                .iter()
                .filter(|swap| swap.done && swap.swap.what == draudio::medic::SILENCE)
                .count();
            let mut did = Vec::new();
            if swapped > made || made == 0 {
                did.push(format!(
                    "cut {}",
                    counted(swapped - made, "album", "albums")
                ));
            }
            if made > 0 {
                did.push(format!(
                    "made silent tracks again in {}",
                    counted(made, "album", "albums")
                ));
            }
            format!(
                "CUE Medic {}, from {}",
                did.join(" and "),
                past.paths.join(", ")
            )
        }
        Some(of) => format!("undid {of}, putting back {} files", past.written),
        None => format!(
            "{} files written in {} albums, from {}",
            past.written,
            past.albums.len(),
            past.paths.join(", ")
        ),
    }
}

/// The names of the runs that undid `past`.
pub(crate) fn undone_by(past: &Past, runs: &[Past]) -> Vec<String> {
    let name = past.name();
    runs.iter()
        .filter(|run| run.undoes.as_deref() == Some(name.as_str()))
        .map(Past::name)
        .collect()
}

/// The record to undo: the one named, as a file or by its name in `dir`, or else the newest run
/// that wrote anything and hasn't been undone.
fn pick_run(dir: &Path, runs: &[Past], named: Option<&Path>) -> Result<Past, String> {
    let path = match named {
        Some(named) if named.is_file() => named.to_path_buf(),
        Some(named) => {
            let mut with_extension = named.as_os_str().to_owned();
            with_extension.push(".jsonl");
            [dir.join(named), dir.join(with_extension)]
                .into_iter()
                .find(|path| path.is_file())
                .ok_or_else(|| {
                    format!(
                        "{}: no such run. `draudio undo --list` shows them",
                        shown(named)
                    )
                })?
        }
        None => undo::newest_to_undo(runs)
            .map(|past| past.path.clone())
            .ok_or("nothing to undo: no run on record wrote anything that's still to put back")?,
    };
    Past::read(&path).map_err(|error| format!("{}: {error}", shown(&path)))
}

fn run_undo(options: UndoOptions) -> ExitCode {
    let Some(dir) = record::default_dir() else {
        complain!("draudio: no folder for run records");
        return ExitCode::FAILURE;
    };
    let runs = match record::runs(&dir) {
        Ok(runs) => runs,
        Err(error) => {
            complain!("draudio: can't read {}: {error}", shown(&dir));
            return ExitCode::FAILURE;
        }
    };
    if options.list {
        list_runs(&dir, &runs);
        return ExitCode::SUCCESS;
    }
    let past = match pick_run(&dir, &runs, options.run.as_deref()) {
        Ok(past) => past,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    if !past.swaps.is_empty() {
        return medic_command::undo(
            &dir,
            &past,
            options.dry_run,
            options.verbose,
            options.config.as_deref(),
        );
    }
    let settings = match load_settings(options.config.as_deref()) {
        // Only the run's values go back, so nothing gets tidied on the way.
        Ok(settings) => Settings {
            force_tidy: false,
            ..settings
        },
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    say!("Undoing {}, from {}", past.name(), past.started);
    if let Some(of) = &past.undoes {
        say!("That was an undo of {of}, so this puts that run's values back on");
    }
    let journal = if options.dry_run {
        None
    } else {
        match ready_journal(&mut print_note) {
            Ok(journal) => Some(journal),
            Err(error) => {
                complain!("draudio: {error}");
                return ExitCode::FAILURE;
            }
        }
    };
    let proving = !options.dry_run && settings.check_health && settings.prove_writes;
    let decoders = if proving {
        find_decoders(&settings, false, &mut print_note)
    } else {
        Decoders::default()
    };
    let record = if options.dry_run {
        None
    } else {
        let created = Basis::new("none", &settings)
            .and_then(|basis| RunRecord::create_undo(&dir, &basis, &past));
        match created {
            Ok(record) => Some(record),
            Err(error) => {
                complain!("draudio: can't start a record in {}: {error}", shown(&dir));
                return ExitCode::FAILURE;
            }
        }
    };
    let undoes = past.name();
    let writing = match (&journal, &record) {
        (Some(journal), Some(record)) => Some(undo::Writing {
            journal,
            record,
            undoes: &undoes,
        }),
        _ => None,
    };
    catch_interrupts();

    let started = Instant::now();
    let jobs = options
        .jobs
        .or(settings.jobs)
        .or_else(|| thread::available_parallelism().ok().map(Into::into))
        .unwrap_or(1)
        .max(1);
    let next = AtomicUsize::new(0);
    let totals = Mutex::new(UndoTotals::default());
    thread::scope(|scope| {
        for _ in 0..jobs.min(past.albums.len().max(1)) {
            scope.spawn(|| {
                while !STOP.load(Ordering::Relaxed) {
                    let Some(album) = past.albums.get(next.fetch_add(1, Ordering::Relaxed)) else {
                        break;
                    };
                    let undone =
                        undo::undo_album(album, &settings, &decoders, writing.as_ref(), &STOP);
                    let mut totals = totals.lock().unwrap();
                    for line in undo_album_lines(&undone, options.verbose, options.dry_run) {
                        say!("{line}");
                    }
                    totals.add(&undone);
                }
            });
        }
    });

    let totals = totals.into_inner().unwrap();
    for line in undo_summary_lines(&totals, started.elapsed().as_secs(), options.dry_run) {
        say!("{line}");
    }
    if let Some(record) = &record {
        say!("Record of this undo: {}", shown(record.path()));
    }
    if totals.unproved > 0 {
        say!("Stopped, because a write made a file less healthy. It was put back as it was");
        ExitCode::FAILURE
    } else if totals.unrecorded > 0 {
        say!("Stopped, because the undo's record can't be added to");
        ExitCode::FAILURE
    } else if STOP.load(Ordering::Relaxed) {
        say!(
            "Stopped early. Run `draudio undo {}` again to finish: files already put back are \
             passed over",
            past.name()
        );
        ExitCode::from(130)
    } else if totals.changed_since + totals.gone + totals.failed + totals.no_heal_reports > 0 {
        if totals.no_heal_reports > 0 {
            say!(
                "{} {} what was put back couldn't be added to",
                totals.no_heal_reports,
                if totals.no_heal_reports == 1 {
                    "heal report"
                } else {
                    "heal reports"
                }
            );
        }
        ExitCode::FAILURE
    } else {
        ExitCode::SUCCESS
    }
}

/// The settings file `settings` changes: the one named with --config, or the user's own.
fn own_settings_file(config: Option<&Path>) -> Result<PathBuf, String> {
    config
        .map(Path::to_path_buf)
        .or_else(settings::config_path)
        .ok_or_else(|| {
            "there's no home folder to keep settings in. Set $HOME, or name a file with --config"
                .to_string()
        })
}

/// The text of the settings file at `path`, and whether it's still to be made, in which case
/// it's what `settings new` would make.
fn read_own(path: &Path) -> Result<(String, bool), String> {
    match fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .map(|text| (text, false))
            .map_err(|_| format!("{} isn't UTF-8 text, which TOML has to be", shown(path))),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Ok((settings::starter(&Settings::default()), true))
        }
        Err(error) => Err(format!("{}: {error}", shown(path))),
    }
}

fn save_own(path: &Path, text: &str, fresh: bool) -> Result<(), String> {
    settings::write_file(path, text, fresh).map_err(|error| format!("{}: {error}", shown(path)))
}

/// Saves `new` over `old` in the user's settings file, and reads every layer back. Settings that
/// don't work together, like `tidy_moves_audio` without `check_health`, only show once they're all
/// read, so if they don't load the file is put back as it was, and nothing has changed.
fn save_checked(
    config: Option<&Path>,
    path: &Path,
    (old, new, fresh): (&str, &str, bool),
    note: Note,
) -> Result<Layers, String> {
    save_own(path, new, fresh)?;
    match load_layers_noting(config, note) {
        Ok(layers) => Ok(layers),
        Err(error) => {
            let put_back = if fresh {
                fs::remove_file(path).map_err(|error| format!("{}: {error}", shown(path)))
            } else {
                save_own(path, old, false)
            };
            match put_back {
                Ok(()) => Err(format!("{error}, so nothing was changed")),
                Err(also) => Err(format!(
                    "{error}, and the old settings can't be put back: {also}"
                )),
            }
        }
    }
}

fn show_settings(config: Option<&Path>) -> Result<(), String> {
    let layers = load_layers(config)?;
    let paths = match config {
        Some(path) => vec![path.to_path_buf()],
        None => settings::config_paths(),
    };
    say!("Settings files, most important first:");
    for path in &paths {
        let state = if layers.files.iter().any(|(read, _)| read == path) {
            "in use"
        } else if layers.skipped.iter().any(|(skipped, _)| skipped == path) {
            "skipped, as it can't be read"
        } else {
            "not there"
        };
        say!("  {}: {state}", shown(path));
    }
    if layers.files.is_empty() {
        say!("No file sets anything, so every setting is at its default");
        say!("`draudio settings new` makes a file with each one explained");
    }
    match journal::state_dir() {
        Some(dir) => say!("Run records and the undo journal: {}", shown(&dir)),
        None => say!("There's no home folder, so a real scan has nowhere to keep its record"),
    }
    let settings = &layers.settings;
    let rsgain = rsgain::choose(&settings.rsgain_command);
    let measuring = Settings {
        rsgain_command: rsgain.clone(),
        ..settings.clone()
    };
    match rsgain::check(&measuring) {
        Ok(version) => say!("rsgain: {version} ({rsgain})"),
        Err(error) => say!("rsgain: {error}"),
    }
    for (tool, command) in [
        (tools::FLAC, &settings.flac_command),
        (tools::FFMPEG, &settings.ffmpeg_command),
    ] {
        match tool.version(command) {
            Ok(version) => say!("{}: {version}", tool.name),
            Err(why) => say!("{}: {why}", tool.name),
        }
    }
    say!("");
    for line in layers.in_effect().lines() {
        say!("{line}");
    }
    Ok(())
}

fn new_settings(config: Option<&Path>) -> Result<(), String> {
    let path = own_settings_file(config)?;
    let text = settings::starter(&Settings::default());
    match settings::write_file(&path, &text, true) {
        Ok(()) => {
            say!(
                "Made {}, with every setting explained and at its default",
                shown(&path)
            );
            say!("Change one with `draudio settings set NAME VALUE`, or by editing the file");
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Err(format!(
            "{} is already there, so it's left as it is. Edit it, or use `draudio settings set`",
            shown(&path)
        )),
        Err(error) => Err(format!("{}: {error}", shown(&path))),
    }
}

/// Sets `name` in the settings file `settings` changes, or with None, puts it back to its default.
pub(crate) fn change_setting(
    config: Option<&Path>,
    name: &str,
    value: Option<&Value>,
    note: Note,
) -> Result<(), String> {
    let path = own_settings_file(config)?;
    let (old, fresh) = read_own(&path)?;
    let new = settings::edit(&old, name, value).map_err(|error| match fresh {
        true => error,
        false => format!("{}: {error}", shown(&path)),
    })?;
    let layers = if new == old {
        match value {
            Some(value) => note(format!(
                "{name} is already {} in {}",
                written(value),
                shown(&path)
            )),
            None => note(format!(
                "{} doesn't set {name}, so it's left as it is",
                shown(&path)
            )),
        }
        load_layers_noting(config, note)?
    } else {
        let layers = save_checked(config, &path, (&old, &new, fresh), note)?;
        match value {
            Some(value) => note(format!(
                "Set {name} = {} in {}",
                written(value),
                shown(&path)
            )),
            None => note(format!("Took {name} out of {}", shown(&path))),
        }
        layers
    };
    if let Some(now) = layers.settings.value_of(name) {
        match layers.source(name) {
            Some(source) if source != path => {
                note(format!(
                    "{name} is {}, from {}",
                    written(&now),
                    shown(source)
                ));
            }
            Some(_) => {}
            None => note(format!("{name} is {}, its default", written(&now))),
        }
    }
    Ok(())
}

/// Takes every setting out of the user's own settings file, which puts each back to its default
/// unless a system-wide file sets it. The file's comments stay.
pub(crate) fn restore_defaults(config: Option<&Path>, note: Note) -> Result<(), String> {
    let path = own_settings_file(config)?;
    let (old, fresh) = read_own(&path)?;
    if fresh {
        note(format!(
            "{} isn't there, so every setting is already its default",
            shown(&path)
        ));
        return Ok(());
    }
    let mut new = old.clone();
    let mut taken = Vec::new();
    for group in settings::GROUPS {
        for option in group.options {
            let key = option.key(group);
            let next = settings::edit(&new, &key, None)
                .map_err(|error| format!("{}: {error}", shown(&path)))?;
            if next != new {
                taken.push(key);
                new = next;
            }
        }
    }
    if taken.is_empty() {
        note(format!(
            "{} sets nothing, so every setting is already its default",
            shown(&path)
        ));
        return Ok(());
    }
    let layers = save_checked(config, &path, (&old, &new, false), note)?;
    note(format!(
        "Took {} out of {}: {}",
        taken.len(),
        shown(&path),
        taken.join(", ")
    ));
    let others: Vec<String> = taken
        .iter()
        .filter(|key| layers.source(key).is_some())
        .cloned()
        .collect();
    if !others.is_empty() {
        note(format!(
            "Still set by a system-wide file: {}",
            others.join(", ")
        ));
    }
    Ok(())
}

pub(crate) fn import_picard(
    config: Option<&Path>,
    ini: Option<&Path>,
    note: Note,
) -> Result<(), String> {
    let looked = match ini {
        Some(ini) => vec![ini.to_path_buf()],
        None => settings::picard_ini_paths(),
    };
    let found: Vec<&PathBuf> = looked.iter().filter(|path| path.is_file()).collect();
    let Some(ini) = found.first() else {
        let looked: Vec<String> = looked.iter().map(|path| shown(path)).collect();
        return Err(format!(
            "Picard's settings aren't in {}. Name the file: draudio settings import-picard FILE",
            looked.join(", ")
        ));
    };
    let bytes = fs::read(ini).map_err(|error| format!("{}: {error}", shown(ini)))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| format!("{} isn't UTF-8 text, so it isn't Picard's", shown(ini)))?;
    let values = settings::picard_values(&text);
    if values.iter().all(|(key, _)| *key == "preserve_timestamps") {
        return Err(format!(
            "{} has no settings from Picard's ReplayGain 2.0 plugin, so there's nothing to import",
            shown(ini)
        ));
    }
    note(format!("Reading {}", shown(ini)));
    for other in &found[1..] {
        note(format!(
            "Also found {}, which can be named to import it instead",
            shown(other)
        ));
    }

    let current = load_layers_noting(config, note)?.settings;
    let path = own_settings_file(config)?;
    let (old, fresh) = read_own(&path)?;
    let mut new = old.clone();
    let mut changes = Vec::new();
    for (key, value) in values {
        let now = current.value_of(key);
        if now.as_ref().is_some_and(|now| settings::same(now, &value)) {
            continue;
        }
        new = settings::edit(&new, key, Some(&value))
            .map_err(|error| format!("{}: {error}", shown(&path)))?;
        changes.push((key, now, value));
    }
    if changes.is_empty() {
        note("Dr. Audiofile's settings already match Picard's, so nothing changed".to_string());
        return Ok(());
    }
    save_checked(config, &path, (&old, &new, fresh), note)?;
    note(format!("Changed in {}:", shown(&path)));
    for (key, old, new) in &changes {
        let old = old.as_ref().map_or("unset".to_string(), written);
        note(format!("  {key}: {old} -> {}", written(new)));
    }
    Ok(())
}

/// The releases of the audio files in `paths`, and how many files have no release ID.
fn releases_in(paths: &[PathBuf]) -> Result<(Vec<Release>, usize), String> {
    let found = library::audio_files(paths).map_err(|error| error.to_string())?;
    let identities: Vec<Identity> = found
        .files
        .iter()
        .filter(|path| tags::is_supported(path))
        .filter_map(|path| tags::read(path).ok())
        .map(|info| info.identity)
        .collect();
    if identities.is_empty() {
        let named: Vec<String> = paths.iter().map(|path| shown(path)).collect();
        return Err(format!(
            "there are no audio files to read in {}",
            named.join(", ")
        ));
    }
    Ok(releases_of(&identities))
}

/// Puts `releases` in `discs_apart`, so that each of their discs is an album of its own, or with
/// `apart` false takes them out, so that all of each one's discs are one album again
/// (`docs/SPEC.md` §4). It goes through `change_setting`, as any setting does. Says what changed,
/// and returns whether anything did.
pub(crate) fn set_discs_apart(
    config: Option<&Path>,
    releases: &[Release],
    apart: bool,
    note: Note,
) -> Result<bool, String> {
    // A file named with --config that isn't there yet is made, as `settings set` makes it.
    let layers = match config {
        Some(path) if !path.exists() => Layers::default(),
        _ => load_layers_noting(config, note)?,
    };
    let mut ids = layers.settings.discs_apart.clone();
    let mut changed = Vec::new();
    for release in releases {
        let there = ids.iter().any(|id| release_key(id) == release.id);
        if apart && !there && release.one_disc() {
            note(format!(
                "{} has one disc, so it's one album either way",
                release.named()
            ));
        } else if there == apart {
            let already = if apart {
                "an album a disc"
            } else {
                "one album, all its discs"
            };
            note(format!("{} is already {already}", release.named()));
        } else {
            if apart {
                ids.push(release.id.clone());
            } else {
                ids.retain(|id| release_key(id) != release.id);
            }
            changed.push(release);
        }
    }
    if changed.is_empty() {
        return Ok(false);
    }
    // An empty list goes back to the default, unless a system-wide file would then put its own
    // list back.
    let own = own_settings_file(config)?;
    let elsewhere = layers
        .files
        .iter()
        .any(|(path, table)| *path != own && table.contains_key("discs_apart"));
    let value = (!ids.is_empty() || elsewhere)
        .then(|| Value::Array(ids.into_iter().map(Value::String).collect()));
    change_setting(config, "discs_apart", value.as_ref(), note)?;
    for release in changed {
        note(if apart {
            format!(
                "Each disc of {} is an album of its own now, and gets an album gain of its own \
                 when it's next scanned",
                release.named()
            )
        } else {
            format!(
                "All the discs of {} are one album again, and get one album gain when they're \
                 next scanned",
                release.named()
            )
        });
    }
    Ok(true)
}

/// `settings discs-apart` and `discs-together`: the releases of the files in `paths`.
fn discs_command(config: Option<&Path>, paths: &[PathBuf], apart: bool) -> Result<(), String> {
    let (releases, without) = releases_in(paths)?;
    let grouped = "so they're grouped by folder and album name, and a disc in a folder of its own \
                   is an album already";
    if releases.is_empty() {
        return Err(format!(
            "none of these files has a MusicBrainz release ID, {grouped}"
        ));
    }
    if without > 0 {
        say!(
            "{} no MusicBrainz release ID, {grouped}",
            counted(without, "file has", "files have")
        );
    }
    set_discs_apart(config, &releases, apart, &mut print_note).map(|_| ())
}

fn settings_command(action: SettingsAction, config: Option<&Path>) -> ExitCode {
    let result = match action {
        SettingsAction::Show => show_settings(config),
        SettingsAction::New => new_settings(config),
        SettingsAction::Set { name, value } => settings::value_from_text(&name, &value)
            .and_then(|value| change_setting(config, &name, Some(&value), &mut print_note)),
        SettingsAction::Reset { name } => change_setting(config, &name, None, &mut print_note),
        SettingsAction::ImportPicard { ini } => {
            import_picard(config, ini.as_deref(), &mut print_note)
        }
        SettingsAction::DiscsApart { paths } => discs_command(config, &paths, true),
        SettingsAction::DiscsTogether { paths } => discs_command(config, &paths, false),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            complain!("draudio: {error}");
            ExitCode::FAILURE
        }
    }
}

fn main() -> ExitCode {
    if let Some(done) = packaging() {
        return done;
    }
    let cli = Cli::parse();
    let config = cli.config.as_deref();
    let Some(command) = cli.command else {
        return tui::run(cli.paths, config);
    };
    match command {
        Command::Check { fast, jobs, paths } => check(&paths, jobs, fast, config),
        Command::Logs {
            jobs,
            verbose,
            logs: named,
            paths,
        } => logs(&paths, &named, jobs, verbose, config),
        Command::Compare { verbose, a, b } => compare_command::compare(&a, &b, verbose, config),
        Command::CueMedic {
            dry_run,
            jobs,
            verbose,
            no_scan,
            graphs,
            inspect,
            logs,
            from,
            toc,
            musicbrainz,
            accuraterip,
            paths,
        } => medic_command::cue_medic(
            &paths,
            medic_command::MedicOptions {
                dry_run,
                jobs,
                verbose,
                scan: !no_scan,
                graphs,
                inspect,
                logs,
                from,
                toc,
                musicbrainz,
                accuraterip,
            },
            config,
        ),
        Command::Inspect {
            graphs,
            jobs,
            paths,
        } => inspect(&paths, graphs.as_deref(), jobs, config),
        Command::Settings { action } => {
            settings_command(action.unwrap_or(SettingsAction::Show), config)
        }
        Command::Undo {
            run,
            list,
            dry_run,
            jobs,
            verbose,
        } => run_undo(UndoOptions {
            run,
            list,
            dry_run,
            jobs,
            verbose,
            config: config.map(Path::to_path_buf),
        }),
        Command::Scan {
            dry_run,
            missing_only,
            resume,
            graphs,
            inspect,
            jobs,
            verbose,
            paths,
        } => run_scan(
            ScanOptions {
                dry_run,
                missing_only,
                resume,
                graphs,
                inspect,
                jobs,
                config: config.map(Path::to_path_buf),
                verbose,
            },
            &paths,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inspect_says_what_a_rip_log_says_of_each_file() {
        use riplog::{Disc, FolderReport, NotCompared, TrackReport};
        let track = |number, outcome| TrackReport {
            number,
            filename: None,
            outcome,
            accuraterip: None,
        };
        let disc = |image, whole, tracks| Disc {
            logs: vec![PathBuf::from("rip.log")],
            ripper: "EAC V1.3".to_string(),
            image,
            whole,
            tracks,
            hidden_left_out: false,
            range: false,
            pregap: None,
            no_toc: false,
        };
        let path = PathBuf::from;
        let report = FolderReport {
            folder: path("album"),
            discs: vec![
                disc(
                    false,
                    None,
                    vec![
                        track(1, Outcome::Ripped(path("01.flac"))),
                        track(
                            2,
                            Outcome::Differs {
                                path: path("02.flac"),
                                frames: 44_100 * 3,
                                ripped: Some(44_100 * 2),
                            },
                        ),
                        track(3, Outcome::Unproven(path("03.flac"))),
                        track(4, Outcome::Missing),
                    ],
                ),
                disc(
                    true,
                    Some(true),
                    vec![
                        track(1, Outcome::AccurateRip(path("d2-01.flac"))),
                        track(2, Outcome::Unproven(path("d2-02.flac"))),
                    ],
                ),
                disc(
                    true,
                    Some(true),
                    vec![
                        track(1, Outcome::Uncut(path("image.flac"))),
                        track(2, Outcome::Uncut(path("image.flac"))),
                    ],
                ),
            ],
            strays: vec![path("bonus.flac")],
            uncompared: vec![(
                path("copy.mp3"),
                NotCompared {
                    why: "it's lossy, so it can't be the audio that was ripped".to_string(),
                    broken: false,
                },
            )],
        };
        let lines: Vec<(String, Said, String)> = rip_lines_of(&report)
            .into_iter()
            .map(|(path, (said, line))| (path.display().to_string(), said, line))
            .collect();
        let expected = [
            (
                "01.flac",
                Said::Whole,
                "bit for bit as ripped, track 1 of EAC V1.3's rip",
            ),
            (
                "02.flac",
                Said::Finding,
                "not the rip: track 2 of EAC V1.3's, by its name, but 1.00 s longer than the rip, \
                 so not its audio",
            ),
            (
                "03.flac",
                Said::Measured,
                "track 3 of EAC V1.3's rip, which its log has no checksum for",
            ),
            (
                "d2-01.flac",
                Said::Whole,
                "matches the AccurateRip checksum of track 1 of EAC V1.3's rip",
            ),
            (
                "d2-02.flac",
                Said::Finding,
                "track 2 of EAC V1.3's image, which its tracks join into, but cut somewhere \
                 else. `draudio cue-medic` can cut them again",
            ),
            (
                "image.flac",
                Said::Whole,
                "bit for bit EAC V1.3's image of the whole disc, never cut into tracks",
            ),
            (
                "bonus.flac",
                Said::Measured,
                "in none of the logs beside it",
            ),
            (
                "copy.mp3",
                Said::Measured,
                "not compared: it's lossy, so it can't be the audio that was ripped",
            ),
        ];
        let expected: Vec<(String, Said, String)> = expected
            .into_iter()
            .map(|(path, said, line)| (path.to_string(), said, format!("{RIP_LOG}{line}")))
            .collect();
        assert_eq!(lines, expected);
    }

    #[test]
    fn the_command_line_is_well_formed() {
        Cli::command().debug_assert();
    }

    #[test]
    fn a_man_page_for_draudio_and_every_command() {
        let folder = std::env::temp_dir().join(format!("draudio-man-{}", process::id()));
        let _ = generate_man(&folder);
        let mut pages: Vec<String> = fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        let draudio = fs::read_to_string(folder.join("draudio.1")).unwrap_or_default();
        let _ = fs::remove_dir_all(&folder);
        pages.sort();
        for page in [
            "draudio.1",
            "draudio-check.1",
            "draudio-cue-medic.1",
            "draudio-logs.1",
            "draudio-scan.1",
            "draudio-settings.1",
            "draudio-settings-discs-apart.1",
            "draudio-settings-set.1",
            "draudio-undo.1",
        ] {
            assert!(pages.iter().any(|name| name == page), "{page} in {pages:?}");
        }
        assert!(!pages.iter().any(|name| name.contains("help")), "{pages:?}");
        assert!(draudio.contains(".TH draudio 1"), "{draudio}");
        assert!(
            !draudio.contains("generate"),
            "packaging's options stay hidden"
        );
    }

    #[test]
    fn completions_know_every_command_and_not_packagings_options() {
        let mut printed = Vec::new();
        clap_complete::generate(Shell::Bash, &mut Cli::command(), "draudio", &mut printed);
        let printed = String::from_utf8(printed).unwrap();
        for command in [
            "check",
            "logs",
            "cue-medic",
            "inspect",
            "scan",
            "undo",
            "settings",
        ] {
            assert!(printed.contains(command), "{command}");
        }
        assert!(!printed.contains("generate"));
    }
}
