//! Files read whole for their check, held to a share of the memory there is.
//!
//! An MP3, FLAC, Ogg or WavPack file is read whole, so that one read feeds its structure check,
//! its decode and the listening. With a job each, a folder of disc images or long recordings at a
//! high rate would hold hundreds of megabytes a job, which a small machine, or a container with a
//! limit of its own, doesn't have. So what's held at once is kept to half the memory there was
//! room for when the first file was read, and a job whose file wouldn't fit waits for the others
//! to let go of theirs. One file is always let through, however large, or it would wait for good.

use std::fs::{self, File};
use std::io::{self, Read};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Condvar, LazyLock, Mutex, MutexGuard, PoisonError};

static BUDGET: LazyLock<Budget> =
    LazyLock::new(|| Budget::new(room().map_or(u64::MAX, |bytes| bytes / 2)));

/// A file's bytes, read whole, holding their share of the budget until they're dropped.
pub struct Whole {
    bytes: Vec<u8>,
    _held: Held<'static>,
}

impl Deref for Whole {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.bytes
    }
}

/// Reads all of `path`, once there's room in the budget for it.
pub fn read(path: &Path) -> io::Result<Whole> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let held = BUDGET.hold(len);
    let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
    file.read_to_end(&mut bytes)?;
    Ok(Whole { bytes, _held: held })
}

/// So many bytes, shared out to whoever asks, waiting while they're all taken.
struct Budget {
    limit: u64,
    held: Mutex<u64>,
    freed: Condvar,
}

/// A share of a budget, given back when it's dropped.
struct Held<'a> {
    budget: &'a Budget,
    bytes: u64,
}

impl Budget {
    fn new(limit: u64) -> Budget {
        Budget {
            limit,
            held: Mutex::new(0),
            freed: Condvar::new(),
        }
    }

    // Nothing panics while the lock is held, but a poisoned lock still counts right.
    fn lock(&self) -> MutexGuard<'_, u64> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hold(&self, bytes: u64) -> Held<'_> {
        let mut held = self.lock();
        while *held > 0 && held.saturating_add(bytes) > self.limit {
            held = self
                .freed
                .wait(held)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *held = held.saturating_add(bytes);
        Held {
            budget: self,
            bytes,
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        let mut held = self.budget.lock();
        *held = held.saturating_sub(self.bytes);
        self.budget.freed.notify_all();
    }
}

/// How much memory there's room for: what the system has available, or less under a limit of
/// the control group draudio runs in, or any it's in, such as a container's.
pub(super) fn room() -> Option<u64> {
    let system = fs::read_to_string("/proc/meminfo")
        .ok()
        .and_then(|text| mem_available(&text));
    let limited = fs::read_to_string("/proc/self/cgroup")
        .ok()
        .and_then(|text| own_group(&text))
        .and_then(|group| room_under(Path::new("/sys/fs/cgroup"), &group));
    match (system, limited) {
        (Some(system), Some(limited)) => Some(system.min(limited)),
        (system, limited) => system.or(limited),
    }
}

/// `MemAvailable` from `/proc/meminfo`, in bytes.
fn mem_available(meminfo: &str) -> Option<u64> {
    let line = meminfo
        .lines()
        .find(|line| line.starts_with("MemAvailable:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    kib.checked_mul(1024)
}

/// The control group `/proc/self/cgroup` puts draudio in, under cgroup v2.
fn own_group(cgroup: &str) -> Option<PathBuf> {
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    Some(PathBuf::from(path.trim().trim_start_matches('/')))
}

/// The least room left under the memory limit of `group` or any group it's in, below `root`, or
/// None if none of them has a limit.
fn room_under(root: &Path, group: &Path) -> Option<u64> {
    let number = |dir: &Path, name: &str| -> Option<u64> {
        fs::read_to_string(dir.join(name)).ok()?.trim().parse().ok()
    };
    group
        .ancestors()
        .filter_map(|group| {
            let dir = root.join(group);
            // `max` means no limit, and doesn't read as a number.
            let max = number(&dir, "memory.max")?;
            let current = number(&dir, "memory.current").unwrap_or(0);
            // Files read are cached in `memory.current` too, up to the limit, but the cache is
            // given back as soon as it's needed, so it's room all the same.
            let cache = fs::read_to_string(dir.join("memory.stat"))
                .map(|stat| cached(&stat))
                .unwrap_or(0);
            Some(max.saturating_sub(current.saturating_sub(cache)))
        })
        .min()
}

/// How much of a control group's memory is files cached, from its `memory.stat`.
fn cached(stat: &str) -> u64 {
    stat.lines()
        .filter_map(|line| line.split_once(' '))
        .filter(|(key, _)| matches!(*key, "active_file" | "inactive_file"))
        .filter_map(|(_, value)| value.trim().parse::<u64>().ok())
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn a_file_waits_while_the_budget_is_taken() {
        let budget: &'static Budget = Box::leak(Box::new(Budget::new(100)));
        let first = budget.hold(60);
        let (sent, got) = mpsc::channel();
        let waiting = thread::spawn(move || {
            let second = budget.hold(60);
            sent.send(()).unwrap();
            drop(second);
        });
        assert!(
            got.recv_timeout(Duration::from_millis(200)).is_err(),
            "the second waits"
        );
        drop(first);
        got.recv_timeout(Duration::from_secs(10))
            .expect("the second goes once the first is let go of");
        waiting.join().unwrap();
        // Room for both at once.
        let (a, b) = (budget.hold(40), budget.hold(60));
        assert_eq!(*budget.lock(), 100);
        drop((a, b));
        assert_eq!(*budget.lock(), 0);
    }

    #[test]
    fn a_file_larger_than_the_budget_goes_alone() {
        let budget = Budget::new(100);
        let large = budget.hold(1_000);
        assert_eq!(*budget.lock(), 1_000);
        drop(large);
        assert_eq!(*budget.lock(), 0);
    }

    #[test]
    fn the_room_there_is_is_read() {
        let meminfo = "MemTotal:       65536000 kB\nMemFree:  100 kB\nMemAvailable:   1000 kB\n";
        assert_eq!(mem_available(meminfo), Some(1_024_000));
        assert_eq!(mem_available("MemTotal: 5 kB\n"), None);
        assert_eq!(
            own_group("0::/user.slice/app.scope\n"),
            Some(PathBuf::from("user.slice/app.scope"))
        );
        assert_eq!(own_group("0::/\n"), Some(PathBuf::from("")));
        assert_eq!(own_group("12:memory:/old\n"), None);
        assert!(room().is_some_and(|bytes| bytes > 0));
    }

    #[test]
    fn the_tightest_limit_over_a_group_counts() {
        let root = std::env::temp_dir().join(format!("draudio-cgroup-{}", std::process::id()));
        let leaf = Path::new("outer/inner");
        fs::create_dir_all(root.join(leaf)).unwrap();
        let put = |dir: &str, max: &str, current: &str| {
            fs::write(root.join(dir).join("memory.max"), max).unwrap();
            fs::write(root.join(dir).join("memory.current"), current).unwrap();
        };
        put("", "max\n", "999999\n");
        put("outer", "1000\n", "400\n");
        put("outer/inner", "max\n", "100\n");
        assert_eq!(room_under(&root, leaf), Some(600));
        put("outer/inner", "500\n", "100\n");
        assert_eq!(room_under(&root, leaf), Some(400));
        put("outer", "max\n", "0\n");
        put("outer/inner", "max\n", "0\n");
        assert_eq!(room_under(&root, leaf), None, "no limit anywhere");
        // A group full of files it has read still has room: the cache is given back.
        put("outer", "1000\n", "1000\n");
        let stat = "anon 300\nfile 700\nactive_file 200\ninactive_file 500\nshmem 0\n";
        fs::write(root.join("outer/memory.stat"), stat).unwrap();
        assert_eq!(room_under(&root, leaf), Some(700));
        assert_eq!(cached(stat), 700);
        assert_eq!(cached("anon 5\n"), 0);
        fs::remove_dir_all(&root).unwrap();
    }
}
