//! Whether this host can run a macOS job now, which decides whether it offers `cf-macos-gpu` at all.

use super::store::{MacStore, Manifest, not_newer_than_host};
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Component, Path, PathBuf};

/// Where macOS mounts other volumes.
pub const VOLUMES: &str = "/Volumes";

/// Apple lets a Mac run at most this many macOS machines at once.
pub const APPLE_LIMIT: usize = 2;

/// The `macos` settings: a store, the image a job runs, and how many macOS jobs at once.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacOsSettings {
    /// The store's folder, absolute, on an APFS volume.
    pub store: PathBuf,
    /// The installed image every macOS job runs.
    pub image: String,
    /// The SHA-256 of that image's `manifest.json`, which names every other file's: the owner's word for which
    /// image this is, which an install and every look check.
    pub image_sha256: String,
    /// How many macOS machines run at once: 1 or 2.
    pub max_jobs: usize,
}

/// The volume a path is on when it is under `volumes` (`/Volumes/<name>`), which must be mounted for the path to
/// be what it says; `None` for a path on the Mac's own disk.
fn volume_of(path: &Path, volumes: &Path) -> Option<PathBuf> {
    let rest = path.strip_prefix(volumes).ok()?;
    match rest.components().next()? {
        Component::Normal(name) => Some(volumes.join(name)),
        _ => None,
    }
}

/// Whether the volume a path is on is mounted: a folder under `volumes` that is a file system of its own. A plain
/// folder there is what is left when a volume is not mounted, and writing into it fills the Mac's own disk.
pub fn volume_mounted(path: &Path, volumes: &Path) -> Result<(), String> {
    let Some(volume) = volume_of(path, volumes) else {
        return Ok(());
    };
    let not = || {
        format!(
            "the volume {} of the macOS store is not mounted",
            volume.display()
        )
    };
    let (Ok(found), Ok(parent)) = (std::fs::metadata(&volume), std::fs::metadata(volumes)) else {
        return Err(not());
    };
    if !found.is_dir() || found.dev() == parent.dev() {
        return Err(not());
    }
    Ok(())
}

/// Whether the store is there and a folder of this user's alone (0700): what is in it may be trusted, an image to
/// run or a process to kill.
pub(crate) fn store_private(store: &Path) -> Result<(), String> {
    let found =
        std::fs::metadata(store).map_err(|_| format!("the macOS store {} is not there", store.display()))?;
    // SAFETY: geteuid takes nothing and cannot fail.
    let me = unsafe { libc::geteuid() };
    if !found.is_dir() || found.uid() != me || found.permissions().mode() & 0o077 != 0 {
        return Err(format!(
            "the macOS store {} is not a folder of this user's alone (0700)",
            store.display()
        ));
    }
    Ok(())
}

/// Whether a macOS job can start here now, and the image it would run: the store's volume is mounted, the store is
/// there and the Runner user's alone (0700), the image is installed and verified with the manifest the settings
/// name, and its macOS is no newer than `host`'s. The error says what is missing, in words for the console.
pub fn check(settings: &MacOsSettings, volumes: &Path, host: Option<&str>) -> Result<Manifest, String> {
    volume_mounted(&settings.store, volumes)?;
    let store = MacStore::new(&settings.store);
    store_private(&settings.store)?;
    let manifest = store.installed_as(&settings.image, &settings.image_sha256)?;
    not_newer_than_host(&manifest.macos_version, host)?;
    Ok(manifest)
}
