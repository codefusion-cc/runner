//! The vm-host: the process that owns one job's virtual machine, from the request to the end.
//!
//! The daemon starts one vm-host per job (`codefusion-runner vm --state-dir <folder>`) and writes the job's
//! [`JobRequest`] to its input. The request holds the job's registration with GitHub, so it travels on that pipe
//! only: never in an argument, the environment or a file. From then on the two share a folder, laid out by
//! [`Layout`]:
//!
//! - `run/<job>.json`: the job's [`JobState`], replaced whole on every change. This is the truth a daemon that
//!   starts again reads: a state without an `end` whose vm-host still answers ([`control::answers`]) is a running
//!   job to adopt, one whose vm-host does not is a job lost with it. The `pid` in the state is no proof of either:
//!   once a vm-host is gone its number may be another process's, so nothing is signalled by it unchecked.
//! - `run/<job>.sock`: a socket the vm-host answers on ([`control`]): one request a connection, the state back.
//! - `run/<job>/`: the machine's own files, gone with the job. With job disks of their own ([`JobDisks`], the
//!   `job_disk_dir` setting) this folder and the disks' templates (`scratch/`) are in that folder instead.
//!   `logs/<job>.console.log` stays, 16 MiB at most: a machine that writes more is stopped. It is made new for each
//!   job, so a job of a name used before starts with an empty log.
//!
//! - On Linux, `machines/` holds the monitor's own folder of each running machine, and `programs/` the monitor the
//!   Runner carries, unpacked by `cf-vmm-ch`. pasta is the system's (`apt install passt`).
//!
//! Each of these files and the socket is this user's alone (0600), whatever the mask of the process is.
//!
//! The state folder, `images/` and each image in it must be this user's and writable by nobody else, or no job
//! starts: an image is verified when it is installed, and that is worth what the folder's permissions are.
//!
//! What a service and a vm-host of another build share has a number, [`VMHOST_CONTRACT`] ([`contract`]).
//!
//! A vm-host is its own session: it does not end with the daemon. It enforces the job's deadline and every wait
//! on the guest by itself ([`Machine`]), so a job never depends on a daemon being there.
//!
//! [`run`] is the whole of it against any [`cf_vmm::Vmm`]; [`task::run_task`] runs one of the guest's small
//! tasks (a probe, formatting a disk) the same way.

pub mod contract;
pub mod control;
mod driver;
mod host_net;
mod job_disks;
mod layout;
mod machine;
pub mod macos;
mod request;
pub mod scratch;
mod state;
pub mod task;
mod volume;

pub use cf_vmm::GuestKind;
pub use contract::VMHOST_CONTRACT;
pub use driver::{GUEST_GRACE, Guest, RunError, run};
pub use host_net::{Network as HostNetwork, host_networks, network_of};
pub use job_disks::{JobDisks, sweep as sweep_job_disks};
pub use layout::{Layout, private, write_private};
pub use machine::{Action, Event, Limits, Machine};
pub use request::{JobRequest, RequestError, VM_OVERHEAD};
pub use state::{End, Ended, JobState, OutOfMemory, Stage, StateError, out_of_memory};
