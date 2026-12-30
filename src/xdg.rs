//! Where draudio keeps its own files, by the XDG Base Directory Specification 0.8
//! (<https://specifications.freedesktop.org/basedir/latest/>): settings in `$XDG_CONFIG_HOME`, with
//! system-wide ones in `$XDG_CONFIG_DIRS`, and run records and the undo journal in
//! `$XDG_STATE_HOME`. draudio keeps nothing of its own in a cache or data folder, but CUE Medic
//! uses the home trash, which the Trash spec puts in `$XDG_DATA_HOME`.

use std::ffi::OsString;
use std::fs::DirBuilder;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

/// draudio's folder in each base directory.
pub const APP: &str = "draudio";

/// The home folder: `$HOME`, or the user's entry in the password database when that's unset.
/// Only an absolute path counts.
pub fn home() -> Option<PathBuf> {
    std::env::home_dir().filter(|home| home.is_absolute())
}

/// `$XDG_CONFIG_HOME`, or `~/.config`.
pub fn config_home() -> Option<PathBuf> {
    base(std::env::var_os("XDG_CONFIG_HOME"), ".config")
}

/// `$XDG_STATE_HOME`, or `~/.local/state`.
pub fn state_home() -> Option<PathBuf> {
    base(std::env::var_os("XDG_STATE_HOME"), ".local/state")
}

/// `$XDG_DATA_HOME`, or `~/.local/share`.
pub fn data_home() -> Option<PathBuf> {
    base(std::env::var_os("XDG_DATA_HOME"), ".local/share")
}

/// `~/.local/bin`, where the spec puts a user's own programs. It has no variable.
pub fn bin_home() -> Option<PathBuf> {
    Some(home()?.join(".local/bin"))
}

/// The user's Music folder: `XDG_MUSIC_DIR` in `$XDG_CONFIG_HOME/user-dirs.dirs`, as xdg-user-dirs
/// writes it, or else `~/Music` if that's there.
pub fn music_dir() -> Option<PathBuf> {
    let home = home()?;
    let listed = config_home()
        .and_then(|config| std::fs::read(config.join("user-dirs.dirs")).ok())
        .and_then(|text| music_in(&text, &home));
    listed.or_else(|| Some(home.join("Music")).filter(|music| music.is_dir()))
}

/// `XDG_MUSIC_DIR` in a `user-dirs.dirs` file. Its value is in double quotes, and either absolute
/// or `$HOME/` and a path under it. `$HOME/` alone means there's no Music folder.
fn music_in(text: &[u8], home: &Path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let line = text
        .split(|&byte| byte == b'\n')
        .rev()
        .find_map(|line| line.trim_ascii().strip_prefix(b"XDG_MUSIC_DIR="))?;
    let quoted = line.trim_ascii().strip_prefix(b"\"")?.strip_suffix(b"\"")?;
    let mut value = Vec::new();
    let mut bytes = quoted.iter();
    while let Some(&byte) = bytes.next() {
        value.push(if byte == b'\\' { *bytes.next()? } else { byte });
    }
    let path = match value.strip_prefix(b"$HOME") {
        Some(b"" | b"/") => return None,
        Some(rest) => home.join(PathBuf::from(OsString::from_vec(
            rest.strip_prefix(b"/")?.to_vec(),
        ))),
        None if value.starts_with(b"/") => PathBuf::from(OsString::from_vec(value)),
        None => return None,
    };
    Some(path)
}

/// `$XDG_CONFIG_DIRS`, or `/etc/xdg`, most important first.
pub fn config_dirs() -> Vec<PathBuf> {
    dirs(std::env::var_os("XDG_CONFIG_DIRS"), "/etc/xdg")
}

fn base(value: Option<OsString>, under_home: &str) -> Option<PathBuf> {
    absolute(value).or_else(|| Some(home()?.join(under_home)))
}

/// The path a variable holds. Unset and empty mean the default, and the spec counts a relative
/// path as invalid, to be ignored.
fn absolute(value: Option<OsString>) -> Option<PathBuf> {
    value.map(PathBuf::from).filter(|path| path.is_absolute())
}

/// A list separated like `$PATH`, keeping its absolute paths in order, or `default` if it has none.
fn dirs(value: Option<OsString>, default: &str) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = Vec::new();
    for dir in std::env::split_paths(&value.unwrap_or_default()) {
        if dir.is_absolute() && !found.contains(&dir) {
            found.push(dir);
        }
    }
    if found.is_empty() {
        found.push(PathBuf::from(default));
    }
    found
}

/// Makes `dir` and any folders above it that are missing, each one open to its owner only, as the
/// spec asks. A folder that's already there keeps its permissions.
pub fn create_dir(dir: &Path) -> io::Result<()> {
    DirBuilder::new().recursive(true).mode(0o700).create(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_music_folder_is_read_the_way_xdg_user_dirs_writes_it() {
        let home = Path::new("/home/someone");
        let music = |text: &str| music_in(text.as_bytes(), home);
        let file = "# written by xdg-user-dirs-update\nXDG_DESKTOP_DIR=\"$HOME/Desktop\"\nXDG_MUSIC_DIR=\"$HOME/Music\"\n";
        assert_eq!(music(file), Some(PathBuf::from("/home/someone/Music")));
        assert_eq!(
            music("XDG_MUSIC_DIR=\"/srv/music\""),
            Some(PathBuf::from("/srv/music"))
        );
        assert_eq!(
            music("XDG_MUSIC_DIR=\"$HOME/M\\\"y \\$Tunes\""),
            Some(PathBuf::from("/home/someone/M\"y $Tunes"))
        );
        assert_eq!(
            music("XDG_MUSIC_DIR=\"$HOME/\""),
            None,
            "the home folder itself means none"
        );
        assert_eq!(
            music("XDG_MUSIC_DIR=\"Music\""),
            None,
            "a relative path isn't allowed"
        );
        assert_eq!(music("XDG_VIDEOS_DIR=\"$HOME/Videos\""), None);
    }
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn a_relative_or_empty_variable_is_ignored() {
        let value = |text: &str| Some(OsString::from(text));
        assert_eq!(absolute(value("/srv/me")), Some(PathBuf::from("/srv/me")));
        assert_eq!(absolute(value("")), None);
        assert_eq!(absolute(value("relative/config")), None);
        assert_eq!(absolute(value("./config")), None);
        assert_eq!(absolute(None), None);
    }

    #[test]
    fn a_list_keeps_its_absolute_paths_in_order() {
        let list = |text: &str| dirs(Some(OsString::from(text)), "/etc/xdg");
        assert_eq!(
            list("/opt/xdg:relative::/etc/xdg:/opt/xdg"),
            [PathBuf::from("/opt/xdg"), PathBuf::from("/etc/xdg")]
        );
        assert_eq!(list(""), [PathBuf::from("/etc/xdg")]);
        assert_eq!(list("relative:also/relative"), [PathBuf::from("/etc/xdg")]);
        assert_eq!(dirs(None, "/etc/xdg"), [PathBuf::from("/etc/xdg")]);
    }

    #[test]
    fn new_folders_are_private_and_old_ones_keep_their_permissions() {
        let root = std::env::temp_dir().join(format!("draudio-xdg-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).unwrap();
        let inner = root.join("state").join(APP);
        create_dir(&inner).unwrap();
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let (outer, made, kept) = (mode(&root.join("state")), mode(&inner), mode(&root));
        create_dir(&inner).unwrap(); // already there is fine
        fs::remove_dir_all(&root).unwrap();
        assert_eq!((outer, made, kept), (0o700, 0o700, 0o755));
    }
}
