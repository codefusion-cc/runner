//! The service on a real host: the operating system read for real, vm-hosts started from the Runner's own binary,
//! records and the outbox in the state folder. The binary and the integration suite both build the service here, so
//! what the suite boots is what the service runs.
//!
//! What differs between systems is a [`Platform`]: [`Mac`] on macOS, [`Linux`] on Linux, and [`This`] the one this
//! build runs on. Everything else is the same code on each. Another system is one more implementation of the trait,
//! with nothing above it reshaped.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod mac;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use cf_budget::{DiskShort, Host, HostError, HostFacts, Limits, Mode, Sandbox, Settings};
use cf_console_client::{Client, OUTBOX_CAPACITY, Outbox};
use cf_ghapp::{Clock, GitHubApp, Http, RetryPolicy, SystemClock};
use cf_guest_proto::Workload;
use cf_secret::Secret;

#[cfg(target_os = "linux")]
pub use linux::{Linux, this_user, this_user_bus_env};
#[cfg(target_os = "macos")]
pub use mac::Mac;

use crate::names::ServePolicy;
use crate::update::{SelfUpdate, SettingsFile};
use crate::{
    Console, DiskStore, HostExtras, LoggedReports, MachineConfig, MachineParts, Machines, Nudge,
    OutboxReports, Reports, Roster, Service, ServiceConfig, ServiceParts, VmHosts,
};

/// The platform this build runs on.
#[cfg(target_os = "macos")]
pub type This = Mac;
/// The platform this build runs on.
#[cfg(target_os = "linux")]
pub type This = Linux;

/// A process as far as the Runner tells one from another.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    /// The program it runs, by its full path.
    pub program: PathBuf,
    /// When it started, in seconds since 1970. A number that went to a later process has a later time.
    pub started_at: u64,
    /// When it started by a clock that no step of the wall clock moves, where the system keeps one: on Linux clock
    /// ticks since the host started. With the host's start, it names the process for good.
    pub mark: Option<u64>,
}

/// What the service needs of the system it runs on, beside what is the same everywhere.
pub trait Platform {
    /// The budget's reader of the host.
    type Host: Host + Send + 'static;
    /// What the system is called in a message: `macOS`, `Linux`.
    const SYSTEM: &'static str;
    /// The file in the state folder's `logs` that the system's service manager writes the Runner's own output to:
    /// what it says when it cannot start, before its log is open.
    const SERVICE_LOG: &'static str;

    /// The host, with the state folder's disk as the one the budget watches. The folder must be there. `also` are
    /// other folders jobs write to (the macOS store, the job disks' own folder), whose volumes' free space counts too
    /// where the system has them.
    fn host(state_dir: &Path, also: &[&Path]) -> Result<Self::Host, HostError>;

    /// The budget's settings for a host with these facts. `mode` is whether a person works there, on a system where
    /// one does. A trusted host runs one machine at a time ([`Settings::one_at_a_time`]); in containers each job
    /// costs the host less ([`Settings::in_containers`]).
    fn settings(facts: HostFacts, mode: Mode, trusted: bool, sandbox: Sandbox) -> Settings;

    /// The size of the file system `folder` is on, in bytes; `None` when the system will not say or the folder is
    /// not there.
    fn disk_bytes(folder: &Path) -> Option<u64>;

    /// A name for this start of the host: another one after every start, the same until the next, whatever the
    /// clock does meanwhile. `None` when the system will not say.
    fn boot_session() -> Option<String>;

    /// The host's name.
    fn host_name() -> Option<String>;

    /// The host's model, for the console; a name for the system when the host names none.
    fn model() -> String;

    /// Reads what the console's page shows beside the budget's reading.
    fn extras(state_dir: &Path) -> Result<Box<dyn Fn() -> HostExtras + Send + Sync>, HostError>;

    /// Whatever the system needs done to a state folder the Runner made: its images, scratch disks and machine
    /// files come from a release or are made again. Never fatal: the answer is what to tell the person when it
    /// could not be done.
    fn keep_state(state_dir: &Path) -> Option<String>;

    /// Whether `program`, a copy of the Runner, can start machines on this host; the error says what is missing.
    fn fit(program: &Path) -> Result<(), String>;

    /// The process with this number; `None` once it is gone, or when the system will not say.
    fn process(pid: u32) -> Option<Process>;

    /// The program the process with this number runs; `None` once it is gone. Cheaper than [`Platform::process`],
    /// and no proof the number is still the same process.
    fn program(pid: u32) -> Option<PathBuf>;

    /// The vm-hosts `program` starts in this state folder.
    fn vm_hosts(program: &Path, state_dir: &Path) -> VmHosts;
}

/// The machines of a host of this platform.
pub type MachinesOf<P> = Machines<<P as Platform>::Host, VmHosts>;
/// The service of a host of this platform.
pub type ServiceOf<P> = Service<<P as Platform>::Host, VmHosts>;
/// The machines of a real host.
pub type HostMachines = MachinesOf<This>;
/// The service of a real host.
pub type HostService = ServiceOf<This>;

/// How long the console has to answer one call. A report that fails is not sent again at once: the next one
/// carries what waits, and meanwhile the service's loop goes on.
const CONSOLE_ANSWER: Duration = Duration::from_secs(15);

/// The size of the file system the state folder is on, in bytes; 0 when the system will not say. A state folder not
/// made yet (`check` and `install` before the first start) will be on its nearest folder's file system.
pub fn state_disk_bytes<P: Platform>(state_dir: &Path) -> u64 {
    state_dir.ancestors().find_map(P::disk_bytes).unwrap_or(0)
}

/// The size of the file system the job disks' own folder is on, in bytes: `None` without one, where the job disks are
/// on the state folder's ([`state_disk_bytes`]), and 0 while its volume is not mounted (nothing is checked then).
pub fn job_disks_bytes<P: Platform>(job_disks: Option<&cf_vmhost::JobDisks>) -> Option<u64> {
    job_disks.map(|disks| disks.measured(P::disk_bytes).unwrap_or(0))
}

/// The budget's numbers on a host of this platform: its defaults with what the owner set on top (`limits`), checked,
/// and checked against the state folder's file system of `disk_bytes` ([`state_disk_bytes`], 0 to check nothing
/// against it: [`Settings::check_disk`]). With job disks of their own, of `job_disks_bytes` ([`job_disks_bytes`]),
/// a job's disk is checked against theirs, and the free disk under which no job starts against both: it holds for
/// both. With the settings comes what the disk settings leave short of, which the Runner starts on and says.
pub fn budget_settings<P: Platform>(
    facts: HostFacts,
    mode: Mode,
    trusted: bool,
    sandbox: Sandbox,
    limits: &Limits,
    (disk_bytes, job_disks_bytes): (u64, Option<u64>),
) -> Result<(Settings, Option<DiskShort>), String> {
    let said = |error: cf_budget::SettingsError| format!("the limits for jobs: {error}");
    let settings = P::settings(facts, mode, trusted, sandbox)
        .limited(limits)
        .map_err(said)?;
    let short = match job_disks_bytes {
        None => settings.check_disk(limits, sandbox, disk_bytes),
        Some(jobs) => {
            let state_only = Limits {
                job_disk_bytes: None,
                ..*limits
            };
            settings
                .check_disk(&state_only, sandbox, disk_bytes)
                .and_then(|_| settings.check_disk(limits, sandbox, jobs))
        }
    }
    .map_err(said)?;
    Ok((settings, short))
}

/// Where the records of machines are kept in a state folder.
pub fn records_dir(state_dir: &Path) -> PathBuf {
    state_dir.join("records")
}

/// What the service on one host is made of.
pub struct HostSetup {
    /// This host's name at GitHub and at the console.
    pub machine: String,
    /// The Runner's version.
    pub version: String,
    /// The folder with everything the Runner keeps. It is made, for this user alone, when it is not there.
    pub state_dir: PathBuf,
    /// The Runner's binary, which every vm-host is started from.
    pub program: PathBuf,
    /// The GitHub App.
    pub app: GitHubApp,
    /// The version of the installed image jobs run in.
    pub image: String,
    /// The longest a job may run.
    pub deadline: Duration,
    /// Whether a person works on the host.
    pub mode: Mode,
    /// What keeps each job from the host, and in containers the engine's socket.
    pub sandbox: (Sandbox, Option<PathBuf>),
    /// What the owner set of the budget on top of the host's defaults.
    pub limits: Limits,
    /// Which repositories are served.
    pub policy: ServePolicy,
    /// The console's address and this host's token, when it reports to one.
    pub console: Option<(String, Secret<String>)>,
    /// What runs in a machine in place of GitHub's Actions runner: the integration suite's command. `None` in
    /// service.
    pub stand_in: Option<Workload>,
    /// How the Runner updates itself; none where it cannot.
    pub updates: Option<Arc<dyn SelfUpdate>>,
    /// The settings file the Runner started with, whose changes it takes up by starting again; none to take up
    /// none.
    pub settings: Option<Arc<dyn SettingsFile>>,
    /// Where the GitHub App's key file was when the host held the key: the report names it while it is there.
    pub app_key_file: Option<PathBuf>,
    /// Why the settings still name the key's folder though the host holds no key it signs with: the report says it
    /// (`appKeyKept`). See [`ServiceConfig::app_key_said`].
    pub app_key_said: Option<String>,
    /// The GitHub App's key the host still holds until the console's scale set calls answered it; `app` signs with
    /// it too. None on a host that goes through the console alone.
    pub held_key: Option<crate::HeldKey>,
}

/// The folders besides the state folder on whose volumes jobs write, whose free space the budget watches too: the
/// macOS store's and the job disks' own. None on a host with neither.
fn also_written(policy: &ServePolicy) -> Vec<&Path> {
    (policy.macos.iter().map(|macos| macos.store.as_path()))
        .chain(policy.job_disks.iter().map(|disks| disks.dir.as_path()))
        .collect()
}

/// Builds the machines and the service of this host, and finds what a Runner before left: records, vm-hosts,
/// waiting job events. Nothing runs yet; [`Service::run`] starts it.
///
/// An error is a host the Runner cannot work on: a state folder that cannot be made, the system not answering what
/// the budget needs, settings no budget takes.
pub fn host_service<P: Platform>(setup: HostSetup) -> Result<(Arc<MachinesOf<P>>, ServiceOf<P>), String> {
    let state = &setup.state_dir;
    let system = |error: HostError| format!("{}: {error}", P::SYSTEM);
    cf_secret::private_dir(state).map_err(|error| format!("{}: {error}", state.display()))?;
    let job_disks = setup.policy.job_disks.clone();
    let host = P::host(state, &also_written(&setup.policy)).map_err(system)?;
    let facts = host.facts().map_err(system)?;
    // A record of before another start of the host has no machine, so the start must be known.
    let boot =
        P::boot_session().ok_or_else(|| format!("{} does not name this start of the host", P::SYSTEM))?;
    let hostname = P::host_name().unwrap_or_else(|| setup.machine.clone());
    let store = DiskStore::new(records_dir(state))
        .map_err(|error| format!("{}: {error}", records_dir(state).display()))?;
    let clock: Arc<dyn Clock> = Arc::new(SystemClock);
    let roster = Arc::new(Roster::new());
    let bell = Arc::new(Nudge::default());
    let console = setup.console.map(|(address, token)| Console {
        client: Client::new(
            &address,
            token,
            Http::new(
                CONSOLE_ANSWER,
                RetryPolicy {
                    retries: 0,
                    ..RetryPolicy::default()
                },
            ),
        ),
        outbox: Arc::new(Outbox::open(state.join("outbox.json"), OUTBOX_CAPACITY)),
    });
    let reports: Arc<dyn Reports> = match &console {
        Some(console) => Arc::new(OutboxReports(console.outbox.clone())),
        None => Arc::new(LoggedReports),
    };
    let (settings, short) = budget_settings::<P>(
        facts,
        setup.mode,
        setup.policy.trusted.is_some(),
        setup.sandbox.0,
        &setup.limits,
        (
            state_disk_bytes::<P>(state),
            job_disks_bytes::<P>(job_disks.as_ref()),
        ),
    )?;
    if let Some(short) = short {
        tracing::warn!(%short, "the disk settings leave a job's disk short");
    }
    let mut config = MachineConfig::new(&setup.machine, &setup.image, &boot, setup.deadline);
    config.stand_in = setup.stand_in;
    config.docker_max_jobs = setup.policy.docker_max_jobs;
    // A budget of 0 keeps no cache, and deletes what the folder held.
    if matches!(setup.sandbox, (Sandbox::Vm, _)) && setup.policy.trusted.is_none() {
        config.cache = Some((state.join("job-cache"), setup.policy.cache_bytes));
    }
    config.macos = setup.policy.macos.clone();
    config.trusted = setup.policy.trusted.clone();
    let rings = bell.clone();
    let machines = Machines::restore(MachineParts {
        host,
        vms: match &setup.sandbox {
            (Sandbox::Container, Some(engine)) => {
                P::vm_hosts(&setup.program, state).in_engine(engine, &setup.machine)
            }
            (Sandbox::Container, None) => return Err("a container host names its engine's socket".into()),
            (Sandbox::Vm, _) => P::vm_hosts(&setup.program, state)
                .with_macos_store(setup.policy.macos.as_ref().map(|macos| macos.store.clone()))
                .with_job_disks(job_disks),
        },
        settings,
        config,
        roster: roster.clone(),
        store: Arc::new(store),
        clock: clock.clone(),
        reports,
        nudge: Box::new(move || rings.fire()),
    })
    .map_err(|error| format!("the budget's settings: {error}"))?;
    let machines = Arc::new(machines);

    let mut service = ServiceConfig::new(&setup.machine, &hostname, &P::model(), &setup.version);
    service.policy = setup.policy;
    service.app_key_file = setup.app_key_file;
    service.app_key_said = setup.app_key_said;
    let service = Service::new(ServiceParts {
        app: setup.app,
        machines: machines.clone(),
        roster,
        clock,
        nudge: bell,
        console,
        config: service,
        extras: P::extras(state).map_err(system)?,
        updates: setup.updates,
        results: Some(state.join("results.json")),
        pause: Some(state.join("pause")),
        holds: Some(crate::holds::holds_dir(state)),
        status: Some(crate::holds::status_file(state)),
        settings: setup.settings,
        held_key: setup.held_key,
        github_cache: Some(state.join(crate::github_cache::FILE)),
        sessions: Some(crate::sessions::sessions_dir(state)),
        log: Some(crate::log_tail::log_file(state)),
    });
    Ok((machines, service))
}

#[cfg(test)]
mod tests {
    use super::*;
    use cf_budget::GIB;

    /// With job disks of their own, a job's disk is measured against their file system alone, and the free disk under
    /// which no job starts against both: the state folder keeps its floor. Without them, or while their volume cannot
    /// be measured (0), everything is measured against the state folder's as before.
    #[test]
    fn with_job_disks_a_jobs_disk_is_checked_against_their_volume_and_the_hold_against_both() {
        let facts = This::host(Path::new("/"), &[])
            .and_then(|host| host.facts())
            .expect("facts");
        let limits = Limits {
            disk_hold_bytes: Some(3 * GIB),
            disk_evict_bytes: Some(GIB),
            job_disk_bytes: Some(6 * GIB),
            ..Limits::default()
        };
        let checked = |disks: (u64, Option<u64>)| {
            budget_settings::<This>(facts, Mode::Dedicated, false, Sandbox::Vm, &limits, disks).map(|_| ())
        };
        let refused = |disks: (u64, Option<u64>), words: &str| {
            let error = checked(disks).expect_err(words);
            assert!(error.contains(words), "{disks:?}: {error}");
        };
        // Off: the state folder's file system holds the job's disk, as before.
        checked((100 * GIB, None)).expect("room for both");
        refused((5 * GIB, None), "a job's disk of");
        // A small own disk and a large volume: the job's disk fits on the volume.
        checked((5 * GIB, Some(100 * GIB))).expect("the disk is on the volume");
        refused((100 * GIB, Some(5 * GIB)), "a job's disk of");
        // The hold holds for both.
        refused((3 * GIB, Some(100 * GIB)), "no job would ever start");
        refused((100 * GIB, Some(3 * GIB)), "no job would ever start");
        // A volume not mounted (0) is not measured: the state folder's still is, and the vm-host refuses the job.
        checked((5 * GIB, Some(0))).expect("nothing measured on the volume");
        refused((3 * GIB, Some(0)), "no job would ever start");
    }

    /// A full job disks' volume holds new jobs and stops one as a full state folder does: the budget reads the less
    /// free of the two. Without the setting, only the state folder's volume is read, as before. `/dev` stands for a
    /// full volume: devfs has no free space.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_full_job_disks_volume_is_the_free_disk_the_budget_reads() {
        let state = tempfile::tempdir().expect("state");
        let free = |policy: &ServePolicy| {
            This::host(state.path(), &also_written(policy))
                .and_then(|mut host| host.read())
                .expect("a reading")
                .disk_free_bytes
        };
        let off = ServePolicy::default();
        assert!(
            also_written(&off).is_empty(),
            "nothing more is watched without the setting"
        );
        assert!(free(&off) > 0, "the state folder's volume has room");
        let on = ServePolicy {
            job_disks: Some(cf_vmhost::JobDisks::new("/dev")),
            ..ServePolicy::default()
        };
        assert_eq!(free(&on), 0, "the job disks' volume is full");
        // A volume not there counts for nothing: the state folder's is read.
        let gone = ServePolicy {
            job_disks: Some(cf_vmhost::JobDisks::new("/Volumes/cf-test-not-mounted/jobs")),
            ..ServePolicy::default()
        };
        assert!(free(&gone) > 0, "an unmounted volume blocks nothing");
    }
}
