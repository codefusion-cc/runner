//! Folders on another volume than the Mac's own disk: whether the volume is there, and what file system it is.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Component, Path, PathBuf};

/// Where macOS mounts other volumes.
pub const VOLUMES: &str = "/Volumes";

/// The volume a path is on when it is under `volumes` (`/Volumes/<name>`), which must be mounted for the path to
/// be what it says; `None` for a path on the Mac's own disk.
pub(crate) fn volume_of(path: &Path, volumes: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(volumes).ok()?;
    match rest.components().next()? {
        Component::Normal(name) => Some(volumes.join(name)),
        _ => None,
    }
}

/// Whether the volume a path is on is mounted: a folder under `volumes` that is a file system of its own. A plain
/// folder there is what is left when a volume is not mounted, and writing into it fills the Mac's own disk. `of`
/// names what is on it, for the error (`the macOS store`).
pub fn volume_mounted(path: &Path, volumes: &Path, of: &str) -> Result<(), String> {
    let Some(volume) = volume_of(path, volumes) else {
        return Ok(());
    };
    let not = || format!("the volume {} of {of} is not mounted", volume.display());
    let (Ok(found), Ok(parent)) = (std::fs::metadata(&volume), std::fs::metadata(volumes)) else {
        return Err(not());
    };
    if !found.is_dir() || found.dev() == parent.dev() {
        return Err(not());
    }
    Ok(())
}

/// What macOS says of the file system a path is on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FileSystem {
    /// Its kind (`apfs`, `hfs`, `exfat`).
    pub name: String,
    /// Where it is mounted (`/Volumes/External`).
    pub mounted_on: PathBuf,
    /// Whether it is mounted with ownership ignored (Finder's "Ignore ownership on this volume"): every user of the
    /// Mac then reads as each file's owner and may write what is mode 0700.
    pub owners_ignored: bool,
}

/// The file system `path` is on; `None` when the system will not say, or off macOS, where it is not asked.
pub(crate) fn file_system(path: &Path) -> Option<FileSystem> {
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut stats = std::mem::MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: the path ends with a NUL and `stats` is a statfs this call may write.
        if unsafe { libc::statfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
            return None;
        }
        // SAFETY: the call succeeded, so it filled the struct in.
        let stats = unsafe { stats.assume_init() };
        // SAFETY: the kernel ends both names with a NUL inside their arrays.
        let (name, mounted_on) = unsafe {
            (
                std::ffi::CStr::from_ptr(stats.f_fstypename.as_ptr()),
                std::ffi::CStr::from_ptr(stats.f_mntonname.as_ptr()),
            )
        };
        Some(FileSystem {
            name: name.to_string_lossy().into_owned(),
            mounted_on: PathBuf::from(std::ffi::OsStr::from_bytes(mounted_on.to_bytes())),
            owners_ignored: stats.f_flags & libc::MNT_IGNORE_OWNERSHIP as u32 != 0,
        })
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_is_the_first_folder_under_volumes_and_a_path_elsewhere_has_none() {
        let volumes = Path::new("/Volumes");
        assert_eq!(
            volume_of(Path::new("/Volumes/External/runner/jobs"), volumes),
            Some(PathBuf::from("/Volumes/External"))
        );
        assert_eq!(
            volume_of(Path::new("/Volumes/External"), volumes),
            Some(PathBuf::from("/Volumes/External"))
        );
        assert_eq!(volume_of(Path::new("/Volumes"), volumes), None);
        assert_eq!(volume_of(Path::new("/Users/me/jobs"), volumes), None);
        assert_eq!(volume_of(Path::new("/VolumesX/a"), volumes), None);
    }

    #[test]
    fn a_plain_folder_where_a_volume_would_be_is_not_mounted_and_a_path_on_the_own_disk_needs_none() {
        let dir = tempfile::tempdir().expect("folder");
        let volumes = dir.path().join("Volumes");
        std::fs::create_dir_all(volumes.join("External")).expect("a plain folder");
        let error = volume_mounted(&volumes.join("External/jobs"), &volumes, "the job disks").unwrap_err();
        assert_eq!(
            error,
            format!(
                "the volume {} of the job disks is not mounted",
                volumes.join("External").display()
            )
        );
        let error = volume_mounted(&volumes.join("Gone/jobs"), &volumes, "the job disks").unwrap_err();
        assert!(error.contains("is not mounted"), "{error}");
        volume_mounted(&dir.path().join("internal/jobs"), &volumes, "the job disks").expect("own disk");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_file_system_of_the_macs_own_disk_is_apfs_with_owners_and_of_a_path_not_there_is_unknown() {
        assert_eq!(
            file_system(Path::new("/")),
            Some(FileSystem {
                name: "apfs".into(),
                mounted_on: PathBuf::from("/"),
                owners_ignored: false,
            })
        );
        assert_eq!(file_system(Path::new("/nonexistent/cf-runner")), None);
    }
}
