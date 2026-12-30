//! `draudio cue-medic`, and `draudio undo` of a run of it (`docs/SPEC.md` §10).

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use draudio::medic::{self, Ending, Options, Report, TrackLine, Writing};
use draudio::record::{self, Basis, CutOutcome, Past, RunRecord};
use draudio::riplog;
use draudio::settings::Settings;
use draudio::text::shown;
use draudio::tools;

use crate::{
    STOP, catch_interrupts, counted, load_settings, print_named, print_note, ready_journal,
};

use draudio::medic::heal_report::cd_time as time;

fn track_line(track: &TrackLine, silence: bool) -> String {
    let name = track.path.file_name().map(Path::new).unwrap_or(&track.path);
    if track.rate == 0 {
        return format!("    {}", shown(name));
    }
    if silence {
        return format!(
            "    {}  {} of silence",
            shown(name),
            time(track.frames, track.rate)
        );
    }
    format!(
        "    {}  from {}, {} long",
        shown(name),
        time(track.start, track.rate),
        time(track.frames, track.rate)
    )
}

#[derive(Default)]
struct Totals {
    /// The folders of albums cut, or in a dry run that would be, which the scan after takes.
    cut: Vec<PathBuf>,
    /// Those whose new tracks keep the old ones' tags, release and all, so that the scan after can
    /// find the rest of each release by them: every album but an image's. A dry run can only go
    /// by the tags there now, so it goes by these too.
    kept_tags: Vec<PathBuf>,
    albums: usize,
    done: usize,
    proved: usize,
    nothing: usize,
    left: usize,
    failed: usize,
    tracks: usize,
    /// Silent tracks made again.
    silent: usize,
    /// Albums changed whose heal report couldn't be written.
    no_report: usize,
}

/// "proved", or "every one proved" of more than one.
fn proved_count(tracks: usize) -> &'static str {
    if tracks == 1 {
        "proved"
    } else {
        "every one proved"
    }
}

/// Where the album's heal report is, or why it isn't, once its audio has changed.
fn print_heal_report(report: &Report) {
    match &report.heal_report {
        Some(Ok(path)) => say!("    heal report: {}", shown(path)),
        Some(Err(why)) => say!("    WARNING: no heal report was written: {why}"),
        None => {}
    }
}

fn print_report(report: &Report, verbose: bool, undoing: bool) {
    let folder = shown(&report.folder);
    let details = |verbose: bool| {
        for line in &report.proof {
            say!("    proved: {line}");
        }
        for line in &report.notes {
            say!("    note: {line}");
        }
        if verbose {
            for track in &report.tracks {
                say!("{}", track_line(track, report.silence));
            }
        }
    };
    match &report.ending {
        Ending::Nothing(why) => {
            if verbose {
                say!("{folder}: {why}");
            }
        }
        Ending::Left(why) => say!("{folder}: {}, left alone: {why}", report.what),
        Ending::Failed(why) => say!("{folder}: {}, failed: {why}", report.what),
        Ending::Proved if undoing => {
            say!(
                "{folder}: {}, would be taken back, so the files from before the run would be \
                 in place again",
                report.what
            );
            if verbose {
                for track in &report.tracks {
                    say!("{}", track_line(track, report.silence));
                }
            }
        }
        Ending::Proved if report.silence => {
            say!(
                "{folder}: {}. Would be made again, {}",
                report.what,
                proved_count(report.tracks.len())
            );
            details(verbose);
        }
        Ending::Proved => {
            say!(
                "{folder}: {}. Would be cut into {}, every one proved",
                report.what,
                counted(report.tracks.len(), "track", "tracks")
            );
            details(verbose);
        }
        Ending::Done(went) if undoing => {
            // An undo of an undo of silent tracks made again takes nothing out.
            let went = if went.is_empty() {
                String::new()
            } else {
                format!(". What the run put there went {went}")
            };
            say!(
                "{folder}: {}, taken back, so the files from before the run are in place \
                 again{went}",
                report.what
            );
            for line in &report.notes {
                say!("    note: {line}");
            }
            print_heal_report(report);
        }
        Ending::Done(_) if report.silence => {
            say!(
                "{folder}: {}. Made again, {} and in place",
                report.what,
                proved_count(report.tracks.len())
            );
            details(verbose);
            print_heal_report(report);
        }
        Ending::Done(went) => {
            say!(
                "{folder}: {}. Cut into {}, proved and in place; the old audio went {went}",
                report.what,
                counted(report.tracks.len(), "track", "tracks")
            );
            details(verbose);
            print_heal_report(report);
        }
    }
}

impl Totals {
    /// Counts an album. Undoing, silent tracks made again are an album put back like any other.
    fn add(&mut self, report: &Report, undoing: bool) {
        self.albums += 1;
        if matches!(report.heal_report, Some(Err(_))) {
            self.no_report += 1;
        }
        let silence = report.silence && !undoing;
        // A folder healed and then given its silent tracks is scanned once.
        if matches!(report.ending, Ending::Done(_) | Ending::Proved) && !undoing {
            if !self.cut.contains(&report.folder) {
                self.cut.push(report.folder.clone());
            }
            if !report.image && !self.kept_tags.contains(&report.folder) {
                self.kept_tags.push(report.folder.clone());
            }
        }
        match report.ending {
            Ending::Done(_) => {
                if silence {
                    self.silent += report.tracks.len();
                } else {
                    self.done += 1;
                    self.tracks += report.tracks.len();
                }
            }
            Ending::Proved if silence => self.silent += report.tracks.len(),
            Ending::Proved => {
                self.proved += 1;
                self.tracks += report.tracks.len();
            }
            Ending::Nothing(_) => self.nothing += 1,
            Ending::Left(_) => self.left += 1,
            Ending::Failed(_) => self.failed += 1,
        }
    }
}

/// What `draudio cue-medic` was asked to do.
pub(crate) struct MedicOptions {
    pub dry_run: bool,
    pub jobs: Option<usize>,
    pub verbose: bool,
    /// Run `scan` over the albums cut, the whole kit after any cut (`docs/SPEC.md` §10).
    pub scan: bool,
    pub graphs: bool,
    pub inspect: bool,
    /// Rip logs named with `--log`: the only ones used, with `paths` the audio they're of.
    pub logs: Vec<PathBuf>,
    /// The disc image the tracks named were cut from, to heal them from (`--from`).
    pub from: Option<PathBuf>,
    /// Where each track starts, for a split whose log has no table of contents (`--toc`).
    pub toc: Option<std::ffi::OsString>,
    /// Ask MusicBrainz, and AccurateRip, about such a split.
    pub musicbrainz: bool,
    pub accuraterip: bool,
}

/// Threads `flac` may give each track: the CPUs that the run's workers leave over, with `-j`, which
/// every flac new enough (`tools::FLAC`, 1.5.0) has. `-8` and above are slow enough on one core to
/// be worth it.
fn threads_each(workers: usize) -> usize {
    let cpus = thread::available_parallelism().map_or(1, usize::from);
    (cpus / workers.max(1)).max(1)
}

pub(crate) fn cue_medic(paths: &[PathBuf], asked: MedicOptions, config: Option<&Path>) -> ExitCode {
    let MedicOptions {
        dry_run, verbose, ..
    } = asked;
    let settings = match load_settings(config) {
        Ok(settings) => settings,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    let version = match tools::FLAC.version(&settings.flac_command) {
        Ok(version) => version,
        Err(why) => {
            complain!("draudio: {why}, and CUE Medic decodes and encodes with it");
            return ExitCode::FAILURE;
        }
    };
    say!("Decoding and encoding with {version}");
    let given = match asked
        .toc
        .as_deref()
        .map(medic::toc_source::given)
        .transpose()
    {
        Ok(given) => given,
        Err(why) => {
            complain!("draudio: --toc: {why}");
            return ExitCode::FAILURE;
        }
    };
    let asking: Vec<&str> = [
        (asked.musicbrainz, "MusicBrainz"),
        (asked.accuraterip, "AccurateRip"),
    ]
    .into_iter()
    .filter_map(|(asked, name)| asked.then_some(name))
    .collect();
    if !asking.is_empty() {
        match std::process::Command::new("curl").arg("--version").output() {
            Ok(output) if output.status.success() => say!(
                "Asking {} through curl, only about tracks cut wrongly beside a log with no table \
                 of contents",
                asking.join(" and ")
            ),
            _ => {
                complain!(
                    "draudio: curl can't be run, and {} can only be asked through it",
                    asking.join(" and ")
                );
                return ExitCode::FAILURE;
            }
        }
    }
    let sources = medic::toc_source::Sources::new(given, asked.musicbrainz, asked.accuraterip);
    // Before anything is looked at, so that an album a crash left mid-swap is whole again first.
    let journal = if dry_run {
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
    let named = !asked.logs.is_empty();
    let found = if let Some(image) = &asked.from {
        riplog::named(&asked.logs, paths).and_then(|named| {
            print_named(&named);
            say!("Healing from the image: {}", shown(image));
            medic::find_from(image, named.folder)
        })
    } else if named {
        riplog::named(&asked.logs, paths).and_then(|named| {
            print_named(&named);
            medic::find_named(named.folder)
        })
    } else {
        medic::find(paths)
    };
    let found = match found {
        Ok(found) => found,
        Err(error) => {
            complain!("draudio: {error}");
            return ExitCode::FAILURE;
        }
    };
    for (path, why) in &found.passed {
        say!("{}: passed over: {why}", shown(path));
    }
    if found.candidates.is_empty() {
        if named {
            say!(
                "Nothing to treat in the audio named: no disc image with a CUE sheet, and the \
                 logs named have no image's CRC to heal a split by, or CRC of every track for \
                 tracks a frame-copying splitter cut, or silent track to make again"
            );
        } else {
            say!(
                "No disc images with CUE sheets, tracks beside image logs, tracks a frame-copying \
                 splitter could have cut beside logs of each track, or logs with silent tracks \
                 were found"
            );
        }
        return ExitCode::SUCCESS;
    }
    let looked_at = found
        .candidates
        .chunk_by(|a, b| a.folder == b.folder)
        .count();
    say!(
        "{} to look at: disc images with CUE sheets, tracks beside image logs, tracks a \
         frame-copying splitter could have cut beside logs of each track, and logs with silent \
         tracks",
        counted(looked_at, "folder", "folders")
    );
    if found.candidates.iter().any(medic::Candidate::needs_ffmpeg) {
        match tools::FFMPEG.version(&settings.ffmpeg_command) {
            Ok(version) => say!("Decoding Monkey's Audio, WavPack and TAK with {version}"),
            Err(why) => {
                say!("WARNING: {why}, so images in Monkey's Audio, WavPack or TAK can't be cut")
            }
        }
    }
    let jobs = asked
        .jobs
        .or(settings.jobs)
        .or_else(|| thread::available_parallelism().ok().map(Into::into))
        .unwrap_or(1)
        .max(1);
    // A folder at a time, so that two images in one folder never swap at once.
    let folders: Vec<&[medic::Candidate]> = found
        .candidates
        .chunk_by(|a, b| a.folder == b.folder)
        .collect();
    let workers = jobs.min(folders.len());
    let options = Options {
        tools: medic::pcm::Tools {
            flac: settings.flac_command.clone(),
            ffmpeg: settings.ffmpeg_command.clone(),
        },
        threads: threads_each(workers),
        settings: settings.cue_medic.clone(),
        hard_links: settings.hard_links,
        sources,
    };
    let record = if dry_run {
        None
    } else {
        let Some(dir) = record::default_dir() else {
            complain!("draudio: no folder for run records");
            return ExitCode::FAILURE;
        };
        let created = Basis::for_medic(&version, &settings)
            .and_then(|basis| RunRecord::create(&dir, &basis, paths));
        match created {
            Ok(record) => Some(record),
            Err(error) => {
                complain!("draudio: can't start a record in {}: {error}", shown(&dir));
                return ExitCode::FAILURE;
            }
        }
    };
    catch_interrupts();
    let next = AtomicUsize::new(0);
    let totals = Mutex::new(Totals::default());
    thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| {
                while let Some(folder) = folders.get(next.fetch_add(1, Ordering::Relaxed)) {
                    for candidate in *folder {
                        if STOP.load(Ordering::Relaxed) {
                            return;
                        }
                        let writing = match (&journal, &record) {
                            (Some(journal), Some(record)) => Some(Writing { journal, record }),
                            _ => None,
                        };
                        let report = medic::treat(candidate, &options, writing, &STOP);
                        let mut totals = totals.lock().unwrap();
                        // Tracks named to heal that need nothing are said to, -v or not.
                        let nothing =
                            asked.from.is_some() && matches!(report.ending, Ending::Nothing(_));
                        print_report(&report, verbose || nothing, false);
                        totals.add(&report, false);
                    }
                }
            });
        }
    });
    let totals = totals.into_inner().unwrap();
    let mut parts = Vec::new();
    // A run that only made silent tracks again cut nothing, and says so no other way.
    if totals.proved + totals.done > 0 || totals.silent == 0 {
        parts.push(if dry_run {
            format!(
                "{} would be cut, into {}, every one proved",
                counted(totals.proved, "album", "albums"),
                counted(totals.tracks, "track", "tracks")
            )
        } else {
            format!(
                "{} cut, into {}, every one proved",
                counted(totals.done, "album", "albums"),
                counted(totals.tracks, "track", "tracks")
            )
        });
    }
    if totals.silent > 0 {
        parts.push(format!(
            "{} {} made again, {}",
            counted(totals.silent, "silent track", "silent tracks"),
            if dry_run { "would be" } else { "were" },
            proved_count(totals.silent)
        ));
    }
    if totals.nothing > 0 {
        parts.push(format!("{} needed nothing", totals.nothing));
    }
    if totals.left > 0 {
        parts.push(format!("{} left alone", totals.left));
    }
    if totals.failed > 0 {
        parts.push(format!("{} failed", totals.failed));
    }
    if totals.no_report > 0 {
        parts.push(format!(
            "{} couldn't be written",
            counted(totals.no_report, "heal report", "heal reports")
        ));
    }
    say!("{}", parts.join(", "));
    if let Some(record) = &record {
        say!("Record of this run: {}", shown(record.path()));
    }
    // The cutting is over: its journal and record close before the scan opens its own.
    drop(record);
    drop(journal);
    let stopped = STOP.load(Ordering::Relaxed);
    let mut cut = totals.cut.clone();
    cut.sort();
    cut.dedup();
    let scanned = if !asked.scan || stopped || cut.is_empty() {
        ExitCode::SUCCESS
    } else if dry_run {
        if totals.proved > 0 {
            say!(
                "Then each album cut gets the whole kit, as draudio scan gives it: checked, \
                 measured, tagged and tidied"
            );
            rest_of_releases(&totals.kept_tags, &cut, &settings, true);
        }
        ExitCode::SUCCESS
    } else {
        say!(
            "Now the whole kit for the {} cut, as draudio scan gives it: checked, measured, tagged \
             and tidied",
            counted(cut.len(), "album", "albums")
        );
        let rest = rest_of_releases(&totals.kept_tags, &cut, &settings, false);
        cut.extend(rest);
        crate::run_scan(
            crate::ScanOptions {
                dry_run: false,
                missing_only: false,
                resume: false,
                graphs: asked.graphs,
                inspect: asked.inspect,
                jobs: asked.jobs,
                config: config.map(Path::to_path_buf),
                verbose,
            },
            &cut,
        )
    };
    if totals.failed > 0 || totals.no_report > 0 {
        ExitCode::FAILURE
    } else if STOP.load(Ordering::Relaxed) {
        say!("Stopped early. Run it again to finish: albums already cut have nothing left to do");
        ExitCode::from(130)
    } else {
        scanned
    }
}

/// The files of the rest of each release that the albums cut are part of, outside the folders cut,
/// which the scan after takes in with them, as album gain covers every disc of a release
/// (`docs/SPEC.md` §4 and §10), unless the settings make each of its discs an album. Said, and
/// returned.
fn rest_of_releases(
    kept_tags: &[PathBuf],
    cut: &[PathBuf],
    settings: &Settings,
    dry_run: bool,
) -> Vec<PathBuf> {
    let rest: Vec<PathBuf> = draudio::scan::rest_of_releases(kept_tags, &settings.discs_apart())
        .into_iter()
        .filter(|path| !cut.iter().any(|folder| path.starts_with(folder)))
        .collect();
    if rest.is_empty() {
        return rest;
    }
    let mut folders: Vec<&Path> = rest.iter().filter_map(|path| path.parent()).collect();
    folders.sort();
    folders.dedup();
    say!(
        "{} with the rest of its release, since album gain covers every disc: {}, in",
        if dry_run {
            "Each would be scanned"
        } else {
            "Each is scanned"
        },
        counted(rest.len(), "more file", "more files")
    );
    for folder in folders {
        say!("    {}", shown(folder));
    }
    rest
}

/// `draudio undo` of a CUE Medic run, or of an undo of one.
pub(crate) fn undo(
    dir: &Path,
    past: &Past,
    dry_run: bool,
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
    say!(
        "Undoing {}, a run of CUE Medic, from {}",
        past.name(),
        past.started
    );
    let options = Options {
        tools: medic::pcm::Tools {
            flac: settings.flac_command.clone(),
            ffmpeg: settings.ffmpeg_command.clone(),
        },
        threads: 1,
        settings: settings.cue_medic.clone(),
        hard_links: settings.hard_links,
        sources: medic::toc_source::Sources::none(),
    };
    let journal = if dry_run {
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
    let record = if dry_run {
        None
    } else {
        let created = Basis::for_medic("", &settings)
            .and_then(|basis| RunRecord::create_undo(dir, &basis, past));
        match created {
            Ok(record) => Some(record),
            Err(error) => {
                complain!("draudio: can't start a record in {}: {error}", shown(dir));
                return ExitCode::FAILURE;
            }
        }
    };
    catch_interrupts();
    let mut totals = Totals::default();
    // A swap the run never said the end of was made if its new files are there: a crash after
    // its last move, which recovery finished.
    let made = |swap: &&record::PastSwap| swap.done || (!swap.ended && medic::was_made(swap));
    for swap in past.swaps.iter().filter(made) {
        if STOP.load(Ordering::Relaxed) {
            break;
        }
        let writing = match (&journal, &record) {
            (Some(journal), Some(record)) => Some(Writing { journal, record }),
            _ => None,
        };
        let report = medic::undo(swap, &past.name(), &options, writing);
        if let (Ending::Left(why), Some(record)) = (&report.ending, &record) {
            let _ = record.cut(&swap.album, CutOutcome::Left, Some(why));
        }
        print_report(&report, verbose, true);
        totals.add(&report, true);
    }
    if dry_run {
        say!(
            "{} would be put back",
            counted(totals.proved, "album", "albums")
        );
    } else {
        say!("{} put back", counted(totals.done, "album", "albums"));
    }
    if totals.left > 0 {
        say!(
            "{} left as the run left it. Once what's in the way is sorted, `draudio undo {}` tries \
             again",
            counted(totals.left, "album", "albums"),
            past.name()
        );
    }
    if totals.no_report > 0 {
        say!(
            "{} couldn't be written",
            counted(totals.no_report, "heal report", "heal reports")
        );
    }
    if let Some(record) = &record {
        say!("Record of this undo: {}", shown(record.path()));
    }
    if totals.failed > 0 || totals.left > 0 || totals.no_report > 0 {
        ExitCode::FAILURE
    } else if STOP.load(Ordering::Relaxed) {
        ExitCode::from(130)
    } else {
        ExitCode::SUCCESS
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn threads_are_what_the_workers_leave() {
        assert!(threads_each(1) >= 1);
        assert_eq!(threads_each(usize::MAX), 1);
    }

    #[test]
    fn times_in_cd_frames() {
        assert_eq!(time(17_530 * 588, 44_100), "3:53.55");
        assert_eq!(time(0, 44_100), "0:00.00");
        assert_eq!(time(22_050, 22_050), "0:01.00");
        assert_eq!(time(64_000, 32_000), "2.000 s");
    }
}
