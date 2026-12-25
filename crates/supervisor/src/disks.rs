//! How a job's root is put together from the image and the job's own disk, and what the guest's kernel does with what
//! the job writes there.
//!
//! The disk goes with its machine, so nothing on it has to outlive a power cut. What reaches it costs every machine of
//! the host, though: they share one disk, on a cloud VM a network one with a throughput limit, and the monitor writes
//! past the host's page cache. On 2026-12-24 five jobs that started together wrote 17 GB in three minutes, each write
//! waited 130 to 157 ms, and a test's database could not migrate within 30 s. So the guest asks for no flush
//! ([`SCRATCH_OPTIONS`]), does not write out what is left when the job is over (`sys::power_off`), and in a job without
//! Docker keeps written files in its own memory while there is room ([`writeback`]).

/// The mount options of the job's disk. `barrier=0`: an `fsync` still writes the file's data, but no longer asks the host
/// to flush its disk, which waits behind every other machine's writes. `noinit_itable`: the disk reads as zeros already.
pub const SCRATCH_OPTIONS: &str = "noinit_itable,barrier=0";

/// The kernel's writeback settings, under `/proc/sys/vm`, in the order they are written. The kernel starts to write
/// files out at 10% of the memory it could use for them, or once they are 30 s old: a file a job makes and deletes, or
/// leaves behind at its end, went to the disk for nothing. Here it starts at 60%, and never for age within a job's
/// time. Above `dirty_ratio` a job's writes wait for the disk, as before. Written pages still make room when the job's
/// memory runs short: the kernel writes them out then. They hold for every disk of the machine; the job's cache,
/// which is kept, is left little of it ([`SCRATCH_SHARE`]).
///
/// A Docker job keeps the kernel's own settings. A container with its own memory limit filled it with files the disk had
/// not taken, 280 of 512 MB, and was then stopped for wanting memory: its soft limit (`memory::soft_limit`) slows it
/// down, but not for as long as a slow disk needs for that much. 4 of 120 such containers were stopped on a disk of 10
/// to 20 MB a second, and none of 48 with the kernel's settings, which leave 80 MB.
#[must_use]
pub fn writeback(docker: bool) -> &'static [(&'static str, &'static str)] {
    if docker {
        return &[];
    }
    &[
        ("vm/dirty_ratio", "75"),
        ("vm/dirty_background_ratio", "60"),
        ("vm/dirty_expire_centisecs", "2160000"),
    ]
}

/// How much of [`writeback`]'s limits is the job's disk's own, in percent (its `bdi/min_ratio`; the kernel takes less
/// than 100). The kernel shares the limits among disks by how much each wrote lately, so one that wrote nothing yet has
/// next to none: the first write past the limit then sends out everything (1 MB of 1,200 stayed in memory), not what is
/// over. The rest is for the job's cache, which outlives the job: the kernel writes most of it out as the job goes. Not
/// all: a disk may always hold back up to an eighth of the room left below the limit (`__wb_calc_thresh`), hundreds of
/// MB in an idle guest, and the job's end writes those out while the host hears from the guest (`linux::cache::let_go`).
pub const SCRATCH_SHARE: &str = "99";

/// The overlay's options: the image below, the job's disk above.
///
/// The two are file systems of their own (erofs and ext4), and the guest's kernel leaves `xino` off then. A folder's
/// inode number is then made up each time the kernel loads it, so one dropped under memory pressure comes back with
/// another, and a program that compares inode numbers takes it for another folder: a test of codefusion's failed so.
/// `xino=on` gives every file and folder the number it has on its layer, with the layer in the high bits: the same
/// for as long as the job runs.
pub fn overlay_options(lower: &str, upper: &str, work: &str) -> String {
    format!("lowerdir={lower},upperdir={upper},workdir={work},xino=on")
}
