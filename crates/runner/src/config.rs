//! The Runner's configuration file: where its state is, which console it gets its GitHub tokens from, what the host
//! is for. One JSON file that the service manager's entry names; nothing in it is a secret.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use cf_budget::{Limits, Millis, Mode, Sandbox, Settings, Size};
use cf_console_client::Os;
use cf_daemon::names::slug;
use serde::Deserialize;

/// The host label a host that runs jobs in containers has and keeps itself for: only a job that asks for it runs
/// there, so deploy, release and signing jobs, which never do, stay on hosts whose jobs have machines of their own.
pub const CONTAINER_LABEL: &str = "cf-container";

/// The label of the cf-runners manager's launchd agent, which the Runner may run beside and never touches.
#[cfg(target_os = "macos")]
pub const OLD_MANAGER_LABEL: &str = "cc.codefusion.runners";
/// The file in the state folder that holds the host's token for its console, as `enroll` keeps it.
pub const CONSOLE_TOKEN: &str = "console-token";

/// What a person works on the Mac means for jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Use {
    /// Nobody works here: jobs run at any time.
    Dedicated,
    /// Someone's own Mac: jobs start only while the person is away.
    Workstation,
}

/// What jobs a host is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    /// CI: the jobs of the repositories it serves, by their labels.
    #[default]
    Shared,
    /// Main's deploy, release and signing jobs of one repository and nothing else (`cf_trusted`): the label
    /// `trusted` alone, one job at a time, no Docker, no test run, and every job checked before its first step.
    Trusted,
}

/// The most the console's `settings` command may give CI on this host ([`Config::console_limits`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsoleLimits {
    /// The most memory for CI, in GB as `ci_memory_gb` says it.
    #[serde(default)]
    pub ci_memory_gb: Option<serde_json::Number>,
    /// The most CPUs for CI.
    #[serde(default)]
    pub ci_cpus: Option<u32>,
}

/// The configuration file.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// What this Mac is called at GitHub and at the console: lowercase letters, digits and single dashes, at most
    /// 24. Its scale sets and Actions runners carry the name, so it must be no other Runner's or manager's.
    pub machine: String,
    /// The folder with everything the Runner keeps: images, job disks, records, the outbox, logs. On the
    /// internal disk: a launchd agent may not open an external volume.
    pub state_dir: PathBuf,
    /// The folder with the GitHub App's `app.json` and `app.pem`, on a host that held the key before the console
    /// held it. The Runner signs with it until the console's scale set calls answered this host, then deletes the key
    /// file and takes this out of the file ([`crate::app_key`]). A new host leaves it out.
    #[serde(default)]
    pub app_dir: Option<PathBuf>,
    /// GitHub's API.
    #[serde(default = "github_api")]
    pub github_api: String,
    /// The version of the installed image jobs run in.
    pub image: String,
    /// Serve only these `owner/name` repositories; empty serves every private repository the App can see.
    #[serde(default)]
    pub repos: Vec<String>,
    /// Public repositories to serve on purpose.
    #[serde(default)]
    pub public_repos: Vec<String>,
    /// The repositories whose `cf-docker` jobs get a Docker daemon of their own. Private ones only: a public one
    /// listed here is not given Docker.
    #[serde(default)]
    pub docker_repos: Vec<String>,
    /// The most Docker jobs at once: a daemon and its builds take more of the Mac's processors than other jobs.
    #[serde(default = "docker_max_jobs")]
    pub docker_max_jobs: usize,
    /// How many GB jobs' caches may hold together, one per repository; 0 keeps none.
    #[serde(default = "cache_gb")]
    pub cache_gb: u64,
    /// The console's address. It holds the GitHub App's key and gives the host its GitHub tokens, so a host that is
    /// not enrolled with it (`enroll`) reaches nothing at GitHub. Required unless the host still holds the key
    /// (`app_dir`); `None` also inside the Runner, for a look that reports to nobody.
    #[serde(default)]
    pub console: Option<String>,
    /// Whether a person works on the Mac. Required on a Mac; on Linux, where nobody sits at the host, it is
    /// `dedicated` or left out.
    #[serde(rename = "use")]
    #[cfg_attr(not(target_os = "macos"), serde(default = "dedicated"))]
    pub mac_use: Use,
    /// The longest a job may run, in minutes.
    #[serde(default = "deadline_minutes")]
    pub deadline_minutes: u64,
    /// The most jobs at once, 1 to 32; left out for as many as memory and CPUs let run.
    #[serde(default)]
    pub max_jobs: Option<u32>,
    /// Minutes without a key or the mouse before a workstation takes jobs, 1 to 1440; left out for 15.
    #[serde(default)]
    pub idle_minutes: Option<u32>,
    /// The memory the host keeps for itself, in percent of the installed memory: 1 to 90, and at least 1 GB. Left out
    /// for the default, 2 GB on a 16 GB Mac nobody works at.
    #[serde(default)]
    pub min_free_memory_percent: Option<u32>,
    /// The most memory CI's machines may hold at once, in GB of 2^30 bytes as the sizes are (`10.6`), each machine
    /// counted with its size and its vm-host's overhead: for a host that runs other work and keeps the rest for it.
    /// More than 0 and no more than the host has; left out for what the budget's defaults give.
    #[serde(default)]
    pub ci_memory_gb: Option<serde_json::Number>,
    /// The CPUs CI's machines may take together, from 1 to every core the host has; left out for the budget's
    /// defaults (all but two on a host of its own). The sizes' vCPUs follow it unless `vcpus` names them.
    #[serde(default)]
    pub ci_cpus: Option<u32>,
    /// How far all machines' vCPUs may add up past the CPUs CI may use, in percent of them, a whole number from 100
    /// (none, the default) to 200; a machine past them starts only while the cores have room to spare. A Linux host
    /// nobody works at only, and never a trusted one. Experimental: README's "Experimental settings".
    #[serde(default)]
    pub cpu_overcommit_percent: Option<u32>,
    /// How long a job GitHub assigned that waits for room holds the host at most, in seconds: until then nothing else
    /// starts, after it others start beside or ahead of it while it keeps its place. 0 to 300, the five minutes after
    /// which GitHub takes back a job no Actions runner took; left out for 120.
    #[serde(default)]
    pub hold_seconds: Option<u32>,
    /// With `cpu_overcommit_percent` above 100: no machine starts past the CPUs CI may use while the running machines'
    /// vCPUs waited for the host's CPUs more than this share of the time, a whole percent from 10 to 100 (stops
    /// nothing). Left out for 40. Experimental: README's "Experimental settings".
    #[serde(default)]
    pub overcommit_wait_percent: Option<u32>,
    /// The free disk under which no job starts, in GB of 2^30 bytes (`3`), at the file system of the state folder
    /// and at that of `job_disk_dir` when it is set: at least 1 and under each file system's size. Left out for 25.
    /// Set alone, it also lowers `disk_stop_gb` to itself when that is higher.
    #[serde(default)]
    pub disk_hold_gb: Option<serde_json::Number>,
    /// The free disk under which the job that wrote the most is stopped, in GB: at least 1 and no more than
    /// `disk_hold_gb`. Left out for 5, or `disk_hold_gb` when that is less.
    #[serde(default)]
    pub disk_stop_gb: Option<serde_json::Number>,
    /// The size of each job's disk, in GB: a machine's scratch disk, or the most a container writes into its layer
    /// (the engine's `StorageOpt` size where it bounds one). 4 to 512 and no larger than the file system the disks
    /// are on: the state folder's, or `job_disk_dir`'s; left out for 40.
    #[serde(default)]
    pub job_disk_gb: Option<serde_json::Number>,
    /// The folder Linux jobs' disks and their templates go in, instead of the state folder: absolute, on an APFS
    /// volume (`/Volumes/External/codefusion-runner/jobs`), through no link, and writable by this user alone. For a
    /// Mac whose own disk is small. Only on a Mac whose jobs have machines; on Linux, put `state_dir` where the disks
    /// should go. While the folder is not ready (its volume not mounted, say), no Linux job runs here and the
    /// console says why; a job whose disk goes away with its volume ends as failed. Left out, the disks stay in the
    /// state folder.
    #[serde(default)]
    pub job_disk_dir: Option<PathBuf>,
    /// vCPUs of a machine of each size named, by its label (`{"cf-4g": 3}`), 1 to 64 and no more than CI may use;
    /// the sizes left out keep the host's defaults.
    #[serde(default)]
    pub vcpus: BTreeMap<String, u32>,
    /// How far the console's `settings` command may raise CI's memory and CPUs here (`{"ci_memory_gb": 40,
    /// "ci_cpus": 12}`); it may always lower them. Each left out is bounded by this file's own value, or by the
    /// budget's default when the file sets none: the rest of the host stays its own.
    #[serde(default)]
    pub console_limits: Option<ConsoleLimits>,
    /// Machines kept for deploy jobs, by deploy label (`{"cf-deploy-4g": 1}`): their memory and vCPUs count as booked
    /// for every other job, and only a deploy job of that size or a smaller one books them. Empty or left out keeps
    /// none. Refused at start when the host could never hold them all at once.
    #[serde(default)]
    pub deploy_reserve: BTreeMap<String, u32>,
    /// The git checkout that belongs to the Runner alone, which the console's `update` fetches, checks out at a
    /// commit and builds in. Without it the Runner is updated by hand: a person's checkout is never touched.
    #[serde(default)]
    pub build_folder: Option<PathBuf>,
    /// The host labels this host has, 8 at most: a job that asks for host labels (`runs-on: [cf-8g, cf-macos]`)
    /// runs only on a host that has every one of them. Left out for its system's: `cf-macos` on a Mac, `cf-linux`
    /// on Linux.
    #[serde(default = "labels")]
    pub labels: Vec<String>,
    /// Host labels of [`Config::labels`] that this host keeps for itself: when set, it serves only the jobs that ask
    /// for one of them (`runs-on: [cf-2g, cf-ops]` with `["cf-ops"]` here), so its room is always there for those.
    /// Left out, it serves every job its labels allow.
    #[serde(default)]
    pub only_labels: Vec<String>,
    /// Host labels whose jobs go first (`runs-on: [cf-2g, cf-ops]`): short, light jobs such as the plan and apply of
    /// the hosts' infrastructure, or the seconds a whole CI run waits for (`cf-gate`). Such a job goes before every
    /// other job that waits for room here, and may take one machine of its size beyond `max_jobs`, `ci_memory_gb`,
    /// `ci_cpus` and the cap, never past the memory the host keeps for itself; nothing that runs is stopped for it.
    /// Left out, `["cf-ops", "cf-gate"]`, which changes nothing on a host that serves no such job; `[]` puts no job
    /// first.
    #[serde(default = "first_labels")]
    pub first_labels: Vec<String>,
    /// What jobs the host is for; left out, `shared`.
    #[serde(default)]
    pub class: Class,
    /// A trusted host's rules: `{"repository": "owner/name", "allow": {"<workflow file>": ["<event>", ...]}}`. Only
    /// with `class: "trusted"`; left out there, `cf_trusted`'s defaults. An allow-list that does not hold starts the
    /// host all the same, and every job it is given is refused with the reason.
    #[serde(default)]
    pub trusted: Option<cf_trusted::Policy>,
    /// What keeps each job from the host: `vm`, a virtual machine of its own (left out, this), or `container`, a
    /// container of its own in a Docker-compatible engine ([`Config::engine`]), for a host that gives no
    /// virtualization. A container shares the host's kernel, so such a host serves private repositories only, gives
    /// no job Docker, is never trusted, and takes only the jobs that ask for [`CONTAINER_LABEL`], which it adds to
    /// `labels` and `only_labels` itself.
    #[serde(default, deserialize_with = "sandbox")]
    pub sandbox: Sandbox,
    /// The API socket of the engine jobs run in with `sandbox: container`, such as
    /// `/run/user/1001/docker.sock` for a rootless Docker or `/run/user/1001/podman/podman.sock`: an absolute path.
    /// Only with `container`, and required there.
    #[serde(default)]
    pub engine: Option<PathBuf>,
    /// macOS jobs (`cf-macos-gpu`): a macOS machine with a GPU, from an image in a store of its own. Left out, no
    /// macOS job runs here. Set, the host has the label `cf-macos-gpu`, which it adds to `labels` itself, and
    /// offers it only while the store is there with its image installed.
    #[serde(default)]
    pub macos: Option<MacOsConfig>,
}

/// The `macos` settings.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacOsConfig {
    /// The store's folder, absolute, on an APFS volume (`/Volumes/External/codefusion-runner/macos`): the images
    /// and each job's clones of their disks. It may be on another volume than `state_dir`; the disk settings hold
    /// for that volume too.
    pub store: PathBuf,
    /// The installed macOS image every macOS job runs (`codefusion-runner macos-image install`).
    pub image: String,
    /// The SHA-256 of that image's `manifest.json` (`shasum -a 256 manifest.json`), 64 lowercase hex digits: an
    /// install of a bundle whose manifest is another is refused, and so is a store that holds another.
    pub image_sha256: String,
    /// The most macOS jobs at once: 1 or 2, Apple's limit; left out for 1.
    #[serde(default = "macos_max_jobs")]
    pub max_jobs: usize,
    /// The vCPUs of each macOS machine, whatever its size: from 2 to the CPUs CI may use on the host; left out for 4.
    /// The budget counts them against `ci_cpus` as it counts a Linux machine's.
    #[serde(default = "macos_cpus")]
    pub cpus: u32,
}

impl MacOsConfig {
    /// What the daemon and the vm-host take of it.
    pub fn settings(&self) -> cf_vmhost::macos::MacOsSettings {
        cf_vmhost::macos::MacOsSettings {
            store: self.store.clone(),
            image: self.image.clone(),
            image_sha256: self.image_sha256.clone(),
            max_jobs: self.max_jobs,
        }
    }

    fn check(&self) -> Result<(), String> {
        if !plain_absolute(&self.store) {
            return Err(format!(
                "macos.store: `{}` is not an absolute path without `..`",
                self.store.display()
            ));
        }
        if !cf_image::store::is_version(&self.image) {
            return Err(format!("macos.image: `{}` is no version", self.image));
        }
        if !cf_vmhost::macos::is_sha256(&self.image_sha256) {
            return Err(
                "macos.image_sha256: the SHA-256 of the image's manifest.json, 64 lowercase hex digits"
                    .into(),
            );
        }
        if !(1..=cf_vmhost::macos::APPLE_LIMIT).contains(&self.max_jobs) {
            return Err("macos.max_jobs: 1 or 2; Apple runs two macOS machines on a Mac at most".into());
        }
        if !(Settings::MACOS_VCPUS_LEAST..=CI_CPUS_MAX).contains(&self.cpus) {
            return Err(format!(
                "macos.cpus: from {} to the CPUs CI may use on this host",
                Settings::MACOS_VCPUS_LEAST
            ));
        }
        Ok(())
    }
}

const fn macos_max_jobs() -> usize {
    1
}

const fn macos_cpus() -> u32 {
    4
}

fn sandbox<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Sandbox, D::Error> {
    match String::deserialize(deserializer)?.as_str() {
        "vm" => Ok(Sandbox::Vm),
        "container" => Ok(Sandbox::Container),
        other => Err(serde::de::Error::custom(format!(
            "sandbox: `{other}` is neither `vm` nor `container`"
        ))),
    }
}

fn github_api() -> String {
    "https://api.github.com".into()
}

const fn deadline_minutes() -> u64 {
    360
}

const fn docker_max_jobs() -> usize {
    1
}

const fn cache_gb() -> u64 {
    30
}

/// Refuses a list of `key` that names a label twice or one that is no host label.
fn host_labels(key: &str, labels: &[String]) -> Result<(), String> {
    for (i, label) in labels.iter().enumerate() {
        if !cf_workflows::is_host_label(label) {
            return Err(format!(
                "{key}: `{label}` is no host label: {}",
                cf_workflows::HOST_LABEL_RULE
            ));
        }
        if labels[..i].contains(label) {
            return Err(format!("{key}: `{label}` is listed twice"));
        }
    }
    Ok(())
}

fn first_labels() -> Vec<String> {
    vec!["cf-ops".into(), cf_workflows::GATE_LABEL.into()]
}

fn labels() -> Vec<String> {
    match Os::this() {
        Some(Os::Macos) => vec!["cf-macos".into()],
        Some(Os::Linux) => vec!["cf-linux".into()],
        None => Vec::new(),
    }
}

#[cfg(not(target_os = "macos"))]
const fn dedicated() -> Use {
    Use::Dedicated
}

impl Config {
    /// Reads and checks the file. One that others can write is refused: it says where the state folder and the
    /// console are.
    pub fn load(path: &Path) -> Result<Config, String> {
        let text = read_settings(path)?;
        Config::parse(&text).map_err(|error| format!("{}: {error}", path.display()))
    }

    /// Reads and checks the file's text.
    pub fn parse(text: &str) -> Result<Config, String> {
        let mut config: Config = serde_json::from_str(text).map_err(|error| error.to_string())?;
        if config.sandbox == Sandbox::Container {
            // Only the jobs that ask for a container run on a container host, whoever wrote its file.
            for list in [&mut config.labels, &mut config.only_labels] {
                if !list.iter().any(|label| label == CONTAINER_LABEL) {
                    list.push(CONTAINER_LABEL.into());
                }
            }
        }
        if config.macos.is_some()
            && !config
                .labels
                .iter()
                .any(|label| label == cf_workflows::MACOS_GPU_LABEL)
        {
            config.labels.push(cf_workflows::MACOS_GPU_LABEL.into());
        }
        config.check()?;
        Ok(config)
    }

    fn check(&self) -> Result<(), String> {
        if self.machine.is_empty() || slug(&self.machine, 24) != self.machine || self.machine.contains("--") {
            return Err(format!(
                "machine: `{}` is no name of lowercase letters, digits and single dashes, 24 at most",
                self.machine
            ));
        }
        let build_folder = self.build_folder.iter().map(|folder| ("build_folder", folder));
        let app_dir = self.app_dir.iter().map(|folder| (APP_DIR, folder));
        let folders = std::iter::once(("state_dir", &self.state_dir)).chain(app_dir);
        for (what, folder) in folders.chain(build_folder.clone()) {
            if !folder.is_absolute() {
                return Err(format!("{what}: `{}` is not an absolute path", folder.display()));
            }
        }
        // A key folder named through `..` could hold a key file outside it, which the Runner would delete.
        if let Some(folder) = &self.app_dir
            && folder
                .components()
                .any(|part| part == std::path::Component::ParentDir)
        {
            return Err(format!("{APP_DIR}: `{}` goes through `..`", folder.display()));
        }
        // The service reads and writes the state folder, and `update` builds in the build folder.
        #[cfg(target_os = "macos")]
        for (what, folder) in std::iter::once(("state_dir", &self.state_dir)).chain(build_folder) {
            if folder.starts_with("/Volumes") {
                return Err(format!(
                    "{what}: `{}` is on an external volume, which a launchd agent may not open",
                    folder.display()
                ));
            }
        }
        #[cfg(not(target_os = "macos"))]
        if self.mac_use == Use::Workstation {
            return Err(
                "use: `workstation` means something on macOS only, where a person works at the Mac; say \
                 `dedicated` or leave `use` out"
                    .into(),
            );
        }
        if self.console.is_none() && self.app_dir.is_none() {
            return Err(NO_CONSOLE.into());
        }
        if self.image.is_empty() {
            return Err("image: no version".into());
        }
        if !(1..=24 * 60).contains(&self.deadline_minutes) {
            return Err("deadline_minutes: between 1 and 1440".into());
        }
        for url in std::iter::once(&self.github_api).chain(&self.console) {
            // The App client's own rule for where a token may go: HTTPS, or this Mac itself.
            if !cf_ghapp::is_safe_address_text(url) {
                return Err(format!("`{url}` is no https address"));
            }
        }
        if self.max_jobs.is_some_and(|jobs| !(1..=32).contains(&jobs)) {
            return Err("max_jobs: between 1 and 32".into());
        }
        if self
            .idle_minutes
            .is_some_and(|minutes| !(1..=24 * 60).contains(&minutes))
        {
            return Err("idle_minutes: between 1 and 1440".into());
        }
        if self.idle_minutes.is_some() && self.mac_use != Use::Workstation {
            return Err(
                "idle_minutes: only a workstation waits for its person; a dedicated host takes jobs at any time"
                    .into(),
            );
        }
        if self
            .min_free_memory_percent
            .is_some_and(|percent| !Settings::FLOOR_PERCENT.contains(&percent))
        {
            return Err(format!(
                "min_free_memory_percent: between {} and {}",
                Settings::FLOOR_PERCENT.start(),
                Settings::FLOOR_PERCENT.end()
            ));
        }
        if self
            .ci_cpus
            .is_some_and(|cpus| !(1..=CI_CPUS_MAX).contains(&cpus))
        {
            return Err(format!("ci_cpus: between 1 and {CI_CPUS_MAX}"));
        }
        if self
            .cpu_overcommit_percent
            .is_some_and(|percent| !Settings::CPU_OVERCOMMIT.contains(&percent))
        {
            return Err(format!(
                "cpu_overcommit_percent: a whole number from {} (none) to {}",
                Settings::CPU_OVERCOMMIT.start(),
                Settings::CPU_OVERCOMMIT.end()
            ));
        }
        let ceiling = self.console_limits.clone().unwrap_or_default();
        if ceiling
            .ci_cpus
            .is_some_and(|cpus| !(1..=CI_CPUS_MAX).contains(&cpus))
        {
            return Err(format!("console_limits: ci_cpus between 1 and {CI_CPUS_MAX}"));
        }
        let hold_most = Settings::HOLD_WAIT_MOST.0 / 1000;
        if let Some(seconds) = self
            .hold_seconds
            .filter(|&seconds| u64::from(seconds) > hold_most)
        {
            return Err(format!(
                "hold_seconds: {seconds} is over {hold_most}, after which GitHub takes back a job no Actions runner took"
            ));
        }
        if self
            .overcommit_wait_percent
            .is_some_and(|percent| !Settings::OVERCOMMIT_WAIT_LIMITS.contains(&percent))
        {
            return Err(format!(
                "overcommit_wait_percent: a whole number from {} to {} (stops nothing)",
                Settings::OVERCOMMIT_WAIT_LIMITS.start(),
                Settings::OVERCOMMIT_WAIT_LIMITS.end()
            ));
        }
        for (key, gb, most) in [
            ("ci_memory_gb", &self.ci_memory_gb, CI_MEMORY_GB_MAX),
            (
                "console_limits: ci_memory_gb",
                &ceiling.ci_memory_gb,
                CI_MEMORY_GB_MAX,
            ),
            ("disk_hold_gb", &self.disk_hold_gb, DISK_GB_MAX),
            ("disk_stop_gb", &self.disk_stop_gb, DISK_GB_MAX),
            ("job_disk_gb", &self.job_disk_gb, JOB_DISK_GB_MAX),
        ] {
            if let Some(gb) = gb
                && !gb
                    .as_f64()
                    .is_some_and(|gb| gb.is_finite() && gb > 0.0 && gb <= most)
            {
                return Err(format!("{key}: more than 0 and at most {most}"));
            }
        }
        if self.labels.len() > 8 {
            return Err("labels: 8 at most".into());
        }
        host_labels("labels", &self.labels)?;
        for (i, label) in self.only_labels.iter().enumerate() {
            if !self.labels.contains(label) {
                return Err(format!("only_labels: `{label}` is not one of the host's labels"));
            }
            if self.only_labels[..i].contains(label) {
                return Err(format!("only_labels: `{label}` is listed twice"));
            }
        }
        host_labels("first_labels", &self.first_labels)?;
        for (label, vcpus) in &self.vcpus {
            let Some(size) = Size::from_label(label) else {
                return Err(format!("vcpus: `{label}` is no size"));
            };
            if size.goes_ahead() {
                return Err(format!(
                    "vcpus: `{label}` has the vCPUs of {}; set those",
                    size.machine().label()
                ));
            }
            if !(1..=64).contains(vcpus) {
                return Err(format!("vcpus: {label} between 1 and 64"));
            }
        }
        for (label, count) in &self.deploy_reserve {
            if !Size::DEPLOY.iter().any(|size| size.label() == label) {
                return Err(format!(
                    "deploy_reserve: `{label}` is no deploy label: cf-deploy or cf-deploy-4g, in lowercase"
                ));
            }
            if !(0..=8).contains(count) {
                return Err(format!("deploy_reserve: {label} between 0 and 8"));
            }
        }
        if self.deploy_reserve.values().any(|count| *count > 0) {
            if self.class == Class::Trusted {
                return Err("deploy_reserve: a trusted host serves no deploy sets".into());
            }
            if self.sandbox == Sandbox::Container {
                return Err(
                    "deploy_reserve: a container host serves no deploy sets; deploys run in machines of their own"
                        .into(),
                );
            }
        }
        if !(1..=8).contains(&self.docker_max_jobs) {
            return Err("docker_max_jobs: between 1 and 8".into());
        }
        if self.cache_gb > 1000 {
            return Err("cache_gb: 0 (no cache) to 1000".into());
        }
        for repo in self
            .repos
            .iter()
            .chain(&self.public_repos)
            .chain(&self.docker_repos)
        {
            let named = repo
                .split_once('/')
                .is_some_and(|(owner, name)| !owner.is_empty() && !name.is_empty() && !name.contains('/'));
            if !named {
                return Err(format!("`{repo}` is no `owner/name` repository"));
            }
        }
        self.check_sandbox()?;
        self.check_macos()?;
        self.check_job_disk_dir()?;
        self.check_class()
    }

    /// Where Linux jobs' disks go when not in the state folder: a folder of their own on a Mac whose jobs have
    /// machines, apart from the state folder and the macOS store. Whether it is ready is looked at as the Runner runs.
    fn check_job_disk_dir(&self) -> Result<(), String> {
        let Some(dir) = &self.job_disk_dir else {
            return Ok(());
        };
        if !plain_absolute(dir) {
            return Err(format!(
                "job_disk_dir: `{}` is not an absolute path without `..`",
                dir.display()
            ));
        }
        if cfg!(not(target_os = "macos")) {
            return Err(
                "job_disk_dir: on Linux, put `state_dir` where the jobs' disks should go and leave this out"
                    .into(),
            );
        }
        if self.sandbox == Sandbox::Container {
            return Err("job_disk_dir: a container host gives its jobs no disks".into());
        }
        let clash = |other: &Path| dir.starts_with(other) || other.starts_with(dir);
        if clash(&self.state_dir) {
            return Err(format!(
                "job_disk_dir: `{}` and the state folder may not hold each other; leave it out to keep the disks there",
                dir.display()
            ));
        }
        if let Some(macos) = &self.macos
            && clash(&macos.store)
        {
            return Err(format!(
                "job_disk_dir: `{}` and the macOS store may not hold each other",
                dir.display()
            ));
        }
        Ok(())
    }

    /// What macOS jobs need: their settings, a Mac whose jobs have machines, and no trusted class.
    fn check_macos(&self) -> Result<(), String> {
        let Some(macos) = &self.macos else {
            if self
                .labels
                .iter()
                .any(|label| label == cf_workflows::MACOS_GPU_LABEL)
            {
                return Err(format!(
                    "labels: `{}` is for a host with `macos` settings",
                    cf_workflows::MACOS_GPU_LABEL
                ));
            }
            return Ok(());
        };
        macos.check()?;
        if cfg!(not(target_os = "macos")) {
            return Err("macos: macOS jobs run on a Mac only".into());
        }
        if self.sandbox == Sandbox::Container {
            return Err("macos: a container host runs no macOS machine".into());
        }
        if self.class == Class::Trusted {
            return Err("macos: a trusted host runs main's own Linux jobs alone".into());
        }
        Ok(())
    }

    /// What a host whose jobs run in containers must have, and what one whose jobs have machines may not.
    fn check_sandbox(&self) -> Result<(), String> {
        let has_label = self.labels.iter().any(|label| label == CONTAINER_LABEL);
        if self.sandbox == Sandbox::Vm {
            if self.engine.is_some() {
                return Err("engine: only with `\"sandbox\": \"container\"`".into());
            }
            if has_label {
                return Err(format!(
                    "labels: `{CONTAINER_LABEL}` names hosts whose jobs run in containers; this one's have machines"
                ));
            }
            return Ok(());
        }
        match &self.engine {
            None => return Err("engine: a container host names its engine's socket".into()),
            Some(socket) if !socket.is_absolute() => {
                return Err(format!("engine: `{}` is not an absolute path", socket.display()));
            }
            Some(_) => {}
        }
        if self.class == Class::Trusted || self.trusted.is_some() {
            return Err(
                "class: a trusted host runs its jobs in machines; a container host is `shared`".into(),
            );
        }
        if !self.docker_repos.is_empty() {
            return Err("docker_repos: a container host gives no job Docker; leave docker_repos out".into());
        }
        if !self.public_repos.is_empty() {
            return Err(
                "public_repos: a container shares the host's kernel, so a stranger's pull request runs only in a \
                 machine; leave public_repos out"
                    .into(),
            );
        }
        Ok(())
    }

    /// What a trusted host may not have: anything that serves more than one repository's `trusted` jobs, one at a
    /// time.
    fn check_class(&self) -> Result<(), String> {
        let Some(policy) = self.trusted_policy() else {
            return match self.trusted {
                Some(_) => Err("trusted: rules for a trusted host only (`\"class\": \"trusted\"`)".into()),
                None => Ok(()),
            };
        };
        let repository = policy.repository().map_err(|why| format!("trusted: {why}"))?;
        // The App's key mints tokens for every repository it is installed on, and with it the Runner registers
        // Actions runners itself whenever the console's tokens are off, past the console's word on which job waits.
        if self.app_dir.is_some() || self.console.is_none() {
            return Err(
                "app_dir: a trusted host keeps no GitHub App key and registers through the console alone; leave \
                 app_dir out and name `console`"
                    .into(),
            );
        }
        if self.max_jobs.is_some_and(|jobs| jobs != 1) {
            return Err("max_jobs: a trusted host runs one job at a time; say 1 or leave it out".into());
        }
        if self.cpu_overcommit_percent.is_some_and(|percent| percent != 100) {
            return Err(
                "cpu_overcommit_percent: a trusted host runs one machine on its CPUs; say 100 or leave it out".into(),
            );
        }
        if self.overcommit_wait_percent.is_some() {
            return Err(
                "overcommit_wait_percent: a trusted host runs one machine on its CPUs and never past them; leave it out"
                    .into(),
            );
        }
        if !self.docker_repos.is_empty() {
            return Err("docker_repos: a trusted host gives no job Docker".into());
        }
        if !self.only_labels.is_empty() {
            return Err(
                "only_labels: a trusted host takes its `trusted` jobs alone; leave only_labels out".into(),
            );
        }
        if !self.public_repos.is_empty() {
            return Err(format!(
                "public_repos: a trusted host serves {repository} alone; leave public_repos out"
            ));
        }
        if self
            .repos
            .iter()
            .any(|repo| !repo.eq_ignore_ascii_case(&repository))
        {
            return Err(format!(
                "repos: a trusted host serves {repository} alone; leave repos out or name only it"
            ));
        }
        Ok(())
    }

    /// Whether this host serves the deploy sets (`cf-deploy`, `cf-deploy-4g`): only a shared host whose jobs run in
    /// machines of their own. A deploy job holds deploy tokens, so it never runs in a container beside the host's
    /// kernel, and a trusted host keeps to its own runner group.
    pub fn serves_deploys(&self) -> bool {
        self.sandbox == Sandbox::Vm && self.class != Class::Trusted
    }

    /// The host labels this host serves: its own ([`Config::labels`]), and `cf-gate` on every shared host, so the jobs
    /// a whole run waits for start wherever there is room and no host's file has to name it. A host kept for some
    /// labels ([`Config::only_labels`]), as a container host is, still leaves them to the rest.
    pub fn host_labels(&self) -> Vec<String> {
        let mut labels = self.labels.clone();
        if self.class != Class::Trusted && !labels.iter().any(|label| label == cf_workflows::GATE_LABEL) {
            labels.push(cf_workflows::GATE_LABEL.into());
        }
        labels
    }

    /// A trusted host's rules, defaults where the file names none; none on a shared host.
    pub fn trusted_policy(&self) -> Option<cf_trusted::Policy> {
        (self.class == Class::Trusted).then(|| self.trusted.clone().unwrap_or_default())
    }

    /// The budget's mode.
    pub const fn mode(&self) -> Mode {
        match self.mac_use {
            Use::Dedicated => Mode::Dedicated,
            Use::Workstation => Mode::Workstation,
        }
    }

    /// What the file sets of the budget on top of its defaults.
    pub fn limits(&self) -> Limits {
        Limits {
            max_machines: match self.class {
                Class::Shared => self.max_jobs,
                Class::Trusted => Some(1),
            },
            idle_after: self.idle_minutes.map(|minutes| Millis::mins(minutes.into())),
            floor_percent: self.min_free_memory_percent,
            vcpus: Size::ALL.map(|size| self.vcpus.get(size.label()).copied()),
            ci_bytes: gb_bytes(self.ci_memory_gb.as_ref()),
            ci_cpus: self.ci_cpus,
            cpu_overcommit_percent: self.cpu_overcommit_percent,
            hold_wait: self.hold_seconds.map(|seconds| Millis::secs(seconds.into())),
            overcommit_wait_percent: self.overcommit_wait_percent,
            disk_hold_bytes: gb_bytes(self.disk_hold_gb.as_ref()),
            disk_evict_bytes: gb_bytes(self.disk_stop_gb.as_ref()),
            job_disk_bytes: gb_bytes(self.job_disk_gb.as_ref()),
            macos_vcpus: self.macos.as_ref().map(|macos| macos.cpus),
            deploy_reserve: Size::DEPLOY
                .map(|size| self.deploy_reserve.get(size.label()).copied().unwrap_or(0)),
        }
    }

    /// The longest a job may run.
    pub const fn deadline(&self) -> Duration {
        Duration::from_secs(self.deadline_minutes * 60)
    }

    /// The job disks' own folder ([`Config::job_disk_dir`]), when the file names one.
    pub fn job_disks(&self) -> Option<cf_vmhost::JobDisks> {
        self.job_disk_dir.clone().map(cf_vmhost::JobDisks::new)
    }

    /// Where the records of machines are kept.
    pub fn records(&self) -> PathBuf {
        cf_daemon::records_dir(&self.state_dir)
    }

    /// Where this Mac's token for the console is kept, readable by its owner alone.
    pub fn console_token(&self) -> PathBuf {
        self.state_dir.join(CONSOLE_TOKEN)
    }

    /// Where the service writes its log.
    pub fn log(&self) -> PathBuf {
        cf_daemon::log_tail::log_file(&self.state_dir)
    }

    /// The installed program: a copy of its own, so that a build folder can go away.
    pub fn program(&self) -> PathBuf {
        self.state_dir.join("bin").join("codefusion-runner")
    }
}

/// The key of the GitHub App's folder, on a host that still holds the key.
pub const APP_DIR: &str = "app_dir";

const NO_CONSOLE: &str =
    "console: the console's address; it holds the GitHub App's key and gives this host its GitHub tokens";

/// The settings file's text, when only its owner can write it: whoever writes it says where the state folder and the
/// console are.
pub fn read_settings(path: &Path) -> Result<String, String> {
    use std::os::unix::fs::PermissionsExt as _;
    let mode = std::fs::metadata(path)
        .map_err(|error| format!("{}: {error}", path.display()))?
        .permissions()
        .mode();
    if mode & 0o022 != 0 {
        return Err(format!(
            "{}: others can write it (mode {:o}); `chmod go-w` it",
            path.display(),
            mode & 0o777
        ));
    }
    std::fs::read_to_string(path).map_err(|error| format!("{}: {error}", path.display()))
}

/// The name the cf-runners manager has on this Mac, when it is installed for this user: the `machine` of its
/// configuration, or the name it makes of the host name. The Runner must not carry it: both name their scale sets
/// `<machine>--…`, each deletes those of its name it does not want, and their sessions would shut each other out.
#[cfg(target_os = "macos")]
pub fn old_manager_name(home: &Path, hostname: &str) -> Option<String> {
    let agent = home
        .join("Library/LaunchAgents")
        .join(format!("{OLD_MANAGER_LABEL}.plist"));
    if !agent.exists() {
        return None;
    }
    #[derive(Deserialize)]
    struct Old {
        #[serde(default)]
        machine: String,
    }
    let configured = std::fs::read_to_string(home.join(".config/codefusion-runners/config.json"))
        .ok()
        .and_then(|text| serde_json::from_str::<Old>(&text).ok())
        .map(|old| old.machine)
        .filter(|machine| !machine.is_empty());
    Some(configured.unwrap_or_else(|| cf_daemon::names::machine_name(hostname)))
}

/// Refuses a machine name the cf-runners manager on this Mac has.
#[cfg(target_os = "macos")]
pub fn check_beside_old_manager(config: &Config, home: &Path, hostname: &str) -> Result<(), String> {
    match old_manager_name(home, hostname) {
        Some(old) if old == config.machine => Err(format!(
            "machine: the cf-runners manager on this Mac is called `{old}` too; give the Runner another name \
             (`{old}-vm`), or the two delete each other's scale sets"
        )),
        _ => Ok(()),
    }
}

/// The most `ci_cpus` may say, above any host's cores: the budget refuses more than the host has.
const CI_CPUS_MAX: u32 = 1024;

/// The most `ci_memory_gb` may say, far above any host's memory: the budget refuses more than the host has.
const CI_MEMORY_GB_MAX: f64 = 4096.0;

/// The bytes of a number of GB of 2^30 bytes in the file, whole bytes down.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    clippy::cast_precision_loss
)]
/// An absolute path that goes through no `..`.
fn plain_absolute(path: &Path) -> bool {
    path.is_absolute()
        && !path
            .components()
            .any(|part| part == std::path::Component::ParentDir)
}

pub fn gb_bytes(gb: Option<&serde_json::Number>) -> Option<u64> {
    // In range by the check: a finite number above 0 and at most DISK_GB_MAX, far inside a u64.
    gb.and_then(serde_json::Number::as_f64)
        .map(|gb| (gb * cf_budget::GIB as f64).floor() as u64)
}

/// The most a disk setting may say, in GB: larger than any disk the Runner is on; the budget and the disk's size
/// refuse what does not fit.
const DISK_GB_MAX: f64 = 65536.0;

/// The most `job_disk_gb` may say: the largest disk a job may have, which the budget checks again.
const JOB_DISK_GB_MAX: f64 = (*Settings::JOB_DISK_RANGE.end() / cf_budget::GIB) as f64;

#[cfg(test)]
mod tests {
    use super::*;

    const WHOLE: &str = r#"{
        "machine": "mac-a-vm",
        "state_dir": "/Users/someone/Library/Application Support/CodeFusion Runner",
        "console": "https://console.example",
        "image": "2026.10.1",
        "use": "dedicated"
    }"#;

    fn with(change: impl FnOnce(&mut serde_json::Value)) -> Result<Config, String> {
        let mut value: serde_json::Value = serde_json::from_str(WHOLE).expect("json");
        change(&mut value);
        Config::parse(&value.to_string())
    }

    #[test]
    fn a_file_others_can_write_is_not_read() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("config.json");
        std::fs::write(&path, WHOLE).expect("a file");
        let set = |mode: u32| {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("a mode");
        };
        // It says where the console's token and the App's key go: whoever writes it has them.
        for mode in [0o666, 0o664, 0o646] {
            set(mode);
            let error = Config::load(&path).expect_err("refused");
            assert!(
                error.contains("others can write it") && error.contains(&path.display().to_string()),
                "{mode:o}: {error}"
            );
        }
        for mode in [0o644, 0o600, 0o444] {
            set(mode);
            Config::load(&path).unwrap_or_else(|error| panic!("{mode:o}: {error}"));
        }
    }

    #[test]
    fn the_smallest_file_has_the_defaults() {
        let config = Config::parse(WHOLE).expect("config");
        assert_eq!(config.github_api, "https://api.github.com");
        assert_eq!(config.deadline(), Duration::from_secs(6 * 3600));
        assert_eq!(config.mode(), Mode::Dedicated);
        assert_eq!(config.console.as_deref(), Some("https://console.example"));
        assert_eq!(config.repos, Vec::<String>::new());
        assert_eq!(
            config.program(),
            Path::new("/Users/someone/Library/Application Support/CodeFusion Runner/bin/codefusion-runner")
        );
    }

    /// A trusted host's file: the console's, with no App key.
    fn trusted_with(change: impl FnOnce(&mut serde_json::Value)) -> Result<Config, String> {
        with(|v| {
            v.as_object_mut().expect("object").remove("app_dir");
            v["console"] = "https://console.example".into();
            v["class"] = "trusted".into();
            change(v);
        })
    }

    #[test]
    fn a_trusted_host_keeps_no_app_key_and_registers_through_the_console() {
        assert!(trusted_with(|_| {}).is_ok());
        for (change, why) in [
            (
                (|v: &mut serde_json::Value| {
                    v["app_dir"] = "/Users/someone/.config/codefusion-runners".into()
                }) as fn(&mut serde_json::Value),
                "the App's key beside the console",
            ),
            (
                |v| {
                    v.as_object_mut().expect("object").remove("console");
                    v["app_dir"] = "/Users/someone/.config/codefusion-runners".into();
                },
                "the App's key alone",
            ),
        ] {
            let error = trusted_with(change).expect_err(why);
            assert!(
                error.starts_with("app_dir:") && error.contains("console"),
                "{why}: {error}"
            );
        }
    }

    #[test]
    fn a_trusted_host_runs_one_job_of_one_repository_by_default_rules() {
        let shared = Config::parse(WHOLE).expect("shared");
        assert_eq!((shared.class, shared.trusted_policy()), (Class::Shared, None));
        let config = trusted_with(|_| {}).expect("trusted");
        assert_eq!(config.trusted_policy(), Some(cf_trusted::Policy::defaults()));
        assert_eq!(config.limits().max_machines, Some(1));
        let one = trusted_with(|v| {
            v["max_jobs"] = 1.into();
            v["repos"] = serde_json::json!(["CodeFusion-cc/codefusion"]);
        })
        .expect("one job, its own repository named");
        assert_eq!(one.limits().max_machines, Some(1));
        let error = with(|v| v["class"] = "Trusted".into()).expect_err("a class nobody knows");
        assert!(error.contains("Trusted"), "{error}");
    }

    #[test]
    fn a_trusted_host_takes_nothing_that_would_serve_more() {
        for (change, says) in [
            (
                (|v| v["max_jobs"] = 2.into()) as fn(&mut serde_json::Value),
                "max_jobs",
            ),
            (
                |v| v["docker_repos"] = serde_json::json!(["codefusion-cc/codefusion"]),
                "docker_repos",
            ),
            (
                |v| v["cpu_overcommit_percent"] = 150.into(),
                "cpu_overcommit_percent",
            ),
            (
                |v| v["cpu_overcommit_percent"] = 101.into(),
                "cpu_overcommit_percent",
            ),
            (
                |v| v["overcommit_wait_percent"] = 45.into(),
                "overcommit_wait_percent",
            ),
            (
                |v| v["public_repos"] = serde_json::json!(["codefusion-cc/codefusion"]),
                "public_repos",
            ),
            (
                |v| v["repos"] = serde_json::json!(["codefusion-cc/codefusion", "org/app"]),
                "repos",
            ),
            (|v| v["repos"] = serde_json::json!(["org/app"]), "repos"),
            (
                |v| {
                    v["labels"] = serde_json::json!(["cf-ops"]);
                    v["only_labels"] = serde_json::json!(["cf-ops"]);
                },
                "only_labels",
            ),
            (
                |v| v["trusted"] = serde_json::json!({ "repository": "codefusion", "allow": {} }),
                "repository",
            ),
            (
                |v| v["trusted"] = serde_json::json!(["deploy.yml"]),
                "not an object",
            ),
        ] {
            let error = trusted_with(change).expect_err(says);
            assert!(error.contains(says), "{says}: {error}");
        }
        // Rules on a shared host would read as if it were guarded.
        let error = with(|v| v["trusted"] = serde_json::json!({ "allow": {} })).expect_err("shared");
        assert!(error.starts_with("trusted:"), "{error}");
    }

    #[test]
    fn a_trusted_host_whose_allow_list_does_not_hold_starts_to_refuse_every_job() {
        for allow in [
            serde_json::json!({}),
            serde_json::json!({ "pr.yml": ["pull_request"] }),
            serde_json::json!({ "../x.yml": ["push"] }),
            serde_json::json!(null),
        ] {
            let config = trusted_with(|v| {
                v["trusted"] = serde_json::json!({ "repository": "org/app", "allow": allow });
            })
            .expect("starts");
            let policy = config.trusted_policy().expect("trusted");
            assert_eq!(policy.repository().as_deref(), Ok("org/app"));
            assert!(policy.rules().is_err(), "{allow}");
        }
    }

    #[test]
    fn a_field_nobody_knows_is_a_mistake_and_not_ignored() {
        let error = with(|v| v["mashine"] = "mac-b".into()).expect_err("refused");
        assert!(error.contains("mashine"), "{error}");
    }

    #[test]
    fn a_machine_name_is_a_slug_of_24_at_most() {
        for name in [
            "",
            "Mac-A",
            "mac a",
            "mac--a",
            "-mac",
            "mac-",
            "a-name-that-is-longer-than-24",
            "mäc",
        ] {
            let error = with(|v| v["machine"] = name.into()).expect_err(name);
            assert!(error.starts_with("machine:"), "{name}: {error}");
        }
        for name in ["m", "mac-a-vm", "a-name-of-twenty-four-ch"] {
            assert_eq!(
                with(|v| v["machine"] = name.into()).map(|c| c.machine),
                Ok(name.to_string())
            );
        }
    }

    #[test]
    fn github_tokens_come_from_the_console_or_a_key_the_host_still_holds() {
        let no_console = with(|v| {
            v.as_object_mut().expect("object").remove("console");
        })
        .expect_err("no console");
        assert!(
            no_console.starts_with("console:") && no_console.contains("GitHub tokens"),
            "{no_console}"
        );
        assert!(
            with(|v| v["console"] = serde_json::Value::Null).is_err(),
            "null is no console"
        );
        // A host that held the App's key before the console held it: taken, with a console or without one.
        let folder = "/Users/someone/.config/codefusion-runners";
        for console in [true, false] {
            let config = with(|v| {
                v["app_dir"] = folder.into();
                if !console {
                    v.as_object_mut().expect("object").remove("console");
                }
            })
            .expect("a key folder");
            assert_eq!(config.app_dir, Some(PathBuf::from(folder)), "{console}");
            assert_eq!(config.console.is_some(), console);
        }
        assert_eq!(Config::parse(WHOLE).expect("whole").app_dir, None);
        // Only an absolute folder that does not go through `..`: the Runner deletes `app.pem` in it.
        for app_dir in [
            serde_json::Value::from("relative/app"),
            serde_json::Value::from(""),
            serde_json::Value::from("/Users/someone/app/../../other"),
            serde_json::Value::from(7),
        ] {
            assert!(with(|v| v["app_dir"] = app_dir.clone()).is_err(), "{app_dir}");
        }
        assert!(
            with(|v| {
                v["app_dir"] = serde_json::Value::Null;
                v.as_object_mut().expect("object").remove("console");
            })
            .is_err(),
            "null is no folder, and no console"
        );
    }

    #[test]
    fn the_state_folder_is_absolute_and_on_a_mac_on_no_external_volume() {
        assert!(with(|v| v["state_dir"] = "state".into()).is_err());
        assert!(with(|v| v["build_folder"] = "~/runner".into()).is_err());
        assert!(with(|v| v["build_folder"] = "".into()).is_err());
        let external = with(|v| v["state_dir"] = "/Volumes/External/runner".into());
        if cfg!(target_os = "macos") {
            let error = external.expect_err("refused");
            assert!(error.contains("external volume"), "{error}");
        } else {
            // A folder of that name is nothing special on Linux.
            assert!(external.is_ok(), "{external:?}");
        }
    }

    #[test]
    fn what_the_host_is_for_is_said_on_a_mac_and_may_be_left_out_on_linux_where_nobody_works_at_it() {
        let without = with(|v| {
            v.as_object_mut().expect("an object").remove("use");
        });
        let workstation = with(|v| v["use"] = "workstation".into());
        if cfg!(target_os = "macos") {
            let error = without.expect_err("required");
            assert!(error.contains("use"), "{error}");
            assert_eq!(workstation.map(|c| c.mode()), Ok(Mode::Workstation));
        } else {
            assert_eq!(without.map(|c| c.mode()), Ok(Mode::Dedicated));
            let error = workstation.expect_err("no person works at a Linux host");
            assert!(
                error.starts_with("use: `workstation` means something on macOS only"),
                "{error}"
            );
        }
        // `dedicated` is read on both, and a word it does not know is refused on both.
        assert_eq!(with(|_| ()).map(|c| c.mode()), Ok(Mode::Dedicated));
        assert!(with(|v| v["use"] = "sometimes".into()).is_err());
    }

    /// Left out, the disks stay in the state folder and nothing names another folder. Set, it is a folder of its own
    /// on a Mac whose jobs have machines, which an external volume may hold; never relative, through `..`, the state
    /// folder or the macOS store, nor on Linux or a container host.
    #[test]
    fn a_job_disk_dir_is_optional_and_a_folder_of_its_own_on_a_mac_whose_jobs_have_machines() {
        let off = with(|_| ()).expect("none");
        assert_eq!((off.job_disk_dir.as_deref(), off.job_disks()), (None, None));
        let jobs = "/Volumes/External/codefusion-runner/jobs";
        let set = with(|v| v["job_disk_dir"] = jobs.into());
        let refused = |change: &dyn Fn(&mut serde_json::Value), words: &str| {
            let error = with(|v| change(v)).expect_err(words);
            assert!(
                error.starts_with("job_disk_dir:") && error.contains(words),
                "{error} does not say {words}"
            );
        };
        refused(
            &|v| v["job_disk_dir"] = "jobs".into(),
            "absolute path without `..`",
        );
        refused(&|v| v["job_disk_dir"] = "".into(), "absolute path without `..`");
        refused(
            &|v| v["job_disk_dir"] = "/Volumes/External/../Users/someone/jobs".into(),
            "absolute path without `..`",
        );
        if cfg!(not(target_os = "macos")) {
            assert!(
                set.expect_err("Linux")
                    .contains("on Linux, put `state_dir` where"),
                "Linux moves the state folder instead"
            );
            return;
        }
        let set = set.expect("an external volume");
        assert_eq!(set.job_disk_dir.as_deref(), Some(Path::new(jobs)));
        assert_eq!(set.job_disks(), Some(cf_vmhost::JobDisks::new(jobs)));
        let state = "/Users/someone/Library/Application Support/CodeFusion Runner";
        refused(
            &|v| v["job_disk_dir"] = state.into(),
            "the state folder may not hold each other",
        );
        refused(
            &|v| v["job_disk_dir"] = format!("{state}/jobs").into(),
            "the state folder may not hold each other",
        );
        refused(
            &|v| v["job_disk_dir"] = "/Users/someone/Library".into(),
            "the state folder may not hold each other",
        );
        // A name that only starts like the state folder's is another folder.
        with(|v| v["job_disk_dir"] = format!("{state} jobs").into()).expect("another folder");
        refused(
            &|v| {
                macos(v);
                v["job_disk_dir"] = "/Volumes/External/codefusion-runner/macos/jobs".into();
            },
            "the macOS store may not hold each other",
        );
        refused(
            &|v| {
                macos(v);
                v["job_disk_dir"] = "/Volumes/External/codefusion-runner".into();
            },
            "the macOS store may not hold each other",
        );
        with(|v| {
            macos(v);
            v["job_disk_dir"] = jobs.into();
        })
        .expect("beside the store");
        refused(
            &|v| {
                container(v);
                v["job_disk_dir"] = jobs.into();
            },
            "a container host gives its jobs no disks",
        );
    }

    #[test]
    fn a_build_folder_is_optional_absolute_and_on_no_external_volume() {
        assert_eq!(with(|_| ()).expect("no build folder").build_folder, None);
        let config =
            with(|v| v["build_folder"] = "/Users/someone/runner-build".into()).expect("a build folder");
        assert_eq!(
            config.build_folder.as_deref(),
            Some(Path::new("/Users/someone/runner-build"))
        );
        let error = with(|v| v["build_folder"] = "runner-build".into()).expect_err("refused");
        assert!(
            error.starts_with("build_folder:") && error.contains("absolute"),
            "{error}"
        );
        if cfg!(target_os = "macos") {
            let error = with(|v| v["build_folder"] = "/Volumes/External/runner".into()).expect_err("refused");
            assert!(
                error.starts_with("build_folder:") && error.contains("external volume"),
                "{error}"
            );
        }
    }

    #[test]
    fn addresses_are_https_or_this_mac() {
        assert!(with(|v| v["console"] = "http://console.example".into()).is_err());
        assert!(with(|v| v["github_api"] = "ftp://api.github.com".into()).is_err());
        assert!(with(|v| v["console"] = "https://console.example".into()).is_ok());
        assert!(with(|v| v["console"] = "http://127.0.0.1:8787".into()).is_ok());
        for url in [
            "http://localhost.example",
            "http://127.0.0.1.example:8787",
            "http://localhost@example.com",
            "http://[::1]x",
            "http://localhost:80a",
            "http://10.0.0.1:8787",
            "https://",
        ] {
            assert!(with(|v| v["console"] = url.into()).is_err(), "{url}");
        }
        for url in [
            "http://localhost",
            "http://localhost:8787/x",
            "http://[::1]:8787",
            "http://[::1]/",
            "http://127.0.0.2:8787",
        ] {
            assert!(with(|v| v["console"] = url.into()).is_ok(), "{url}");
        }
    }

    #[test]
    fn a_deadline_is_between_a_minute_and_a_day_and_repositories_are_named_whole() {
        assert!(with(|v| v["deadline_minutes"] = 0.into()).is_err());
        assert!(with(|v| v["deadline_minutes"] = 1441.into()).is_err());
        assert_eq!(
            with(|v| v["deadline_minutes"] = 1440.into()).map(|c| c.deadline()),
            Ok(Duration::from_secs(86400))
        );
        for repo in ["app", "/app", "org/", "org/app/x"] {
            assert!(
                with(|v| v["repos"] = serde_json::json!([repo])).is_err(),
                "{repo}"
            );
        }
        assert!(with(|v| v["public_repos"] = serde_json::json!(["org/app"])).is_ok());
        assert!(with(|v| v["use"] = "sometimes".into()).is_err());
    }

    #[test]
    fn docker_is_for_no_repository_and_one_job_at_a_time_unless_set() {
        let config = Config::parse(WHOLE).expect("config");
        assert_eq!(config.docker_repos, Vec::<String>::new());
        assert_eq!(config.docker_max_jobs, 1);
        assert_eq!(config.cache_gb, 30);
        assert_eq!(with(|v| v["cache_gb"] = 0.into()).map(|c| c.cache_gb), Ok(0));
        assert!(with(|v| v["cache_gb"] = 1000.into()).is_ok());
        assert!(with(|v| v["cache_gb"] = 1001.into()).is_err());
        assert!(with(|v| v["cache_gb"] = (-1).into()).is_err());
        let set = with(|v| {
            v["docker_repos"] = serde_json::json!(["org/shop"]);
            v["docker_max_jobs"] = 2.into();
        })
        .expect("config");
        assert_eq!(set.docker_repos, ["org/shop"]);
        assert_eq!(set.docker_max_jobs, 2);
        for repo in ["shop", "org/", "/shop", "org/shop/x"] {
            assert!(
                with(|v| v["docker_repos"] = serde_json::json!([repo])).is_err(),
                "{repo}"
            );
        }
        for max in [0, 9] {
            assert!(with(|v| v["docker_max_jobs"] = max.into()).is_err(), "{max}");
        }
        assert!(with(|v| v["docker_max_jobs"] = 8.into()).is_ok());
    }

    fn macos(v: &mut serde_json::Value) {
        v["macos"] = serde_json::json!({
            "store": "/Volumes/External/codefusion-runner/macos",
            "image": "v1",
            "image_sha256": "ab".repeat(32),
        });
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_settings_give_the_host_cf_macos_gpu_and_one_or_two_jobs_at_once() {
        let host = with(macos).expect("macOS settings");
        let set = host.macos.as_ref().expect("macos");
        assert_eq!(
            (set.store.to_str(), set.image.as_str(), set.max_jobs),
            (Some("/Volumes/External/codefusion-runner/macos"), "v1", 1)
        );
        assert_eq!(host.labels, ["cf-macos", "cf-macos-gpu"]);
        assert!(
            host.only_labels.is_empty(),
            "the host still serves its other jobs"
        );
        let listed = with(|v| {
            macos(v);
            v["labels"] = serde_json::json!(["cf-macos-gpu", "cf-macos"]);
        })
        .expect("the label listed already");
        assert_eq!(listed.labels, ["cf-macos-gpu", "cf-macos"], "not added twice");
        for (max, ok) in [(0, false), (1, true), (2, true), (3, false)] {
            let made = with(|v| {
                macos(v);
                v["macos"]["max_jobs"] = max.into();
            });
            assert_eq!(made.is_ok(), ok, "max_jobs {max}: {made:?}");
            if let Err(error) = made {
                assert!(error.contains("macos.max_jobs: 1 or 2"), "{error}");
            }
        }
        assert_eq!(
            with(|v| {
                macos(v);
                v["macos"]["max_jobs"] = 2.into();
            })
            .expect("two")
            .macos
            .expect("macos")
            .settings()
            .max_jobs,
            2
        );
    }

    /// A macOS machine's vCPUs: 4 left out, at least 2, and counted by the budget, which refuses more than CI may use
    /// on the host.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_cpus_are_4_left_out_and_at_least_2() {
        assert_eq!(with(macos).expect("default").limits().macos_vcpus, Some(4));
        assert_eq!(with(|_| ()).expect("none").limits().macos_vcpus, None);
        for (cpus, ok) in [
            (0, false),
            (1, false),
            (2, true),
            (6, true),
            (CI_CPUS_MAX, true),
            (CI_CPUS_MAX + 1, false),
        ] {
            let made = with(|v| {
                macos(v);
                v["macos"]["cpus"] = cpus.into();
            });
            assert_eq!(made.is_ok(), ok, "cpus {cpus}: {made:?}");
            match made {
                Ok(config) => assert_eq!(config.limits().macos_vcpus, Some(cpus)),
                Err(error) => assert!(error.contains("macos.cpus: from 2"), "{error}"),
            }
        }
        refused_cpus(-1);
        refused_cpus("6");
    }

    #[cfg(target_os = "macos")]
    fn refused_cpus(cpus: impl Into<serde_json::Value>) {
        let made = with(|v| {
            macos(v);
            v["macos"]["cpus"] = cpus.into();
        });
        assert!(made.is_err(), "{made:?}");
    }

    #[test]
    fn macos_settings_with_a_store_or_image_no_job_could_use_are_refused() {
        let refused = |change: &dyn Fn(&mut serde_json::Value), words: &str| {
            let error = with(|v| {
                macos(v);
                change(v);
            })
            .expect_err(words);
            assert!(error.contains(words), "{error} does not say {words}");
        };
        refused(&|v| v["macos"]["store"] = "relative/macos".into(), "macos.store");
        refused(
            &|v| v["macos"]["store"] = "/Volumes/External/../Users/macos".into(),
            "without `..`",
        );
        refused(&|v| v["macos"]["image"] = "../v1".into(), "macos.image");
        refused(&|v| v["macos"]["image"] = "".into(), "macos.image");
        refused(
            &|v| v["macos"]["image_sha256"] = "AB".repeat(32).into(),
            "macos.image_sha256",
        );
        refused(
            &|v| v["macos"]["image_sha256"] = "ab".repeat(31).into(),
            "macos.image_sha256",
        );
        refused(&|v| v["macos"]["image_sha256"] = "".into(), "macos.image_sha256");
        refused(&|v| v["macos"]["cache"] = true.into(), "unknown field `cache`");
        refused(
            &|v| {
                v["macos"]
                    .as_object_mut()
                    .unwrap()
                    .remove("image")
                    .map(drop)
                    .unwrap_or(())
            },
            "missing field `image`",
        );
        #[cfg(not(target_os = "macos"))]
        refused(&|_| (), "macOS jobs run on a Mac only");
        #[cfg(target_os = "macos")]
        refused(&container, "a container host runs no macOS machine");
        let error =
            with(|v| v["labels"] = serde_json::json!(["cf-macos", "cf-macos-gpu"])).expect_err("no settings");
        assert!(
            error.contains("`cf-macos-gpu` is for a host with `macos` settings"),
            "{error}"
        );
        assert_eq!(with(|_| ()).expect("none").macos, None);
    }

    /// Deploy jobs hold deploy tokens: they run only in machines of their own on a shared host. A container host and
    /// a trusted host make no deploy set and serve none a workflow names, whatever other labels it has.
    #[test]
    fn only_a_shared_host_of_machines_serves_deploy_sets() {
        use cf_workflows::LabelSet;
        let deploys = |labels: &[&str]| LabelSet::new(labels.iter().copied());
        let machines = crate::service::serve_policy(&with(|_| ()).expect("config"));
        assert!(machines.deploy_sets);
        assert!(machines.serves_labels(&deploys(&["cf-deploy"])));
        assert!(machines.serves_labels(&deploys(&["cf-deploy-4g"])));
        for host in [
            with(container).expect("a container host"),
            with(|v| {
                container(v);
                v["labels"] = serde_json::json!(["cf-linux", "cf-container", "cf-ops"]);
                v["only_labels"] = serde_json::json!(["cf-ops"]);
            })
            .expect("labels of its own"),
        ] {
            assert!(!host.serves_deploys());
            let policy = crate::service::serve_policy(&host);
            assert!(!policy.deploy_sets, "a container host makes no deploy set");
            for labels in [
                &["cf-deploy"][..],
                &["cf-deploy-4g"],
                &["cf-deploy", "cf-container"],
                &["cf-deploy-4g", "cf-ops"],
            ] {
                assert_eq!(
                    policy.labels_refusal(&deploys(labels)),
                    Some("this host serves no deploy jobs"),
                    "{labels:?}"
                );
            }
            assert!(policy.serves_labels(&deploys(&["cf-2g", "cf-container"])));
            assert!(
                policy.serves_labels(&deploys(&["cf-merge-2g", "cf-container"])),
                "a merge job is no deploy: any host that serves its twin serves it"
            );
        }
    }

    #[test]
    fn deploy_reserve_names_deploy_labels_and_counts_a_machine_host_serves() {
        let reserve = |reserve: serde_json::Value| with(move |v| v["deploy_reserve"] = reserve);
        assert_eq!(
            reserve(serde_json::json!({}))
                .expect("none")
                .limits()
                .deploy_reserve,
            [0, 0]
        );
        assert_eq!(
            reserve(serde_json::json!({"cf-deploy": 1, "cf-deploy-4g": 2}))
                .expect("both")
                .limits()
                .deploy_reserve,
            [1, 2]
        );
        assert_eq!(
            reserve(serde_json::json!({"cf-deploy-4g": 1}))
                .expect("one")
                .limits()
                .deploy_reserve,
            [0, 1]
        );
        let refused = |value: serde_json::Value, said: &str| {
            let error = reserve(value).expect_err("refused");
            assert!(error.contains(said), "{error}");
        };
        refused(
            serde_json::json!({"cf-2g": 1}),
            "deploy_reserve: `cf-2g` is no deploy label: cf-deploy or cf-deploy-4g, in lowercase",
        );
        refused(
            serde_json::json!({"cf-deploy": 9}),
            "deploy_reserve: cf-deploy between 0 and 8",
        );
        let error = with(|v| {
            container(v);
            v["deploy_reserve"] = serde_json::json!({"cf-deploy": 1});
        })
        .expect_err("a container host");
        assert_eq!(
            error,
            "deploy_reserve: a container host serves no deploy sets; deploys run in machines of their own"
        );
        assert!(
            with(|v| {
                container(v);
                v["deploy_reserve"] = serde_json::json!({"cf-deploy": 0});
            })
            .is_ok(),
            "0 keeps nothing"
        );
        let error =
            with(|v| v["vcpus"] = serde_json::json!({"cf-deploy-4g": 2})).expect_err("a twin's vCPUs");
        assert!(
            error.contains("vcpus: `cf-deploy-4g` has the vCPUs of cf-4g; set those"),
            "{error}"
        );
        // A merge size is its twin's machine as well, and no deploy to keep machines for.
        let error = with(|v| v["vcpus"] = serde_json::json!({"cf-merge-6g": 2})).expect_err("a twin's vCPUs");
        assert!(
            error.contains("vcpus: `cf-merge-6g` has the vCPUs of cf-6g; set those"),
            "{error}"
        );
        refused(
            serde_json::json!({"cf-merge-4g": 1}),
            "deploy_reserve: `cf-merge-4g` is no deploy label",
        );
    }

    /// A container host: its engine.
    fn container(v: &mut serde_json::Value) {
        v["sandbox"] = "container".into();
        v["engine"] = "/run/user/1001/docker.sock".into();
    }

    #[test]
    fn a_host_runs_jobs_in_machines_unless_it_names_an_engine_and_keeps_itself_for_containers() {
        let vm = with(|_| ()).expect("config");
        assert_eq!((vm.sandbox, vm.engine), (Sandbox::Vm, None));
        let host = with(container).expect("a container host");
        assert_eq!(host.sandbox, Sandbox::Container);
        assert_eq!(
            (host.labels, host.only_labels),
            (
                [labels(), vec!["cf-container".into()]].concat(),
                vec!["cf-container".into()]
            ),
            "it takes only the jobs that ask for a container"
        );
        let kept = with(|v| {
            container(v);
            v["labels"] = serde_json::json!(["cf-linux", "cf-container", "cf-ops"]);
            v["only_labels"] = serde_json::json!(["cf-ops"]);
        })
        .expect("labels of its own");
        assert_eq!(
            (kept.labels, kept.only_labels),
            (
                vec!["cf-linux".into(), "cf-container".into(), "cf-ops".into()],
                vec!["cf-ops".into(), "cf-container".into()]
            )
        );
        assert_eq!(
            host.engine.as_deref(),
            Some(Path::new("/run/user/1001/docker.sock"))
        );
        assert_eq!(
            with(|v| v["sandbox"] = "vm".into()).expect("said").sandbox,
            Sandbox::Vm
        );

        let refused = |change: fn(&mut serde_json::Value)| {
            with(|v| {
                container(v);
                change(v);
            })
            .err()
            .unwrap_or_else(|| "taken".into())
        };
        let said = refused(|v| v["sandbox"] = "chroot".into());
        assert!(said.contains("neither `vm` nor `container`"), "{said}");
        for (change, word) in [
            (
                (|v| v["engine"] = serde_json::Value::Null) as fn(&mut serde_json::Value),
                "engine:",
            ),
            (|v| v["engine"] = "docker.sock".into(), "not an absolute path"),
            (
                |v| v["docker_repos"] = serde_json::json!(["org/app"]),
                "docker_repos",
            ),
            (
                |v| v["public_repos"] = serde_json::json!(["org/site"]),
                "public_repos",
            ),
            (|v| v["class"] = "trusted".into(), "class:"),
        ] {
            let said = refused(change);
            assert!(said != "taken" && said.contains(word), "{word}: {said}");
        }
        // A host whose jobs have machines names no engine and does not pass for a container host.
        let said = with(|v| v["engine"] = "/run/docker.sock".into()).expect_err("an engine for nothing");
        assert!(said.starts_with("engine:"), "{said}");
        let said = with(|v| v["labels"] = serde_json::json!(["cf-container"])).expect_err("a machine host");
        assert!(said.contains("`cf-container` names hosts"), "{said}");
    }

    #[test]
    fn a_host_keeps_itself_only_for_labels_it_has() {
        assert_eq!(
            with(|_| ()).expect("config").only_labels,
            Vec::<String>::new(),
            "left out, it keeps itself for nothing"
        );
        let set = |labels: serde_json::Value, only: serde_json::Value| {
            with(|v| {
                v["labels"] = labels;
                v["only_labels"] = only;
            })
        };
        assert_eq!(
            set(
                serde_json::json!(["cf-linux", "cf-ops"]),
                serde_json::json!(["cf-ops"])
            )
            .expect("set")
            .only_labels,
            ["cf-ops"]
        );
        assert_eq!(
            set(serde_json::json!(["cf-linux"]), serde_json::json!(["cf-ops"]))
                .err()
                .as_deref(),
            Some("only_labels: `cf-ops` is not one of the host's labels")
        );
        assert_eq!(
            set(
                serde_json::json!(["cf-ops"]),
                serde_json::json!(["cf-ops", "cf-ops"])
            )
            .err()
            .as_deref(),
            Some("only_labels: `cf-ops` is listed twice")
        );
        assert_eq!(
            set(serde_json::json!(["cf-ops"]), serde_json::json!(["cf-2g"]))
                .err()
                .as_deref(),
            Some("only_labels: `cf-2g` is not one of the host's labels"),
            "a size is no host label"
        );
    }

    #[test]
    fn cf_ops_and_cf_gate_jobs_go_first_unless_the_file_names_other_labels_or_none() {
        assert_eq!(with(|_| ()).expect("config").first_labels, ["cf-ops", "cf-gate"]);
        let set = |first: serde_json::Value| with(|v| v["first_labels"] = first);
        assert_eq!(
            set(serde_json::json!([])).expect("set").first_labels,
            Vec::<String>::new()
        );
        assert_eq!(
            set(serde_json::json!(["cf-release", "cf-ops"]))
                .expect("set")
                .first_labels,
            ["cf-release", "cf-ops"],
            "a label the host does not have is fine: no such job comes"
        );
        assert_eq!(
            set(serde_json::json!(["cf-ops", "cf-ops"])).err().as_deref(),
            Some("first_labels: `cf-ops` is listed twice")
        );
        // A deploy label asks for a size of machine: its jobs go first already.
        for wrong in [
            "cf-2g",
            "cf-deploy",
            "cf-merge-4g",
            "cf-deploy-4g",
            "ops",
            "CF-OPS",
            "",
        ] {
            let refused = set(serde_json::json!([wrong])).err().unwrap_or_default();
            assert!(
                refused.starts_with(&format!("first_labels: `{wrong}` is no host label")),
                "{refused}"
            );
        }
    }

    /// The jobs a whole run waits for start on any shared host, whose file need not name the label. A host kept for
    /// other labels leaves them to the rest, and a trusted host keeps to its own runner group.
    #[test]
    fn every_shared_host_serves_cf_gate_jobs_and_puts_them_first() {
        use cf_workflows::LabelSet;
        let policy = |config: Result<Config, String>| crate::service::serve_policy(&config.expect("config"));
        let gate = LabelSet::new(["cf-2g", "cf-gate"]);
        for shared in [
            policy(with(|_| ())),
            policy(with(|v| v["labels"] = serde_json::json!([]))),
            policy(with(|v| v["labels"] = serde_json::json!(["cf-gate"]))),
        ] {
            assert!(shared.serves_labels(&gate));
            assert!(cf_daemon::first::goes_first(&shared.first_labels, gate.labels()));
            let named = shared.host_labels.iter().filter(|label| *label == "cf-gate");
            assert_eq!(named.count(), 1, "{:?}", shared.host_labels);
            assert!(!shared.serves_labels(&LabelSet::new(["cf-2g", "cf-studio"])));
        }
        let kept = policy(with(|v| {
            v["labels"] = serde_json::json!(["cf-ops"]);
            v["only_labels"] = serde_json::json!(["cf-ops"]);
        }));
        let trusted = policy(trusted_with(|_| {}));
        for other in [kept, policy(with(container)), trusted] {
            assert!(!other.serves_labels(&gate), "{:?}", other.host_labels);
        }
    }

    #[test]
    fn a_hosts_labels_are_its_systems_unless_set_and_only_host_labels() {
        let system = if cfg!(target_os = "macos") {
            "cf-macos"
        } else {
            "cf-linux"
        };
        assert_eq!(with(|_| ()).expect("config").labels, [system]);
        let set = |labels: serde_json::Value| with(|v| v["labels"] = labels);
        assert_eq!(
            set(serde_json::json!(["cf-macos", "cf-studio"]))
                .expect("set")
                .labels,
            ["cf-macos", "cf-studio"]
        );
        assert_eq!(
            set(serde_json::json!([])).expect("none").labels,
            Vec::<String>::new(),
            "a host with none serves only what asks for none"
        );
        let eight: Vec<String> = (0..8).map(|i| format!("cf-host{i}")).collect();
        assert!(set(serde_json::json!(eight)).is_ok(), "eight");
        let nine: Vec<String> = (0..9).map(|i| format!("cf-host{i}")).collect();
        assert_eq!(
            set(serde_json::json!(nine)).err().as_deref(),
            Some("labels: 8 at most")
        );
        for label in [
            "cf-8g",
            "cf-docker",
            "macos",
            "CF-MACOS",
            "cf-",
            "self-hosted",
            "cf-mac os",
        ] {
            assert_eq!(
                set(serde_json::json!([label])).err(),
                Some(format!(
                    "labels: `{label}` is no host label: {}",
                    cf_workflows::HOST_LABEL_RULE
                )),
                "{label}"
            );
        }
        assert_eq!(
            set(serde_json::json!(["cf-macos", "cf-macos"])).err().as_deref(),
            Some("labels: `cf-macos` is listed twice")
        );
        assert!(
            set(serde_json::json!("cf-macos")).is_err(),
            "a list, not one label"
        );
    }

    #[test]
    fn the_vcpus_of_a_size_are_set_by_its_label_and_only_for_a_size_there_is() {
        let set = with(|v| v["vcpus"] = serde_json::json!({"cf-4g": 3, "cf-6g": 3}))
            .expect("config")
            .limits();
        assert_eq!(set.vcpus, [None, Some(3), Some(3), None]);
        for (vcpus, why) in [
            (serde_json::json!({"cf-5g": 3}), "cf-5g"),
            (serde_json::json!({"cf-4g": 0}), "between 1 and 64"),
            (serde_json::json!({"cf-4g": 65}), "between 1 and 64"),
        ] {
            let error = with(|v| v["vcpus"] = vcpus.clone()).expect_err("refused");
            assert!(error.contains(why), "{vcpus}: {error}");
        }
        assert!(with(|v| v["vcpus"] = serde_json::json!({"cf-4g": -1})).is_err());
        assert!(with(|v| v["vcpus"] = serde_json::json!([3])).is_err());
    }

    #[test]
    fn memory_for_ci_is_read_in_gigabytes_of_the_sizes_and_only_within_reason() {
        assert_eq!(Config::parse(WHOLE).expect("config").limits().ci_bytes, None);
        let gib = cf_budget::GIB;
        for (gb, bytes) in [
            (serde_json::json!(10.6), 11_381_663_334),
            (serde_json::json!(6.4), 6_871_947_673),
            (serde_json::json!(10), 10 * gib),
            (serde_json::json!(4096), 4096 * gib),
        ] {
            assert_eq!(
                with(|v| v["ci_memory_gb"] = gb.clone()).map(|c| c.limits().ci_bytes),
                Ok(Some(bytes)),
                "{gb}"
            );
        }
        for gb in [
            serde_json::json!(0),
            serde_json::json!(-1),
            serde_json::json!(4096.01),
            serde_json::json!(1e300),
        ] {
            let error = with(|v| v["ci_memory_gb"] = gb.clone()).expect_err("refused");
            assert!(error.contains("ci_memory_gb"), "{gb}: {error}");
        }
        for gb in [serde_json::json!("10.6"), serde_json::json!([10])] {
            assert!(with(|v| v["ci_memory_gb"] = gb.clone()).is_err(), "{gb}");
        }
        assert_eq!(
            with(|v| v["ci_memory_gb"] = serde_json::Value::Null).map(|c| c.limits().ci_bytes),
            Ok(None)
        );
    }

    #[test]
    fn the_disk_settings_are_gb_above_0_and_left_out_keep_the_defaults() {
        let gib = cf_budget::GIB;
        let whole = Config::parse(WHOLE).expect("config").limits();
        assert_eq!(
            (
                whole.disk_hold_bytes,
                whole.disk_evict_bytes,
                whole.job_disk_bytes
            ),
            (None, None, None)
        );
        type Read = fn(&Limits) -> Option<u64>;
        let keys: [(&str, Read, u64); 3] = [
            ("disk_hold_gb", |l| l.disk_hold_bytes, 65536),
            ("disk_stop_gb", |l| l.disk_evict_bytes, 65536),
            ("job_disk_gb", |l| l.job_disk_bytes, 512),
        ];
        for (key, of, most) in keys {
            for (gb, bytes) in [
                (serde_json::json!(3), Some(3 * gib)),
                (serde_json::json!(2.5), Some(5 * gib / 2)),
                (serde_json::json!(1e-9), Some(1)),
                (serde_json::json!(most), Some(most * gib)),
                (serde_json::Value::Null, None),
            ] {
                assert_eq!(
                    with(|v| v[key] = gb.clone()).map(|c| of(&c.limits())),
                    Ok(bytes),
                    "{key} {gb}"
                );
            }
            for gb in [
                serde_json::json!(0),
                serde_json::json!(-0.0),
                serde_json::json!(-1),
                serde_json::json!(-1e300),
                serde_json::json!(most as f64 + 0.5),
                serde_json::json!(1e300),
            ] {
                let error = with(|v| v[key] = gb.clone()).expect_err("refused");
                assert_eq!(error, format!("{key}: more than 0 and at most {most}"), "{gb}");
            }
            for gb in [
                serde_json::json!("3"),
                serde_json::json!([3]),
                serde_json::json!({"gb": 3}),
                serde_json::json!(true),
            ] {
                let error = with(|v| v[key] = gb.clone()).expect_err("refused");
                assert!(error.contains("invalid type"), "{key} {gb}: {error}");
            }
        }
    }

    #[test]
    fn cpus_for_ci_are_whole_and_within_reason() {
        assert_eq!(Config::parse(WHOLE).expect("config").limits().ci_cpus, None);
        for cpus in [1, 6, 1024] {
            assert_eq!(
                with(|v| v["ci_cpus"] = cpus.into()).map(|c| c.limits().ci_cpus),
                Ok(Some(cpus)),
            );
        }
        for cpus in [serde_json::json!(0), serde_json::json!(1025)] {
            let error = with(|v| v["ci_cpus"] = cpus.clone()).expect_err("refused");
            assert!(error.contains("ci_cpus"), "{cpus}: {error}");
        }
        for cpus in [
            serde_json::json!(-1),
            serde_json::json!(5.5),
            serde_json::json!("6"),
        ] {
            assert!(with(|v| v["ci_cpus"] = cpus.clone()).is_err(), "{cpus}");
        }
    }

    #[test]
    fn the_cpu_wait_limit_is_a_whole_percent_from_10_to_100() {
        assert_eq!(
            Config::parse(WHOLE)
                .expect("config")
                .limits()
                .overcommit_wait_percent,
            None,
            "the budget's 40 unless set"
        );
        for percent in [10, 11, 45, 99, 100] {
            assert_eq!(
                with(|v| v["overcommit_wait_percent"] = percent.into())
                    .map(|c| c.limits().overcommit_wait_percent),
                Ok(Some(percent)),
            );
        }
        for percent in [0, 1, 9, 101, 1000] {
            let error = with(|v| v["overcommit_wait_percent"] = percent.into()).expect_err("refused");
            assert_eq!(
                error, "overcommit_wait_percent: a whole number from 10 to 100 (stops nothing)",
                "{percent}"
            );
        }
        for percent in [
            serde_json::json!(-1),
            serde_json::json!(45.5),
            serde_json::json!("45"),
            serde_json::json!(true),
            serde_json::json!(u64::from(u32::MAX) + 1),
        ] {
            assert!(
                with(|v| v["overcommit_wait_percent"] = percent.clone()).is_err(),
                "{percent}"
            );
        }
        // The budget takes what the file says, and refuses what it would not.
        let facts = cf_budget::HostFacts {
            total_bytes: 64 << 30,
            cores: 8,
        };
        let limited = |percent| {
            cf_budget::Settings::for_headless(facts, 0).limited(&Limits {
                overcommit_wait_percent: Some(percent),
                ..Limits::default()
            })
        };
        assert_eq!(limited(10).map(|s| s.overcommit_wait_percent), Ok(10));
        assert_eq!(limited(100).map(|s| s.overcommit_wait_percent), Ok(100));
        assert!(limited(9).is_err() && limited(101).is_err());
    }

    #[test]
    fn the_cpu_overcommit_is_a_whole_percent_from_100_to_200() {
        assert_eq!(
            Config::parse(WHOLE)
                .expect("config")
                .limits()
                .cpu_overcommit_percent,
            None,
            "off unless set"
        );
        for percent in [100, 101, 150, 200] {
            assert_eq!(
                with(|v| v["cpu_overcommit_percent"] = percent.into())
                    .map(|c| c.limits().cpu_overcommit_percent),
                Ok(Some(percent)),
            );
        }
        for percent in [0, 1, 99, 201, 300] {
            let error = with(|v| v["cpu_overcommit_percent"] = percent.into()).expect_err("refused");
            assert_eq!(
                error, "cpu_overcommit_percent: a whole number from 100 (none) to 200",
                "{percent}"
            );
        }
        for percent in [
            serde_json::json!(-1),
            serde_json::json!(150.5),
            serde_json::json!("150"),
            serde_json::json!(true),
            serde_json::json!(u64::from(u32::MAX) + 1),
        ] {
            assert!(
                with(|v| v["cpu_overcommit_percent"] = percent.clone()).is_err(),
                "{percent}"
            );
        }
        assert_eq!(
            with(|v| v["cpu_overcommit_percent"] = serde_json::Value::Null)
                .map(|c| c.limits().cpu_overcommit_percent),
            Ok(None)
        );
        // A trusted host saying 100 says nothing.
        assert!(trusted_with(|v| v["cpu_overcommit_percent"] = 100.into()).is_ok());
    }

    #[test]
    fn the_hold_is_whole_seconds_from_0_to_300() {
        assert_eq!(
            Config::parse(WHOLE).expect("config").limits().hold_wait,
            None,
            "the budget's two minutes unless set"
        );
        for seconds in [0u32, 1, 120, 300] {
            assert_eq!(
                with(|v| v["hold_seconds"] = seconds.into()).map(|c| c.limits().hold_wait),
                Ok(Some(Millis::secs(seconds.into()))),
            );
        }
        for seconds in [301u64, 3600, u64::from(u32::MAX)] {
            assert_eq!(
                with(|v| v["hold_seconds"] = seconds.into()).map(|c| c.limits().hold_wait),
                Err(format!(
                    "hold_seconds: {seconds} is over 300, after which GitHub takes back a job no Actions runner took"
                )),
            );
        }
        for seconds in [
            serde_json::json!(-1),
            serde_json::json!(120.5),
            serde_json::json!("120"),
            serde_json::json!(u64::from(u32::MAX) + 1),
        ] {
            assert!(
                with(|v| v["hold_seconds"] = seconds.clone()).is_err(),
                "{seconds}"
            );
        }
        // What the file says is what the budget runs with.
        let settings = Settings::for_host(
            cf_budget::HostFacts {
                total_bytes: 16 * cf_budget::GIB,
                cores: 8,
            },
            Mode::Dedicated,
        );
        let limits = with(|v| v["hold_seconds"] = 300.into()).expect("config").limits();
        assert_eq!(
            settings.limited(&limits).map(|s| s.hold_wait),
            Ok(Millis::secs(300))
        );
    }

    #[test]
    fn the_limits_for_jobs_are_the_defaults_unless_set_and_set_only_within_reason() {
        assert_eq!(Config::parse(WHOLE).expect("config").limits(), Limits::default());
        assert_eq!(
            with(|v| {
                v["max_jobs"] = 2.into();
                v["min_free_memory_percent"] = 8.into();
            })
            .map(|c| c.limits()),
            Ok(Limits {
                max_machines: Some(2),
                idle_after: None,
                floor_percent: Some(8),
                ..Limits::default()
            })
        );
        // Idle minutes are a workstation's, and only a Mac is one.
        let mut bounds = vec![("max_jobs", 1, 32), ("min_free_memory_percent", 1, 90)];
        if cfg!(target_os = "macos") {
            assert_eq!(
                with(|v| {
                    v["use"] = "workstation".into();
                    v["idle_minutes"] = 20.into();
                })
                .map(|c| c.limits().idle_after),
                Ok(Some(Millis::mins(20)))
            );
            bounds.push(("idle_minutes", 1, 1440));
        }
        for (key, low, high) in bounds {
            let set = |value: i64| {
                with(|v| {
                    if key == "idle_minutes" {
                        v["use"] = "workstation".into();
                    }
                    v[key] = value.into();
                })
            };
            assert!(set(low).is_ok(), "{key} {low}");
            assert!(set(high).is_ok(), "{key} {high}");
            assert_eq!(
                set(low - 1).err(),
                Some(format!("{key}: between {low} and {high}"))
            );
            assert_eq!(
                set(high + 1).err(),
                Some(format!("{key}: between {low} and {high}"))
            );
            assert!(set(-1).is_err(), "{key} -1");
        }
        assert_eq!(
            with(|v| v["idle_minutes"] = 20.into()).err().as_deref(),
            Some(
                "idle_minutes: only a workstation waits for its person; a dedicated host takes jobs at any time"
            )
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_old_managers_name_is_refused_only_while_the_old_manager_is_installed() {
        let home = tempfile::tempdir().expect("home");
        let config = with(|v| v["machine"] = "build-mac-2".into()).expect("config");
        // No old manager: any name.
        assert_eq!(old_manager_name(home.path(), "Build-Mac-2.local"), None);
        assert_eq!(
            check_beside_old_manager(&config, home.path(), "Build-Mac-2.local"),
            Ok(())
        );
        // Installed, with the name it makes of the host name.
        let agents = home.path().join("Library/LaunchAgents");
        std::fs::create_dir_all(&agents).expect("folder");
        std::fs::write(agents.join("cc.codefusion.runners.plist"), "").expect("plist");
        assert_eq!(
            old_manager_name(home.path(), "Build-Mac-2.local"),
            Some("build-mac-2".to_string())
        );
        let error = check_beside_old_manager(&config, home.path(), "Build-Mac-2.local").expect_err("refused");
        assert!(error.contains("`build-mac-2-vm`"), "{error}");
        let other = with(|v| v["machine"] = "build-mac-2-vm".into()).expect("config");
        assert_eq!(
            check_beside_old_manager(&other, home.path(), "Build-Mac-2.local"),
            Ok(())
        );
        // Installed, with a name of its own.
        let old = home.path().join(".config/codefusion-runners");
        std::fs::create_dir_all(&old).expect("folder");
        std::fs::write(
            old.join("config.json"),
            r#"{"machine": "build-mac-2-vm", "maxJobs": 2}"#,
        )
        .expect("config");
        assert!(check_beside_old_manager(&other, home.path(), "Build-Mac-2.local").is_err());
        assert_eq!(
            check_beside_old_manager(&config, home.path(), "Build-Mac-2.local"),
            Ok(())
        );
    }
}
