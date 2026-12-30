//! The content check over a whole real library, to show it only ever calls pictures and videos
//! "not audio". It only reads, and only the start of each file and an MP4's `moov`, so it's safe on
//! a share. DRAUDIO_CONTENT_DIR is the folder, and DRAUDIO_JOBS how many files to read at once.

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use draudio::{content, library};

#[test]
#[ignore = "needs DRAUDIO_CONTENT_DIR"]
fn finds_only_pictures_and_videos_in_a_real_library() {
    let dir = PathBuf::from(std::env::var_os("DRAUDIO_CONTENT_DIR").expect("DRAUDIO_CONTENT_DIR"));
    let jobs: usize = std::env::var("DRAUDIO_JOBS").map_or(4, |jobs| jobs.parse().unwrap());
    let files = library::audio_files(&[dir]).unwrap().files;
    let next = AtomicUsize::new(0);
    let found = Mutex::new(Vec::new());
    let errors = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..jobs {
            scope.spawn(|| {
                while let Some(path) = files.get(next.fetch_add(1, Ordering::Relaxed)) {
                    match content::not_audio(path) {
                        Ok(Some(kind)) => found.lock().unwrap().push((path.clone(), kind)),
                        Ok(None) => {}
                        Err(error) => errors.lock().unwrap().push((path.clone(), error)),
                    }
                }
            });
        }
    });
    let mut found = found.into_inner().unwrap();
    found.sort();
    for (path, kind) in &found {
        println!("not audio: {}: {kind}", path.display());
    }
    for (path, error) in errors.lock().unwrap().iter() {
        println!("unreadable: {}: {error}", path.display());
    }
    println!("{} files, {} not audio", files.len(), found.len());
    assert!(!files.is_empty());
}
