//! What macOS jobs of an earlier Runner left: their folders, and a machine whose vm-host is gone. Apple runs at most
//! two macOS machines on a Mac, so one left running would hold a place for good.

use super::store::MacStore;
use cf_vmm::Owner;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant, SystemTime};

/// The vm-host of the job, in its folder: `<pid>-<start>-<boot>` ([`Owner::label`]).
pub const OWNER_FILE: &str = "owner";
/// The framework's process that runs the job's machine, the same way.
pub const MACHINE_FILE: &str = "machine";
/// A folder with no owner yet is one a vm-host is making: left alone this long.
const MAKING: Duration = Duration::from_secs(60);

fn owner_in(folder: &Path, name: &str) -> Option<Owner> {
    Owner::parse(fs::read_to_string(folder.join(name)).ok()?.trim())
}

/// Ends and removes what macOS jobs left whose vm-host no longer runs: the machine, by its process, only while that
/// very process still runs (its number, start and boot), and then the job's folder with its clones and share. A job
/// whose vm-host runs is left to it. Nothing while the store is not there or not this user's alone (0700). Says what
/// it did, a line each, for the log.
pub fn sweep(store: &MacStore) -> Vec<String> {
    let mut said = Vec::new();
    // Only a store of this user's alone: a process named in one others may write is not this Runner's to kill.
    if super::ready::store_private(store.root()).is_err() {
        return said;
    }
    let Ok(entries) = fs::read_dir(store.jobs()) else {
        return said;
    };
    for entry in entries.flatten() {
        let folder = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            let _ = fs::remove_file(&folder);
            continue;
        }
        match owner_in(&folder, OWNER_FILE) {
            Some(owner) if owner.alive() => continue,
            Some(_) => {}
            None => {
                let young = entry
                    .metadata()
                    .and_then(|found| found.modified())
                    .ok()
                    .and_then(|made| SystemTime::now().duration_since(made).ok())
                    .is_none_or(|age| age < MAKING);
                if young {
                    continue;
                }
            }
        }
        said.extend(clear(&folder, &name));
    }
    said
}

/// Ends and removes what one job left once its vm-host is gone: [`sweep`] for that job alone, whatever the folder's
/// age. A folder whose vm-host still runs is left to it. Nothing while the store is not there; a store that is not
/// this user's alone (0700) is refused, with a line that says so.
pub fn clear_job(store: &MacStore, job: &str) -> Vec<String> {
    if fs::symlink_metadata(store.root()).is_err() {
        return Vec::new();
    }
    // A process named in a store others may write is not this Runner's to kill.
    if let Err(why) = super::ready::store_private(store.root()) {
        return vec![format!("what the macOS job {job} left is not cleared: {why}")];
    }
    let folder = store.job(job);
    let alone = fs::symlink_metadata(&folder).is_ok_and(|found| found.is_dir())
        && !owner_in(&folder, OWNER_FILE).is_some_and(|owner| owner.alive());
    if alone { clear(&folder, job) } else { Vec::new() }
}

/// Kills the job's machine, only while that very process runs, and removes its folder. Says what it did.
fn clear(folder: &Path, name: &str) -> Vec<String> {
    let mut said = Vec::new();
    if let Some(machine) = owner_in(folder, MACHINE_FILE)
        && machine.alive()
        && let Ok(pid) = i32::try_from(machine.pid)
    {
        // SAFETY: kill takes two numbers and no pointer; the number is that very process's, checked just now.
        unsafe { libc::kill(pid, libc::SIGKILL) };
        let since = Instant::now();
        while machine.alive() && since.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(20));
        }
        said.push(format!(
            "the macOS machine of {name} ran on without its vm-host: ended (process {pid})"
        ));
    }
    said.push(match remove_job_folder(folder) {
        Ok(()) => format!("the macOS job folder {name} was left behind: removed"),
        Err(error) => format!("the macOS job folder {name} could not be removed: {error}"),
    });
    said
}

/// Removes a job's folder, its share with the registration first, then the clones of the disks. The share is
/// read-only to everyone, its own user included, so it is opened up before.
pub fn remove_job_folder(folder: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let gone = |result: std::io::Result<()>| match result {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    };
    let share = folder.join(super::SHARE);
    // Opened up only when it is the share itself: a link's target is not the job's.
    if fs::symlink_metadata(&share).is_ok_and(|found| found.is_dir()) {
        let _ = fs::set_permissions(&share, fs::Permissions::from_mode(0o700));
    }
    gone(fs::remove_dir_all(&share))?;
    gone(fs::remove_dir_all(folder))
}
