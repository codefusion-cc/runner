//! macOS jobs (`cf-macos-gpu`): a macOS machine of Apple's Virtualization framework with a GPU, from an image in a
//! store of its own.
//!
//! - `<store>/images/<version>/`: an installed image ([`store`]): `disk.img`, `aux.img`, `hardware-model.bin` and
//!   `manifest.json`, verified once when installed.
//! - `<store>/jobs/<job>/`: a running job's clones of the image's disks and its share, gone with the job
//!   ([`run`]); what a vm-host that was killed or a Runner that stopped left there is ended and removed at the
//!   Runner's next look ([`sweep`]).
//!
//! There is no channel to the guest. The image starts GitHub's Actions runner at login with the one-job
//! configuration it finds in its share, and powers the machine off when the job is done.

mod ready;
mod run;
mod store;
mod sweep;

pub use crate::volume::{VOLUMES, volume_mounted};
pub use ready::{APPLE_LIMIT, MacOsSettings, check};
pub use run::{MacWaits, blocked_networks, run_macos};
pub use store::{
    AUX, DISK, FileEntry, HARDWARE_MODEL, IMAGE_FILES, Installed, MANIFEST, MacStore, Manifest, host_version,
    is_sha256, not_newer_than_host, owned_bytes, parse_version,
};
pub use sweep::{MACHINE_FILE, OWNER_FILE, clear_job, remove_job_folder, sweep};

/// The one folder of a job the guest sees, read-only: macOS mounts it at `/Volumes/My Shared Files`.
pub const SHARE: &str = "share";
/// The Actions runner's one-job configuration, in the share.
pub const JITCONFIG: &str = "jitconfig";
/// The IPv4 networks the guest keeps its job from, in the share: one `a.b.c.d/n` a line. The image's firewall,
/// loaded by root before the job's user logs in, blocks each, and a guest with no such file runs no job.
pub const BLOCKED: &str = "blocked";
