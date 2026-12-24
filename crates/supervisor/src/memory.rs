//! What a job holds of memory without the page cache the kernel can drop, from its cgroup's `memory.current` and
//! `memory.stat`.
//!
//! Subtracted: `active_file` and `inactive_file`, the file pages on the kernel's lists to reclaim. Kept counted:
//! `shmem` (tmpfs, shared memory; on the anonymous lists, droppable only to swap, which a guest has none of), so
//! this is not `memory.current` less `file`, which holds `shmem`; and `slab_reclaimable` (dentries and inodes),
//! because the kernel frees it only through its shrinkers, never the part in use, and a build that walks many files
//! holds much of it for as long as it runs. Counting it makes the number at most a little high, and the number
//! decides whether a job fits a smaller machine: too low is the error that costs a job.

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

/// Files a job may have unwritten before its memory is given a soft limit: the disk takes this much in seconds. The
/// limit goes once half of it is left, so it does not come and go.
const UNWRITTEN: u64 = 64 << 20;

/// The job's soft limit (`memory.high`) while it has files the disk has not taken (`file_dirty` and `file_writeback`
/// of `memory.stat`), given whether it has one now; `None` for no soft limit.
///
/// The kernel cannot give such a file's memory to the job before the disk took it, and at the hard limit it soon gives
/// up waiting and stops the job's largest process. Over the soft limit it slows the job down instead, for as long as
/// the disk needs. Without unwritten files the job gets its whole limit at full speed.
#[must_use]
pub fn soft_limit(limit: u64, stat: &str, now: bool) -> Option<u64> {
    let unwritten = stat_value(stat, "file_dirty")?.saturating_add(stat_value(stat, "file_writeback")?);
    (unwritten > if now { UNWRITTEN / 2 } else { UNWRITTEN }).then(|| limit - limit / 10)
}
