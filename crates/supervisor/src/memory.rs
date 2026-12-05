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
