//! Undo log for in-place edits. An edit can die halfway, especially on a network mount, so the
//! original bytes are kept on local disk until the new ones are safely in place. Anything left
//! here after a crash is put back by `recover`.
//!
//! More than one draudio can run at once, say a scan overnight and the TUI, so each journal has an
//! owner, named at the start of its entries, and keeps `<owner>.live` locked while it's open.
//! `recover` only touches the entries of owners that are gone: a lock nobody holds means a crash.
//! And `hold` keeps two of them from writing one file at once.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::xdg;

const MAGIC: &[u8; 8] = b"RGUNDO3\n";
/// An entry naming a new file being built beside the one it'll replace.
const TEMP_MAGIC: &[u8; 8] = b"RGTEMP1\n";
/// Every new file built beside another starts with this, and nothing else is ever removed by
/// recovery.
pub const TEMP_PREFIX: &str = ".draudio-";

static NEXT_ENTRY: AtomicU64 = AtomicU64::new(0);
/// Tells apart journals opened by one process, which tests do.
static NEXT_JOURNAL: AtomicU64 = AtomicU64::new(0);

/// What `recover` did with an entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Recovery {
    /// The edit had finished, or never started.
    Clean(PathBuf),
    /// The edit died halfway and the original bytes are back.
    Restored(PathBuf),
    /// The file can't be reached right now. The entry is kept for next time.
    Pending(PathBuf),
    /// A new file that a crash left half built beside the one it was for, now removed.
    Removed(PathBuf),
}

/// What a file has to pass before an edit to it counts, given where its new contents are. The
/// error says what's wrong with them.
pub type Guard = Arc<dyn Fn(&Path) -> Result<(), String> + Send + Sync>;

pub struct Journal {
    dir: PathBuf,
    /// The start of every entry's name: the process, when it opened this, and which journal of
    /// the process's this is, so that no two are ever the same.
    owner: String,
    /// `<owner>.live`, locked for as long as this is open. Removed on the way out.
    _live: File,
    guards: Mutex<HashMap<PathBuf, Guard>>,
    /// Finished edits to guarded files, kept until they've been proved or undone.
    held: Mutex<HashMap<PathBuf, PathBuf>>,
    /// New files being built beside others, and the entries that name them.
    temps: Mutex<HashMap<PathBuf, PathBuf>>,
}

/// Keeps every other draudio from writing a file, until it's dropped.
pub struct Hold {
    /// Locked, and unlocked as it closes, after `name` has gone.
    _file: File,
    name: PathBuf,
}

impl Drop for Hold {
    fn drop(&mut self) {
        // Removed while still locked, so that anyone waiting finds it gone and starts again.
        let _ = fs::remove_file(&self.name);
    }
}

impl Drop for Journal {
    fn drop(&mut self) {
        // Removed while still locked. An edit still held stays on record, for `recover`.
        let _ = fs::remove_file(self.dir.join(format!("{}.live", self.owner)));
    }
}

/// Opens and locks the lock file at `name`, waiting if `wait`, and makes sure it's still the one
/// there: whoever held it may have removed it before letting go. None if it's held and `wait` is
/// off, or if there's none and `create` is off.
fn lock_at(name: &Path, create: bool, wait: bool) -> io::Result<Option<File>> {
    loop {
        let opened = OpenOptions::new()
            .read(true)
            .write(create)
            .create(create)
            .truncate(false)
            .open(name);
        let file = match opened {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound && !create => return Ok(None),
            Err(error) => return Err(error),
        };
        if wait {
            file.lock()?;
        } else {
            match file.try_lock() {
                Ok(()) => {}
                Err(TryLockError::WouldBlock) => return Ok(None),
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        let held = file.metadata()?;
        match fs::metadata(name) {
            Ok(now) if now.dev() == held.dev() && now.ino() == held.ino() => return Ok(Some(file)),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !create {
                    return Ok(None);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

/// What a hold on `path` is named after: the file it is, by device and inode, or its real path if
/// there's no file there to ask.
fn hold_key(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(metadata) => format!("{:x}-{:x}", metadata.dev(), metadata.ino()),
        Err(_) => {
            let real = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
            format!("{:016x}", fnv(real.as_os_str().as_bytes()))
        }
    }
}

/// Who an entry belongs to: its name up to the last `-`.
fn owner_of(stem: &str) -> &str {
    stem.rsplit_once('-').map_or(stem, |(owner, _)| owner)
}

/// Swap `old` for `new` at `offset`.
#[derive(Debug, Clone, Copy)]
pub struct Edit<'a> {
    pub offset: u64,
    pub old: &'a [u8],
    pub new: &'a [u8],
}

/// ~/.local/state/draudio/journal
pub fn default_dir() -> Option<PathBuf> {
    Some(state_dir()?.join("journal"))
}

/// ~/.local/state/draudio
pub fn state_dir() -> Option<PathBuf> {
    Some(xdg::state_home()?.join(xdg::APP))
}

impl Journal {
    pub fn open(dir: &Path) -> io::Result<Journal> {
        xdg::create_dir(dir)?;
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos());
        let owner = format!(
            "{}.{started}.{}",
            std::process::id(),
            NEXT_JOURNAL.fetch_add(1, Ordering::Relaxed)
        );
        let live = lock_at(&dir.join(format!("{owner}.live")), true, true)?;
        Ok(Journal {
            dir: dir.to_path_buf(),
            owner,
            _live: live.expect("a lock that waits"),
            guards: Mutex::new(HashMap::new()),
            held: Mutex::new(HashMap::new()),
            temps: Mutex::new(HashMap::new()),
        })
    }

    /// Waits until no other draudio is writing `path`, then keeps them all from it until the hold
    /// is dropped. Every write to a file, its proof and anything it takes to put it back happen
    /// under one. A hold is on the file, not the name, so every name for it shares one, a symlink
    /// or a hard link, as does every thread. If another draudio puts a new file in the name's place
    /// meanwhile, the hold moves to that one.
    pub fn hold(&self, path: &Path) -> io::Result<Hold> {
        loop {
            let key = hold_key(path);
            let name = self.dir.join(format!("{key}.hold"));
            let file = lock_at(&name, true, true)?.expect("a lock that waits");
            let hold = Hold { _file: file, name };
            if hold_key(path) == key {
                return Ok(hold);
            }
        }
    }

    /// A name for a new file to be built beside `path`, which takes its place or is removed. It's
    /// on record first, so that if this process dies before then, the next `recover` removes it.
    pub fn temp_beside(&self, path: &Path) -> io::Result<PathBuf> {
        let number = NEXT_ENTRY.fetch_add(1, Ordering::Relaxed);
        let stem = format!("{}-{number}", self.owner);
        // Not built from the file's name, which may already be as long as the disk allows.
        let temp = path.with_file_name(format!("{TEMP_PREFIX}{stem}"));
        let raw = temp.as_os_str().as_bytes();
        let mut bytes = TEMP_MAGIC.to_vec();
        bytes.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        bytes.extend_from_slice(raw);
        let entry = self.write_entry(&stem, "temp", &bytes)?;
        self.temps.lock().unwrap().insert(temp.clone(), entry);
        Ok(temp)
    }

    /// A name beside `path` for a file that's on record in some other entry, like old audio
    /// waiting to be deleted by a swap. Nothing is written.
    pub(crate) fn name_beside(&self, path: &Path) -> PathBuf {
        let number = NEXT_ENTRY.fetch_add(1, Ordering::Relaxed);
        path.with_file_name(format!("{TEMP_PREFIX}{}-{number}", self.owner))
    }

    /// Writes an entry of `kind` for `recover` to act on if this process dies before taking it
    /// away. Says where it is.
    pub(crate) fn add_entry(&self, kind: &str, bytes: &[u8]) -> io::Result<PathBuf> {
        let number = NEXT_ENTRY.fetch_add(1, Ordering::Relaxed);
        self.write_entry(&format!("{}-{number}", self.owner), kind, bytes)
    }

    /// The file `temp_beside` named has taken its place or been removed, so its entry goes.
    pub fn temp_gone(&self, temp: &Path) -> io::Result<()> {
        match self.temps.lock().unwrap().remove(temp) {
            Some(entry) => fs::remove_file(entry),
            None => Ok(()),
        }
    }

    /// Makes the next edit to `path` pass `guard`, up to `prove` or `undo`. A whole new file passes
    /// it before taking the old one's place. An edit in place can't be tested until it's done, so
    /// its undo entry stays until `prove` has tested it.
    pub fn guard(&self, path: &Path, guard: Guard) {
        self.guards
            .lock()
            .unwrap()
            .insert(path.to_path_buf(), guard);
    }

    /// Tests `new`, a whole new file that's about to take the place of `path`.
    pub fn check_new(&self, path: &Path, new: &Path) -> Result<(), String> {
        let guard = self.guards.lock().unwrap().get(path).cloned();
        guard.map_or(Ok(()), |guard| guard(new))
    }

    /// Tests the edit being held for `path`, and either finishes it or puts the file back. Returns
    /// what was wrong, if it had to go back.
    pub fn prove(&self, path: &Path) -> io::Result<Option<String>> {
        let guard = self.guards.lock().unwrap().remove(path);
        let Some(entry) = self.held.lock().unwrap().remove(path) else {
            return Ok(None);
        };
        match guard.and_then(|guard| guard(path).err()) {
            Some(problem) => {
                put_back(&entry, path)?;
                Ok(Some(problem))
            }
            None => {
                fs::remove_file(entry)?;
                Ok(None)
            }
        }
    }

    /// Puts `path` back the way it was before the edit being held for it, if there is one.
    pub fn undo(&self, path: &Path) -> io::Result<()> {
        self.guards.lock().unwrap().remove(path);
        match self.held.lock().unwrap().remove(path) {
            Some(entry) => put_back(&entry, path),
            None => Ok(()),
        }
    }

    /// Swap `old` for the same number of bytes of `new` at `offset`.
    pub fn replace(&self, path: &Path, offset: u64, old: &[u8], new: &[u8]) -> io::Result<()> {
        self.replace_all(path, &[Edit { offset, old, new }])
    }

    /// Make several edits to one file as one: a crash leaves all of them undone.
    pub fn replace_all(&self, path: &Path, edits: &[Edit]) -> io::Result<()> {
        for edit in edits {
            assert_eq!(
                edit.old.len(),
                edit.new.len(),
                "an in-place edit can't change the file's size"
            );
        }
        let target = OpenOptions::new().write(true).open(path)?;
        let len = target.metadata()?.len();
        self.apply(path, target, edits, len, len)
    }

    /// As `replace_all`, but the last edit runs to the end of the file and can be any length, so
    /// the file can grow or shrink. A crash puts the old length back too.
    pub fn replace_tail(&self, path: &Path, edits: &[Edit]) -> io::Result<()> {
        let (last, others) = edits.split_last().expect("an edit");
        for edit in others {
            assert_eq!(
                edit.old.len(),
                edit.new.len(),
                "only the last edit can change the file's size"
            );
        }
        let target = OpenOptions::new().write(true).open(path)?;
        let old_len = target.metadata()?.len();
        assert_eq!(
            last.offset + last.old.len() as u64,
            old_len,
            "the last edit has to reach the end of the file"
        );
        let new_len = last.offset + last.new.len() as u64;
        self.apply(path, target, edits, old_len, new_len)
    }

    fn apply(
        &self,
        path: &Path,
        // Opened first: a file we can't write to shouldn't leave an entry behind.
        target: File,
        edits: &[Edit],
        old_len: u64,
        new_len: u64,
    ) -> io::Result<()> {
        let entry = self.record_all(path, edits, old_len, new_len)?;
        let written = edits
            .iter()
            .try_for_each(|edit| target.write_all_at(edit.new, edit.offset))
            .and_then(|()| target.set_len(new_len))
            .and_then(|()| target.sync_all());
        if let Err(error) = written {
            // Put it back now if we can. If not, the entry stays for `recover`.
            if edits
                .iter()
                .try_for_each(|edit| target.write_all_at(edit.old, edit.offset))
                .and_then(|()| target.set_len(old_len))
                .and_then(|()| target.sync_all())
                .is_ok()
            {
                fs::remove_file(&entry)?;
            }
            return Err(error);
        }
        if self.guards.lock().unwrap().contains_key(path) {
            self.held.lock().unwrap().insert(path.to_path_buf(), entry);
            return Ok(());
        }
        fs::remove_file(entry)
    }

    #[cfg(test)]
    pub(crate) fn record(
        &self,
        path: &Path,
        offset: u64,
        old: &[u8],
        new: &[u8],
    ) -> io::Result<PathBuf> {
        let len = fs::metadata(path)?.len();
        self.record_all(path, &[Edit { offset, old, new }], len, len)
    }

    /// Write the entry fully to disk, under its final name only once it's complete.
    pub(crate) fn record_all(
        &self,
        path: &Path,
        edits: &[Edit],
        old_len: u64,
        new_len: u64,
    ) -> io::Result<PathBuf> {
        let stem = format!(
            "{}-{}",
            self.owner,
            NEXT_ENTRY.fetch_add(1, Ordering::Relaxed)
        );
        let path = path.as_os_str().as_bytes();
        let mut bytes = Vec::new();
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&(path.len() as u64).to_le_bytes());
        bytes.extend_from_slice(path);
        bytes.extend_from_slice(&old_len.to_le_bytes());
        bytes.extend_from_slice(&new_len.to_le_bytes());
        bytes.extend_from_slice(&(edits.len() as u64).to_le_bytes());
        for edit in edits {
            bytes.extend_from_slice(&edit.offset.to_le_bytes());
            bytes.extend_from_slice(&(edit.old.len() as u64).to_le_bytes());
            bytes.extend_from_slice(&(edit.new.len() as u64).to_le_bytes());
            bytes.extend_from_slice(&fnv(edit.new).to_le_bytes());
            bytes.extend_from_slice(edit.old);
        }

        self.write_entry(&stem, "undo", &bytes)
    }

    /// Writes an entry fully to disk, and only then gives it its final name.
    fn write_entry(&self, stem: &str, kind: &str, bytes: &[u8]) -> io::Result<PathBuf> {
        let entry = self.dir.join(format!("{stem}.{kind}"));
        let partial = self.dir.join(format!("{stem}.partial"));
        let mut file = File::create(&partial)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&partial, &entry)?;
        File::open(&self.dir)?.sync_all()?;
        Ok(entry)
    }

    /// Run at startup, before any new edit. Finishes off whatever a crash left behind.
    /// Every entry in the journal folder, whoever it belongs to: undo entries, copies on record and
    /// entries still being written. Not the locks and holds beside them.
    pub fn entries(&self) -> io::Result<Vec<PathBuf>> {
        let mut found = Vec::new();
        for item in fs::read_dir(&self.dir)? {
            let path = item?.path();
            if stem_and_kind(&path)
                .is_some_and(|(_, kind)| matches!(kind, "undo" | "partial" | "temp" | "swap"))
            {
                found.push(path);
            }
        }
        found.sort();
        Ok(found)
    }

    /// Entries belonging to another draudio that's still running are left alone: they're edits
    /// in progress, not a crash's.
    pub fn recover(&self) -> io::Result<Vec<Recovery>> {
        let mut names: Vec<PathBuf> = fs::read_dir(&self.dir)?
            .map(|item| item.map(|item| item.path()))
            .collect::<io::Result<_>>()?;
        names.sort();
        let mut results = Vec::new();
        // What's known of each owner. The lock of one found gone is held until this is over, so
        // that two draudios starting at once can't both recover its entries.
        let mut owners: HashMap<String, Owner> = HashMap::new();
        // Swaps go last, once every copy a crash left half built is gone: a swap puts back only
        // what it moved, and a copy it hadn't moved yet is its own entry's to remove.
        let mut swaps = Vec::new();
        for entry in &names {
            let Some((stem, kind)) = stem_and_kind(entry) else {
                continue;
            };
            if !matches!(kind, "undo" | "partial" | "temp" | "swap") {
                continue;
            }
            let owner = owner_of(stem);
            if owner != self.owner {
                if !owners.contains_key(owner) {
                    owners.insert(owner.to_string(), self.owner_state(owner)?);
                }
                if matches!(owners[owner], Owner::Running) {
                    continue;
                }
            }
            match kind {
                "undo" => results.extend(self.recover_entry(entry)?),
                // The edit starts only after the rename, so this one never began.
                "partial" => remove_if_there(entry)?,
                "swap" => swaps.push(entry.clone()),
                _ => results.extend(recover_temp(entry)?),
            }
        }
        for entry in &swaps {
            results.extend(crate::medic::swap::recover(entry)?);
        }
        // A lock nobody holds was left by a crash, and so was a hold nobody holds. Each is removed
        // while it's locked, so that anyone who opened it first finds it gone and starts again.
        for name in &names {
            let Some((stem, kind)) = stem_and_kind(name) else {
                continue;
            };
            let lock = match kind {
                "live" if stem != self.owner => match owners.remove(stem) {
                    Some(Owner::Gone(lock)) => lock,
                    Some(Owner::Running) => None,
                    None => match self.owner_state(stem)? {
                        Owner::Gone(lock) => lock,
                        Owner::Running => None,
                    },
                },
                "hold" => lock_at(name, false, false)?,
                _ => None,
            };
            if lock.is_some() {
                remove_if_there(name)?;
            }
            drop(lock);
        }
        Ok(results)
    }

    /// Whether the draudio that owns entries starting `owner` is still running.
    fn owner_state(&self, owner: &str) -> io::Result<Owner> {
        let file = match File::open(self.dir.join(format!("{owner}.live"))) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Owner::Gone(None)),
            Err(error) => return Err(error),
        };
        match file.try_lock() {
            Ok(()) => Ok(Owner::Gone(Some(file))),
            Err(TryLockError::WouldBlock) => Ok(Owner::Running),
            Err(TryLockError::Error(error)) => Err(error),
        }
    }

    /// None if another draudio recovered it first.
    fn recover_entry(&self, entry: &Path) -> io::Result<Option<Recovery>> {
        let bytes = match fs::read(entry) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let damaged = || {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("damaged undo entry {entry:?}"),
            )
        };
        let undo = parse(&bytes).ok_or_else(damaged)?;
        let path = undo.path.clone();

        let target = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(target) => target,
            Err(_) => return Ok(Some(Recovery::Pending(path))),
        };
        let Ok(len) = target.metadata().map(|metadata| metadata.len()) else {
            return Ok(Some(Recovery::Pending(path)));
        };
        let (mut untouched, mut finished) = (len == undo.old_len, len == undo.new_len);
        for part in &undo.parts {
            // A file cut short by a crash simply doesn't match.
            let holds = |wanted: usize| -> io::Result<Option<Vec<u8>>> {
                let mut current = vec![0; wanted];
                match target.read_exact_at(&mut current, part.offset) {
                    Ok(()) => Ok(Some(current)),
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(None),
                    Err(error) => Err(error),
                }
            };
            let (Ok(old), Ok(new)) = (holds(part.old.len()), holds(part.new_len)) else {
                return Ok(Some(Recovery::Pending(path)));
            };
            untouched &= old.as_deref() == Some(part.old);
            finished &= new.is_some_and(|new| fnv(&new) == part.new_hash);
        }
        let result = if untouched || finished {
            Recovery::Clean(path)
        } else if restore(&target, &undo).is_ok() {
            Recovery::Restored(path)
        } else {
            // Still can't write to it. Keep the entry, and let the other entries run.
            return Ok(Some(Recovery::Pending(path)));
        };
        remove_if_there(entry)?;
        Ok(Some(result))
    }
}

/// What's known of whoever owns some entries.
enum Owner {
    Running,
    /// Gone, with its lock held, if it had one.
    Gone(Option<File>),
}

/// An entry's name split at its last dot.
fn stem_and_kind(path: &Path) -> Option<(&str, &str)> {
    path.file_name()?.to_str()?.rsplit_once('.')
}

fn remove_if_there(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// Removes the new file a crash left half built, if it's there and can be reached. Its entry is
/// kept for next time if it can't: a copy in the way blocks nothing, so it isn't `Pending`.
fn recover_temp(entry: &Path) -> io::Result<Option<Recovery>> {
    let bytes = match fs::read(entry) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let temp = parse_temp(&bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("damaged journal entry {entry:?}"),
        )
    })?;
    let ours = temp
        .file_name()
        .is_some_and(|name| name.as_bytes().starts_with(TEMP_PREFIX.as_bytes()));
    if !ours {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("journal entry {entry:?} names a file Dr. Audiofile didn't make"),
        ));
    }
    let result = match fs::symlink_metadata(&temp) {
        Ok(metadata) if metadata.is_file() => match fs::remove_file(&temp) {
            Ok(()) => Some(Recovery::Removed(temp)),
            Err(_) => return Ok(None),
        },
        Ok(_) => None,
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(_) => return Ok(None),
    };
    remove_if_there(entry)?;
    Ok(result)
}

fn parse_temp(bytes: &[u8]) -> Option<PathBuf> {
    if bytes.get(..8)? != TEMP_MAGIC {
        return None;
    }
    let len = usize::try_from(u64::from_le_bytes(bytes.get(8..16)?.try_into().ok()?)).ok()?;
    let raw = bytes.get(16..16usize.checked_add(len)?)?;
    Some(PathBuf::from(std::ffi::OsString::from_vec(raw.to_vec())))
}

/// Writes an entry's original bytes and length back.
fn restore(target: &File, undo: &Undo) -> io::Result<()> {
    undo.parts
        .iter()
        .try_for_each(|part| target.write_all_at(part.old, part.offset))
        .and_then(|()| target.set_len(undo.old_len))
        .and_then(|()| target.sync_all())
}

/// Undoes a finished edit. The entry goes last, so a failure here leaves it for `recover`.
fn put_back(entry: &Path, path: &Path) -> io::Result<()> {
    let bytes = fs::read(entry)?;
    let undo = parse(&bytes).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("damaged undo entry {entry:?}"),
        )
    })?;
    restore(&OpenOptions::new().write(true).open(path)?, &undo)?;
    fs::remove_file(entry)
}

/// An undo entry, as read back.
struct Undo<'a> {
    path: PathBuf,
    old_len: u64,
    new_len: u64,
    parts: Vec<Part<'a>>,
}

/// One edit in an undo entry.
struct Part<'a> {
    offset: u64,
    new_len: usize,
    new_hash: u64,
    old: &'a [u8],
}

fn parse(bytes: &[u8]) -> Option<Undo<'_>> {
    let u64_at = |at: usize| Some(u64::from_le_bytes(bytes.get(at..at + 8)?.try_into().ok()?));
    if bytes.get(..8)? != MAGIC {
        return None;
    }
    let path_len = usize::try_from(u64_at(8)?).ok()?;
    let path_end = 16usize.checked_add(path_len)?;
    let path = bytes.get(16..path_end)?.to_vec();
    let old_len = u64_at(path_end)?;
    let new_len = u64_at(path_end + 8)?;
    let count = u64_at(path_end + 16)?;

    let mut parts = Vec::new();
    let mut at = path_end + 24;
    for _ in 0..count {
        let offset = u64_at(at)?;
        let len = usize::try_from(u64_at(at + 8)?).ok()?;
        let part_new_len = usize::try_from(u64_at(at + 16)?).ok()?;
        let new_hash = u64_at(at + 24)?;
        let start = at + 32;
        let end = start.checked_add(len)?;
        parts.push(Part {
            offset,
            new_len: part_new_len,
            new_hash,
            old: bytes.get(start..end)?,
        });
        at = end;
    }
    Some(Undo {
        path: PathBuf::from(std::ffi::OsString::from_vec(path)),
        old_len,
        new_len,
        parts,
    })
}

/// FNV-1a. Only used to recognise a finished edit, so it needs to be stable, not cryptographic.
pub(crate) fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x100000001b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let dir =
                std::env::temp_dir().join(format!("draudio-journal-{}-{name}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Temp(dir)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn setup(name: &str) -> (Temp, Journal, PathBuf) {
        let temp = Temp::new(name);
        let journal = Journal::open(&temp.0.join("journal")).unwrap();
        let file = temp.0.join("song.flac");
        fs::write(&file, b"0123456789").unwrap();
        (temp, journal, file)
    }

    /// Undo entries and the like, not locks.
    fn entries(temp: &Temp) -> usize {
        named(temp, &["undo", "partial", "temp"])
    }

    fn named(temp: &Temp, kinds: &[&str]) -> usize {
        fs::read_dir(temp.0.join("journal"))
            .unwrap()
            .filter(|item| {
                let path = item.as_ref().unwrap().path();
                stem_and_kind(&path).is_some_and(|(_, kind)| kinds.contains(&kind))
            })
            .count()
    }

    #[test]
    fn several_edits_land_together() {
        let (temp, journal, file) = setup("several");
        journal
            .replace_all(
                &file,
                &[
                    Edit {
                        offset: 1,
                        old: b"12",
                        new: b"ab",
                    },
                    Edit {
                        offset: 7,
                        old: b"78",
                        new: b"cd",
                    },
                ],
            )
            .unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"0ab3456cd9");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_crash_between_edits_undoes_all_of_them() {
        let (temp, journal, file) = setup("torn-several");
        let edits = [
            Edit {
                offset: 1,
                old: b"12",
                new: b"ab",
            },
            Edit {
                offset: 7,
                old: b"78",
                new: b"cd",
            },
        ];
        journal.record_all(&file, &edits, 10, 10).unwrap();
        fs::write(&file, b"0ab3456789").unwrap(); // only the first edit reached the disk
        assert_eq!(
            journal.recover().unwrap(),
            [Recovery::Restored(file.clone())]
        );
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn every_edit_landing_counts_as_finished() {
        let (_temp, journal, file) = setup("all-landed");
        let edits = [
            Edit {
                offset: 1,
                old: b"12",
                new: b"ab",
            },
            Edit {
                offset: 7,
                old: b"78",
                new: b"cd",
            },
        ];
        journal.record_all(&file, &edits, 10, 10).unwrap();
        fs::write(&file, b"0ab3456cd9").unwrap();
        assert_eq!(journal.recover().unwrap(), [Recovery::Clean(file.clone())]);
        assert_eq!(fs::read(&file).unwrap(), b"0ab3456cd9");
    }

    fn tail_edit<'a>(new: &'a [u8]) -> [Edit<'a>; 2] {
        [
            Edit {
                offset: 0,
                old: b"01",
                new: b"ab",
            },
            Edit {
                offset: 6,
                old: b"6789",
                new,
            },
        ]
    }

    #[test]
    fn a_tail_can_grow_or_shrink() {
        let (temp, journal, file) = setup("tail");
        journal
            .replace_tail(&file, &tail_edit(b"longer tail"))
            .unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"ab2345longer tail");
        assert_eq!(entries(&temp), 0);

        let (_temp, journal, file) = setup("tail-shrink");
        journal.replace_tail(&file, &tail_edit(b"x")).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"ab2345x");
    }

    #[test]
    fn a_crash_while_growing_puts_the_old_length_back() {
        let (temp, journal, file) = setup("tail-torn");
        journal
            .record_all(&file, &tail_edit(b"longer tail"), 10, 17)
            .unwrap();
        fs::write(&file, b"ab2345long").unwrap(); // the tail didn't all land
        assert_eq!(
            journal.recover().unwrap(),
            [Recovery::Restored(file.clone())]
        );
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_crash_while_shrinking_puts_the_old_length_back() {
        let (_temp, journal, file) = setup("shrink-torn");
        journal.record_all(&file, &tail_edit(b"x"), 10, 7).unwrap();
        fs::write(&file, b"ab2345x789").unwrap(); // written, but not yet cut to length
        assert_eq!(
            journal.recover().unwrap(),
            [Recovery::Restored(file.clone())]
        );
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
    }

    #[test]
    fn a_cut_short_file_is_restored_too() {
        let (_temp, journal, file) = setup("cut-torn");
        journal.record_all(&file, &tail_edit(b"x"), 10, 7).unwrap();
        fs::write(&file, b"ab2345").unwrap(); // cut to where the tail starts
        assert_eq!(
            journal.recover().unwrap(),
            [Recovery::Restored(file.clone())]
        );
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
    }

    #[test]
    fn a_finished_tail_is_kept() {
        let (_temp, journal, file) = setup("tail-done");
        journal
            .record_all(&file, &tail_edit(b"longer tail"), 10, 17)
            .unwrap();
        fs::write(&file, b"ab2345longer tail").unwrap();
        assert_eq!(journal.recover().unwrap(), [Recovery::Clean(file.clone())]);
        assert_eq!(fs::read(&file).unwrap(), b"ab2345longer tail");
    }

    #[test]
    fn a_finished_edit_leaves_nothing_behind() {
        let (temp, journal, file) = setup("done");
        journal.replace(&file, 2, b"234", b"abc").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"01abc56789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_crash_halfway_is_put_back() {
        let (temp, journal, file) = setup("torn");
        journal.record(&file, 2, b"2345", b"abcd").unwrap();
        fs::write(&file, b"01ab456789").unwrap(); // only half of the edit reached the disk
        assert_eq!(
            journal.recover().unwrap(),
            [Recovery::Restored(file.clone())]
        );
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_crash_after_the_edit_keeps_it() {
        let (temp, journal, file) = setup("finished");
        journal.record(&file, 2, b"2345", b"abcd").unwrap();
        fs::write(&file, b"01abcd6789").unwrap();
        assert_eq!(journal.recover().unwrap(), [Recovery::Clean(file.clone())]);
        assert_eq!(fs::read(&file).unwrap(), b"01abcd6789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_crash_before_the_edit_changes_nothing() {
        let (temp, journal, file) = setup("unstarted");
        journal.record(&file, 2, b"2345", b"abcd").unwrap();
        assert_eq!(journal.recover().unwrap(), [Recovery::Clean(file.clone())]);
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn an_unreachable_file_keeps_its_entry_for_later() {
        let (temp, journal, file) = setup("offline");
        journal.record(&file, 2, b"2345", b"abcd").unwrap();
        let hidden = file.with_extension("away");
        fs::rename(&file, &hidden).unwrap(); // as if a network share were down
        assert_eq!(
            journal.recover().unwrap(),
            [Recovery::Pending(file.clone())]
        );
        assert_eq!(entries(&temp), 1);

        fs::write(&file, b"01ab456789").unwrap(); // back, with the edit half done
        assert_eq!(
            journal.recover().unwrap(),
            [Recovery::Restored(file.clone())]
        );
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
    }

    #[test]
    fn a_failed_write_keeps_its_undo_entry() {
        // /dev/full refuses every write, like a full or vanished disk, even the rollback.
        let (temp, journal, _file) = setup("full");
        let full = Path::new("/dev/full");
        assert!(journal.replace(full, 0, b"abc", b"xyz").is_err());
        assert_eq!(entries(&temp), 1);
        assert_eq!(
            journal.recover().unwrap(),
            [Recovery::Pending(full.to_path_buf())]
        );
        assert_eq!(
            entries(&temp),
            1,
            "the original bytes must not be thrown away"
        );
    }

    #[test]
    fn a_file_that_cannot_be_opened_for_writing_stays_untouched() {
        use std::os::unix::fs::PermissionsExt;
        let (temp, journal, file) = setup("read-only");
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        let error = journal.replace(&file, 2, b"234", b"abc").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn an_entry_that_never_finished_writing_is_dropped() {
        let (temp, journal, _file) = setup("partial");
        fs::write(temp.0.join("journal/1-0.partial"), b"RGUNDO1\n").unwrap();
        assert_eq!(journal.recover().unwrap(), []);
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_damaged_entry_is_reported_not_trusted() {
        let (temp, journal, _file) = setup("damaged");
        fs::write(temp.0.join("journal/1-0.undo"), b"nonsense").unwrap();
        assert!(journal.recover().is_err());
        assert_eq!(entries(&temp), 1);
    }

    fn guard(result: Result<(), &'static str>) -> Guard {
        Arc::new(move |_: &Path| result.map_err(str::to_string))
    }

    fn edit_ab(journal: &Journal, file: &Path) {
        journal.replace(file, 1, b"12", b"ab").unwrap();
    }

    #[test]
    fn without_a_guard_nothing_is_held() {
        let (temp, journal, file) = setup("unguarded");
        edit_ab(&journal, &file);
        assert_eq!(entries(&temp), 0);
        assert_eq!(journal.prove(&file).unwrap(), None);
        assert_eq!(fs::read(&file).unwrap(), b"0ab3456789");
    }

    #[test]
    fn a_guarded_edit_waits_for_its_proof() {
        let (temp, journal, file) = setup("proved");
        journal.guard(&file, guard(Ok(())));
        edit_ab(&journal, &file);
        assert_eq!(entries(&temp), 1, "the undo entry has to outlast the write");
        assert_eq!(journal.prove(&file).unwrap(), None);
        assert_eq!(entries(&temp), 0);
        assert_eq!(fs::read(&file).unwrap(), b"0ab3456789");
    }

    #[test]
    fn an_edit_that_fails_its_proof_goes_back() {
        let (temp, journal, file) = setup("disproved");
        journal.guard(&file, guard(Err("it got worse")));
        edit_ab(&journal, &file);
        let problem = journal.prove(&file).unwrap();
        assert_eq!(problem.as_deref(), Some("it got worse"));
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn going_back_restores_the_length_too() {
        let (temp, journal, file) = setup("length");
        journal.guard(&file, guard(Err("no")));
        let edits = [
            Edit {
                offset: 1,
                old: b"1",
                new: b"a",
            },
            Edit {
                offset: 7,
                old: b"789",
                new: b"",
            },
        ];
        journal.replace_tail(&file, &edits).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"0a23456");
        journal.prove(&file).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_failed_write_can_be_undone_without_a_proof() {
        let (temp, journal, file) = setup("undo");
        journal.guard(&file, guard(Ok(())));
        edit_ab(&journal, &file);
        journal.undo(&file).unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(entries(&temp), 0);
        journal.undo(&file).unwrap();
    }

    #[test]
    fn a_proof_only_covers_one_edit() {
        let (temp, journal, file) = setup("once");
        journal.guard(&file, guard(Ok(())));
        edit_ab(&journal, &file);
        journal.prove(&file).unwrap();
        journal.replace(&file, 5, b"5", b"c").unwrap();
        assert_eq!(entries(&temp), 0, "the guard went with the proof");
    }

    #[test]
    fn a_new_file_has_to_pass_the_guard() {
        let (_temp, journal, file) = setup("new");
        let new = file.with_extension("new");
        assert_eq!(journal.check_new(&file, &new), Ok(()), "no guard, no test");
        journal.guard(&file, guard(Err("no")));
        assert_eq!(journal.check_new(&file, &new), Err("no".to_string()));
    }

    #[test]
    fn a_crash_while_an_edit_waits_keeps_the_finished_edit() {
        let (temp, journal, file) = setup("held-crash");
        journal.guard(&file, guard(Ok(())));
        edit_ab(&journal, &file);
        drop(journal);

        let journal = Journal::open(&temp.0.join("journal")).unwrap();
        assert_eq!(journal.recover().unwrap(), [Recovery::Clean(file.clone())]);
        assert_eq!(fs::read(&file).unwrap(), b"0ab3456789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_running_draudios_edit_is_left_alone() {
        let (temp, running, file) = setup("running");
        running.record(&file, 2, b"2345", b"abcd").unwrap();
        fs::write(&file, b"01ab456789").unwrap(); // halfway, and still going
        let starting = Journal::open(&temp.0.join("journal")).unwrap();
        assert_eq!(starting.recover().unwrap(), []);
        assert_eq!(fs::read(&file).unwrap(), b"01ab456789");
        assert_eq!(entries(&temp), 1);

        drop(running); // it's gone now, with its edit unfinished
        assert_eq!(
            starting.recover().unwrap(),
            [Recovery::Restored(file.clone())]
        );
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_running_draudios_held_edit_waits_for_its_own_proof() {
        let (temp, running, file) = setup("running-held");
        running.guard(&file, guard(Ok(())));
        edit_ab(&running, &file);
        let starting = Journal::open(&temp.0.join("journal")).unwrap();
        assert_eq!(starting.recover().unwrap(), []);
        assert_eq!(entries(&temp), 1, "the edit is still waiting for its proof");
        assert_eq!(running.prove(&file).unwrap(), None);
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_running_draudios_unfinished_entry_is_left_alone() {
        let (temp, running, _file) = setup("running-partial");
        let partial = temp.0.join(format!("journal/{}-7.partial", running.owner));
        fs::write(&partial, b"RGUNDO3\n").unwrap();
        let starting = Journal::open(&temp.0.join("journal")).unwrap();
        starting.recover().unwrap();
        assert!(partial.exists());
    }

    #[test]
    fn a_crashed_draudios_lock_is_cleared_with_its_edits() {
        let (temp, journal, file) = setup("crashed");
        let dir = temp.0.join("journal");
        // What a crash leaves: a lock file nobody holds, an entry, and a hold nobody holds.
        fs::write(dir.join("99.1.0.live"), b"").unwrap();
        fs::write(dir.join("0123456789abcdef.hold"), b"").unwrap();
        let other = Journal::open(&dir).unwrap();
        other.record(&file, 2, b"2345", b"abcd").unwrap();
        let entry = fs::read_dir(&dir)
            .unwrap()
            .map(|item| item.unwrap().path())
            .find(|path| path.extension().is_some_and(|kind| kind == "undo"))
            .unwrap();
        fs::rename(&entry, dir.join("99.1.0-3.undo")).unwrap();
        drop(other);
        fs::write(&file, b"01ab456789").unwrap();

        assert_eq!(
            journal.recover().unwrap(),
            [Recovery::Restored(file.clone())]
        );
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(named(&temp, &["live"]), 1, "only its own lock is left");
        assert_eq!(named(&temp, &["hold", "undo"]), 0);
    }

    #[test]
    fn a_journal_cleans_up_its_lock_on_the_way_out() {
        let (temp, journal, _file) = setup("way-out");
        assert_eq!(named(&temp, &["live"]), 1);
        drop(journal);
        assert_eq!(named(&temp, &["live"]), 0);
    }

    #[test]
    fn two_draudios_take_turns_with_a_file() {
        use std::sync::atomic::AtomicBool;
        let (temp, first, file) = setup("turns");
        let second = Journal::open(&temp.0.join("journal")).unwrap();
        // The same file under other names: a symlink, and a hard link, whose path has nothing in
        // common with the file's.
        let symlink = temp.0.join("symlink.flac");
        std::os::unix::fs::symlink(&file, &symlink).unwrap();
        let hard_link = temp.0.join("hard link.flac");
        fs::hard_link(&file, &hard_link).unwrap();
        for other in [&symlink, &hard_link] {
            let held = first.hold(&file).unwrap();
            let got = Arc::new(AtomicBool::new(false));
            std::thread::scope(|scope| {
                let waiting = scope.spawn(|| {
                    let hold = second.hold(other).unwrap();
                    got.store(true, Ordering::SeqCst);
                    drop(hold);
                });
                std::thread::sleep(std::time::Duration::from_millis(200));
                assert!(
                    !got.load(Ordering::SeqCst),
                    "the second waits for the first, through {other:?}"
                );
                drop(held);
                waiting.join().unwrap();
            });
            assert!(got.load(Ordering::SeqCst));
        }
        assert_eq!(named(&temp, &["hold"]), 0, "a hold leaves nothing behind");
    }

    #[test]
    fn a_hold_moves_to_a_new_file_put_in_the_names_place() {
        use std::sync::atomic::AtomicBool;
        let (temp, first, file) = setup("moves");
        let second = Journal::open(&temp.0.join("journal")).unwrap();
        let held = first.hold(&file).unwrap();
        let got = Arc::new(AtomicBool::new(false));
        std::thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                let hold = second.hold(&file).unwrap();
                got.store(true, Ordering::SeqCst);
                hold
            });
            std::thread::sleep(std::time::Duration::from_millis(200));
            // As a copy swapped in does, while the second waits on the old file.
            let new = temp.0.join("new");
            fs::write(&new, b"new").unwrap();
            fs::rename(&new, &file).unwrap();
            assert!(!got.load(Ordering::SeqCst));
            drop(held);
            let hold = waiting.join().unwrap();
            assert!(got.load(Ordering::SeqCst));
            let metadata = fs::metadata(&file).unwrap();
            assert!(
                hold.name
                    .ends_with(format!("{:x}-{:x}.hold", metadata.dev(), metadata.ino())),
                "held on the new file"
            );
        });
        assert_eq!(named(&temp, &["hold"]), 0);
    }

    #[test]
    fn a_copy_a_crash_left_half_made_is_removed() {
        let (temp, crashed, file) = setup("temp-crash");
        let copy = crashed.temp_beside(&file).unwrap();
        assert!(
            copy.file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with(TEMP_PREFIX)
        );
        fs::write(&copy, b"half a co").unwrap();
        let starting = Journal::open(&temp.0.join("journal")).unwrap();
        assert_eq!(starting.recover().unwrap(), [], "it's still being made");
        assert!(copy.exists());

        drop(crashed);
        assert_eq!(
            starting.recover().unwrap(),
            [Recovery::Removed(copy.clone())]
        );
        assert!(!copy.exists());
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
        assert_eq!(entries(&temp), 0);
    }

    #[test]
    fn a_finished_copy_leaves_nothing_on_record() {
        let (temp, journal, file) = setup("temp-done");
        let copy = journal.temp_beside(&file).unwrap();
        assert_eq!(entries(&temp), 1);
        fs::write(&copy, b"new").unwrap();
        fs::rename(&copy, &file).unwrap();
        journal.temp_gone(&copy).unwrap();
        assert_eq!(entries(&temp), 0);
        drop(journal);
        let again = Journal::open(&temp.0.join("journal")).unwrap();
        assert_eq!(again.recover().unwrap(), []);
        assert_eq!(fs::read(&file).unwrap(), b"new");
    }

    #[test]
    fn recovery_removes_nothing_it_didnt_make() {
        let (temp, journal, file) = setup("temp-not-ours");
        let raw = file.as_os_str().as_bytes();
        let mut bytes = TEMP_MAGIC.to_vec();
        bytes.extend_from_slice(&(raw.len() as u64).to_le_bytes());
        bytes.extend_from_slice(raw);
        fs::write(temp.0.join("journal/5-5.temp"), bytes).unwrap();
        assert!(journal.recover().is_err());
        assert_eq!(fs::read(&file).unwrap(), b"0123456789");
    }
}
