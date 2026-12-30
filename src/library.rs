//! Finding the audio files under a folder.

use std::collections::HashSet;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

const AUDIO_EXTENSIONS: [&str; 18] = [
    "aif", "aiff", "ape", "flac", "m4a", "mp2", "mp3", "mp4", "mpc", "oga", "ogg", "opus", "spx",
    "tak", "wav", "wma", "wv", "aifc",
];

/// Folders a NAS keeps for itself (`docs/SPEC.md` §6).
const SKIPPED_FOLDERS: [&str; 4] = ["@eaDir", "#recycle", "#snapshot", "lost+found"];

/// True for a folder a NAS keeps for itself.
pub(crate) fn is_skipped(name: &str) -> bool {
    SKIPPED_FOLDERS.contains(&name)
}

pub(crate) fn is_audio(path: &Path) -> bool {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let extension = path.extension().unwrap_or_default().to_ascii_lowercase();
    !name.starts_with("._") && AUDIO_EXTENSIONS.iter().any(|known| extension == *known)
}

/// True for a dot and then a letter, like `.cache` or `.Trash-1000`. Albums can start with a dot
/// too, like `...And Then Some` and `.5 The Half Measure`, and those aren't hidden.
pub(crate) fn is_hidden(name: &str) -> bool {
    let mut chars = name.chars();
    chars.next() == Some('.') && chars.next().is_some_and(char::is_alphabetic)
}

/// What's in the folders a run was given.
#[derive(Debug, Default)]
pub struct Found {
    /// Every audio file, sorted by path.
    pub files: Vec<PathBuf>,
    /// Hidden folders that were left out, which might be albums with an unlucky name.
    pub hidden: Vec<PathBuf>,
    /// Pipes, sockets and devices with a music file's name, left out because reading one could
    /// wait forever.
    pub special: Vec<PathBuf>,
}

/// Folders already walked, by device and inode, so that a symlink back up the tree can't send the
/// walk round forever, and an album reached two ways is only found once.
type Seen = HashSet<(u64, u64)>;

fn walk(folder: &Path, found: &mut Found, seen: &mut Seen) -> io::Result<()> {
    let metadata = fs::metadata(folder)?;
    if !seen.insert((metadata.dev(), metadata.ino())) {
        return Ok(());
    }
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        match fs::metadata(&path).map(|metadata| metadata.file_type()) {
            Ok(kind) if kind.is_dir() => {
                let name = path.file_name().unwrap_or_default().to_string_lossy();
                if is_hidden(&name) {
                    found.hidden.push(path);
                } else if !SKIPPED_FOLDERS.contains(&name.as_ref()) {
                    walk(&path, found, seen)?;
                }
            }
            // A pipe, a socket or a device, which could keep a reader waiting forever.
            Ok(kind) if !kind.is_file() => {
                if is_audio(&path) {
                    found.special.push(path);
                }
            }
            // A file, through any symlinks, or a symlink to nothing, which fails as missing.
            _ => {
                if is_audio(&path) {
                    found.files.push(path);
                }
            }
        }
    }
    Ok(())
}

/// "1 pipe, socket or device", or as many as there are.
pub fn special_count(count: usize) -> String {
    if count == 1 {
        "1 pipe, socket or device".to_string()
    } else {
        format!("{count} pipes, sockets or devices")
    }
}

/// Every audio file named or under a folder named in `paths`. A hidden folder named there counts.
pub fn audio_files(paths: &[PathBuf]) -> io::Result<Found> {
    let mut found = Found::default();
    let mut seen = Seen::new();
    for path in paths {
        match fs::metadata(path) {
            Ok(metadata) if metadata.is_dir() => walk(path, &mut found, &mut seen)?,
            Ok(metadata) if metadata.is_file() => found.files.push(path.clone()),
            Ok(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "{}: not a file of music, but a pipe, socket or device",
                        crate::text::shown(path)
                    ),
                ));
            }
            Err(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{}: no such file or folder", crate::text::shown(path)),
                ));
            }
        }
    }
    found.files.sort();
    found.files.dedup();
    found.hidden.sort();
    found.special.sort();
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Temp(PathBuf);

    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn touch(path: PathBuf) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"").unwrap();
    }

    #[test]
    fn finds_audio_and_skips_what_the_nas_keeps_for_itself() {
        let temp =
            Temp(std::env::temp_dir().join(format!("draudio-library-{}", std::process::id())));
        let root = temp.0.clone();
        touch(root.join("Artist/Album/02 Song.MP3"));
        touch(root.join("Artist/Album/01 Song.flac"));
        touch(root.join("Artist/Album/cover.jpg"));
        touch(root.join("Artist/Album/._01 Song.flac"));
        touch(root.join("Artist/@eaDir/thumb.flac"));
        touch(root.join("#recycle/old.mp3"));
        touch(root.join(".hidden/song.flac"));
        touch(root.join("loose.m4a"));

        let found = audio_files(std::slice::from_ref(&root)).unwrap();
        assert_eq!(found.hidden, [root.join(".hidden")]);
        let names: Vec<_> = found
            .files
            .iter()
            .map(|path| {
                path.strip_prefix(&root)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            names,
            [
                "Artist/Album/01 Song.flac",
                "Artist/Album/02 Song.MP3",
                "loose.m4a"
            ]
        );
    }

    #[test]
    fn albums_can_start_with_a_dot() {
        for name in ["...And Then Some", ".5 The Half Measure", "..", ".", ".357"] {
            assert!(!is_hidden(name), "{name}");
        }
        for name in [".cache", ".Trash-1000", ".git", ".日本語"] {
            assert!(is_hidden(name), "{name}");
        }
    }

    #[test]
    fn a_hidden_folder_named_on_the_command_line_counts() {
        let temp =
            Temp(std::env::temp_dir().join(format!("draudio-hidden-{}", std::process::id())));
        let hidden = temp.0.join(".hack");
        touch(hidden.join("01.flac"));
        touch(temp.0.join("...And Then Some/01.flac"));
        let found = audio_files(std::slice::from_ref(&temp.0)).unwrap();
        assert_eq!(found.files, [temp.0.join("...And Then Some/01.flac")]);
        assert_eq!(found.hidden, std::slice::from_ref(&hidden));
        let found = audio_files(std::slice::from_ref(&hidden)).unwrap();
        assert_eq!(found.files, [hidden.join("01.flac")]);
    }

    #[test]
    fn a_path_that_isnt_there_is_an_error() {
        assert!(audio_files(&[PathBuf::from("/no/such/place")]).is_err());
    }

    #[test]
    fn pipes_sockets_and_devices_are_left_out() {
        let temp =
            Temp(std::env::temp_dir().join(format!("draudio-special-{}", std::process::id())));
        let album = temp.0.join("Album");
        touch(album.join("01.flac"));
        let socket = album.join("02.flac");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let device = album.join("03.flac");
        std::os::unix::fs::symlink("/dev/null", &device).unwrap();
        let nowhere = album.join("04.flac");
        std::os::unix::fs::symlink(album.join("missing"), &nowhere).unwrap();

        let found = audio_files(std::slice::from_ref(&temp.0)).unwrap();
        assert_eq!(found.files, [album.join("01.flac"), nowhere]);
        assert_eq!(found.special, [socket.clone(), device]);
        let error = audio_files(&[socket]).unwrap_err();
        assert!(
            error.to_string().contains("pipe, socket or device"),
            "{error}"
        );
    }

    #[test]
    fn a_symlink_back_up_the_tree_is_walked_once() {
        let temp = Temp(std::env::temp_dir().join(format!("draudio-loop-{}", std::process::id())));
        touch(temp.0.join("Artist/Album/01.flac"));
        std::os::unix::fs::symlink(&temp.0, temp.0.join("Artist/Album/back")).unwrap();
        std::os::unix::fs::symlink(temp.0.join("Artist"), temp.0.join("Same artist")).unwrap();
        let found = audio_files(std::slice::from_ref(&temp.0)).unwrap();
        assert_eq!(found.files.len(), 1, "{:?}", found.files);
    }
}
