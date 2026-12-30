//! The programs Dr. Audiofile runs, and the oldest of each it works with.
//!
//! The oldest is the newest release there is when Dr. Audiofile is tested, since that's what its
//! checks are proved against. A copy older than that is treated as one that can't be run, and
//! the message says which version was found and which is needed (`docs/SPEC.md` §1).

use std::process::Command;

/// A program, the flag that makes it say its version, and the oldest version that will do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tool {
    pub name: &'static str,
    pub flag: &'static str,
    pub oldest: &'static [u32],
}

pub const RSGAIN: Tool = Tool {
    name: "rsgain",
    flag: "--version",
    oldest: &[3, 8],
};

pub const FLAC: Tool = Tool {
    name: "flac",
    flag: "--version",
    oldest: &[1, 5, 0],
};

pub const FFMPEG: Tool = Tool {
    name: "ffmpeg",
    flag: "-version",
    oldest: &[9, 0],
};

/// FFmpeg 9.0's libavcodec, for a build from FFmpeg's own git, which has no release number:
/// `ffmpeg version N-121234-g1a2b3c4d5e`.
const FFMPEG_LIBAVCODEC: u32 = 63;

impl Tool {
    /// The oldest version, as a release is numbered: `1.5.0`.
    pub fn oldest_shown(&self) -> String {
        dotted(self.oldest)
    }

    /// True if `numbers` is this version or newer. `3.8` and `3.8.0` are the same release.
    pub fn new_enough(&self, numbers: &[u32]) -> bool {
        let length = numbers.len().max(self.oldest.len());
        let padded = |version: &[u32]| {
            let mut padded = version.to_vec();
            padded.resize(length, 0);
            padded
        };
        padded(numbers) >= padded(self.oldest)
    }

    /// What `command` says its version is, as `flac 1.5.0`, if it runs and is new enough.
    /// Otherwise why it won't do, as a phrase: "can't run `flac`".
    pub fn version(&self, command: &str) -> Result<String, String> {
        let output = Command::new(command)
            .arg(self.flag)
            .output()
            .map_err(|_| format!("can't run `{command}`"))?;
        if !output.status.success() {
            return Err(format!("can't run `{command}`"));
        }
        self.judge(command, &String::from_utf8_lossy(&output.stdout))
    }

    /// `version`'s verdict on what the program printed.
    pub fn judge(&self, command: &str, printed: &str) -> Result<String, String> {
        let Some(said) = said_version(printed) else {
            return Err(format!(
                "`{command}` doesn't say which version of {name} it is, and Dr. Audiofile needs \
                 {name} {} or newer",
                self.oldest_shown(),
                name = self.name,
            ));
        };
        let shown = format!("{} {}", self.name, said.word);
        let new_enough = match &said.numbers {
            Some(numbers) => self.new_enough(numbers),
            None if *self == FFMPEG => {
                libavcodec(printed).is_some_and(|major| major >= FFMPEG_LIBAVCODEC)
            }
            None => false,
        };
        if new_enough {
            Ok(shown)
        } else {
            Err(format!(
                "`{command}` is {shown}, and Dr. Audiofile needs {} {} or newer",
                self.name,
                self.oldest_shown()
            ))
        }
    }
}

fn dotted(numbers: &[u32]) -> String {
    numbers
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// The word a program gives as its version, and the numbers it starts with, if it does.
struct Said<'a> {
    word: &'a str,
    numbers: Option<Vec<u32>>,
}

/// The version in the first line that has one. After the word `version` if there is one, as
/// FFmpeg has it (`ffmpeg version 9.0.2 Copyright...`, or `n9.0.2-14-g...` from a build of a
/// release's git branch), or else the first word to start with a digit (`flac 1.5.0`, and
/// `rsgain 3.8 - using:` once its colours are taken off).
fn said_version(printed: &str) -> Option<Said<'_>> {
    printed.lines().find_map(|line| {
        let words: Vec<&str> = line.split_whitespace().collect();
        let word = match words.iter().position(|&word| word == "version") {
            Some(at) => *words.get(at + 1)?,
            None => *words.iter().find(|word| {
                word.trim_start_matches(|c: char| !c.is_ascii_alphanumeric())
                    .starts_with(|c: char| c.is_ascii_digit())
            })?,
        };
        let word = word.trim_start_matches(|c: char| !c.is_ascii_alphanumeric());
        Some(Said {
            word,
            numbers: numbers(word.strip_prefix('n').unwrap_or(word)),
        })
    })
}

/// The dotted numbers a version starts with: `9.0.2` from `9.0.2-6+b1`. None if it doesn't start
/// with one, as a build from git's `N-121234-g...` doesn't.
fn numbers(word: &str) -> Option<Vec<u32>> {
    let leading = word
        .split(|c: char| !c.is_ascii_digit() && c != '.')
        .next()?;
    let numbers: Option<Vec<u32>> = leading
        .split('.')
        .filter(|part| !part.is_empty())
        .map(|part| part.parse().ok())
        .collect();
    numbers.filter(|numbers| !numbers.is_empty())
}

/// libavcodec's major version, from `libavcodec     63.  1.102 / 63.  1.102`.
fn libavcodec(printed: &str) -> Option<u32> {
    printed
        .lines()
        .find_map(|line| line.trim_start().strip_prefix("libavcodec"))?
        .trim_start()
        .split('.')
        .next()?
        .trim()
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    const FFMPEG_9: &str = "ffmpeg version 9.0.2 Copyright (c) 2000-2026 the FFmpeg developers\n\
        built with gcc 16 (GCC)\n\
        libavutil      61.  1.102 / 61.  1.102\n\
        libavcodec     63.  1.102 / 63.  1.102\n";

    #[test]
    fn the_newest_releases_will_do() {
        assert_eq!(
            FFMPEG.judge("ffmpeg", FFMPEG_9),
            Ok("ffmpeg 9.0.2".to_string())
        );
        assert_eq!(
            FLAC.judge("flac", "flac 1.5.0\n"),
            Ok("flac 1.5.0".to_string())
        );
        let rsgain = "\x1b[1;32mrsgain\x1b[0m 3.8 - using:\n  libebur128 1.2.6\n";
        assert_eq!(
            RSGAIN.judge("rsgain", &crate::rsgain::strip_ansi(rsgain)),
            Ok("rsgain 3.8".to_string())
        );
    }

    #[test]
    fn an_older_release_wont_and_says_what_will() {
        let ubuntu = "ffmpeg version 8.0.1-3ubuntu2 Copyright (c) 2000-2025 the FFmpeg developers\n\
            libavcodec     62. 11.100 / 62. 11.100\n";
        assert_eq!(
            FFMPEG.judge("ffmpeg", ubuntu),
            Err(
                "`ffmpeg` is ffmpeg 8.0.1-3ubuntu2, and Dr. Audiofile needs ffmpeg 9.0 or newer"
                    .to_string()
            )
        );
        assert_eq!(
            FLAC.judge("/usr/bin/flac", "flac 1.4.3\n"),
            Err(
                "`/usr/bin/flac` is flac 1.4.3, and Dr. Audiofile needs flac 1.5.0 or newer"
                    .to_string()
            )
        );
        assert!(RSGAIN.judge("rsgain", "rsgain 3.6 - using:\n").is_err());
        assert!(RSGAIN.judge("rsgain", "rsgain 3.7.9 - using:\n").is_err());
    }

    #[test]
    fn newer_releases_and_patches_will_do() {
        assert!(
            FFMPEG
                .judge("ffmpeg", "ffmpeg version 9.0 Copyright\n")
                .is_ok()
        );
        assert!(
            FFMPEG
                .judge("ffmpeg", "ffmpeg version 10.1.1 Copyright\n")
                .is_ok()
        );
        assert!(FLAC.judge("flac", "flac 1.5\n").is_ok());
        assert!(FLAC.judge("flac", "flac 1.10.0\n").is_ok());
        assert!(RSGAIN.judge("rsgain", "rsgain 3.8.1 - using:\n").is_ok());
        assert!(RSGAIN.judge("rsgain", "rsgain 4.0 - using:\n").is_ok());
    }

    #[test]
    fn a_build_from_a_release_branch_is_that_release() {
        // As BtbN's builds say it. The first word to start with a digit is the copyright's years.
        let branch = "ffmpeg version n9.0.2-14-g0a1b2c3d4e-20261101 Copyright (c) 2000-2026\n";
        assert_eq!(
            FFMPEG.judge("ffmpeg", branch),
            Ok("ffmpeg n9.0.2-14-g0a1b2c3d4e-20261101".to_string())
        );
        let old = "ffmpeg version n8.1.3-2-gffffffffff-20261001 Copyright (c) 2000-2026\n";
        assert!(FFMPEG.judge("ffmpeg", old).is_err());
    }

    #[test]
    fn a_build_from_ffmpegs_git_goes_by_its_libavcodec() {
        let master = |libavcodec: &str| {
            format!(
                "ffmpeg version N-121234-g1a2b3c4d5e-20261110 Copyright (c) 2000-2026\n\
                 libavcodec     {libavcodec} / {libavcodec}\n"
            )
        };
        assert!(FFMPEG.judge("ffmpeg", &master("63.  4.100")).is_ok());
        assert!(FFMPEG.judge("ffmpeg", &master("62. 28.100")).is_err());
        let unsaid = "ffmpeg version N-121234-g1a2b3c4d5e Copyright (c) 2000-2026\n";
        assert!(FFMPEG.judge("ffmpeg", unsaid).is_err());
    }

    #[test]
    fn a_version_that_cant_be_read_wont_do() {
        assert_eq!(
            FLAC.judge("myflac", "nothing to see\n"),
            Err(
                "`myflac` doesn't say which version of flac it is, and Dr. Audiofile needs flac \
                 1.5.0 or newer"
                    .to_string()
            )
        );
        // A build from git with no number, which can't be told from an old one.
        assert!(FLAC.judge("flac", "flac git-1a2b3c4\n").is_err());
        assert!(RSGAIN.judge("rsgain", "rsgain - using:\n").is_err());
    }

    #[test]
    fn a_program_that_isnt_there_cant_be_run() {
        assert_eq!(
            FLAC.version("/nonexistent/flac"),
            Err("can't run `/nonexistent/flac`".to_string())
        );
    }
}
