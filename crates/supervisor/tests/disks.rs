use cf_supervisor::disks::{SCRATCH_OPTIONS, SCRATCH_SHARE, overlay_options, writeback};

/// The kernel reads the options as a comma-separated list: each of the job's root.
fn options(text: &str) -> Vec<&str> {
    text.split(',').collect()
}

#[test]
fn the_root_keeps_its_inode_numbers_and_its_layers() {
    let text = overlay_options("/mnt/image", "/mnt/scratch/upper", "/mnt/scratch/work");
    let mut listed = options(&text);
    listed.sort_unstable();
    assert_eq!(
        listed,
        [
            "lowerdir=/mnt/image",
            "upperdir=/mnt/scratch/upper",
            "workdir=/mnt/scratch/work",
            "xino=on",
        ]
    );
}

#[test]
fn the_jobs_disk_asks_for_no_flush() {
    let listed = options(SCRATCH_OPTIONS);
    assert!(listed.contains(&"barrier=0"), "{listed:?}");
    assert!(listed.contains(&"noinit_itable"), "{listed:?}");
}

#[test]
fn files_stay_in_memory_for_a_whole_job_and_writers_still_have_a_limit() {
    let value = |name: &str| -> u64 {
        let found: Vec<_> = writeback(false)
            .iter()
            .filter(|(path, _)| *path == name)
            .collect();
        assert_eq!(found.len(), 1, "{name}");
        found[0].1.parse().expect("a number")
    };
    let (background, limit) = (value("vm/dirty_background_ratio"), value("vm/dirty_ratio"));
    // The kernel takes half the limit for a background share that is not under it.
    assert!(background < limit, "{background} is not under {limit}");
    assert!(background > 10 && limit < 100, "{background} {limit}");
    // The kernel refuses a share of 100.
    assert!(SCRATCH_SHARE.parse::<u8>().is_ok_and(|share| share < 100));
    // The longest job a host may allow is 6 hours unless its owner says more; a file's age is in hundredths of a second.
    assert!(value("vm/dirty_expire_centisecs") >= 6 * 3600 * 100);
}

/// A container with a small limit of its own would fill it with files the disk has not taken.
#[test]
fn a_docker_job_keeps_the_kernels_own_writeback() {
    assert_eq!(writeback(true), []);
}
