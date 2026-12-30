//! Everything about a file but its bytes: its owner and group, its permissions, its ACL and its
//! other extended attributes, and how many names it has. A new copy has to take all but its names
//! over before it takes the file's place, or swapping it in would change who can read the file,
//! which an edit in place never does (`docs/SPEC.md` §3).

use std::collections::BTreeMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, File, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::text::shown;

/// Kept by the kernel from the file's bytes, so a copy gets its own.
const KERNELS: &[&[u8]] = &[b"security.ima", b"security.evm"];

/// ACLs on a network share that `listxattr` doesn't list. Each is compared whole, owner included,
/// and set through the second name, which leaves the owner as the share made it, or whole if that
/// isn't enough.
const HIDDEN: &[(&CStr, &CStr)] = &[(c"system.cifs_ntsd", c"system.cifs_acl")];

type Attributes = BTreeMap<CString, Vec<u8>>;

/// A file with more than one name (hard links). Every name is this inode on this device, so
/// `find MOUNT -xdev -inum INODE` lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Links {
    pub names: u64,
    pub device: u64,
    pub inode: u64,
}

impl Links {
    /// "other name", or "2 other names".
    pub fn others(&self) -> String {
        match self.names - 1 {
            1 => "other name".to_string(),
            others => format!("{others} other names"),
        }
    }

    /// What its other names do, as a verb: "keeps" for one, "keep" for more.
    pub fn others_keep(&self) -> &'static str {
        if self.names == 2 { "keeps" } else { "keep" }
    }
}

/// `path`'s names, if it has more than one. They're asked of the filesystem itself: a network
/// share's client can otherwise answer from what it noted as it listed the folder, and miss a link.
pub fn links_of(path: &Path) -> Option<Links> {
    let forced = CString::new(path.as_os_str().as_bytes())
        .ok()
        .and_then(|name| {
            // SAFETY: statx fills in the zeroed struct it's given, and `name` is NUL-terminated.
            let mut found: libc::statx = unsafe { std::mem::zeroed() };
            let result = unsafe {
                libc::statx(
                    libc::AT_FDCWD,
                    name.as_ptr(),
                    libc::AT_STATX_FORCE_SYNC,
                    libc::STATX_NLINK | libc::STATX_INO,
                    &mut found,
                )
            };
            (result == 0).then(|| Links {
                names: u64::from(found.stx_nlink),
                device: libc::makedev(found.stx_dev_major, found.stx_dev_minor),
                inode: found.stx_ino,
            })
        });
    // A kernel without statx, or a sandbox that refuses it, still has stat.
    let links = forced.or_else(|| {
        let metadata = fs::metadata(path).ok()?;
        Some(Links {
            names: metadata.nlink(),
            device: metadata.dev(),
            inode: metadata.ino(),
        })
    })?;
    (links.names > 1).then_some(links)
}

/// True if this process can't write `path` itself, as an edit in place would. Such a file is left
/// alone however it would be written, even by a new copy, which only needs to write its folder:
/// whoever made it read-only meant it to stay as it is.
pub fn read_only(path: &Path) -> bool {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `name` is NUL-terminated.
    if unsafe { libc::access(name.as_ptr(), libc::W_OK) } == 0 {
        return false;
    }
    let error = io::Error::last_os_error();
    matches!(
        error.raw_os_error(),
        Some(libc::EACCES | libc::EPERM | libc::EROFS)
    )
}

fn unreadable(error: io::Error) -> String {
    format!("what it allows can't be read: {error}")
}

fn checked(result: isize) -> io::Result<usize> {
    usize::try_from(result).map_err(|_| io::Error::last_os_error())
}

/// No such attribute, or none of its kind on this filesystem.
fn absent(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::ENODATA | libc::EOPNOTSUPP))
}

/// What `read` returns, into a buffer as big as it asks for, which can grow in between.
fn sized(read: impl Fn(*mut libc::c_void, usize) -> isize) -> io::Result<Vec<u8>> {
    loop {
        let size = checked(read(std::ptr::null_mut(), 0))?;
        let mut buffer = vec![0u8; size];
        match checked(read(buffer.as_mut_ptr().cast(), size)) {
            Ok(got) => {
                buffer.truncate(got);
                return Ok(buffer);
            }
            Err(error) if error.raw_os_error() == Some(libc::ERANGE) => continue,
            Err(error) => return Err(error),
        }
    }
}

fn names(file: &File) -> io::Result<Vec<CString>> {
    let fd = file.as_raw_fd();
    // SAFETY: `sized` passes a buffer of at least `size` bytes, or a null one with a size of 0.
    let list = match sized(|buffer, size| unsafe { libc::flistxattr(fd, buffer.cast(), size) }) {
        Ok(list) => list,
        Err(error) if absent(&error) => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    Ok(list
        .split(|&byte| byte == 0)
        .filter(|name| !name.is_empty())
        .map(|name| CString::new(name).expect("split at every NUL"))
        .collect())
}

fn value(file: &File, name: &CStr) -> io::Result<Option<Vec<u8>>> {
    let fd = file.as_raw_fd();
    // SAFETY: as in `names`, and `name` is NUL-terminated.
    match sized(|buffer, size| unsafe { libc::fgetxattr(fd, name.as_ptr(), buffer, size) }) {
        Ok(value) => Ok(Some(value)),
        Err(error) if absent(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

fn set(file: &File, name: &CStr, value: &[u8]) -> io::Result<()> {
    let (fd, data) = (file.as_raw_fd(), value.as_ptr().cast());
    // SAFETY: `data` points to `value.len()` bytes, and `name` is NUL-terminated.
    let result = unsafe { libc::fsetxattr(fd, name.as_ptr(), data, value.len(), 0) };
    checked(result as isize).map(drop)
}

fn remove(file: &File, name: &CStr) -> io::Result<()> {
    // SAFETY: `name` is NUL-terminated.
    let result = unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr()) };
    checked(result as isize).map(drop)
}

/// Every attribute of `file` a copy has to have too.
fn attributes(file: &File) -> io::Result<Attributes> {
    let mut found = Attributes::new();
    for name in names(file)? {
        if KERNELS.contains(&name.to_bytes()) {
            continue;
        }
        if let Some(value) = value(file, &name)? {
            found.insert(name, value);
        }
    }
    for (name, _) in HIDDEN {
        if let Some(value) = value(file, name)? {
            found.insert((*name).to_owned(), value);
        }
    }
    Ok(found)
}

/// Every new file gets one of these from the system, whatever the file it copies had.
fn given_to_all(name: &CStr) -> bool {
    name.to_bytes().starts_with(b"security.")
}

/// What an attribute is, for a message.
fn what(name: &CStr) -> String {
    match name.to_bytes() {
        b"system.posix_acl_access" => "its ACL".to_string(),
        b"system.cifs_ntsd" | b"system.nfs4_acl" => "its ACL on the server".to_string(),
        b"security.selinux" => "its SELinux label".to_string(),
        other => format!(
            "its extended attribute {}",
            shown(Path::new(OsStr::from_bytes(other)))
        ),
    }
}

/// Gives `copy` everything `original` has but its bytes and its names: its owner and group, its
/// permissions, its ACL and its other extended attributes. Says what the copy couldn't be given, if
/// anything. `copy` has to be a new file this process made, and `finish` proves it once its bytes
/// are in.
pub fn keep(original: &File, copy: &File) -> Result<(), String> {
    let (was, is) = (
        original.metadata().map_err(unreadable)?,
        copy.metadata().map_err(unreadable)?,
    );
    if (was.uid(), was.gid()) != (is.uid(), is.gid()) {
        // SAFETY: a plain system call on a file descriptor that stays open throughout.
        if unsafe { libc::fchown(copy.as_raw_fd(), was.uid(), was.gid()) } != 0 {
            let error = io::Error::last_os_error();
            return Err(format!(
                "a new copy of it can't keep its owner and group (user {}, group {}): {error}",
                was.uid(),
                was.gid()
            ));
        }
    }
    // After the owner, since a change of owner can clear the set-user-ID bits.
    copy.set_permissions(Permissions::from_mode(was.mode() & 0o7777))
        .map_err(|error| format!("a new copy of it can't keep its permissions: {error}"))?;

    let want = attributes(original).map_err(unreadable)?;
    let have = attributes(copy).map_err(unreadable)?;
    let refused = |name: &CStr, error: io::Error| {
        format!("a new copy of it can't keep {}: {error}", what(name))
    };
    for (name, wanted) in &want {
        if have.get(name) == Some(wanted) {
            continue;
        }
        match HIDDEN.iter().find(|(read, _)| *read == name.as_c_str()) {
            Some((_, through)) => keep_hidden(original, copy, name, wanted, through),
            None => set(copy, name, wanted),
        }
        .map_err(|error| refused(name, error))?;
    }
    for name in have.keys() {
        if !want.contains_key(name) && !given_to_all(name) {
            remove(copy, name).map_err(|error| refused(name, error))?;
        }
    }
    Ok(())
}

/// Gives `copy` `wanted`, the whole of an ACL a network share keeps as `name`. It's set through
/// `through` first, which leaves the owner as the share made it: the same as the original's when
/// one account made both. If that isn't enough, the whole of it is set, owner included, which the
/// server allows only to some.
fn keep_hidden(
    original: &File,
    copy: &File,
    name: &CStr,
    wanted: &[u8],
    through: &CStr,
) -> io::Result<()> {
    if let Some(acl) = value(original, through)? {
        set(copy, through, &acl)?;
        if value(copy, name)?.as_deref() == Some(wanted) {
            return Ok(());
        }
    }
    set(copy, name, wanted)
}

/// Proves `copy`, with its bytes written, has everything `original` has but those and its names,
/// after setting its permissions again: writing to a file can clear its set-user-ID and
/// set-group-ID bits. Otherwise says what's missing.
pub fn finish(original: &File, copy: &File) -> Result<(), String> {
    let mode = original.metadata().map_err(unreadable)?.mode() & 0o7777;
    if copy.metadata().map_err(unreadable)?.mode() & 0o7777 != mode {
        copy.set_permissions(Permissions::from_mode(mode))
            .map_err(|error| format!("a new copy of it can't keep its permissions: {error}"))?;
    }
    same(original, copy)
}

/// True, as `Ok`, if `copy` has everything `original` has but its bytes and its names. Otherwise
/// what's missing.
fn same(original: &File, copy: &File) -> Result<(), String> {
    let (was, is) = (
        original.metadata().map_err(unreadable)?,
        copy.metadata().map_err(unreadable)?,
    );
    if (was.uid(), was.gid()) != (is.uid(), is.gid()) {
        return Err("a new copy of it didn't keep its owner and group".to_string());
    }
    if was.mode() & 0o7777 != is.mode() & 0o7777 {
        return Err("a new copy of it didn't keep its permissions".to_string());
    }
    let want = attributes(original).map_err(unreadable)?;
    let have = attributes(copy).map_err(unreadable)?;
    if let Some(name) = want.keys().find(|name| have.get(*name) != want.get(*name)) {
        return Err(format!("a new copy of it didn't keep {}", what(name)));
    }
    if let Some(name) = have
        .keys()
        .find(|name| !want.contains_key(*name) && !given_to_all(name))
    {
        return Err(format!(
            "a new copy of it has {} that it didn't have",
            what(name)
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::PathBuf;
    use std::process::Command;

    /// A folder beside the build, which is on a real disk, unlike /tmp on many systems, whose
    /// tmpfs may not take every kind of attribute.
    struct Temp(PathBuf);

    impl Temp {
        fn new(name: &str) -> Temp {
            let folder = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("target")
                .join(format!("attributes-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&folder);
            fs::create_dir_all(&folder).unwrap();
            Temp(folder)
        }
    }

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn new_file(path: &Path) -> File {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
    }

    fn acl(path: &Path) -> String {
        let out = Command::new("getfacl")
            .args(["-cp"])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }

    /// True if this system and filesystem take POSIX ACLs, which the test then needs.
    fn takes_acls(path: &Path) -> bool {
        Command::new("setfacl")
            .args(["-m", "u:nobody:r"])
            .arg(path)
            .status()
            .is_ok_and(|status| status.success())
    }

    #[test]
    fn a_copy_gets_the_acl_attributes_group_and_mode() {
        let temp = Temp::new("all");
        let (original_path, copy_path) = (temp.0.join("song.flac"), temp.0.join("copy"));
        let original = new_file(&original_path);
        if !takes_acls(&original_path) {
            eprintln!("skipped: no POSIX ACLs here");
            return;
        }
        Command::new("setfacl")
            .args(["-m", "u:nobody:rw,g:nobody:r,m::rw"])
            .arg(&original_path)
            .status()
            .unwrap();
        set(&original, c"user.draudio.test", b"kept").unwrap();
        // Any group this user is in will do: not being root, it's the only kind it can give.
        let groups = nix_groups();
        let group = groups
            .iter()
            .copied()
            .find(|&g| g != original.metadata().unwrap().gid());
        if let Some(group) = group {
            assert_eq!(
                unsafe { libc::fchown(original.as_raw_fd(), u32::MAX, group) },
                0
            );
        }
        let before = acl(&original_path);
        assert!(before.contains("user:nobody:rw-"), "{before}");

        let copy = new_file(&copy_path);
        keep(&original, &copy).unwrap();
        assert_eq!(acl(&copy_path), before);
        assert_eq!(
            value(&copy, c"user.draudio.test").unwrap().unwrap(),
            b"kept"
        );
        let (was, is) = (original.metadata().unwrap(), copy.metadata().unwrap());
        assert_eq!(
            (was.uid(), was.gid(), was.mode()),
            (is.uid(), is.gid(), is.mode())
        );
        same(&original, &copy).unwrap();
    }

    #[test]
    fn a_copy_loses_what_the_original_doesnt_have() {
        let temp = Temp::new("extra");
        let (original_path, copy_path) = (temp.0.join("song.flac"), temp.0.join("copy"));
        let original = new_file(&original_path);
        let copy = new_file(&copy_path);
        // As a folder's default ACL would give a new file.
        if !takes_acls(&copy_path) {
            eprintln!("skipped: no POSIX ACLs here");
            return;
        }
        set(&copy, c"user.draudio.stray", b"x").unwrap();
        assert!(same(&original, &copy).is_err());
        keep(&original, &copy).unwrap();
        assert!(!acl(&copy_path).contains("nobody"));
        assert_eq!(value(&copy, c"user.draudio.stray").unwrap(), None);
    }

    #[test]
    fn a_change_to_the_original_after_the_copy_is_caught() {
        let temp = Temp::new("later");
        let (original_path, copy_path) = (temp.0.join("song.flac"), temp.0.join("copy"));
        let original = new_file(&original_path);
        let copy = new_file(&copy_path);
        keep(&original, &copy).unwrap();
        fs::set_permissions(&original_path, Permissions::from_mode(0o640)).unwrap();
        assert_eq!(
            same(&original, &copy).unwrap_err(),
            "a new copy of it didn't keep its permissions"
        );
        if set(&original, c"user.draudio.late", b"x").is_ok() {
            keep(&original, &copy).unwrap();
            set(&original, c"user.draudio.late", b"y").unwrap();
            assert_eq!(
                same(&original, &copy).unwrap_err(),
                "a new copy of it didn't keep its extended attribute user.draudio.late"
            );
        }
    }

    #[test]
    fn an_owner_that_cant_be_given_is_refused_and_said() {
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root can give any owner");
            return;
        }
        let temp = Temp::new("owner");
        let original = File::open("/etc/hostname")
            .or_else(|_| File::open("/etc/passwd"))
            .unwrap();
        let copy = new_file(&temp.0.join("copy"));
        let error = keep(&original, &copy).unwrap_err();
        assert!(
            error.starts_with("a new copy of it can't keep its owner and group (user 0, group 0)"),
            "{error}"
        );
    }

    #[test]
    fn set_id_bits_writing_clears_come_back_before_the_check() {
        let temp = Temp::new("set-id");
        let (original_path, copy_path) = (temp.0.join("song.flac"), temp.0.join("copy"));
        let original = new_file(&original_path);
        fs::set_permissions(&original_path, Permissions::from_mode(0o4755)).unwrap();
        let mut copy = new_file(&copy_path);
        keep(&original, &copy).unwrap();
        io::Write::write_all(&mut copy, b"audio").unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(
                copy.metadata().unwrap().mode() & 0o7777,
                0o755,
                "a write by anyone but root clears set-user-ID"
            );
        }
        finish(&original, &copy).unwrap();
        assert_eq!(copy.metadata().unwrap().mode() & 0o7777, 0o4755);
    }

    #[test]
    fn links_are_counted_from_the_filesystem() {
        let temp = Temp::new("links");
        let (one, two) = (temp.0.join("one.flac"), temp.0.join("two.flac"));
        drop(new_file(&one));
        assert_eq!(links_of(&one), None);
        fs::hard_link(&one, &two).unwrap();
        let metadata = fs::metadata(&one).unwrap();
        let links = links_of(&two).unwrap();
        assert_eq!(
            links,
            Links {
                names: 2,
                device: metadata.dev(),
                inode: metadata.ino()
            }
        );
        assert_eq!(
            (links.others(), links.others_keep()),
            ("other name".to_string(), "keeps")
        );
        assert_eq!(links_of(&temp.0.join("gone.flac")), None);
    }

    #[test]
    fn read_only_is_a_file_this_process_cant_write() {
        let temp = Temp::new("read-only");
        let path = temp.0.join("song.flac");
        drop(new_file(&path));
        assert!(!read_only(&path));
        assert!(
            !read_only(&temp.0.join("gone.flac")),
            "missing isn't read-only"
        );
        fs::set_permissions(&path, Permissions::from_mode(0o444)).unwrap();
        if unsafe { libc::geteuid() } != 0 {
            assert!(read_only(&path));
        }
    }

    fn nix_groups() -> Vec<u32> {
        // SAFETY: asks for the count first, then fills a buffer that size.
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let mut groups = vec![0; usize::try_from(count).unwrap()];
        let got = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        groups.truncate(usize::try_from(got).unwrap());
        groups
    }
}
