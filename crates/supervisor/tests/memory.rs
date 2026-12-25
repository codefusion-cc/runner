//! What a job holds without its droppable page cache, against the kernel's `memory.stat` and the ways it fails.

use cf_supervisor::memory::{Peak, droppable_cache, may_set, own_limits, soft_limit, without_cache};
use proptest::prelude::*;
use std::fs;
use std::path::PathBuf;

const MIB: u64 = 1 << 20;

/// A cgroup v2 `memory.stat` as a 6.x kernel writes it, cut to the lines that matter and a few around them.
fn stat(active_file: u64, inactive_file: u64, shmem: u64) -> String {
    format!(
        "anon 734003200\nfile {}\nkernel 41943040\nshmem {shmem}\nslab_reclaimable 20971520\n\
         inactive_anon 700000000\nactive_anon 34003200\ninactive_file {inactive_file}\nactive_file {active_file}\n\
         unevictable 0\n",
        active_file + inactive_file + shmem
    )
}

#[test]
fn the_droppable_cache_is_active_and_inactive_file_and_not_shmem() {
    // A live cf-4g job: 3.45 GB held, 2.78 GB of it cache, of which tmpfs holds 100 MiB.
    let text = stat(2000 * MIB, 650 * MIB, 100 * MIB);
    assert_eq!(droppable_cache(&text), Some(2650 * MIB));
    assert_eq!(without_cache(3450 * MIB, &text), Some(800 * MIB));
}

#[test]
fn a_cache_larger_than_what_is_held_never_goes_below_zero() {
    // The two files are read at different instants: the cache can have grown past `memory.current` in between.
    let text = stat(3 << 30, 1 << 30, 0);
    assert_eq!(without_cache(1 << 30, &text), Some(0));
    assert_eq!(without_cache(4 << 30, &text), Some(0));
    assert_eq!(without_cache((4 << 30) + 1, &text), Some(1));
}

#[test]
fn a_missing_or_malformed_stat_is_unknown_and_never_zero_cache() {
    for text in [
        "",
        "anon 5\nfile 9\n",
        "active_file 5\n",
        "inactive_file 5\n",
        "active_file x\ninactive_file 5\n",
        "active_file -5\ninactive_file 5\n",
        "active_file 5\ninactive_file 18446744073709551616\n",
        "active_file\ninactive_file 5\n",
        // A longer key that begins with the name is another key.
        "active_file_x 5\ninactive_file 5\n",
    ] {
        assert_eq!(droppable_cache(text), None, "{text:?}");
        assert_eq!(without_cache(1 << 30, text), None, "{text:?}");
    }
    // Two values that add past u64 are not a reading either.
    let huge = format!("active_file {}\ninactive_file 1\n", u64::MAX);
    assert_eq!(droppable_cache(&huge), None);
    assert_eq!(droppable_cache("active_file 0\ninactive_file 0\n"), Some(0));
    assert_eq!(droppable_cache("active_file 7 \ninactive_file 3\n"), Some(10));
}

#[test]
fn the_peak_is_the_largest_reading_not_the_last() {
    let mut peak = Peak::default();
    assert_eq!(peak.get(), None, "a job shorter than a heartbeat has no reading");
    assert_eq!(peak.see(None), None, "nothing known yet");
    assert_eq!(peak.see(Some(300 * MIB)), Some(300 * MIB));
    assert_eq!(peak.see(Some(900 * MIB)), Some(900 * MIB));
    assert_eq!(peak.see(Some(400 * MIB)), Some(900 * MIB));
    assert_eq!(
        peak.see(None),
        Some(900 * MIB),
        "an unknown reading forgets nothing"
    );
    assert_eq!(peak.see(Some(0)), Some(900 * MIB));
    assert_eq!(peak.see(Some(900 * MIB + 1)), Some(900 * MIB + 1));
    assert_eq!(peak.get(), Some(900 * MIB + 1), "looking changes nothing");
}

proptest! {
    #[test]
    fn the_peak_is_the_most_of_every_known_reading(readings in proptest::collection::vec(proptest::option::of(any::<u64>()), 0..50)) {
        let mut peak = Peak::default();
        let mut last = None;
        for reading in &readings {
            last = peak.see(*reading);
        }
        prop_assert_eq!(last, readings.iter().flatten().max().copied());
    }

    #[test]
    fn without_cache_is_at_most_what_is_held(current in any::<u64>(), active in any::<u32>(), inactive in any::<u32>(), shmem in any::<u32>()) {
        let text = stat(u64::from(active), u64::from(inactive), u64::from(shmem));
        let held = without_cache(current, &text).expect("a whole stat");
        prop_assert!(held <= current);
        prop_assert_eq!(held, current.saturating_sub(u64::from(active) + u64::from(inactive)));
    }
}

#[test]
fn a_job_is_slowed_only_while_the_disk_owes_it_memory() {
    let unwritten =
        |dirty: u64, writeback: u64| format!("anon 1\nfile_dirty {dirty}\nfile_writeback {writeback}\n");
    let limit = 3750 * MIB;
    // Nothing unwritten, or as much as the disk takes at once: the whole limit at full speed.
    assert_eq!(soft_limit(limit, &unwritten(0, 0), false), None);
    assert_eq!(soft_limit(limit, &unwritten(64 * MIB, 0), false), None);
    // One page more, waiting or on its way, counts the same.
    assert_eq!(
        soft_limit(limit, &unwritten(64 * MIB + 4096, 0), false),
        Some(3375 * MIB)
    );
    assert_eq!(
        soft_limit(limit, &unwritten(4096, 64 * MIB), false),
        Some(3375 * MIB)
    );
    assert_eq!(
        soft_limit(limit, &unwritten(u64::MAX, u64::MAX), false),
        Some(3375 * MIB)
    );
    // One that has a soft limit keeps it until half is left.
    assert_eq!(
        soft_limit(limit, &unwritten(32 * MIB + 4096, 0), true),
        Some(3375 * MIB)
    );
    assert_eq!(soft_limit(limit, &unwritten(32 * MIB, 0), true), None);
    // A container's small limit: what is little for a job fills it, so its share counts, a sixteenth.
    let small = 160 * MIB;
    assert_eq!(soft_limit(small, &unwritten(10 * MIB, 0), false), None);
    assert_eq!(
        soft_limit(small, &unwritten(10 * MIB, 4096), false),
        Some(144 * MIB)
    );
    assert_eq!(
        soft_limit(small, &unwritten(5 * MIB + 4096, 0), true),
        Some(144 * MIB)
    );
    assert_eq!(soft_limit(small, &unwritten(5 * MIB, 0), true), None);
    // From 1 GiB on it is the job's figure again.
    assert_eq!(soft_limit(1024 * MIB, &unwritten(64 * MIB, 0), false), None);
    assert_eq!(soft_limit(0, &unwritten(0, 0), false), None);
    // A kernel that does not say: no soft limit, never one that stays.
    assert_eq!(soft_limit(limit, "", false), None);
    assert_eq!(soft_limit(limit, "file_dirty 999999999\n", false), None);
}

/// A folder of groups, each with what its `memory.max` says, gone with the value.
struct Groups(PathBuf);

impl Groups {
    fn new(name: &str) -> Groups {
        let root = std::env::temp_dir().join(format!("cf-groups-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        Groups(root)
    }

    fn with(&self, below: &str, limit: &str) {
        fs::create_dir_all(self.0.join(below)).unwrap();
        fs::write(self.0.join(below).join("memory.max"), limit).unwrap();
    }

    fn found(&self, job: u64) -> Vec<(String, u64)> {
        let root = self.0.to_str().unwrap();
        let mut found: Vec<_> = own_limits(root, job)
            .into_iter()
            .map(|(group, limit)| (group[root.len() + 1..].to_string(), limit))
            .collect();
        found.sort();
        found
    }
}

impl Drop for Groups {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn only_a_limit_below_the_jobs_is_a_containers_own() {
    let job = 1792 * MIB;
    let groups = Groups::new("own");
    // The daemon's own file is no container's.
    groups.with("", "1048576\n");
    groups.with("docker/one", "536870912\n");
    groups.with("docker/one/inner", "268435456\n");
    groups.with("just-below", &format!("{}\n", job - 4096));
    // The job's own limit, and one above it, is the job's to keep.
    groups.with("the-jobs", &job.to_string());
    groups.with("above", &(job + 4096).to_string());
    for (n, text) in ["max\n", "", "-1\n", "12x\n", "18446744073709551616\n"]
        .into_iter()
        .enumerate()
    {
        groups.with(&format!("no-number-{n}"), text);
    }
    fs::write(groups.0.join("a-file"), "1").unwrap();
    let expected = [
        ("docker/one", 512 * MIB),
        ("docker/one/inner", 256 * MIB),
        ("just-below", job - 4096),
    ];
    assert_eq!(
        groups.found(job),
        expected.map(|(group, limit)| (group.to_string(), limit))
    );
    assert_eq!(own_limits("/nowhere/at/all", job), []);
}

#[test]
fn a_tree_a_job_makes_without_end_is_looked_at_only_so_far_and_its_nearest_groups_first() {
    let groups = Groups::new("endless");
    let deep = vec!["d"; 200].join("/");
    fs::create_dir_all(groups.0.join(&deep)).unwrap();
    groups.with(&deep, "1000");
    groups.with("container", "2000");
    assert_eq!(groups.found(MIB), [("container".to_string(), 2000), (deep, 1000)]);
    for n in 0..400 {
        groups.with(&format!("container/{n}"), "3000");
    }
    let found = groups.found(MIB);
    assert_eq!(found[0], ("container".to_string(), 2000));
    assert!((200..=256).contains(&found.len()), "{} groups", found.len());
}

#[test]
fn a_soft_limit_somebody_else_set_is_theirs_before_the_supervisors_and_after() {
    let ours = 483_183_821;
    for (high, set, may) in [
        ("max\n", None, true),
        ("314572800\n", None, false),
        ("0\n", None, false),
        // What the kernel keeps of ours: whole pages of 4 KB, or of 64.
        ("483183821\n", Some(ours), true),
        ("483180544\n", Some(ours), true),
        ("483131392\n", Some(ours), true),
        ("314572800\n", Some(ours), false),
        ("483183822\n", Some(ours), false),
        ("483118285\n", Some(ours), false),
        ("max\n", Some(ours), false),
        // The group is gone.
        ("", None, false),
        ("", Some(ours), false),
    ] {
        assert_eq!(may_set(high, set), may, "{high:?} with {set:?}");
    }
}
