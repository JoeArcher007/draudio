//! Where old audio goes once the tracks that replace it are proved (`docs/SPEC.md` §10): the
//! freedesktop.org Trash, a `Wounded audio` folder in the album, or nowhere.
//!
//! The Trash is the Trash Specification 1.0's (<https://specifications.freedesktop.org/trash/latest/>):
//! the home trash in `$XDG_DATA_HOME/Trash` for a file on the same filesystem, and otherwise a
//! trash at the top of the file's own filesystem, so that putting a file there is a rename and never
//! a copy. A file in `files/` has its `.trashinfo` in `info/`, which says where it came from and
//! when, and is written before the file moves.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fs;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::record::RecordedPath;
use crate::settings::Replaced;
use crate::xdg;

/// Where a file went, as a run's record keeps it, so that `undo` can bring it back.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Place {
    Trash {
        file: RecordedPath,
        info: RecordedPath,
    },
    Folder {
        file: RecordedPath,
    },
    Deleted,
}

impl Place {
    /// Where the file is now, if it's anywhere.
    pub fn file(&self) -> Option<&Path> {
        match self {
            Place::Trash { file, .. } | Place::Folder { file } => Some(&file.0),
            Place::Deleted => None,
        }
    }
}

/// How to put a file aside.
#[derive(Debug, Clone)]
pub struct Aside {
    pub place: Place,
    /// What it's renamed to: its place, or a name beside it to be deleted from.
    pub to: PathBuf,
    /// The trash entry to write first, and what it says.
    pub info: Option<(PathBuf, String)>,
    /// A folder to make first, if it isn't there.
    pub folder: Option<PathBuf>,
}

/// The name a folder of old audio has in its album.
pub const WOUNDED_FOLDER: &str = "Wounded audio";
/// What each name in it ends with, so that no player or tagger takes it for music.
pub const WOUNDED_SUFFIX: &str = ".woundedaudio";
/// The longest name a filesystem takes, in bytes.
const LONGEST_NAME: usize = 255;

/// A trash, with the folder a relative `Path=` is from: the top of its filesystem, or none for the
/// home trash, whose paths are absolute.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Trash {
    dir: PathBuf,
    top: Option<PathBuf>,
}

fn uid() -> u32 {
    // SAFETY: getuid can't fail.
    unsafe { libc::getuid() }
}

/// The device a path is on, or the nearest folder above it that's there.
fn device_of(path: &Path) -> Option<u64> {
    path.ancestors()
        .find_map(|path| fs::metadata(path).ok())
        .map(|metadata| metadata.dev())
}

/// The highest folder above `dir` that's on its filesystem.
fn top_of(dir: &Path) -> Option<PathBuf> {
    let dev = fs::metadata(dir).ok()?.dev();
    let mut top = dir.to_path_buf();
    while let Some(up) = top.parent() {
        match fs::metadata(up) {
            Ok(metadata) if metadata.dev() == dev => top = up.to_path_buf(),
            _ => break,
        }
    }
    Some(top)
}

/// True if `dir` is a folder of this user's that isn't a link, or isn't there yet.
fn usable(dir: &Path) -> Result<(), String> {
    match fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.file_type().is_symlink() => {
            Err(format!("{} is a link", crate::text::shown(dir)))
        }
        Ok(metadata) if !metadata.is_dir() => {
            Err(format!("{} isn't a folder", crate::text::shown(dir)))
        }
        Ok(metadata) if metadata.uid() != uid() => {
            Err(format!("{} isn't yours", crate::text::shown(dir)))
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "{} can't be read: {error}",
            crate::text::shown(dir)
        )),
    }
}

/// The trash a file at `path` goes to. Nothing is made: see `make`.
fn trash_for(path: &Path) -> Result<Trash, String> {
    let absolute = std::path::absolute(path).map_err(|error| error.to_string())?;
    let parent = absolute.parent().ok_or("it has no folder")?;
    let parent = fs::canonicalize(parent).map_err(|error| error.to_string())?;
    let dev = fs::metadata(&parent)
        .map_err(|error| error.to_string())?
        .dev();
    if let Some(data) = xdg::desktop_data_home()
        && device_of(&data) == Some(dev)
    {
        let dir = data.join("Trash");
        usable(&dir)?;
        return Ok(Trash { dir, top: None });
    }
    let top = top_of(&parent).ok_or("its filesystem's top can't be found")?;
    // An administrator's `.Trash`, sticky and not a link, holds a folder for each user.
    let shared = top.join(".Trash");
    if let Ok(metadata) = fs::symlink_metadata(&shared)
        && metadata.is_dir()
        && metadata.permissions().mode() & 0o1000 != 0
    {
        let dir = shared.join(uid().to_string());
        if usable(&dir).is_ok() {
            return Ok(Trash {
                dir,
                top: Some(top),
            });
        }
    }
    let dir = top.join(format!(".Trash-{}", uid()));
    usable(&dir)?;
    Ok(Trash {
        dir,
        top: Some(top),
    })
}

/// Makes a trash's folders, 0700 as the spec asks, and proves a file at `path` can be renamed into
/// it: on the same filesystem, and not across mounts of one.
fn make(trash: &Trash, path: &Path) -> Result<(), String> {
    for dir in [trash.dir.join("files"), trash.dir.join("info")] {
        xdg::create_dir(&dir)
            .map_err(|error| format!("{} can't be made: {error}", crate::text::shown(&dir)))?;
        usable(&dir)?;
    }
    usable(&trash.dir)?;
    let files = fs::metadata(trash.dir.join("files")).map_err(|error| error.to_string())?;
    let file = fs::metadata(path).map_err(|error| error.to_string())?;
    if files.dev() != file.dev() {
        return Err("it's on another filesystem".to_string());
    }
    Ok(())
}

/// `name` cut to `limit` bytes, between characters if it's text.
fn cut_name(name: &[u8], limit: usize) -> Vec<u8> {
    if name.len() <= limit {
        return name.to_vec();
    }
    match std::str::from_utf8(name) {
        Ok(text) => {
            let mut end = limit;
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            text.as_bytes()[..end].to_vec()
        }
        Err(_) => name[..limit].to_vec(),
    }
}

/// The first of `name`, `name.2`, `name.3`... that `free` allows, with `suffix` after it.
fn free_name(
    name: &[u8],
    suffix: &str,
    mut free: impl FnMut(&[u8]) -> bool,
) -> Result<Vec<u8>, String> {
    // Room for `.999`.
    let base = cut_name(name, LONGEST_NAME - suffix.len() - 4);
    for number in 1..1000 {
        let mut candidate = base.clone();
        if number > 1 {
            candidate.extend_from_slice(format!(".{number}").as_bytes());
        }
        candidate.extend_from_slice(suffix.as_bytes());
        if free(&candidate) {
            return Ok(candidate);
        }
    }
    Err("no free name is left for it".to_string())
}

fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// `Path=` as the spec writes it: every byte but letters, digits, `-_.~` and `/` as `%XX`.
fn escaped(path: &[u8]) -> String {
    let mut text = String::new();
    for &byte in path {
        if byte.is_ascii_alphanumeric() || b"-_.~/".contains(&byte) {
            text.push(byte as char);
        } else {
            text.push_str(&format!("%{byte:02X}"));
        }
    }
    text
}

/// The time now, in the local time zone.
pub(super) fn local_tm() -> libc::tm {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
        .try_into()
        .unwrap_or_default();
    // SAFETY: localtime_r only writes to `tm`.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    unsafe { libc::localtime_r(&now, &mut tm) };
    tm
}

/// The time now, in the local time zone, as `DeletionDate=` has it.
fn local_now() -> String {
    let tm = local_tm();
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

/// Where `path` goes, by `replaced`, and why it isn't the trash if the trash was asked for and
/// can't be had. `make` makes any folder it needs, which a dry run doesn't. `beside` gives a name
/// beside the file for one to be deleted. `taken` holds names already given out in this album.
pub fn aside(
    path: &Path,
    replaced: Replaced,
    make_folders: bool,
    beside: impl FnOnce() -> PathBuf,
    taken: &mut HashSet<PathBuf>,
) -> Result<(Aside, Option<String>), String> {
    let name = path.file_name().ok_or("it has no name")?.as_bytes();
    let mut fallback = None;
    if replaced == Replaced::Trash {
        let trash = trash_for(path).and_then(|trash| {
            if make_folders {
                make(&trash, path)?;
            }
            Ok(trash)
        });
        match trash {
            Ok(trash) => {
                let files = trash.dir.join("files");
                let info = trash.dir.join("info");
                let chosen = free_name(name, "", |candidate| {
                    let file = files.join(OsString::from_vec(candidate.to_vec()));
                    let mut entry = candidate.to_vec();
                    entry.extend_from_slice(b".trashinfo");
                    let entry = info.join(OsString::from_vec(entry));
                    !exists(&file) && !exists(&entry) && !taken.contains(&file)
                })?;
                let file = files.join(OsString::from_vec(chosen.clone()));
                let mut entry = chosen;
                entry.extend_from_slice(b".trashinfo");
                let entry = info.join(OsString::from_vec(entry));
                let absolute = std::path::absolute(path).map_err(|error| error.to_string())?;
                let original = match &trash.top {
                    Some(top) => fs::canonicalize(absolute.parent().unwrap_or(Path::new("/")))
                        .ok()
                        .map(|parent| parent.join(path.file_name().unwrap_or_default()))
                        .and_then(|real| real.strip_prefix(top).ok().map(Path::to_path_buf))
                        .unwrap_or(absolute),
                    None => absolute,
                };
                let text = format!(
                    "[Trash Info]\nPath={}\nDeletionDate={}\n",
                    escaped(original.as_os_str().as_bytes()),
                    local_now()
                );
                taken.insert(file.clone());
                return Ok((
                    Aside {
                        place: Place::Trash {
                            file: RecordedPath(file.clone()),
                            info: RecordedPath(entry.clone()),
                        },
                        to: file,
                        info: Some((entry, text)),
                        folder: None,
                    },
                    None,
                ));
            }
            Err(why) => fallback = Some(format!("the trash can't be used: {why}")),
        }
    }
    if replaced == Replaced::Delete {
        let to = beside();
        return Ok((
            Aside {
                place: Place::Deleted,
                to,
                info: None,
                folder: None,
            },
            None,
        ));
    }
    let folder = path.with_file_name(WOUNDED_FOLDER);
    let chosen = free_name(name, WOUNDED_SUFFIX, |candidate| {
        let file = folder.join(OsString::from_vec(candidate.to_vec()));
        !exists(&file) && !taken.contains(&file)
    })?;
    let file = folder.join(OsString::from_vec(chosen));
    taken.insert(file.clone());
    Ok((
        Aside {
            place: Place::Folder {
                file: RecordedPath(file.clone()),
            },
            to: file,
            info: None,
            folder: (!exists(&folder)).then_some(folder),
        },
        fallback,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_are_escaped_as_urls() {
        assert_eq!(
            escaped(b"/a b/c%d/\xff\xc3\xa9.flac"),
            "/a%20b/c%25d/%FF%C3%A9.flac"
        );
        assert_eq!(escaped(b"AC-DC_x.~"), "AC-DC_x.~");
    }

    #[test]
    fn names_are_cut_between_characters_and_numbered() {
        let long = "é".repeat(200);
        let name = free_name(long.as_bytes(), WOUNDED_SUFFIX, |_| true).unwrap();
        assert!(name.len() <= LONGEST_NAME);
        assert!(std::str::from_utf8(&name).is_ok());
        let mut tried = 0;
        let name = free_name(b"01. Song.flac", "", |_| {
            tried += 1;
            tried == 3
        })
        .unwrap();
        assert_eq!(name, b"01. Song.flac.3");
        let raw = free_name(&[0xff; 300], "", |_| true).unwrap();
        assert_eq!(raw.len(), LONGEST_NAME - 4);
    }

    #[test]
    fn a_folder_when_asked_for() {
        let dir = std::env::temp_dir().join(format!("draudio-aside-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("image.flac");
        fs::write(&file, b"x").unwrap();
        let mut taken = HashSet::new();
        let (aside, why) = aside(
            &file,
            Replaced::Folder,
            false,
            || unreachable!(),
            &mut taken,
        )
        .unwrap();
        assert_eq!(why, None);
        assert_eq!(
            aside.to,
            dir.join(WOUNDED_FOLDER).join("image.flac.woundedaudio")
        );
        assert_eq!(aside.folder, Some(dir.join(WOUNDED_FOLDER)));
        // A second file of the same name in one album gets another.
        let (again, _) = super::aside(
            &file,
            Replaced::Folder,
            false,
            || unreachable!(),
            &mut taken,
        )
        .unwrap();
        assert_eq!(
            again.to,
            dir.join(WOUNDED_FOLDER).join("image.flac.2.woundedaudio")
        );
        let (gone, _) = super::aside(
            &file,
            Replaced::Delete,
            false,
            || dir.join(".draudio-x-1"),
            &mut taken,
        )
        .unwrap();
        assert_eq!(
            (gone.place, gone.to),
            (Place::Deleted, dir.join(".draudio-x-1"))
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_local_time_looks_right() {
        let now = local_now();
        assert_eq!(now.len(), 19);
        assert_eq!(&now[4..5], "-");
        assert_eq!(&now[10..11], "T");
    }
}
