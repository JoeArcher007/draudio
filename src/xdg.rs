//! Where draudio keeps its own files, by the XDG Base Directory Specification 0.8
//! (<https://specifications.freedesktop.org/basedir/latest/>): settings in `$XDG_CONFIG_HOME`, with
//! system-wide ones in `$XDG_CONFIG_DIRS`, and run records and the undo journal in
//! `$XDG_STATE_HOME`. draudio keeps nothing of its own in a cache or data folder, but CUE Medic
//! uses the home trash, which the Trash spec puts in `$XDG_DATA_HOME`.
//!
//! A Flatpak gets base directories of its own, in `~/.var/app`. draudio's own files belong there,
//! but the trash, the Music folder and Picard's settings are the desktop's, so they're looked for
//! where the desktop has them.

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

/// The desktop's `$XDG_CONFIG_HOME`, or `~/.config`, even from inside a Flatpak.
pub fn desktop_config_home() -> Option<PathBuf> {
    base(desktops("XDG_CONFIG_HOME"), ".config")
}

/// The desktop's `$XDG_DATA_HOME`, or `~/.local/share`, even from inside a Flatpak.
pub fn desktop_data_home() -> Option<PathBuf> {
    base(desktops("XDG_DATA_HOME"), ".local/share")
}

fn desktops(name: &str) -> Option<OsString> {
    outside(name, |name| std::env::var_os(name))
}

/// A variable as it is outside any Flatpak draudio is in. Flatpak, which sets `$FLATPAK_ID`, puts
/// its own folder in the variable and keeps the desktop's as `$HOST_XDG_...`, if it had one.
fn outside(name: &str, var: impl Fn(&str) -> Option<OsString>) -> Option<OsString> {
    match var("FLATPAK_ID") {
        Some(_) => var(&format!("HOST_{name}")),
        None => var(name),
    }
}

/// `~/.local/bin`, where the spec puts a user's own programs. It has no variable.
pub fn bin_home() -> Option<PathBuf> {
    Some(home()?.join(".local/bin"))
}

/// The user's Music folder: `XDG_MUSIC_DIR` in the desktop's `$XDG_CONFIG_HOME/user-dirs.dirs`, as
/// xdg-user-dirs writes it, or else `~/Music` if that's there.
pub fn music_dir() -> Option<PathBuf> {
    let home = home()?;
    let listed = desktop_config_home()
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
    fn a_flatpak_looks_for_the_desktops_folders_outside_itself() {
        let seen = |vars: &'static [(&str, &str)]| {
            outside("XDG_DATA_HOME", |name| {
                let (_, value) = vars.iter().find(|(known, _)| *known == name)?;
                Some(OsString::from(value))
            })
        };
        assert_eq!(
            seen(&[
                ("FLATPAK_ID", "an.app"),
                ("XDG_DATA_HOME", "/home/someone/.var/app/an.app/data"),
                ("HOST_XDG_DATA_HOME", "/data"),
            ]),
            Some("/data".into())
        );
        // The desktop never set one, so it's the default, and never the Flatpak's own.
        assert_eq!(
            seen(&[
                ("FLATPAK_ID", "an.app"),
                ("XDG_DATA_HOME", "/home/someone/.var/app/an.app/data"),
            ]),
            None
        );
        assert_eq!(
            seen(&[("XDG_DATA_HOME", "/data"), ("HOST_XDG_DATA_HOME", "/no")]),
            Some("/data".into())
        );
    }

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
