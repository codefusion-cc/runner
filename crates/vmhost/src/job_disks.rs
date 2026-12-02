//! The job disks' own folder (`job_disk_dir`): each Linux job's folder with its disk, and the disks' templates, on a
//! volume of their own in place of the state folder's. The folder is looked at before every job and while the
//! Runner runs: a volume that is not there takes no job, and a job whose disk goes away mid-job ends.

use crate::layout::{Layout, make_dir, private};
use crate::volume::{FileSystem, VOLUMES, file_system, volume_mounted};
use std::fs;
use std::path::{Component, Path, PathBuf};

/// What the job disks' folder is called in what is said of it.
const WHAT: &str = "the job disks";

/// Where the job disks and their templates are when not in the state folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobDisks {
    /// The folder, absolute: `run/<job>/` for each job's machine files and disk, `scratch/` for the templates.
    pub dir: PathBuf,
    /// Where other volumes are mounted ([`VOLUMES`]): a folder under it is on a volume that must be mounted.
    pub volumes: PathBuf,
}

impl JobDisks {
    /// Job disks in `dir`, with other volumes mounted where macOS mounts them.
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            volumes: PathBuf::from(VOLUMES),
        }
    }

    /// `run/`: one folder a running job, gone with it.
    pub fn run(&self) -> PathBuf {
        self.dir.join("run")
    }

    /// `scratch/`: the templates every job's disk is a copy of.
    pub fn scratch(&self) -> PathBuf {
        self.dir.join("scratch")
    }

    /// Whether job disks can be made in the folder now, making it and its `run/` and `scratch/` when the volume is
    /// there. Refused, with the reason in words for the console: a path that is not absolute or goes through `..`
    /// or a link, a volume that is not mounted (whose plain folder in its place is the Mac's own disk), a folder that
    /// is not this user's alone or that others can write, and on macOS one not on APFS, which alone clones a
    /// template into a job's disk at no cost, or on a volume that ignores ownership, where every user may write it.
    /// Never a fallback to the state folder.
    pub fn ready(&self) -> Result<(), String> {
        self.looked_at(true)
    }

    /// [`JobDisks::ready`] without making anything, for `check`: a folder not there yet is one the Runner makes.
    pub fn would_be_ready(&self) -> Result<(), String> {
        self.looked_at(false)
    }

    fn looked_at(&self, make: bool) -> Result<(), String> {
        let dir = &self.dir;
        if !dir.is_absolute() || dir.components().any(|part| part == Component::ParentDir) {
            return Err(format!(
                "{WHAT}' folder {} is not an absolute path without `..`",
                dir.display()
            ));
        }
        volume_mounted(dir, &self.volumes, WHAT)?;
        no_link_on_the_way(dir)?;
        // Before anything is made: a volume that is not APFS gets no folder, and says so rather than what its
        // file system makes of modes.
        #[cfg(target_os = "macos")]
        fits(
            dir,
            self.nearest().and_then(|folder| file_system(&folder)).as_ref(),
        )?;
        for folder in [dir.clone(), self.run(), self.scratch()] {
            if !make && fs::symlink_metadata(&folder).is_err() {
                continue;
            }
            make_dir(&folder).map_err(|error| format!("{WHAT}' folder {}: {error}", folder.display()))?;
            private(&folder)?;
        }
        Ok(())
    }

    /// The file system the job disks are on, by `measure` (its size, its free space) of the nearest folder of theirs
    /// that is there; `None` while the folder's volume is not mounted, or nothing of the folder or its volume is
    /// there yet. Never the Mac's own disk in a volume's place.
    pub fn measured(&self, measure: impl Fn(&Path) -> Option<u64>) -> Option<u64> {
        volume_mounted(&self.dir, &self.volumes, WHAT).ok()?;
        self.nearest().and_then(|folder| measure(&folder))
    }

    /// The folder itself, or the nearest folder above it that is there, on its volume: never above the volume.
    fn nearest(&self) -> Option<PathBuf> {
        let volume = crate::volume::volume_of(&self.dir, &self.volumes);
        self.dir
            .ancestors()
            .take_while(|folder| volume.as_deref().is_none_or(|volume| folder.starts_with(volume)))
            .find(|folder| folder.exists())
            .map(Path::to_path_buf)
    }
}

/// Refuses a path whose nearest folder that is there is reached through a link: the disks would go where the link
/// points, maybe the Mac's own disk, while the settings name the volume.
fn no_link_on_the_way(dir: &Path) -> Result<(), String> {
    let Some(there) = dir
        .ancestors()
        .find(|folder| fs::symlink_metadata(folder).is_ok())
    else {
        return Err(format!(
            "{WHAT}' folder {}: nothing of it is there",
            dir.display()
        ));
    };
    let real = fs::canonicalize(there).map_err(|error| format!("{}: {error}", there.display()))?;
    if real != there {
        return Err(format!(
            "{WHAT}' folder {} goes through a link to {}; name the folder itself",
            dir.display(),
            real.display()
        ));
    }
    Ok(())
}

/// Refuses a file system other than APFS, and one that ignores ownership, where every user is each file's owner.
/// `found`: what macOS says of it, `None` when it would not say.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn fits(dir: &Path, found: Option<&FileSystem>) -> Result<(), String> {
    let Some(found) = found else {
        return Err(format!(
            "{WHAT}' folder {}: macOS does not say what file system it is on",
            dir.display()
        ));
    };
    if found.name != "apfs" {
        return Err(format!(
            "{WHAT}' folder {} is on {}, not APFS: a job's disk is a clone of its template, which APFS alone makes \
             for free",
            dir.display(),
            found.name
        ));
    }
    if found.owners_ignored {
        let volume = found.mounted_on.display();
        return Err(format!(
            "{WHAT}' folder {}: the volume {volume} ignores ownership, so every user of this Mac could change the \
             job disks: turn that off with `sudo diskutil enableOwnership {volume}`",
            dir.display()
        ));
    }
    Ok(())
}

/// Removes what jobs left in the job disks' `run/`: a folder whose job has nothing in the state folder's `run/` (no
/// state, socket or note of its vm-host). The daemon writes the note before the vm-host makes the folder, and a
/// job's folder is removed before its note, so a job that runs never loses its folder here. Nothing without job
/// disks of their own, or while their folder is not ready. Says what it removed, a line each, for the log.
pub fn sweep(layout: &Layout) -> Vec<String> {
    let mut said = Vec::new();
    let Some(disks) = layout.job_disks() else {
        return said;
    };
    if disks.ready().is_err() {
        return said;
    }
    let Ok(entries) = fs::read_dir(disks.run()) else {
        return said;
    };
    let run = layout.run();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let known = ["", ".json", ".sock", ".pid"]
            .iter()
            .any(|suffix| fs::symlink_metadata(run.join(format!("{name}{suffix}"))).is_ok());
        if known {
            continue;
        }
        let path = entry.path();
        let removed = if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            fs::remove_dir_all(&path)
        } else {
            fs::remove_file(&path)
        };
        said.push(match removed {
            Ok(()) => format!("removed {}, which no job has", path.display()),
            Err(error) => format!("{} is no job's and could not be removed: {error}", path.display()),
        });
    }
    said
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// A folder whose path has no link on the way (the temporary folder on macOS is under `/var`, a link).
    fn real(dir: &tempfile::TempDir) -> PathBuf {
        fs::canonicalize(dir.path()).expect("the folder")
    }

    fn disks(dir: PathBuf, volumes: PathBuf) -> JobDisks {
        JobDisks { dir, volumes }
    }

    #[test]
    fn a_folder_on_the_own_disk_is_made_for_this_user_alone_with_run_and_scratch() {
        let dir = tempfile::tempdir().expect("folder");
        let root = real(&dir);
        let jobs = disks(root.join("jobs"), root.join("Volumes"));
        jobs.ready().expect("ready");
        for folder in [jobs.dir.clone(), jobs.run(), jobs.scratch()] {
            let mode = fs::metadata(&folder).expect("made").permissions().mode();
            assert_eq!(mode & 0o777, 0o700, "{}", folder.display());
        }
    }

    #[test]
    fn a_relative_path_or_one_through_dotdot_is_refused_and_nothing_is_made() {
        let dir = tempfile::tempdir().expect("folder");
        let root = real(&dir);
        for path in [PathBuf::from("jobs"), root.join("a/../jobs")] {
            let error = disks(path.clone(), root.join("Volumes")).ready().unwrap_err();
            assert!(error.contains("not an absolute path without `..`"), "{error}");
        }
        assert!(!root.join("a").exists() && !root.join("jobs").exists());
    }

    #[test]
    fn a_volume_that_is_not_mounted_is_refused_and_its_plain_folder_gets_nothing() {
        let dir = tempfile::tempdir().expect("folder");
        let volumes = real(&dir).join("Volumes");
        // What is left of a volume that is not mounted: a plain folder on the Mac's own disk.
        fs::create_dir_all(volumes.join("External")).expect("a plain folder");
        let jobs = disks(volumes.join("External/runner/jobs"), volumes.clone());
        let error = jobs.ready().unwrap_err();
        assert_eq!(
            error,
            format!(
                "the volume {} of the job disks is not mounted",
                volumes.join("External").display()
            )
        );
        assert!(
            !volumes.join("External/runner").exists(),
            "nothing is made on the own disk"
        );
        // Not there at all: the same.
        let gone = disks(volumes.join("Gone/jobs"), volumes.clone());
        assert!(gone.ready().unwrap_err().contains("is not mounted"));
        assert_eq!(jobs.measured(|_| Some(1)), None, "no size of a volume not there");
    }

    #[test]
    fn a_folder_reached_through_a_link_is_refused_whether_the_link_is_the_folder_or_above_it() {
        let dir = tempfile::tempdir().expect("folder");
        let root = real(&dir);
        let elsewhere = root.join("elsewhere");
        fs::create_dir_all(elsewhere.join("jobs")).expect("a folder");
        fs::set_permissions(elsewhere.join("jobs"), fs::Permissions::from_mode(0o700)).expect("mode");
        std::os::unix::fs::symlink(elsewhere.join("jobs"), root.join("jobs")).expect("a link");
        std::os::unix::fs::symlink(&elsewhere, root.join("above")).expect("a link");
        for path in [
            root.join("jobs"),
            root.join("above/jobs"),
            root.join("above/new/jobs"),
        ] {
            let error = disks(path.clone(), root.join("Volumes")).ready().unwrap_err();
            assert!(
                error.contains("goes through a link"),
                "{}: {error}",
                path.display()
            );
        }
        assert!(
            !elsewhere.join("new").exists(),
            "nothing is made where the link points"
        );
    }

    #[test]
    fn a_folder_others_can_write_is_refused() {
        let dir = tempfile::tempdir().expect("folder");
        let root = real(&dir);
        let jobs = disks(root.join("jobs"), root.join("Volumes"));
        fs::create_dir_all(&jobs.dir).expect("a folder");
        for mode in [0o777, 0o770, 0o702] {
            fs::set_permissions(&jobs.dir, fs::Permissions::from_mode(mode)).expect("mode");
            let error = jobs.ready().unwrap_err();
            assert!(
                error.contains("can be written by other users"),
                "{mode:o}: {error}"
            );
        }
        fs::set_permissions(&jobs.dir, fs::Permissions::from_mode(0o755)).expect("mode");
        jobs.ready()
            .expect("readable by others, written by this user alone");
        // A `run/` others may write is refused as well: a job's folder in it could be swapped.
        fs::set_permissions(jobs.run(), fs::Permissions::from_mode(0o777)).expect("mode");
        assert!(
            jobs.ready()
                .unwrap_err()
                .contains("can be written by other users")
        );
    }

    #[test]
    fn only_apfs_with_owners_takes_job_disks_and_a_file_system_macos_does_not_name_is_refused_too() {
        let dir = Path::new("/Volumes/External/jobs");
        let on = |name: &str, owners_ignored: bool| FileSystem {
            name: name.into(),
            mounted_on: PathBuf::from("/Volumes/External"),
            owners_ignored,
        };
        fits(dir, Some(&on("apfs", false))).expect("apfs");
        for (found, said) in [
            (Some(on("exfat", false)), "is on exfat, not APFS"),
            (Some(on("hfs", false)), "is on hfs, not APFS"),
            (Some(on("", false)), "is on , not APFS"),
            (None, "does not say what file system"),
            (
                Some(on("apfs", true)),
                "/Volumes/External ignores ownership, so every user of this Mac could change the job disks: \
                 turn that off with `sudo diskutil enableOwnership /Volumes/External`",
            ),
        ] {
            let error = fits(dir, found.as_ref()).unwrap_err();
            assert!(error.contains(said), "{found:?}: {error}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_folder_on_the_macs_own_apfs_disk_is_ready() {
        let dir = tempfile::tempdir().expect("folder");
        let root = real(&dir);
        disks(root.join("jobs"), PathBuf::from(VOLUMES))
            .ready()
            .expect("on APFS");
    }

    #[test]
    fn the_size_is_of_the_nearest_folder_there_and_never_above_the_volume() {
        let dir = tempfile::tempdir().expect("folder");
        let root = real(&dir);
        let jobs = disks(root.join("a/b/jobs"), root.join("Volumes"));
        let asked = std::cell::RefCell::new(Vec::new());
        let size = jobs.measured(|folder| {
            asked.borrow_mut().push(folder.to_path_buf());
            Some(7)
        });
        assert_eq!(size, Some(7));
        assert_eq!(
            *asked.borrow(),
            std::slice::from_ref(&root),
            "the nearest folder that is there"
        );
    }

    #[test]
    fn the_sweep_removes_folders_no_job_has_and_leaves_those_a_job_has() {
        let dir = tempfile::tempdir().expect("folder");
        let root = real(&dir);
        let jobs = disks(root.join("jobs"), root.join("Volumes"));
        let layout = Layout::new(root.join("state")).with_job_disks(Some(jobs.clone()));
        jobs.ready().expect("ready");
        fs::create_dir_all(layout.run()).expect("run");
        for job in ["noted", "running", "socket", "left", "left-file"] {
            if job == "left-file" {
                fs::write(jobs.run().join(job), b"x").expect("a file");
            } else {
                fs::create_dir_all(layout.job_dir(job)).expect("a folder");
                fs::write(layout.job_dir(job).join("scratch.img"), b"disk").expect("a disk");
            }
        }
        fs::write(layout.run().join("noted.pid"), b"{}").expect("a note");
        fs::write(layout.state("running"), b"{}").expect("a state");
        fs::write(layout.socket("socket"), b"").expect("a socket");
        let said = sweep(&layout);
        assert_eq!(said.len(), 2, "{said:?}");
        assert!(said.iter().all(|line| line.starts_with("removed")), "{said:?}");
        for job in ["noted", "running", "socket"] {
            assert!(layout.job_dir(job).join("scratch.img").exists(), "{job} kept");
        }
        assert!(!layout.job_dir("left").exists() && !jobs.run().join("left-file").exists());
        // Without job disks of their own the sweep leaves the state folder's `run/` to the daemon.
        fs::create_dir_all(Layout::new(root.join("state")).job_dir("other")).expect("a folder");
        assert!(sweep(&Layout::new(root.join("state"))).is_empty());
        assert!(Layout::new(root.join("state")).job_dir("other").exists());
    }

    #[test]
    fn without_job_disks_every_path_is_the_state_folders_as_before() {
        let layout = Layout::new("/state");
        assert_eq!(layout.job_disks(), None);
        assert_eq!(layout.job_dir("j"), Path::new("/state/run/j"));
        assert_eq!(layout.scratch_templates(), Path::new("/state/scratch"));
        assert_eq!(layout.state("j"), Path::new("/state/run/j.json"));
        assert_eq!(layout.socket("j"), Path::new("/state/run/j.sock"));
        let moved = layout
            .clone()
            .with_job_disks(Some(JobDisks::new("/Volumes/External/jobs")));
        assert_eq!(moved.job_dir("j"), Path::new("/Volumes/External/jobs/run/j"));
        assert_eq!(
            moved.scratch_templates(),
            Path::new("/Volumes/External/jobs/scratch")
        );
        // What is not a job's disk stays in the state folder.
        for (a, b) in [
            (moved.state("j"), layout.state("j")),
            (moved.socket("j"), layout.socket("j")),
            (moved.console("j"), layout.console("j")),
            (moved.images(), layout.images()),
            (moved.logs(), layout.logs()),
            (moved.machines(), layout.machines()),
            (moved.programs(), layout.programs()),
        ] {
            assert_eq!(a, b);
        }
        assert_eq!(moved.with_job_disks(None), layout);
    }
}
