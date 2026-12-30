//! The runs on record, for undoing one from the TUI as `draudio undo` does (`docs/SPEC.md` §6, §7).
//! Each run is described in `undo --list`'s words, and only what the list shows is kept: a run's
//! record is read again, in full, when it's undone.

use std::io;
use std::path::{Path, PathBuf};

use draudio::record;
use draudio::undo;
use ratatui::crossterm::event::{KeyCode, KeyEvent};

use crate::{undone_by, what_run_did};

/// A run as the list shows it.
#[derive(Debug, Clone)]
pub struct Run {
    pub path: PathBuf,
    pub name: String,
    pub started: String,
    /// What it did, in `undo --list`'s words.
    pub what: String,
    /// The undos of it.
    pub undone_by: Vec<String>,
    /// The run it undid, if it's an undo.
    pub undoes: Option<String>,
    /// Files with changes on record, and the albums they're in.
    pub files: usize,
    pub albums: usize,
    /// A run of CUE Medic, which `draudio undo` takes back.
    pub medic: bool,
}

pub enum Outcome {
    Stay,
    Close,
    /// Undo this run, after asking.
    Undo(Run),
}

pub struct RunsScreen {
    pub dir: PathBuf,
    /// Newest first.
    pub runs: Vec<Run>,
    pub cursor: usize,
    /// Why the run chosen can't be undone, if it can't.
    pub message: Option<String>,
}

impl RunsScreen {
    /// Every run on record in `dir`, newest first, with the cursor on the one `draudio undo`
    /// would undo with no run named.
    pub fn load(dir: &Path) -> io::Result<RunsScreen> {
        let pasts = match record::runs(dir) {
            Ok(pasts) => pasts,
            // No runs yet: the folder is made by the first.
            Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(error) => return Err(error),
        };
        let newest = undo::newest_to_undo(&pasts).map(|past| past.path.clone());
        let runs: Vec<Run> = pasts
            .iter()
            .rev()
            .map(|past| Run {
                path: past.path.clone(),
                name: past.name(),
                started: past.started.clone(),
                what: what_run_did(past),
                undone_by: undone_by(past, &pasts),
                undoes: past.undoes.clone(),
                files: past.albums.iter().map(|album| album.files.len()).sum(),
                albums: past.albums.iter().filter(|a| !a.files.is_empty()).count(),
                medic: !past.swaps.is_empty(),
            })
            .collect();
        let cursor = newest
            .and_then(|newest| runs.iter().position(|run| run.path == newest))
            .unwrap_or(0);
        Ok(RunsScreen {
            dir: dir.to_path_buf(),
            runs,
            cursor,
            message: None,
        })
    }

    pub fn current(&self) -> Option<&Run> {
        self.runs.get(self.cursor)
    }

    pub fn step(&mut self, by: isize) {
        let last = self.runs.len().saturating_sub(1) as isize;
        self.cursor = (self.cursor as isize + by).clamp(0, last) as usize;
        self.message = None;
    }

    pub fn key(&mut self, key: KeyEvent) -> Outcome {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'u') => return Outcome::Close,
            KeyCode::Up | KeyCode::Char('k') => self.step(-1),
            KeyCode::Down | KeyCode::Char('j') => self.step(1),
            KeyCode::PageUp => self.step(-10),
            KeyCode::PageDown => self.step(10),
            KeyCode::Home | KeyCode::Char('g') => self.step(isize::MIN / 2),
            KeyCode::End | KeyCode::Char('G') => self.step(isize::MAX / 2),
            KeyCode::Enter => {
                if let Some(run) = self.current() {
                    return Outcome::Undo(run.clone());
                }
            }
            _ => {}
        }
        Outcome::Stay
    }
}
