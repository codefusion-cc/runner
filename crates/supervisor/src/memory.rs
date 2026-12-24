//! What a job holds of memory without the page cache the kernel can drop, from its cgroup's `memory.current` and
//! `memory.stat`.
//!
//! Subtracted: `active_file` and `inactive_file`, the file pages on the kernel's lists to reclaim. Kept counted:
//! `shmem` (tmpfs, shared memory; on the anonymous lists, droppable only to swap, which a guest has none of), so
//! this is not `memory.current` less `file`, which holds `shmem`; and `slab_reclaimable` (dentries and inodes),
//! because the kernel frees it only through its shrinkers, never the part in use, and a build that walks many files
//! holds much of it for as long as it runs. Counting it makes the number at most a little high, and the number
//! decides whether a job fits a smaller machine: too low is the error that costs a job.

use std::fs;

/// The value of the line `name` in a flat-keyed cgroup file such as `memory.stat`; `None` when the line is missing
/// or not a number.
#[must_use]
pub fn stat_value(stat: &str, name: &str) -> Option<u64> {
    stat.lines().find_map(|line| {
        let (key, value) = line.split_once(' ')?;
        (key == name).then(|| value.trim().parse().ok())?
    })
}

/// The page cache in a cgroup's `memory.stat` the kernel can drop: `active_file` + `inactive_file`. `None` when
/// either line is missing or not a number.
#[must_use]
pub fn droppable_cache(stat: &str) -> Option<u64> {
    stat_value(stat, "active_file")?.checked_add(stat_value(stat, "inactive_file")?)
}

/// What the cgroup holds now without the page cache it can drop: `current` less [`droppable_cache`], never below
/// zero (the two files are not read at the same instant). `None` when `memory.stat` gives no cache.
#[must_use]
pub fn without_cache(current: u64, stat: &str) -> Option<u64> {
    Some(current.saturating_sub(droppable_cache(stat)?))
}

/// The largest reading seen. An unknown reading changes nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Peak(Option<u64>);

impl Peak {
    /// Takes one reading and answers the peak so far.
    pub fn see(&mut self, reading: Option<u64>) -> Option<u64> {
        // `None` orders below every `Some`.
        self.0 = self.0.max(reading);
        self.0
    }

    /// The peak so far, `None` before any known reading.
    #[must_use]
    pub fn get(self) -> Option<u64> {
        self.0
    }
}

/// Files a job may have unwritten before its memory is given a soft limit: the disk takes this much in seconds. A group
/// too small for that much to be little gets it at a sixteenth of its limit. The soft limit goes once half of it is
/// left, so it does not come and go.
const UNWRITTEN: u64 = 64 << 20;

/// The soft limit (`memory.high`) of a group with this hard limit, the job or a container with a limit of its own, while
/// it has files the disk has not taken (`file_dirty` and `file_writeback` of `memory.stat`), given whether it has one
/// now; `None` for no soft limit.
///
/// The kernel cannot give such a file's memory to the group before the disk took it, and at the hard limit it soon gives
/// up waiting and stops the group's largest process. Over the soft limit it slows the job down instead, for as long as
/// the disk needs. Without unwritten files the group gets its whole limit at full speed.
#[must_use]
pub fn soft_limit(limit: u64, stat: &str, now: bool) -> Option<u64> {
    let unwritten = stat_value(stat, "file_dirty")?.saturating_add(stat_value(stat, "file_writeback")?);
    let many = UNWRITTEN.min(limit / 16);
    (unwritten > if now { many / 2 } else { many }).then(|| limit - limit / 10)
}

/// Groups looked at below the Docker daemon's: far more than a job has containers, and no more work than that for a tree
/// a job's own root makes without end.
const GROUPS: usize = 256;

/// The groups below `root` with a hard limit of their own (`memory.max`), each with it: a container started with
/// `--memory`. At the job's own limit or above it the job's soft limit does. The ones nearest to `root` first, at most
/// [`GROUPS`] looked at, and one folder open at a time however deep they are.
#[must_use]
pub fn own_limits(root: &str, job: u64) -> Vec<(String, u64)> {
    let mut found = Vec::new();
    let mut groups = vec![root.to_string()];
    let mut next = 0;
    while next < groups.len() {
        for entry in fs::read_dir(&groups[next]).into_iter().flatten().flatten() {
            if groups.len() > GROUPS {
                break;
            }
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                let below = format!("{}/{}", groups[next], entry.file_name().to_string_lossy());
                let limit = fs::read_to_string(format!("{below}/memory.max")).unwrap_or_default();
                if let Some(limit) = limit.trim().parse().ok().filter(|&limit| limit < job) {
                    found.push((below.clone(), limit));
                }
                groups.push(below);
            }
        }
        next += 1;
    }
    found
}

/// Whether a group's soft limit is the supervisor's to set, given what its `memory.high` says and what the supervisor
/// set there last: nobody's, or still that one. The kernel keeps whole pages, of 64 KB at most.
#[must_use]
pub fn may_set(high: &str, ours: Option<u64>) -> bool {
    match ours {
        None => high.trim() == "max",
        Some(bytes) => high
            .trim()
            .parse()
            .is_ok_and(|high: u64| high <= bytes && bytes - high < 64 << 10),
    }
}
