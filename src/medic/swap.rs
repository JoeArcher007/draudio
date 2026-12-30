//! Old audio out and new audio in, as one journal entry (`docs/SPEC.md` §10): every rename in
//! order, then any deletions. A crash before the last rename puts everything back, and one after
//! it finishes the deletions, so an album is never part old and part new, and its audio is always
//! somewhere. The entry is marked once every rename is made, before anything is deleted, since a
//! deleted file leaves nothing to tell its move was made. A file that can't be reached keeps the
//! entry for next time: nothing is put back, or finished, on a guess.

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::journal::{Journal, Recovery};
use crate::record::RecordedPath;

/// A trash entry written just before a move, or taken away just after it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Info {
    pub path: RecordedPath,
    pub text: String,
    /// True if the move writes it, false if it takes it away: a file coming back out of the trash.
    pub written: bool,
}

/// How a move is put back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Back {
    /// Renamed back where it was.
    Rename,
    /// Deleted: a new track, which can be made again.
    Delete,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Move {
    pub from: RecordedPath,
    pub to: RecordedPath,
    /// The file being moved, so that recovery never moves another.
    pub dev: u64,
    pub ino: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<Info>,
    /// A folder made for it, taken away again if it's put back and the folder is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<RecordedPath>,
    pub back: Back,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Swap {
    pub moves: Vec<Move>,
    /// Files to delete once every move is made: old audio renamed beside itself to wait for it.
    pub deletes: Vec<RecordedPath>,
    /// True once every move is made, which is written before the first deletion: from then on a
    /// crash finishes the swap.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub made: bool,
}

impl Swap {
    /// Adds the move of the file now at `from`.
    pub fn add(
        &mut self,
        from: &Path,
        to: &Path,
        info: Option<Info>,
        folder: Option<&Path>,
        back: Back,
    ) -> io::Result<()> {
        let metadata = fs::symlink_metadata(from)?;
        self.moves.push(Move {
            from: from.into(),
            to: to.into(),
            dev: metadata.dev(),
            ino: metadata.ino(),
            info,
            folder: folder.map(Into::into),
            back,
        });
        Ok(())
    }
}

fn c_path(path: &Path) -> io::Result<CString> {
    CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a path with a NUL in it"))
}

/// Renames `from` to `to`, unless something is at `to` already, which is never written over.
pub fn rename_new(from: &Path, to: &Path) -> io::Result<()> {
    let (source, target) = (c_path(from)?, c_path(to)?);
    // The system call itself, not libc's wrapper: musl before 1.2.6, which static builds carry,
    // has no `renameat2`, and the wrapper is only this call anyway.
    // SAFETY: both are NUL-terminated paths that live past the call.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        // A filesystem that can't refuse for itself: asked first, under the holds on both.
        Some(libc::EINVAL | libc::ENOSYS) => {
            if fs::symlink_metadata(to).is_ok() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "something has its name",
                ));
            }
            fs::rename(from, to)
        }
        _ => Err(error),
    }
}

/// Where a move's file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    /// At `to`, and not at `from`, which may hold another file now: a healed track takes the name
    /// of the old track it replaces.
    Made,
    /// At `from`, or, for a new track, at neither: a copy not yet moved is its own entry's, which
    /// recovery takes away first.
    NotMade,
    /// At neither, or a name couldn't be asked about: a share that can't be reached, most likely.
    Unknown,
}

/// True if the folder `path` is in can be reached.
fn folder_there(path: &Path) -> bool {
    path.parent()
        .is_some_and(|folder| fs::metadata(folder).is_ok_and(|metadata| metadata.is_dir()))
}

fn state(step: &Move) -> State {
    let holds = |path: &Path| match fs::symlink_metadata(path) {
        Ok(metadata) => Some(metadata.dev() == step.dev && metadata.ino() == step.ino),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Some(false),
        Err(_) => None,
    };
    let (Some(at_to), Some(at_from)) = (holds(&step.to.0), holds(&step.from.0)) else {
        return State::Unknown;
    };
    // A folder made for the move is only there if the move began.
    let to_folder_there = match &step.folder {
        Some(folder) => folder_there(&folder.0),
        None => folder_there(&step.to.0),
    };
    if !folder_there(&step.from.0) || !to_folder_there {
        return State::Unknown;
    }
    match (at_to, at_from) {
        (true, false) => State::Made,
        (_, true) => State::NotMade,
        (false, false) if step.back == Back::Delete => State::NotMade,
        (false, false) => State::Unknown,
    }
}

/// Rewrites the entry at `entry` to say every move is made, wholly or not at all.
fn mark_made(entry: &Path, swap: &Swap) -> io::Result<()> {
    let bytes = serde_json::to_vec(&Swap {
        made: true,
        ..swap.clone()
    })
    .map_err(io::Error::other)?;
    // A partial entry is never recovered: a crash before the rename leaves the old one.
    let partial = entry.with_extension("partial");
    let mut file = fs::File::create(&partial)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    fs::rename(&partial, entry)?;
    if let Some(folder) = entry.parent() {
        fs::File::open(folder)?.sync_all()?;
    }
    Ok(())
}

fn write_info(info: &Info) -> io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&info.path.0)?;
    file.write_all(info.text.as_bytes())?;
    file.sync_all()
}

/// Takes away a trash entry, if it's the one this wrote.
fn remove_info(info: &Info) -> io::Result<()> {
    match fs::read(&info.path.0) {
        Ok(text) if text == info.text.as_bytes() => fs::remove_file(&info.path.0),
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn step(step: &Move) -> io::Result<()> {
    if let Some(folder) = &step.folder {
        match fs::create_dir(&folder.0) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
    }
    if let Some(info) = step.info.as_ref().filter(|info| info.written) {
        write_info(info)?;
    }
    if let Err(error) = rename_new(&step.from.0, &step.to.0) {
        if let Some(info) = step.info.as_ref().filter(|info| info.written) {
            let _ = remove_info(info);
        }
        return Err(error);
    }
    if let Some(info) = step.info.as_ref().filter(|info| !info.written) {
        remove_info(info)?;
    }
    Ok(())
}

/// Puts a move back if it was made, and takes away anything it wrote. A move that can't be told
/// made or not is an error, so that its entry is kept for next time.
fn unstep(step: &Move) -> io::Result<()> {
    match state(step) {
        State::Made => match step.back {
            Back::Rename => rename_new(&step.to.0, &step.from.0)?,
            Back::Delete => fs::remove_file(&step.to.0)?,
        },
        State::NotMade => {}
        State::Unknown => {
            return Err(io::Error::other(
                "it can't be found, or its folder can't be reached",
            ));
        }
    }
    match &step.info {
        Some(info) if info.written => remove_info(info)?,
        // Back in the trash, it needs its entry again.
        Some(info) if fs::symlink_metadata(&info.path.0).is_err() && made_back(step) => {
            write_info(info)?;
        }
        _ => {}
    }
    if let Some(folder) = &step.folder {
        let _ = fs::remove_dir(&folder.0);
    }
    Ok(())
}

/// True if a move's file is back at `from`.
fn made_back(step: &Move) -> bool {
    fs::symlink_metadata(&step.from.0)
        .is_ok_and(|metadata| metadata.dev() == step.dev && metadata.ino() == step.ino)
}

fn finish(swap: &Swap) -> Vec<String> {
    let mut problems = Vec::new();
    for gone in &swap.deletes {
        match fs::remove_file(&gone.0) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => problems.push(format!(
                "{} couldn't be deleted: {error}",
                crate::text::shown(&gone.0)
            )),
            _ => {}
        }
    }
    problems
}

/// Makes every move, then the deletions. If a move fails, those made are put back, and nothing
/// has changed. A deletion that fails leaves the swap made, and is said.
pub fn apply(journal: &Journal, swap: &Swap) -> Result<Vec<String>, String> {
    let bytes = serde_json::to_vec(swap).map_err(|error| error.to_string())?;
    let entry = journal
        .add_entry("swap", &bytes)
        .map_err(|error| format!("the journal can't be written: {error}"))?;
    for (index, each) in swap.moves.iter().enumerate() {
        if let Err(error) = step(each) {
            let mut why = format!(
                "{} couldn't be moved to {}: {error}",
                crate::text::shown(&each.from.0),
                crate::text::shown(&each.to.0)
            );
            for done in swap.moves[..index].iter().rev() {
                if let Err(error) = unstep(done) {
                    why.push_str(&format!(
                        ", and {} couldn't be put back: {error}; the journal keeps it for next time",
                        crate::text::shown(&done.from.0)
                    ));
                    return Err(why);
                }
            }
            let _ = fs::remove_file(&entry);
            return Err(why);
        }
    }
    if !swap.deletes.is_empty()
        && let Err(error) = mark_made(&entry, swap)
    {
        // Every move is made, and nothing is deleted yet: recovery finishes it, as it would after
        // a crash here.
        return Ok(vec![format!(
            "the old audio waits beside the new to be deleted, the next time draudio starts, \
             since the journal can't be written: {error}"
        )]);
    }
    let problems = finish(swap);
    if problems.is_empty() {
        let _ = fs::remove_file(&entry);
    }
    Ok(problems)
}

/// Finishes or puts back the swap a crash left at `entry`.
pub fn recover(entry: &Path) -> io::Result<Vec<Recovery>> {
    let bytes = match fs::read(entry) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let swap: Swap = serde_json::from_slice(&bytes).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("damaged journal entry {entry:?}"),
        )
    })?;
    let first = swap
        .moves
        .first()
        .map_or_else(PathBuf::new, |each| each.from.0.clone());
    let pending = Ok(vec![Recovery::Pending(first.clone())]);
    let states: Vec<State> = if swap.made {
        Vec::new()
    } else {
        swap.moves.iter().map(state).collect()
    };
    if states.contains(&State::Unknown) {
        return pending;
    }
    let result = if swap.made || states.iter().all(|&each| each == State::Made) {
        // Deletions wait beside the old audio's folder, which has to be reachable to tell one
        // made from one that can't be.
        if swap.deletes.iter().any(|gone| !folder_there(&gone.0)) {
            return pending;
        }
        if !swap.made && !swap.deletes.is_empty() && mark_made(entry, &swap).is_err() {
            return pending;
        }
        for each in &swap.moves {
            if let Some(info) = each.info.as_ref().filter(|info| !info.written)
                && remove_info(info).is_err()
            {
                return pending;
            }
        }
        if !finish(&swap).is_empty() {
            return pending;
        }
        Recovery::Clean(first)
    } else {
        for each in swap.moves.iter().rev() {
            if unstep(each).is_err() {
                return pending;
            }
        }
        Recovery::Restored(first)
    };
    fs::remove_file(entry)?;
    Ok(vec![result])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("draudio-swap-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn never_writes_over_a_name() {
        let dir = dir("over");
        fs::write(dir.join("a"), b"a").unwrap();
        fs::write(dir.join("b"), b"b").unwrap();
        assert!(rename_new(&dir.join("a"), &dir.join("b")).is_err());
        assert_eq!(fs::read(dir.join("b")).unwrap(), b"b");
        rename_new(&dir.join("a"), &dir.join("c")).unwrap();
        assert_eq!(fs::read(dir.join("c")).unwrap(), b"a");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// An album of an image and its sheet, swapped for two tracks, with the old audio to a trash.
    fn album(dir: &Path) -> Swap {
        let trash = dir.join("trash");
        fs::create_dir_all(trash.join("files")).unwrap();
        fs::create_dir_all(trash.join("info")).unwrap();
        fs::write(dir.join("image.flac"), b"image").unwrap();
        fs::write(dir.join(".new-1"), b"one").unwrap();
        fs::write(dir.join(".new-2"), b"two").unwrap();
        let mut swap = Swap::default();
        swap.add(
            &dir.join("image.flac"),
            &trash.join("files/image.flac"),
            Some(Info {
                path: RecordedPath(trash.join("info/image.flac.trashinfo")),
                text: "[Trash Info]\n".to_string(),
                written: true,
            }),
            None,
            Back::Rename,
        )
        .unwrap();
        for (temp, name) in [(".new-1", "01. One.flac"), (".new-2", "02. Two.flac")] {
            swap.add(&dir.join(temp), &dir.join(name), None, None, Back::Delete)
                .unwrap();
        }
        swap
    }

    #[test]
    fn a_crash_partway_puts_it_all_back() {
        let dir = dir("back");
        let swap = album(&dir);
        // Two of three moves made, then a crash.
        step(&swap.moves[0]).unwrap();
        step(&swap.moves[1]).unwrap();
        let entry = dir.join("x.swap");
        fs::write(&entry, serde_json::to_vec(&swap).unwrap()).unwrap();
        recover(&entry).unwrap();
        assert_eq!(fs::read(dir.join("image.flac")).unwrap(), b"image");
        assert!(!dir.join("trash/info/image.flac.trashinfo").exists());
        assert!(!dir.join("trash/files/image.flac").exists());
        assert!(!dir.join("01. One.flac").exists(), "a new track goes");
        assert!(
            dir.join(".new-2").exists(),
            "the copy not yet moved is its temp entry's"
        );
        assert!(!entry.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_crash_after_the_last_move_finishes_it() {
        let dir = dir("forward");
        let mut swap = album(&dir);
        fs::write(dir.join("cue"), b"sheet").unwrap();
        swap.add(
            &dir.join("cue"),
            &dir.join(".gone"),
            None,
            None,
            Back::Rename,
        )
        .unwrap();
        swap.deletes.push(RecordedPath(dir.join(".gone")));
        for each in &swap.moves {
            step(each).unwrap();
        }
        let entry = dir.join("x.swap");
        fs::write(&entry, serde_json::to_vec(&swap).unwrap()).unwrap();
        recover(&entry).unwrap();
        assert_eq!(fs::read(dir.join("01. One.flac")).unwrap(), b"one");
        assert_eq!(
            fs::read(dir.join("trash/files/image.flac")).unwrap(),
            b"image"
        );
        assert!(dir.join("trash/info/image.flac.trashinfo").exists());
        assert!(!dir.join(".gone").exists());
        assert!(!entry.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A bad split of two tracks healed in place: each old track goes to `.old-N` to be deleted,
    /// and each new one takes its name.
    fn healed(dir: &Path) -> Swap {
        let mut swap = Swap::default();
        for (n, name) in ["01. One.flac", "02. Two.flac"].iter().enumerate() {
            fs::write(dir.join(name), format!("wounded {n}")).unwrap();
            fs::write(dir.join(format!(".new-{n}")), format!("healed {n}")).unwrap();
            let gone = dir.join(format!(".old-{n}"));
            swap.add(&dir.join(name), &gone, None, None, Back::Rename)
                .unwrap();
            swap.deletes.push(RecordedPath(gone));
        }
        for (n, name) in ["01. One.flac", "02. Two.flac"].iter().enumerate() {
            swap.add(
                &dir.join(format!(".new-{n}")),
                &dir.join(name),
                None,
                None,
                Back::Delete,
            )
            .unwrap();
        }
        swap
    }

    fn healed_tracks_are_there(dir: &Path) {
        assert_eq!(fs::read(dir.join("01. One.flac")).unwrap(), b"healed 0");
        assert_eq!(fs::read(dir.join("02. Two.flac")).unwrap(), b"healed 1");
    }

    #[test]
    fn a_heal_crashed_after_its_last_move_is_finished_not_undone() {
        let dir = dir("heal-forward");
        let swap = healed(&dir);
        for each in &swap.moves {
            step(each).unwrap();
        }
        let entry = dir.join("x.swap");
        fs::write(&entry, serde_json::to_vec(&swap).unwrap()).unwrap();
        assert_eq!(
            recover(&entry).unwrap(),
            [Recovery::Clean(dir.join("01. One.flac"))]
        );
        healed_tracks_are_there(&dir);
        assert!(!dir.join(".old-0").exists() && !dir.join(".old-1").exists());
        assert!(!entry.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_crash_between_deletions_finishes_them() {
        let dir = dir("heal-deleting");
        let swap = healed(&dir);
        for each in &swap.moves {
            step(each).unwrap();
        }
        let entry = dir.join("x.swap");
        fs::write(&entry, serde_json::to_vec(&swap).unwrap()).unwrap();
        mark_made(&entry, &swap).unwrap();
        // The first old track is deleted, then a crash.
        fs::remove_file(dir.join(".old-0")).unwrap();
        recover(&entry).unwrap();
        healed_tracks_are_there(&dir);
        assert!(!dir.join(".old-1").exists());
        assert!(!entry.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_deletion_that_fails_keeps_the_new_tracks() {
        let dir = dir("heal-undeletable");
        let swap = healed(&dir);
        for each in &swap.moves {
            step(each).unwrap();
        }
        let entry = dir.join("x.swap");
        fs::write(&entry, serde_json::to_vec(&swap).unwrap()).unwrap();
        mark_made(&entry, &swap).unwrap();
        fs::remove_file(dir.join(".old-0")).unwrap();
        // What's left to delete can't be: a folder in its place.
        fs::remove_file(dir.join(".old-1")).unwrap();
        fs::create_dir(dir.join(".old-1")).unwrap();
        assert_eq!(
            recover(&entry).unwrap(),
            [Recovery::Pending(dir.join("01. One.flac"))]
        );
        healed_tracks_are_there(&dir);
        assert!(entry.exists(), "kept for next time");
        fs::remove_dir(dir.join(".old-1")).unwrap();
        recover(&entry).unwrap();
        healed_tracks_are_there(&dir);
        assert!(!entry.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_heal_crashed_partway_is_put_back() {
        let dir = dir("heal-back");
        let swap = healed(&dir);
        for each in &swap.moves[..3] {
            step(each).unwrap();
        }
        let entry = dir.join("x.swap");
        fs::write(&entry, serde_json::to_vec(&swap).unwrap()).unwrap();
        // The copy not yet moved is its own entry's, which recovery takes away first.
        fs::remove_file(dir.join(".new-1")).unwrap();
        recover(&entry).unwrap();
        assert_eq!(fs::read(dir.join("01. One.flac")).unwrap(), b"wounded 0");
        assert_eq!(fs::read(dir.join("02. Two.flac")).unwrap(), b"wounded 1");
        assert!(!dir.join(".new-0").exists());
        assert!(!entry.exists());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn files_out_of_reach_keep_their_entry() {
        let dir = dir("unreachable");
        let swap = healed(&dir);
        for each in &swap.moves[..3] {
            step(each).unwrap();
        }
        let entry = dir.join("x.swap");
        fs::write(&entry, serde_json::to_vec(&swap).unwrap()).unwrap();
        // The album's folder can't be reached, as a share that's down can't.
        let away = dir.with_file_name(format!("{}-away", dir.file_name().unwrap().display()));
        let _ = fs::remove_dir_all(&away);
        fs::create_dir(&away).unwrap();
        fs::rename(&entry, away.join("x.swap")).unwrap();
        let entry = away.join("x.swap");
        let hidden = dir.with_extension("hidden");
        fs::rename(&dir, &hidden).unwrap();
        assert_eq!(
            recover(&entry).unwrap(),
            [Recovery::Pending(dir.join("01. One.flac"))]
        );
        assert!(entry.exists(), "kept for when it can be reached");
        fs::rename(&hidden, &dir).unwrap();
        assert_eq!(fs::read(dir.join("01. One.flac")).unwrap(), b"healed 0");
        recover(&entry).unwrap();
        assert_eq!(fs::read(dir.join("01. One.flac")).unwrap(), b"wounded 0");
        assert_eq!(fs::read(dir.join("02. Two.flac")).unwrap(), b"wounded 1");
        fs::remove_dir_all(&dir).unwrap();
        fs::remove_dir_all(&away).unwrap();
    }

    #[test]
    fn out_of_the_trash_and_back_again() {
        let dir = dir("untrash");
        let trash = dir.join("trash");
        fs::create_dir_all(trash.join("files")).unwrap();
        fs::create_dir_all(trash.join("info")).unwrap();
        fs::write(trash.join("files/image.flac"), b"image").unwrap();
        fs::write(trash.join("info/image.flac.trashinfo"), b"[Trash Info]\n").unwrap();
        let mut swap = Swap::default();
        swap.add(
            &trash.join("files/image.flac"),
            &dir.join("image.flac"),
            Some(Info {
                path: RecordedPath(trash.join("info/image.flac.trashinfo")),
                text: "[Trash Info]\n".to_string(),
                written: false,
            }),
            None,
            Back::Rename,
        )
        .unwrap();
        step(&swap.moves[0]).unwrap();
        assert!(!trash.join("info/image.flac.trashinfo").exists());
        unstep(&swap.moves[0]).unwrap();
        assert!(trash.join("files/image.flac").exists());
        assert!(trash.join("info/image.flac.trashinfo").exists());
        fs::remove_dir_all(&dir).unwrap();
    }
}
