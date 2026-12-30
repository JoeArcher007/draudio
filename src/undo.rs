//! Putting back what a run changed, from its record (`docs/SPEC.md` §6). The record holds every
//! changed tag's old value, saved before the file was touched, so undoing a run writes those back
//! through the same writers and the same proof as any other write. An undo keeps a record of its
//! own, so it can be undone in turn.
//!
//! A file is only put back if it still holds what the run wrote. If anything has changed it since,
//! like Picard or a later run, putting the old values back would undo that too, so it's left alone.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::health::{self, Decoders};
use crate::journal::Journal;
use crate::medic::heal_report::{self, FileChanges};
use crate::record::{Ending, Outcome, Past, PastAlbum, PastChange, PastFile, RunRecord};
use crate::scan::{self, Left, Links, WrittenHere};
use crate::settings::{HardLinks, Settings};
use crate::tags::{self, Change, Stored};
use crate::values::{RG_TAGS, Wanted};

/// What became of one file, or would on a dry run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Undone {
    /// Its old values went back, with these changes.
    PutBack(Vec<Change>),
    /// It already holds them: the run never wrote it, or it's been put back already.
    AsBefore,
    /// Something has changed its tags since the run, so it's left as it is.
    ChangedSince,
    Gone,
    /// Left as the run left it, for this reason, in these words: a file in its album is
    /// read-only, or has other names (hard links) and `hard_links` leaves those alone.
    Left(Left, String),
    Failed(String),
}

pub struct FileUndo {
    pub path: PathBuf,
    pub undone: Undone,
    /// Changes the run made that a record can't reverse, like an upgrade to ID3v2.4.
    pub kept: Vec<String>,
    /// True if a tag held more than one value before the run, so only its first came back.
    pub first_only: bool,
    /// True if it was written, and came out as healthy as it went in.
    pub proved: bool,
    /// True if a write failed that test, which leaves the file as it was and stops the undo.
    pub unproved: bool,
    /// Its names as it was written, or as it stood if it wasn't, if it had more than one.
    pub links: Option<Links>,
}

pub struct AlbumUndo {
    pub label: String,
    pub files: Vec<FileUndo>,
    /// Why the undo's own record couldn't be added to, which stops it.
    pub unrecorded: Option<String>,
    /// The heal reports what was put back went into, in folders CUE Medic healed, or why one
    /// couldn't be added to.
    pub heal_reports: Vec<Result<PathBuf, String>>,
}

/// The newest run that wrote anything, or that CUE Medic cut albums in, and hasn't been undone. An undo is never picked, so running
/// `undo` twice doesn't put a run back on: name the undo's record for that. An undo that left files
/// alone, for a read-only file or `hard_links`, hasn't finished, so its run is picked again, to be
/// undone once the file or the setting allows.
pub fn newest_to_undo(runs: &[Past]) -> Option<&Past> {
    let undone = |past: &Past| {
        let name = past.name();
        runs.iter()
            .any(|run| run.undoes.as_deref() == Some(name.as_str()) && run.left == 0)
    };
    runs.iter().rev().find(|past| {
        past.undoes.is_none()
            && (past.albums.iter().any(|album| !album.files.is_empty())
                || past.swaps.iter().any(|swap| swap.done || !swap.ended))
            && !undone(past)
    })
}

/// What a file holds for `name`, the way a record writes it.
fn held(stored: &[Stored], name: &str) -> Option<String> {
    let values: Vec<&str> = stored
        .iter()
        .filter(|tag| tag.key.eq_ignore_ascii_case(name))
        .map(|tag| tag.value.as_str())
        .collect();
    (!values.is_empty()).then(|| values.join("; "))
}

/// A file ready to be put back.
struct Planned {
    want: Wanted,
    /// How the file was when it was read, so that one changed before it's written is left alone.
    stamp: Option<scan::Stamp>,
    restores: Vec<Change>,
    kept: Vec<String>,
    first_only: bool,
}

fn plan(file: &PastFile) -> Result<Planned, Undone> {
    if fs::symlink_metadata(&file.path).is_err() {
        return Err(Undone::Gone);
    }
    let stamp = scan::stamp_of(&file.path);
    let info = tags::read(&file.path).map_err(|error| Undone::Failed(error.to_string()))?;
    let mut values: Vec<(&'static str, &PastChange)> = Vec::new();
    let mut kept = Vec::new();
    for change in &file.changes {
        match RG_TAGS.iter().find(|&&name| name == change.tag) {
            Some(&name) => values.push((name, change)),
            None => kept.push(change.tag.clone()),
        }
    }
    let now: Vec<Option<String>> = values
        .iter()
        .map(|(name, _)| held(&info.stored, name))
        .collect();
    let holds = |pick: fn(&PastChange) -> &Option<String>| {
        values
            .iter()
            .zip(&now)
            .all(|((_, change), now)| pick(change) == now)
    };
    if !holds(|change| &change.new) {
        return Err(if holds(|change| &change.old) {
            Undone::AsBefore
        } else {
            Undone::ChangedSince
        });
    }

    let mut first_only = false;
    let want = Wanted::from_fn(|name| match values.iter().find(|(n, _)| *n == name) {
        Some((_, change)) => change.old.as_ref().map(|old| {
            // Values a tag held more than once are kept in the record joined by "; ".
            let mut entries = old.split("; ");
            let first = entries.next().unwrap_or_default().to_string();
            first_only |= entries.any(|entry| entry != first);
            first
        }),
        None => info
            .stored
            .iter()
            .find(|tag| tag.key.eq_ignore_ascii_case(name))
            .map(|tag| tag.value.clone()),
    });
    let restores = tags::diff(&info.stored, &want, info.is_opus);
    // Only what the run changed goes back. Anything else that would change has been touched since.
    if restores
        .iter()
        .any(|change| !values.iter().any(|(name, _)| *name == change.name))
    {
        return Err(Undone::ChangedSince);
    }
    Ok(Planned {
        want,
        stamp,
        restores,
        kept,
        first_only,
    })
}

/// A real undo writes through `journal`, after saving what it replaces in `record`.
pub struct Writing<'a> {
    pub journal: &'a Journal,
    pub record: &'a RunRecord,
    /// The name of the record of the run being undone, as heal reports give it.
    pub undoes: &'a str,
}

/// Puts back one album's files, or says what would be put back if `writing` is None. Every file's
/// values are on record before any is written, as in a scan.
pub fn undo_album(
    album: &PastAlbum,
    settings: &Settings,
    decoders: &Decoders,
    writing: Option<&Writing>,
    stop: &AtomicBool,
) -> AlbumUndo {
    let mut plans: Vec<_> = album.files.iter().map(plan).collect();
    let label = Path::new(&album.label);
    let restores =
        |plan: &Result<Planned, Undone>| plan.as_ref().is_ok_and(|p| !p.restores.is_empty());
    let name = |path: &Path| crate::text::shown(Path::new(path.file_name().unwrap_or_default()));
    // As in a scan, an album with a file that's read-only, or has other names when `hard_links`
    // says to leave them, is left whole, rather than have all but that file put back.
    let find = |test: &dyn Fn(&Path) -> bool| {
        let mut files = album.files.iter().zip(&plans);
        files
            .find(|(file, plan)| restores(plan) && test(&file.path))
            .map(|(file, _)| name(&file.path))
    };
    let left = if let Some(locked) = find(&|path| scan::read_only(path)) {
        Some((Left::ReadOnly, format!("{locked} is read-only")))
    } else if settings.hard_links == HardLinks::Leave
        && let Some(linked) = find(&|path| scan::links_of(path).is_some())
    {
        let reason = format!(
            "{linked} has other names (hard links), and hard_links leaves their albums alone"
        );
        Some((Left::Links, reason))
    } else {
        None
    };
    if let Some((why, reason)) = left {
        for plan in &mut plans {
            if restores(plan) {
                *plan = Err(Undone::Left(why, reason.clone()));
            }
        }
    }
    if let Some(writing) = writing {
        let planned = album.files.iter().zip(&plans).filter_map(|(file, plan)| {
            let plan = plan
                .as_ref()
                .ok()
                .filter(|plan| !plan.restores.is_empty())?;
            Some((file.path.as_path(), plan.restores.as_slice()))
        });
        if let Err(error) = writing.record.writing(label, planned) {
            stop.store(true, Ordering::Relaxed);
            return AlbumUndo {
                label: album.label.clone(),
                files: Vec::new(),
                unrecorded: Some(format!("the undo's record can't be added to: {error}")),
                heal_reports: Vec::new(),
            };
        }
    }

    let mut files = Vec::new();
    let mut here = WrittenHere::default();
    for (file, plan) in album.files.iter().zip(plans) {
        let mut done = FileUndo {
            path: file.path.clone(),
            undone: Undone::AsBefore,
            kept: Vec::new(),
            first_only: false,
            proved: false,
            unproved: false,
            links: scan::links_of(&file.path),
        };
        match plan {
            Err(undone) => done.undone = undone,
            Ok(plan) if plan.restores.is_empty() => {}
            Ok(plan) => {
                done.kept = plan.kept;
                done.first_only = plan.first_only;
                done.undone = match writing {
                    None => Undone::PutBack(plan.restores),
                    // Put back already, through its other name in this album.
                    Some(_) if here.has(&file.path) => Undone::PutBack(plan.restores),
                    Some(writing) => {
                        let before = if settings.check_health && settings.prove_writes {
                            health::check(&file.path, decoders)
                        } else {
                            Ok(None)
                        };
                        match before {
                            Err(error) => {
                                Undone::Failed(format!("its audio can't be checked: {error}"))
                            }
                            Ok(before) => {
                                let written = scan::write_file(
                                    &file.path,
                                    &plan.want,
                                    before,
                                    plan.stamp,
                                    settings,
                                    decoders,
                                    writing.journal,
                                );
                                done.proved = written.proved;
                                done.unproved = written.undone;
                                done.links = written.links;
                                if written.error.is_none() {
                                    here.add(&file.path, written.links);
                                }
                                if written.stops {
                                    stop.store(true, Ordering::Relaxed);
                                }
                                match written.error {
                                    Some(error) => Undone::Failed(error),
                                    None => Undone::PutBack(written.changes),
                                }
                            }
                        }
                    }
                };
            }
        }
        files.push(done);
    }

    let mut unrecorded = None;
    if let Some(writing) = writing {
        let endings = files.iter().map(|file| {
            let (outcome, error) = match &file.undone {
                Undone::PutBack(_) => (Outcome::Written, None),
                Undone::AsBefore => (Outcome::Unchanged, None),
                Undone::ChangedSince => (
                    Outcome::Failed,
                    Some("changed since that run, so it's left as it is"),
                ),
                Undone::Gone => (Outcome::Failed, Some("not there any more")),
                Undone::Left(..) => (Outcome::Skipped, None),
                Undone::Failed(error) => (Outcome::Failed, Some(error.as_str())),
            };
            let left = match &file.undone {
                Undone::Left(why, _) => Some(*why),
                _ => None,
            };
            Ending {
                path: &file.path,
                outcome,
                error,
                damaged: None,
                links: file.links,
                left,
            }
        });
        if let Err(error) = writing.record.finished(label, endings) {
            stop.store(true, Ordering::Relaxed);
            unrecorded = Some(format!("the undo's record can't be added to: {error}"));
        }
    }
    let heal_reports = match writing {
        Some(writing) if unrecorded.is_none() => add_to_heal_reports(&files, writing),
        _ => Vec::new(),
    };
    AlbumUndo {
        label: album.label.clone(),
        files,
        unrecorded,
        heal_reports,
    }
}

/// Adds what was put back to the heal report of each folder that has one, as a scan adds what it
/// wrote (`docs/SPEC.md` §10).
fn add_to_heal_reports(files: &[FileUndo], writing: &Writing) -> Vec<Result<PathBuf, String>> {
    let mut folders: Vec<&Path> = files.iter().filter_map(|file| file.path.parent()).collect();
    folders.sort();
    folders.dedup();
    let mut added = Vec::new();
    for folder in folders {
        if !heal_report::is_in(folder) {
            continue;
        }
        let changed: Vec<FileChanges> = files
            .iter()
            .filter(|file| file.path.parent() == Some(folder))
            .filter_map(|file| match &file.undone {
                Undone::PutBack(changes) => Some(FileChanges {
                    path: &file.path,
                    changes: changes
                        .iter()
                        .map(|change| (change.name, change.old.as_deref(), change.new.as_deref()))
                        .collect(),
                }),
                _ => None,
            })
            .collect();
        if changed.is_empty() {
            continue;
        }
        let entry = heal_report::scan_undone(&changed, writing.undoes, writing.record.path());
        added.push(heal_report::add(writing.journal, folder, &entry));
    }
    added
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored(pairs: &[(&str, &str)]) -> Vec<Stored> {
        pairs
            .iter()
            .map(|(key, value)| Stored {
                key: key.to_string(),
                value: value.to_string(),
            })
            .collect()
    }

    fn past(name: &str, undoes: Option<&str>, files: usize) -> Past {
        Past {
            path: PathBuf::from(format!("/runs/{name}")),
            started: String::new(),
            paths: Vec::new(),
            undoes: undoes.map(str::to_string),
            albums: vec![PastAlbum {
                label: "album".to_string(),
                files: (0..files)
                    .map(|n| PastFile {
                        path: PathBuf::from(format!("/m/{n}.flac")),
                        changes: Vec::new(),
                    })
                    .collect(),
            }],
            written: files,
            left: 0,
            swaps: Vec::new(),
        }
    }

    #[test]
    fn held_joins_what_a_tag_holds_the_way_a_record_does() {
        let tags = stored(&[
            ("REPLAYGAIN_TRACK_GAIN", "-1.00 dB"),
            ("replaygain_track_gain", "-2.00 dB"),
        ]);
        assert_eq!(
            held(&tags, "replaygain_track_gain").as_deref(),
            Some("-1.00 dB; -2.00 dB")
        );
        assert_eq!(held(&tags, "replaygain_album_gain"), None);
    }

    #[test]
    fn a_run_whose_undo_left_files_alone_is_picked_again() {
        let left = Past {
            left: 1,
            ..past("3.jsonl", Some("2.jsonl"), 1)
        };
        let runs = [past("1.jsonl", None, 3), past("2.jsonl", None, 2), left];
        assert_eq!(
            newest_to_undo(&runs).map(Past::name).as_deref(),
            Some("2.jsonl"),
            "not 1.jsonl, which the user didn't ask to undo"
        );
        let [one, two, left] = runs;
        let runs = [one, two, left, past("4.jsonl", Some("2.jsonl"), 1)];
        assert_eq!(
            newest_to_undo(&runs).map(Past::name).as_deref(),
            Some("1.jsonl")
        );
    }

    #[test]
    fn the_newest_run_not_yet_undone_is_picked() {
        let runs = [
            past("1.jsonl", None, 3),
            past("2.jsonl", None, 2),
            past("3.jsonl", Some("2.jsonl"), 2),
        ];
        assert_eq!(
            newest_to_undo(&runs).map(Past::name).as_deref(),
            Some("1.jsonl")
        );
        let runs = [past("1.jsonl", None, 3), past("2.jsonl", None, 0)];
        assert_eq!(
            newest_to_undo(&runs).map(Past::name).as_deref(),
            Some("1.jsonl")
        );
        let runs = [
            past("1.jsonl", None, 1),
            past("2.jsonl", Some("1.jsonl"), 1),
        ];
        assert!(newest_to_undo(&runs).is_none());
    }
}
