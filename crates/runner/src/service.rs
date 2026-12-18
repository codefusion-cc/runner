//! The Runner as a service of one host: `daemon` (what the service manager runs), `enroll` at the console, `check`
//! before an install, `install` and `uninstall`. What differs between macOS and Linux is the daemon's
//! [`Platform`] and the [`ServiceManager`].

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use cf_budget::{Budget, DiskShort, Host as _, HostFacts, HostReading, Settings, Size, admit};
use cf_console_client::ConsoleTokens;
use cf_daemon::names::ServePolicy;
use cf_daemon::update::{
    Changed, SETTINGS, STAYS_UP, SelfUpdate, SettingsChange, SettingsFile, SettingsLook, SettingsSaid,
    UpdateFile,
};
use cf_daemon::{
    HostMachines, HostService, HostSetup, Lines, Platform, ROLL_AT, This, host_service, state_disk_bytes,
};
use cf_ghapp::{AppCredentials, GitHubApp, Http, KeyTokens, RetryPolicy, SystemClock, SystemMonotonic};
use cf_secret::Secret;

use crate::app_key::When;
use crate::commands::VERSION;
use crate::config::{Class, Config};
use crate::console_settings;
use crate::hidden::{self, NoLine};
use crate::manager::ServiceManager;
use crate::release_update::ReleaseUpdate;
use crate::update::{self, CheckoutUpdate, Installer, Started};

/// How long GitHub and the console have to answer one call of a command.
const ANSWER: Duration = Duration::from_secs(30);
/// How long an uninstall waits for the machines to end and their registrations to go.
const RETIRE_WAIT: Duration = Duration::from_secs(120);

/// Set by a signal that asks the service to end.
static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn asked_to_stop(_signal: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

fn watch_signals() {
    let handler = asked_to_stop as extern "C" fn(libc::c_int) as libc::sighandler_t;
    for signal in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: the handler only stores into an atomic, which a signal handler may do, and lives as long as
        // the program.
        unsafe {
            libc::signal(signal, handler);
        }
    }
}

fn home() -> Result<PathBuf, String> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|home| home.is_absolute())
        .ok_or_else(|| "HOME names no folder".into())
}

fn hostname() -> String {
    This::host_name().unwrap_or_default()
}

fn runtime(threads: usize) -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
        .map_err(|error| format!("no runtime: {error}"))
}

/// The GitHub App client, with its tokens and its scale set calls from the console the host is enrolled with, which
/// holds the App's key; on a host that still holds the key ([`held_key`]), signed for with it, and the key's tokens
/// beside it.
fn app_and_key(config: &Config) -> Result<(GitHubApp, Option<Arc<KeyTokens>>), String> {
    let http = Http::new(ANSWER, RetryPolicy::default());
    if let Some(key) = held_key(config, &http)? {
        let app = GitHubApp::with_source(key.clone(), &config.github_api, http);
        return Ok((app, Some(key)));
    }
    let (address, token) = console(config)?
        .ok_or("no GitHub tokens: the settings name no console, which holds the GitHub App's key")?;
    let client = cf_console_client::Client::new(&address, token, http.clone());
    let tokens = ConsoleTokens::new(
        client,
        &config.machine,
        Arc::new(SystemClock),
        Arc::new(SystemMonotonic),
    );
    Ok((
        GitHubApp::with_source(Arc::new(tokens), &config.github_api, http),
        None,
    ))
}

/// [`app_and_key`]'s client alone.
fn app(config: &Config) -> Result<GitHubApp, String> {
    app_and_key(config).map(|(app, _)| app)
}

/// The tokens of the GitHub App's key, when the settings name its folder (`app_dir`) and its key file is there (a
/// link counts): the host signs with it until the console's scale set calls answered it. A key file that is there and
/// does not load keeps the Runner from starting, as before the console held the key.
fn held_key(config: &Config, http: &Http) -> Result<Option<Arc<KeyTokens>>, String> {
    let Some(dir) = config.app_dir.as_deref().filter(|dir| holds_key(dir)) else {
        return Ok(None);
    };
    let credentials =
        AppCredentials::load(dir).map_err(|error| format!("the GitHub App in {}: {error}", dir.display()))?;
    Ok(Some(Arc::new(KeyTokens::from_credentials(
        credentials,
        &config.github_api,
        http.clone(),
        Arc::new(SystemClock),
    ))))
}

/// Whether the App's folder `dir` holds a key file: anything but a file that is not there counts, a link or a file
/// that cannot be read included, so that the Runner says why it does not load.
fn holds_key(dir: &Path) -> bool {
    !matches!(
        std::fs::symlink_metadata(dir.join(crate::app_key::KEY_FILE)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound
    )
}

/// This host's token for the console, when the configuration names one.
fn console(config: &Config) -> Result<Option<(String, Secret<String>)>, String> {
    let Some(address) = &config.console else {
        return Ok(None);
    };
    let path = config.console_token();
    let token = std::fs::read_to_string(&path)
        .map(|text| text.trim().to_string())
        .ok()
        .filter(|token| !token.is_empty())
        .ok_or_else(|| format!("{}: no token for the console; run `enroll` first", path.display()))?;
    Ok(Some((address.clone(), Secret::new(token))))
}

/// The budget's numbers on this host under the configuration: the defaults with what the file sets on top, checked
/// against the file systems of `disks` ([`disks_of`]; 0 checks nothing against one), with what its disk settings
/// leave short of.
fn budget_of(
    facts: HostFacts,
    config: &Config,
    disks: (u64, Option<u64>),
) -> Result<(Settings, Option<DiskShort>), String> {
    cf_daemon::budget_settings::<This>(
        facts,
        config.mode(),
        config.class == Class::Trusted,
        config.sandbox,
        &config.limits(),
        disks,
    )
}

/// The sizes of the file systems jobs write to under the configuration: the state folder's, and the job disks' own
/// folder's when the file names one (0 while its volume is not mounted).
fn disks_of(config: &Config) -> (u64, Option<u64>) {
    (
        state_disk_bytes::<This>(&config.state_dir),
        cf_daemon::job_disks_bytes::<This>(config.job_disks().as_ref()),
    )
}

/// The host a Runner's settings are checked against: its facts and the sizes of the file systems jobs write to.
/// [`Here::THIS`] reads them from the machine it runs on; tests give a host of fixed numbers.
#[derive(Clone, Copy)]
struct Here {
    facts: fn() -> Result<HostFacts, String>,
    disks: fn(&Config) -> (u64, Option<u64>),
}

impl Here {
    /// The machine the Runner runs on.
    const THIS: Here = Here {
        facts: this_host,
        disks: disks_of,
    };

    /// The budget's numbers on this host under `config` ([`budget_of`]).
    fn budget(&self, config: &Config) -> Result<(Settings, Option<DiskShort>), String> {
        budget_of((self.facts)()?, config, (self.disks)(config))
    }
}

/// The settings in `path`, when a Runner can start on them: the file is one it takes, its limits are ones the budget
/// takes on this host, the image it names is installed (no job is taken from GitHub to fail for a missing image),
/// and the host holds a token for the console it names, a host that signs with the App's key it still holds too, as
/// [`service`] needs it.
fn startable(here: Here, path: &Path) -> Result<Config, String> {
    let config = Config::load(path)?;
    #[cfg(target_os = "macos")]
    crate::config::check_beside_old_manager(&config, &home()?, &hostname())?;
    here.budget(&config)?;
    installed_image(&config)?;
    app(&config)?;
    console(&config)?;
    Ok(config)
}

/// What this host is made of, for its budget.
fn this_host() -> Result<HostFacts, String> {
    This::host(Path::new("/"), &[])
        .and_then(|host| host.facts())
        .map_err(|error| format!("{}: {error}", This::SYSTEM))
}

/// The settings a Runner runs with when the console's `overrides` go over the host's file at `path`, and the budget's
/// numbers of them; or why no Runner may start on them. The host's file must be one a Runner starts on by itself, the
/// two together are checked as one file is ([`startable`]), and the console never gives CI more memory or CPUs than
/// the host's ceiling ([`ceiling`]).
fn startable_with(
    here: Here,
    path: &Path,
    overrides: &console_settings::Overrides,
) -> Result<(Config, Settings), String> {
    startable_over(here, path, startable(here, path)?, overrides)
}

/// [`startable_with`] over `host`, the host's file as a Runner starts on it.
fn startable_over(
    here: Here,
    path: &Path,
    host: Config,
    overrides: &console_settings::Overrides,
) -> Result<(Config, Settings), String> {
    let (host_settings, _) = here.budget(&host)?;
    if overrides.is_empty() {
        return Ok((host, host_settings));
    }
    let said =
        |error: &dyn std::fmt::Display| format!("{} with the console's settings: {error}", path.display());
    let text = crate::config::read_settings(path)?;
    let file: serde_json::Value = serde_json::from_str(&text).map_err(|error| said(&error))?;
    let config = Config::parse(&console_settings::over(&file, overrides).to_string()).map_err(|error| {
        // Name the console's setting the file cannot take, not a column of a text nobody wrote.
        let key = overrides.iter().find_map(|(key, value)| {
            let alone = std::iter::once((key.clone(), value.clone())).collect();
            Config::parse(&console_settings::over(&file, &alone).to_string())
                .is_err()
                .then_some(key)
        });
        match key {
            Some(key) => said(&format!(
                "{key}: {}",
                error.split(" at line ").next().unwrap_or_default()
            )),
            None => said(&error),
        }
    })?;
    ceiling(&host, &host_settings, overrides, &config).map_err(|error| said(&error))?;
    let (settings, _) = here.budget(&config).map_err(|error| said(&error))?;
    settings.check().map_err(|error| said(&error))?;
    Ok((config, settings))
}

/// Whether the console's `overrides` stay within what the host lets CI take: its file's `console_limits`, else its
/// own `ci_memory_gb` and `ci_cpus`, else what its budget gives CI by default (`host_settings`). Lower is always
/// within.
fn ceiling(
    host: &Config,
    host_settings: &Settings,
    overrides: &console_settings::Overrides,
    merged: &Config,
) -> Result<(), String> {
    let limits = host.console_limits.clone().unwrap_or_default();
    // The values as the merged file reads them, which it checked already; one it cannot read is over the ceiling.
    if overrides.contains_key("ci_memory_gb") {
        let ceiling = limits.ci_memory_gb.as_ref().or(host.ci_memory_gb.as_ref());
        let most = crate::config::gb_bytes(ceiling)
            .unwrap_or_else(|| host_settings.ci_bytes.unwrap_or(host_settings.away.cap_bytes));
        if crate::config::gb_bytes(merged.ci_memory_gb.as_ref()).is_none_or(|bytes| bytes > most) {
            return Err(format!(
                "ci_memory_gb: the console may give CI at most {} GB here; `console_limits` in the host's file raises that",
                (most as f64 / cf_budget::GIB as f64 * 100.0).floor() / 100.0
            ));
        }
    }
    if overrides.contains_key("ci_cpus") {
        let most = limits.ci_cpus.or(host.ci_cpus).unwrap_or(host_settings.away.cpus);
        if merged.ci_cpus.is_none_or(|cpus| cpus > most) {
            return Err(format!(
                "ci_cpus: the console may give CI at most {most} CPUs here; `console_limits` in the host's file raises that"
            ));
        }
    }
    Ok(())
}

/// The Runner's settings as it started with them, which the service looks at for changes, and the console's changes,
/// which go into the console's own file in the state folder and never into the host's.
struct ConfigFile {
    path: PathBuf,
    read: Vec<u8>,
    /// The host's file as the Runner started with it, for where each setting comes from.
    host: serde_json::Value,
    /// The state folder and the name the Runner started with, which only `install` changes: the service manager
    /// runs the program in that folder, and the machines, records and scale sets go by that name.
    started: (PathBuf, String),
    /// The console's settings the Runner runs with.
    console: std::sync::Mutex<InForce>,
    /// The host the settings are checked against.
    here: Here,
}

/// The console's settings in force: their file's bytes (`None` without one), the settings, and why they are not
/// applied when the Runner started on the host's file alone.
#[derive(Debug, Default)]
struct InForce {
    bytes: Option<Vec<u8>>,
    overrides: console_settings::Overrides,
    not_applied: Option<String>,
    /// Settings taken that only a start applies, though they said they apply at once: the budget refused them.
    owed: bool,
}

impl ConfigFile {
    fn state(&self) -> &Path {
        &self.started.0
    }

    /// The settings a Runner starting now runs with: the host's file with the console's settings over it, or the
    /// host's file alone when those are no longer ones it may start on, as a start does.
    fn starts_on(&self) -> Result<Config, String> {
        let overrides = console_settings::read(self.state())
            .ok()
            .flatten()
            .map(|(overrides, _)| overrides);
        let config =
            match overrides.and_then(|overrides| startable_with(self.here, &self.path, &overrides).ok()) {
                Some((config, _)) => config,
                None => startable(self.here, &self.path)?,
            };
        if (&config.state_dir, &config.machine) == (&self.started.0, &self.started.1) {
            Ok(config)
        } else {
            Err("`state_dir` and `machine` change only with `uninstall` and `install`".into())
        }
    }
}

impl SettingsFile for ConfigFile {
    fn look(&self) -> SettingsLook {
        let host = match std::fs::read(&self.path) {
            Ok(host) => host,
            Err(error) => {
                return SettingsLook::Unusable {
                    why: format!("{}: {error}", self.path.display()),
                };
            }
        };
        // Read under the lock `change` writes under: never its new file beside the bytes in force before it.
        let (console, same) = {
            let force = self.console.lock().expect("console");
            let console = console_settings::load(self.state()).ok().flatten();
            let same = console == force.bytes && !force.owed;
            (console, same)
        };
        if host == self.read && same {
            return SettingsLook::Same;
        }
        match self.starts_on() {
            Ok(_) => SettingsLook::Changed {
                id: version_of(&[host, console.unwrap_or_default()].concat()),
            },
            Err(why) => SettingsLook::Unusable { why },
        }
    }

    /// Writes the console's settings with `change` made, when a Runner could start on the host's file with them over
    /// it; else writes nothing and says why. Settings of the budget alone apply at once, any other when the Runner
    /// starts again.
    fn change(&self, change: &SettingsChange) -> Result<Changed, String> {
        // One change at a time, from the read to the write.
        let _one = crate::app_key::one_change();
        // A file that is unusable now gives way to a fresh one.
        let (now, bytes) = match console_settings::read(self.state()) {
            Ok(Some((overrides, bytes))) => (overrides, Some(bytes)),
            Ok(None) | Err(_) => (console_settings::Overrides::new(), None),
        };
        let next = console_settings::changed(&now, change);
        if next.is_empty() && bytes.is_none() {
            // Nothing to write; what was kept aside before is no longer why they do not apply.
            console_settings::write(self.state(), &next)?;
            self.console.lock().expect("console").not_applied = None;
        }
        if next == now && bytes.is_some() == !next.is_empty() {
            // The files say this already; a start may still be waited for to run with it.
            return Ok(if self.console.lock().expect("console").bytes == bytes {
                Changed::Unchanged
            } else {
                Changed::AtStart
            });
        }
        let (_, settings) = startable_with(self.here, &self.path, &next)?;
        let live = SETTINGS
            .iter()
            .filter(|setting| now.get(setting.file) != next.get(setting.file))
            .all(|setting| setting.live);
        // Held across the write, so that `look` never sees the new file beside the bytes in force before it.
        let mut force = self.console.lock().expect("console");
        console_settings::write(self.state(), &next)?;
        force.not_applied = None;
        // A change that waits for a start is still under way, the console's or one in the host's file: the files stay
        // other than what runs until then, and the budget's numbers come from them only at that start.
        let host_as_started = std::fs::read(&self.path).is_ok_and(|host| host == self.read);
        let written = (!next.is_empty()).then(|| console_settings::text(&next));
        if host_as_started && force.bytes == written {
            // Back to what runs: a start that was waited for is no longer needed.
            return Ok(Changed::Unchanged);
        }
        if live && host_as_started && !force.owed && force.bytes == bytes {
            force.bytes = written;
            force.overrides = next;
            Ok(Changed::Live(Box::new(settings)))
        } else {
            Ok(Changed::AtStart)
        }
    }

    fn not_taken_live(&self) {
        self.console.lock().expect("console").owed = true;
    }

    fn said(&self) -> SettingsSaid {
        let force = self.console.lock().expect("console");
        let mut said = SettingsSaid {
            not_applied: force.not_applied.clone(),
            ..SettingsSaid::default()
        };
        for setting in SETTINGS {
            let host = self.host.get(setting.file);
            let source = if force.overrides.contains_key(setting.file) {
                said.host_values.insert(
                    setting.console.into(),
                    host.map(|value| setting.as_console(value)).unwrap_or_default(),
                );
                "console"
            } else if host.is_some() {
                "host"
            } else {
                "default"
            };
            said.sources.insert(setting.console.into(), source.into());
        }
        said
    }
}

/// What this host serves, from its file.
pub(crate) fn serve_policy(config: &Config) -> ServePolicy {
    ServePolicy {
        repos: config.repos.clone(),
        public_repos: config.public_repos.clone(),
        docker_repos: config.docker_repos.clone(),
        docker_max_jobs: config.docker_max_jobs,
        cache_bytes: config.cache_gb << 30,
        host_labels: config.labels.clone(),
        only_labels: config.only_labels.clone(),
        first_labels: config.first_labels.clone(),
        deploy_sets: config.serves_deploys(),
        trusted: config.trusted_policy(),
        macos: config.macos.as_ref().map(crate::config::MacOsConfig::settings),
        job_disks: config.job_disks(),
    }
}

/// A name for one version of a file's bytes, within one Runner's life.
fn version_of(bytes: &[u8]) -> String {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    bytes.hash(&mut hasher);
    format!("{:016x}", hasher.finish())
}

/// The installed image's root file system; in container mode, its folder, as the engine holds the rest (`check`
/// asks the engine).
fn installed_image(config: &Config) -> Result<PathBuf, String> {
    let store = cf_image::store::Store::new(config.state_dir.join("images"));
    let (installed, how) = match config.sandbox {
        cf_budget::Sandbox::Vm => (store.rootfs(&config.image), "`image install`"),
        cf_budget::Sandbox::Container => (store.installed(&config.image), "`image install` with `--engine`"),
    };
    installed.ok_or_else(|| {
        format!(
            "image {} is not installed in {}; run {how}",
            config.image,
            config.state_dir.display()
        )
    })
}

/// What only a Runner that runs gives its service; a command that only looks or cleans up gives none of it.
#[derive(Default)]
struct Running {
    updates: Option<Arc<dyn SelfUpdate>>,
    settings: Option<Arc<dyn SettingsFile>>,
    /// What the report says of the GitHub App's key from the start: why the settings still name the key's folder,
    /// when they do and no key serves.
    app_key_said: Option<String>,
}

fn service(
    config: &Config,
    (app, held_key): (GitHubApp, Option<cf_daemon::HeldKey>),
    program: &Path,
    Running {
        updates,
        settings,
        app_key_said,
    }: Running,
) -> Result<(Arc<HostMachines>, HostService), String> {
    host_service::<This>(HostSetup {
        machine: config.machine.clone(),
        version: VERSION.into(),
        state_dir: config.state_dir.clone(),
        program: program.to_path_buf(),
        app,
        image: config.image.clone(),
        deadline: config.deadline(),
        mode: config.mode(),
        sandbox: (config.sandbox, config.engine.clone()),
        limits: config.limits(),
        policy: serve_policy(config),
        console: console(config)?,
        stand_in: None,
        updates,
        settings,
        app_key_file: crate::app_key::remembered(&config.state_dir),
        app_key_said,
        held_key,
    })
}

/// The one Runner of a state folder: held for as long as the file it returns is. Two Runners over the same folder
/// would each end the machines the other started and remove what it wrote.
fn only_runner(config: &Config) -> Result<std::fs::File, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let folder = &config.state_dir;
    let said = |error: std::io::Error| format!("{}: {error}", folder.display());
    cf_secret::private_dir(folder).map_err(said)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(cf_daemon::holds::lock_file(folder))
        .map_err(said)?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(std::fs::TryLockError::WouldBlock) => Err(format!(
            "another Runner runs over {}; end it first",
            folder.display()
        )),
        Err(std::fs::TryLockError::Error(error)) => Err(said(error)),
    }
}

/// The GitHub App client an uninstall removes this host's Actions runners with (`config` as [`as_enrolled`] made it):
/// none for a host with no console token it can use (lost, or taken by an earlier `uninstall --leave`) and no App key
/// file, whatever folder its settings name. It can remove nothing at GitHub then, and must still be able to go; the
/// console's Remove takes its Actions runners off GitHub.
fn github_for_uninstall(config: &Config) -> Result<Option<(GitHubApp, Option<cf_daemon::HeldKey>)>, String> {
    if config.console.is_none() && !config.app_dir.as_deref().is_some_and(holds_key) {
        return Ok(None);
    }
    app_and_key(config).map(looking).map(Some)
}

/// [`app_and_key`]'s client and key for a command that only looks or cleans up: it signs with a key the host still
/// holds, and never takes it out, which only a Runner that runs does.
fn looking((app, key): (GitHubApp, Option<Arc<KeyTokens>>)) -> (GitHubApp, Option<cf_daemon::HeldKey>) {
    let held = key.map(|tokens| cf_daemon::HeldKey {
        tokens,
        file: PathBuf::new(),
        take_out: Arc::new(|| Err("only a Runner that runs takes the key out".into())),
    });
    (app, held)
}

/// The configuration with its console only when the host holds a token it can use: one that never enrolled, or whose
/// enrolment was cut off, has nobody to tell when it goes and no tokens to get from it.
fn as_enrolled(mut config: Config) -> Config {
    if console(&config).is_err() {
        config.console = None;
    }
    config
}

fn own_program() -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|error| format!("the Runner's own program: {error}"))
}

/// The state folder of the installed program `program` runs as: `<state>/bin/codefusion-runner`. `None` for a
/// program run from elsewhere, such as a build.
fn installed_state(program: &Path) -> Option<&Path> {
    let bin = program.parent()?;
    (bin.file_name()? == "bin").then_some(bin.parent()?)
}

/// How long a Runner that cannot start runs before it ends, so that the service manager, which starts it again at
/// once, has it try twice a minute and not twice a second: a missing image or key is said twice a minute in the log.
pub const FAILED_START_WAIT: Duration = Duration::from_secs(30);

/// What the service manager runs: the service until it is asked to end. Machines that stand then go on, and the
/// Runner that starts next finds them. One that cannot start ends no sooner than [`FAILED_START_WAIT`] after it
/// began, or at once when it is asked to.
pub fn daemon(config: &Path) -> Result<(), String> {
    let began = std::time::Instant::now();
    let ran = run_daemon(config);
    // SAFETY: no pointer; it only asks whether standard input is a terminal.
    let by_hand = unsafe { libc::isatty(libc::STDIN_FILENO) } == 1;
    if let Err(message) = &ran
        && !by_hand
    {
        // Said now, not after the wait: the log shows why at once.
        eprintln!("codefusion-runner: {message}");
        watch_signals();
        hold_until(began + FAILED_START_WAIT, &STOP);
        std::process::exit(1);
    }
    ran
}

/// How long the Runner has to end after a signal before it ends at once: under launchd's `ExitTimeOut` (60 s) and
/// systemd's `TimeoutStopSec` (90 s), and well over the closing of its sessions at GitHub.
pub const END_WAIT: Duration = Duration::from_secs(55);

/// Set once the service ended after a signal: [`end_on_signal`] waits for it.
static ENDED: AtomicBool = AtomicBool::new(false);

/// Waits on a thread of its own for a signal (`stop`), then has the service end (`trigger`), and ends the program
/// (`end`) when the service has not ended (`ended`) within `wait`: a loop held up by a call that never returns (an
/// open on a volume macOS holds) would not see the signal, and the service manager would wait on it for good.
/// Machines that stand go on and the Runner that starts next finds them, as after any end.
fn end_on_signal(
    stop: &AtomicBool,
    ended: &AtomicBool,
    wait: Duration,
    trigger: impl FnOnce(),
    end: impl FnOnce(),
) {
    while !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(200));
    }
    trigger();
    hold_until(std::time::Instant::now() + wait, ended);
    if !ended.load(Ordering::Relaxed) {
        end();
    }
}

/// Waits until `until`, or until `stop` is set.
fn hold_until(until: std::time::Instant, stop: &AtomicBool) {
    while std::time::Instant::now() < until && !stop.load(Ordering::Relaxed) {
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn run_daemon(config: &Path) -> Result<(), String> {
    let program = own_program()?;
    // First, before anything a new program could fail at: an update under way counts its starts, and puts the
    // program before back when it does not stay up.
    let started = match installed_state(&program) {
        Some(state) => update::guard(state, &program, VERSION)?,
        None => Started::Nothing,
    };
    let Starting {
        config,
        settings,
        key_taken_out,
        console_said,
        only: _only,
    } = start_on(Here::THIS, config)?;
    let path_of_settings = settings.path.clone();
    tracing::subscriber::set_global_default(Lines::new(&config.log(), ROLL_AT))
        .map_err(|error| format!("the log: {error}"))?;
    if let Some(said) = This::keep_state(&config.state_dir) {
        tracing::warn!("{said}");
    }
    if let Some(taken) = &key_taken_out {
        log_key_taken_out(taken);
    }
    if let Some(said) = &console_said {
        tracing::warn!("{said}; the Runner runs on its settings file alone");
    }
    // Only the installed program replaces itself: one run from elsewhere would replace another.
    let updates = (program == config.program())
        .then(|| self_update(&config))
        .flatten();
    let runtime = runtime(2)?;
    let ran = runtime.block_on(async {
        let updates = updates.clone();
        let (app, key) = app_and_key(&config)?;
        let held = key.map(|tokens| held(&config, &path_of_settings, tokens));
        // A key that serves says why it is kept, in its own words.
        let app_key_said = key_taken_out
            .as_ref()
            .filter(|taken| held.is_none() && taken.app_dir_kept.is_some())
            .map(said_of);
        let (_machines, service) = service(
            &config,
            (app, held),
            &program,
            Running {
                updates,
                settings: Some(Arc::new(settings)),
                app_key_said,
            },
        )?;
        let (trigger, stop) = cf_scaleset::shutdown();
        watch_signals();
        std::thread::Builder::new()
            .name("signals".into())
            .spawn(move || {
                end_on_signal(&STOP, &ENDED, END_WAIT, || trigger.trigger(), || {
                    tracing::error!(
                        wait_s = END_WAIT.as_secs(),
                        "the Runner did not end after the signal: it ends now; machines that stand go on and are found again"
                    );
                    // Not an end in order: an update under way counts a program that had to be ended as a failed
                    // start, and puts the one before back after three.
                    std::process::exit(1);
                });
            })
            .map_err(|error| format!("no thread for signals: {error}"))?;
        tracing::info!(version = VERSION, machine = %config.machine, "the Runner starts");
        if let Some(policy) = config.trusted_policy() {
            match trusted_rules(&policy) {
                Ok(line) => tracing::info!(rules = %line, "trusted"),
                Err(why) => tracing::error!(%why, "a trusted host whose rules refuse every job"),
            }
        }
        // Before the first report: the console sends the update's command again until it has the result.
        if let Started::Trying(pending) = &started {
            service.take_up(pending);
        }
        let stays_up = async {
            match started {
                Started::Nothing => {}
                Started::Failed { id, message } => {
                    tracing::warn!(%message, "the update did not take");
                    service.said(&id, false, &message);
                }
                Started::Trying(pending) => {
                    tokio::time::sleep(STAYS_UP).await;
                    service.said(
                        &pending.id,
                        true,
                        &format!("now runs {} (was {})", pending.to, pending.from),
                    );
                    if let Err(error) = UpdateFile::in_state(&config.state_dir).remove() {
                        tracing::warn!(%error, "the update is done, and its file stays");
                    }
                }
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = service.run(stop) => {}
            () = stays_up => {}
        }
        tracing::info!("the Runner ends; machines that stand go on and are found again");
        ENDED.store(true, Ordering::Relaxed);
        Ok(())
    });
    // An update's build is ended with the Runner (the console sends its command again to the one that starts
    // next), and a git call of one is not waited for.
    if let Some(updates) = &updates {
        updates.end();
    }
    runtime.shutdown_timeout(Duration::from_secs(5));
    // Nothing is filtered any more: the record's copies of the secrets are zeroed. A value a task that did not end
    // still holds stays where that task has it, until the process ends.
    cf_secret::forget_held();
    if ran.is_ok()
        && let Some(state) = installed_state(&program)
        && let Err(error) = update::ended_in_order(state, VERSION)
    {
        tracing::warn!(%error, "the update under way still counts this start");
    }
    ran
}

/// How the installed program updates itself: from the checkout it was built in when the configuration names that
/// as its build folder; else, on a host the Runner's releases are made for, from the release of the commit the
/// console names; else from a checkout, whose build says why it builds nothing.
fn self_update(config: &Config) -> Option<Arc<dyn SelfUpdate>> {
    let installer = || Installer {
        installed: config.program(),
        records: config.records(),
        state_dir: config.state_dir.clone(),
        fit: This::fit,
    };
    let checkout = || {
        CheckoutUpdate::of_this_program(
            &config.state_dir,
            &config.program(),
            &config.records(),
            config.build_folder.as_deref(),
            This::fit,
        )
        .map(|update| Arc::new(update) as Arc<dyn SelfUpdate>)
    };
    if config.build_folder.is_some() {
        return checkout();
    }
    ReleaseUpdate::of_this_program(installer(), &config.github_api)
        .map(|update| Arc::new(update) as Arc<dyn SelfUpdate>)
        .or_else(checkout)
}

/// What a Runner starts on: its settings, as [`startable_with`] took them, what became of the App's key folder they
/// named, what became of the console's settings, and the state folder's lock, which it holds for as long as it runs.
struct Starting {
    config: Config,
    settings: ConfigFile,
    key_taken_out: Option<crate::app_key::TakenOut>,
    /// What the log is told of the console's settings, when they are kept aside.
    console_said: Option<String>,
    only: std::fs::File,
}

/// Reads the settings file at `path` as a Runner starts on it, with the console's settings over it when a Runner may
/// start on the two. The console's settings never keep it from starting: ones it may not start on are kept aside and
/// it starts on the host's file alone, as if the console had set nothing.
fn start_on(here: Here, path: &Path) -> Result<Starting, String> {
    // The state folder's lock first: a Runner started beside one that runs changes nothing, the settings file
    // included, which the one that runs may be changing.
    let named = Config::load(path)?;
    let only = only_runner(&named)?;
    // Before the settings are checked: a file that still names the App's key folder whose key file this Runner's
    // take-out deleted loses the folder, or the Runner does not start and an update under way puts the program before
    // back. A key file that is there stays and serves until the console's scale set calls answered this host.
    let key_taken_out = crate::app_key::take_out(path, When::KeyGone)?;
    // As read before it is checked: a change that comes meanwhile is one more start, not one missed.
    let read = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    let host = startable(here, path)?;
    if host.state_dir != named.state_dir {
        return Err(format!(
            "{}: `state_dir` changed while the Runner started; start it again",
            path.display()
        ));
    }
    let state = host.state_dir.clone();
    // A file that cannot be read now says nothing of what it holds: it stays where it is, and the Runner runs without
    // it. One whose settings no Runner could start on is kept aside.
    let console = match console_settings::load(&state) {
        Err(why) => Err((why, false)),
        Ok(None) => Ok(None),
        Ok(Some(bytes)) => console_settings::settings_in(&state, &bytes)
            .and_then(|overrides| {
                startable_over(here, path, host.clone(), &overrides)
                    .map(|(config, _)| Some((config, overrides, bytes)))
            })
            .map_err(|why| (why, true)),
    };
    let (config, force, console_said) = match console {
        Ok(Some((config, overrides, bytes))) => (
            config,
            InForce {
                bytes: Some(bytes),
                overrides,
                ..InForce::default()
            },
            None,
        ),
        Ok(None) => (
            host,
            InForce {
                not_applied: console_settings::set_aside_why(&state),
                ..InForce::default()
            },
            None,
        ),
        Err((why, unusable)) => {
            let said = if unusable {
                let failed = console_settings::set_aside(&state, &why);
                format!(
                    "the console's settings are not applied and are kept as {}: {why}{}",
                    console_settings::SET_ASIDE,
                    failed.map_or(String::new(), |failed| format!(" ({failed})"))
                )
            } else {
                format!("the console's settings are not applied this time: {why}")
            };
            (
                host,
                InForce {
                    // A file that could not be kept aside is the one this Runner runs beside: no start on it again.
                    bytes: console_settings::load(&state).ok().flatten(),
                    not_applied: Some(console_settings::why_said(&why)),
                    ..InForce::default()
                },
                Some(said),
            )
        }
    };
    let settings = ConfigFile {
        path: path.to_path_buf(),
        host: serde_json::from_slice(&read).unwrap_or_default(),
        read,
        started: (config.state_dir.clone(), config.machine.clone()),
        console: std::sync::Mutex::new(force),
        here,
    };
    Ok(Starting {
        config,
        settings,
        key_taken_out,
        console_said,
        only,
    })
}

/// The key the host still holds, for the service: it takes it out of the settings file at `settings` once the
/// console's scale set calls answered this host.
fn held(config: &Config, settings: &Path, tokens: Arc<KeyTokens>) -> cf_daemon::HeldKey {
    let file = config
        .app_dir
        .as_deref()
        .unwrap_or(Path::new("/"))
        .join(crate::app_key::KEY_FILE);
    let settings = settings.to_path_buf();
    cf_daemon::HeldKey {
        tokens,
        file,
        take_out: Arc::new(
            move || match crate::app_key::take_out(&settings, When::Answered)? {
                Some(taken) => Ok(said_of(&taken)),
                None => Ok("the settings name no key folder any more".into()),
            },
        ),
    }
}

/// What became of the App's key file a settings file still named, in words for the log.
fn said_of(taken: &crate::app_key::TakenOut) -> String {
    use crate::app_key::Key;
    let file = taken
        .key_file
        .as_deref()
        .map_or_else(|| "none".to_string(), |file| file.display().to_string());
    let key = match &taken.key {
        Key::Deleted => format!("the key file {file} is deleted"),
        Key::Missing => format!("no key file is at {file}"),
        Key::LinkDeleted { to } => format!(
            "the key file {file} was a link, which is deleted; the file it named, {}, is left: delete it",
            to.display()
        ),
        Key::Kept { why } => format!("the key file {file} could not be deleted ({why}): delete it"),
    };
    match &taken.app_dir_kept {
        None => format!("{key}; `app_dir` is out of the settings"),
        Some(why) => format!("{key}; the settings still name its folder (`app_dir`): {why}"),
    }
}

/// Says in the log what became of the App's key file a settings file still named.
fn log_key_taken_out(taken: &crate::app_key::TakenOut) {
    tracing::warn!(done = %said_of(taken), "the console holds the GitHub App's key");
}

/// The console's one-time code from standard input. A person at a terminal is told what is waited for, and what
/// they type is not shown; a pipe is asked nothing.
fn one_time_code(machine: &str) -> Result<Secret<String>, String> {
    let question =
        format!("The one-time code the console made for `{machine}` (it is not shown), then Enter: ");
    let line = match hidden::read_line(libc::STDIN_FILENO, &question, std::io::stderr()) {
        Ok(line) => line,
        Err(NoLine::Signal(signal)) => hidden::end_by(signal),
        Err(NoLine::NoCode) => return Err("the line on standard input is no code".into()),
        Err(NoLine::Io(error)) => return Err(format!("standard input: {error}")),
    };
    let code = line.trim();
    if code.is_empty() {
        return Err("no code on standard input".into());
    }
    Ok(Secret::new(code.to_string()))
}

/// Enrols this host at the console with the one-time code on standard input, and keeps the token the console
/// answers in the state folder, for this user alone. Neither is printed, and the code is not shown while it is
/// typed.
pub fn enroll(config: &Path) -> Result<(), String> {
    let config = Config::load(config)?;
    let address = config
        .console
        .clone()
        .ok_or("the configuration names no console")?;
    let path = config.console_token();
    if path.exists() {
        return Err(format!(
            "{} is there: this host is enrolled; `uninstall --leave` first",
            path.display()
        ));
    }
    let code = one_time_code(&config.machine)?;
    cf_secret::private_dir(&config.state_dir)
        .map_err(|error| format!("{}: {error}", config.state_dir.display()))?;
    if let Some(said) = This::keep_state(&config.state_dir) {
        eprintln!("note: {said}");
    }
    let facts = This::host(&config.state_dir, &[])
        .and_then(|host| host.facts())
        .map_err(|error| format!("{}: {error}", This::SYSTEM))?;
    let enrolled = runtime(1)?
        .block_on(cf_console_client::enroll(
            // The code is spent by the first request that reaches the console: a retry after a lost answer would
            // meet a token that is gone.
            &Http::new(
                ANSWER,
                RetryPolicy {
                    retries: 0,
                    ..RetryPolicy::default()
                },
            ),
            &address,
            &cf_console_client::Enroll {
                code,
                machine: config.machine.clone(),
                hostname: hostname(),
                model: This::model(),
                version: VERSION.into(),
                cpus: facts.cores,
                memory_bytes: facts.total_bytes,
                os: cf_console_client::Os::this(),
            },
        ))
        .map_err(|error| format!("the console: {error}"))?;
    cf_secret::replace_private(&path, enrolled.token.expose().as_bytes())
        .map_err(|error| format!("{}: {error}", path.display()))?;
    println!(
        "ok: enrolled as {}; the token is in {}",
        enrolled.name,
        path.display()
    );
    Ok(())
}

/// What this host gives jobs under the configuration, as lines of `check`: the sizes it runs, with their CPUs, and
/// how many of the commonest fit side by side ([`room_line`]); then the disk limits they run under ([`disk_line`]).
fn room(config: &Config) -> Vec<Result<String, String>> {
    let disk = disks_of(config);
    let read = This::host(Path::new("/"), &[])
        .and_then(|host| host.facts())
        .map_err(|error| format!("{}: {error}", This::SYSTEM));
    let (facts, (settings, short)) = match read.and_then(|facts| Ok((facts, budget_of(facts, config, disk)?)))
    {
        Ok(read) => read,
        Err(error) => return vec![Err(error)],
    };
    #[cfg(target_os = "macos")]
    let (whose, when) = match config.mac_use {
        crate::config::Use::Dedicated => ("nobody works here", ""),
        crate::config::Use::Workstation => ("someone's own Mac", " while the person is away, none otherwise"),
    };
    #[cfg(not(target_os = "macos"))]
    let (whose, when) = ("nobody sits at it", "");
    vec![
        Ok(room_line(facts, &settings, whose, when)),
        Ok(disk_line(&settings, disk, short)),
    ]
}

/// [`room`]'s line of the disk limits on a state folder's file system of `disk_bytes` (0: not known), and the job
/// disks' own one when they have one ([`disks_of`]), with what they leave short of.
fn disk_line(
    settings: &Settings,
    (disk_bytes, job_disks_bytes): (u64, Option<u64>),
    short: Option<DiskShort>,
) -> String {
    let size = |bytes| match bytes {
        0 => "cannot be read".to_string(),
        bytes => format!("has {}", gib(bytes)),
    };
    let disk = match job_disks_bytes {
        None => match disk_bytes {
            0 => "the size of its file system cannot be read".to_string(),
            bytes => format!("its file system has {}", gib(bytes)),
        },
        Some(jobs) => format!(
            "both file systems: the state folder's {}, the job disks' {}",
            size(disk_bytes),
            size(jobs)
        ),
    };
    let line = format!(
        "no job starts under {} free disk, a job is stopped under {}, each job's disk is {}; {disk}",
        gib(settings.disk_hold_bytes),
        gib(settings.disk_evict_bytes),
        gib(settings.job_disk_bytes),
    );
    match short {
        Some(short) => format!("{line}; but {short}"),
        None => line,
    }
}

/// [`room`]'s line for these facts and settings, in GiB as [`memory_now`]'s.
fn room_line(facts: HostFacts, settings: &Settings, whose: &str, when: &str) -> String {
    let sizes: Vec<String> = [Size::G2, Size::G4, Size::G6, Size::G8]
        .into_iter()
        .filter(|size| settings.can_run(*size).is_ok())
        .map(|size| format!("{} with {} CPUs", size.label(), settings.vcpus_of(size)))
        .collect();
    let ci = settings.ci_bytes.map_or(String::new(), |bytes| {
        format!(" (memory for CI {}, each machine with its overhead)", gib(bytes))
    });
    let overcommit = if settings.cpu_overcommit_percent > 100 {
        format!(
            " carrying {} vCPUs ({}%, while the cores have room)",
            settings.booked_cpus(settings.away.cpus),
            settings.cpu_overcommit_percent
        )
    } else {
        String::new()
    };
    let kept: Vec<String> = Size::DEPLOY
        .into_iter()
        .zip(settings.deploy_reserve)
        .filter(|(_, count)| *count > 0)
        .map(|(size, count)| format!("{count} {}", size.label()))
        .collect();
    let kept = if kept.is_empty() {
        String::new()
    } else {
        format!("; kept for deploys: {}", kept.join(", "))
    };
    format!(
        "{} and {} cores, {whose}: {} and {} CPUs for machines{overcommit}{ci}{when}; {}; {} cf-4g side by side{kept}",
        gib(facts.total_bytes),
        facts.cores,
        gib(settings.away.cap_bytes),
        settings.away.cpus,
        if sizes.is_empty() {
            "no size fits".to_string()
        } else {
            sizes.join(", ")
        },
        settings.side_by_side(&settings.away, Size::G4),
    )
}

/// Memory as `check` and `install` print it: GiB with two decimals.
fn gib(bytes: u64) -> String {
    format!("{:.2} GiB", bytes as f64 / cf_budget::GIB as f64)
}

/// The host's memory at this moment against the floor the budget keeps free, and the sizes a machine could have
/// right now. The budget's own numbers and arithmetic, so the line never disagrees with a Runner that runs; a
/// Runner still waits out its calm minute before it starts one.
fn memory_now(settings: &Settings, reading: &HostReading) -> String {
    // The budget itself says which limits are in force: with the person there, a workstation's are others.
    let limits = match Budget::new(settings.clone()) {
        Ok(mut budget) => {
            budget.observe(reading.at, Some(*reading));
            budget.status(reading.at).limits
        }
        Err(error) => return format!("the settings do not fit this host: {error}"),
    };
    let fit: Vec<&str> = [Size::G2, Size::G4, Size::G6, Size::G8]
        .into_iter()
        .filter(|size| admit(settings, &limits, reading.available_bytes, &[], *size).is_ok())
        .map(Size::label)
        .collect();
    let floor = limits.floor_bytes;
    format!(
        "{} of memory available, {}; {}",
        gib(reading.available_bytes),
        if reading.available_bytes >= floor {
            format!(
                "{} above the floor of {}",
                gib(reading.available_bytes - floor),
                gib(floor)
            )
        } else {
            format!(
                "{} under the floor of {}",
                gib(floor - reading.available_bytes),
                gib(floor)
            )
        },
        if fit.is_empty() {
            "no machine fits beside what runs".to_string()
        } else {
            format!("a machine fits beside what runs: {}", fit.join(", "))
        },
    )
}

/// What the host reads at this moment, as a line of `check`. A look, not something an install needs.
fn now_line(config: &Config) -> String {
    let read = This::host(Path::new("/"), &[]).and_then(|mut host| {
        let facts = host.facts()?;
        Ok((facts, host.read()?))
    });
    match read {
        Ok((facts, reading)) => match budget_of(facts, config, (0, None)) {
            Ok((settings, _)) => memory_now(&settings, &reading),
            Err(error) => error,
        },
        Err(error) => format!("{} could not be read: {error}", This::SYSTEM),
    }
}

/// What an install needs, each as a line that says whether it is there. Nothing is changed. On a Mac that includes
/// a name that is not the cf-runners manager's; on Linux KVM, the cgroups, the user's systemd, user namespaces, pasta
/// and a state folder that runs programs ([`crate::linux::lines`]).
fn needs(config: &Config, home: &Path, hostname: &str, program: &Path) -> Vec<Result<String, String>> {
    #[cfg(target_os = "macos")]
    let mut lines = vec![
        crate::config::check_beside_old_manager(config, home, hostname).map(|()| {
            match crate::config::old_manager_name(home, hostname) {
                Some(old) => format!(
                    "the name `{}` is not the cf-runners manager's (`{old}`), which is left as it is",
                    config.machine
                ),
                None => format!(
                    "the name `{}`; no cf-runners manager is installed for this user",
                    config.machine
                ),
            }
        }),
    ];
    #[cfg(target_os = "linux")]
    let _ = (home, hostname);
    #[cfg(target_os = "linux")]
    let mut lines = crate::linux::lines(
        &crate::linux::Facts::of_this_host(Path::new("/"), &config.state_dir),
        config.sandbox == cf_budget::Sandbox::Container,
    );
    lines.extend(common_needs(config, program));
    lines
}

/// What an install needs on every system.
fn common_needs(config: &Config, program: &Path) -> Vec<Result<String, String>> {
    let key = held_key(config, &Http::new(ANSWER, RetryPolicy::default()));
    let holds_key = matches!(key, Ok(Some(_)));
    let mut lines = vec![
        installed_image(config).map(|_| format!("image {}", config.image)),
        console(config).and_then(|console| match console {
            Some((address, _)) => Ok(format!(
                "a token for the console at {address}, which holds the GitHub App's key"
            )),
            None if holds_key => {
                Ok("no console: the GitHub App's key here serves, and job reports go to the log".into())
            }
            None => {
                Err("no console: it holds the GitHub App's key and gives this host its GitHub tokens".into())
            }
        }),
        This::fit(program).map(|()| format!("{} can start machines", program.display())),
    ];
    lines.extend(room(config));
    lines.extend(config.job_disks().map(|disks| job_disks_line(&disks)));
    // Right after the image: the engine must hold it too.
    if let Some(socket) = &config.engine {
        lines.insert(1, cf_vmm_oci::probe(socket, &config.image));
    }
    if let Some(dir) = &config.app_dir {
        lines.insert(
            0,
            key.map(|key| match key {
                Some(_) => format!(
                    "the GitHub App's key in {}, until the console's scale set calls answer this host",
                    dir.display()
                ),
                None => format!("no key file in {}: GitHub tokens from the console", dir.display()),
            }),
        );
    }
    lines.extend(config.trusted_policy().map(|policy| trusted_rules(&policy)));
    lines
}

/// Where Linux jobs' disks go when the file names their own folder, with the free space of its volume, or why no
/// Linux job would run here now. Nothing is made: a folder not there yet the Runner makes.
fn job_disks_line(disks: &cf_vmhost::JobDisks) -> Result<String, String> {
    disks
        .would_be_ready()
        .map_err(|why| format!("Linux jobs' disks: {why}; no Linux job runs here until it is"))?;
    let free = disks.measured(|folder| {
        This::host(folder, &[])
            .and_then(|mut host| host.read())
            .ok()
            .map(|reading| reading.disk_free_bytes)
    });
    let size = disks.measured(This::disk_bytes);
    Ok(match (free, size) {
        (Some(free), Some(size)) => format!(
            "Linux jobs' disks in {}: its volume has {} free of {}",
            disks.dir.display(),
            gib(free),
            gib(size)
        ),
        _ => format!(
            "Linux jobs' disks in {}: the free space of its volume cannot be read",
            disks.dir.display()
        ),
    })
}

/// What a trusted host runs, or why its rules refuse every job: an install waits for rules that hold, and a running
/// host whose rules stop holding refuses each job with the reason.
fn trusted_rules(policy: &cf_trusted::Policy) -> Result<String, String> {
    let rules = policy
        .rules()
        .map_err(|why| format!("trusted rules that hold; as written they refuse every job: {why}"))?;
    let runs: Vec<String> = rules
        .allow
        .iter()
        .map(|(file, events)| {
            format!(
                "{file} on {}",
                events.iter().map(String::as_str).collect::<Vec<_>>().join(", ")
            )
        })
        .collect();
    Ok(format!(
        "a trusted host: {}'s main runs {}",
        rules.repository,
        runs.join("; ")
    ))
}

fn print(lines: &[Result<String, String>]) -> usize {
    for line in lines {
        match line {
            Ok(line) => println!("ok: {line}"),
            Err(line) => println!("MISSING: {line}"),
        }
    }
    lines.iter().filter(|line| line.is_err()).count()
}

/// Says what an install would find, and with `github` what GitHub shows this host: the repositories it would
/// serve and what the App may not read. It reads only: no scale set, no registration, no file.
pub fn check(config: &Path, github: bool) -> Result<(), String> {
    let config = Config::load(config)?;
    let program = own_program()?;
    let mut missing = print(&needs(&config, &home()?, &hostname(), &program));
    println!("now: {}", now_line(&config));
    if github {
        // The service is built on a folder of its own that is removed after: building it takes up what a Runner
        // that runs leaves in the real one (machines, records, job events), and a look must change none of that.
        let scratch = crate::vm::Scratch::new("check")?;
        let github = looking(app_and_key(&config)?);
        // Nor may it sweep the job disks' folder, whose jobs the scratch state folder does not know.
        let probe = Config {
            state_dir: scratch.path().to_path_buf(),
            console: None,
            job_disk_dir: None,
            ..config.clone()
        };
        let (served, problems) = runtime(1)?.block_on(async {
            let (_machines, service) = service(&probe, github, &program, Running::default())?;
            Ok::<_, String>(service.survey().await)
        })?;
        for line in &served {
            println!("serves: {line}");
        }
        if served.is_empty() && problems.is_empty() {
            println!("serves: nothing; no workflow of a repository the App sees asks for this host");
        }
        for problem in &problems {
            println!("MISSING: {problem}");
        }
        missing += problems.len();
    }
    if missing == 0 {
        Ok(())
    } else {
        Err(format!("{missing} of the checks failed"))
    }
}

/// The Runner's entry in this user's launchd.
#[cfg(target_os = "macos")]
fn manager(home: &Path) -> impl ServiceManager + '_ {
    crate::launchd::Agent {
        home,
        // SAFETY: no arguments; it cannot fail.
        uid: unsafe { libc::getuid() },
        run: &crate::launchd::launchctl,
        pause: crate::launchd::AGENT_PAUSE,
    }
}

/// The Runner's unit in this user's systemd, in the configuration folder that systemd reads.
#[cfg(target_os = "linux")]
fn manager(home: &Path) -> impl ServiceManager + '_ {
    crate::systemd::UserUnit {
        config_home: crate::systemd::config_home(home, &crate::systemd::systemctl),
        run: &crate::systemd::systemctl,
        pause: crate::systemd::UNIT_PAUSE,
    }
}

/// Where the service manager writes what the Runner prints before its own log is open.
fn manager_log(config: &Config) -> PathBuf {
    config.state_dir.join("logs").join(This::SERVICE_LOG)
}

/// Installs this program as the user's service, or replaces the one installed before (the update). It is refused
/// while a machine stands: the Runner that starts would have to take over machines of another version.
pub fn install(config_path: &Path) -> Result<(), String> {
    let config = Config::load(config_path)?;
    let config_path =
        std::fs::canonicalize(config_path).map_err(|error| format!("{}: {error}", config_path.display()))?;
    let (home, program) = (home()?, own_program()?);
    if print(&needs(&config, &home, &hostname(), &program)) > 0 {
        return Err("not installed: the lines marked MISSING first".into());
    }
    let manager = manager(&home);
    let log = manager_log(&config);
    // Before anything is stopped: a path the service manager cannot be told of changes nothing.
    let definition = manager.definition(&config.program(), &config_path, &config.state_dir, &log)?;
    let waits = "wait for its job to end, or `uninstall` to stop it";
    match crate::update::standing(&config.records()) {
        0 => {}
        n => return Err(format!("not installed: {n} machines stand; {waits}")),
    }
    let before = std::fs::read_to_string(manager.path()).ok();
    manager.stop()?;
    // A job may have come between the look and the stop.
    if let (n @ 1.., Some(before)) = (crate::update::standing(&config.records()), &before) {
        manager.start(before)?;
        return Err(format!(
            "not installed: {n} machines stand, the Runner of before runs again; {waits}"
        ));
    }
    crate::update::place(&program, &config.program(), This::fit)?;
    if let Some(said) = This::keep_state(&config.state_dir) {
        eprintln!("note: {said}");
    }
    // The service manager writes there before the Runner has opened its own log.
    if let Some(logs) = log.parent() {
        cf_secret::private_dir(logs).map_err(|error| format!("{}: {error}", logs.display()))?;
    }
    manager.start(&definition)?;
    println!(
        "ok: installed as {}; it runs {} and logs to {}",
        manager.name(),
        config.program().display(),
        config.log().display()
    );
    println!("to look at it: {}", manager.look());
    println!(
        "to undo: codefusion-runner uninstall --config {}",
        config_path.display()
    );
    Ok(())
}

/// Ends the service, stops every machine, removes what this host has at GitHub and removes the service's entry and
/// the program's copy. `leave` also takes the host off the console; `purge` removes the state folder with the images
/// and the logs. What could not be removed is said, and is an error.
pub fn uninstall(config: &Path, leave: bool, purge: bool) -> Result<(), String> {
    let config = as_enrolled(Config::load(config)?);
    let home = home()?;
    let manager = manager(&home);
    manager.stop()?;
    // A Runner started by hand is not the service's and was not ended with it.
    let _only = only_runner(&config)?;
    // The installed copy when it is there: a vm-host is known by the program it runs.
    let installed = config.program();
    let program = if installed.exists() {
        installed
    } else {
        own_program()?
    };
    let nothing_removed = |error: String| {
        format!(
            "{error}; nothing was removed at GitHub, and a machine that stands ends with its job or at its deadline"
        )
    };
    let github = github_for_uninstall(&config).map_err(nothing_removed)?;
    let left = match github {
        None => {
            println!(
                "{}",
                nothing_removed("no GitHub tokens here: no token for the console and no App key file".into())
            );
            Vec::new()
        }
        Some(github) => runtime(2)?.block_on(async {
            let (machines, service) =
                service(&config, github, &program, Running::default()).map_err(nothing_removed)?;
            let ticks = tokio::spawn(async move {
                loop {
                    let machines = machines.clone();
                    let _ = tokio::task::spawn_blocking(move || machines.tick()).await;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            });
            let left = service.retire(RETIRE_WAIT, leave).await;
            ticks.abort();
            Ok::<_, String>(left)
        })?,
    };
    manager.remove()?;
    for line in &left {
        println!("LEFT: {line}");
    }
    if !left.is_empty() {
        return Err(format!(
            "the service is removed, {} things are not; run `uninstall` again",
            left.len()
        ));
    }
    let remove = |path: PathBuf| match std::fs::remove_file(&path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
            Err(format!("{}: {error}", path.display()))
        }
        _ => Ok(()),
    };
    remove(config.program())?;
    if leave {
        remove(config.console_token())?;
    }
    if purge {
        std::fs::remove_dir_all(&config.state_dir)
            .map_err(|error| format!("{}: {error}", config.state_dir.display()))?;
    }
    println!(
        "ok: uninstalled; {}",
        if purge {
            "the state folder is removed".to_string()
        } else {
            format!("{} is kept (`--purge` removes it)", config.state_dir.display())
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A host of fixed numbers, whatever machine runs the tests: 6 cores, 12 GiB, a 1 TiB disk for the state folder
    /// and no folder of its own for job disks.
    const FIXED: Here = Here {
        facts: || {
            Ok(HostFacts {
                total_bytes: 12 * cf_budget::GIB,
                cores: 6,
            })
        },
        disks: |_| (1024 * cf_budget::GIB, None),
    };

    /// `check` says where Linux jobs' disks go and how free their volume is, or why no Linux job would run, and makes
    /// nothing; the disk limits' line names both file systems. Without the setting, there is no such line and the
    /// disk line reads as before.
    #[test]
    fn check_says_where_job_disks_go_with_their_volumes_free_space_or_why_not_and_makes_nothing() {
        use std::os::unix::fs::PermissionsExt as _;
        let root = tempfile::tempdir().expect("a folder");
        let root = std::fs::canonicalize(root.path()).expect("the folder itself");
        let disks = cf_vmhost::JobDisks {
            dir: root.join("jobs"),
            volumes: root.join("Volumes"),
        };
        let line = job_disks_line(&disks).expect("a folder the Runner makes");
        let start = format!("Linux jobs' disks in {}: its volume has ", disks.dir.display());
        assert!(
            line.starts_with(&start) && line.contains(" GiB free of ") && line.ends_with(" GiB"),
            "{line}"
        );
        assert!(!disks.dir.exists(), "check made the folder");
        std::fs::create_dir(&disks.dir).expect("a folder");
        std::fs::set_permissions(&disks.dir, std::fs::Permissions::from_mode(0o777)).expect("open to all");
        let why = job_disks_line(&disks).expect_err("others can write it");
        assert!(
            why.starts_with("Linux jobs' disks: ") && why.ends_with("; no Linux job runs here until it is"),
            "{why}"
        );
        let gone = cf_vmhost::JobDisks {
            dir: root.join("Volumes/External/jobs"),
            volumes: root.join("Volumes"),
        };
        std::fs::create_dir_all(root.join("Volumes/External")).expect("a plain folder");
        let why = job_disks_line(&gone).expect_err("no volume");
        assert!(why.contains("of the job disks is not mounted"), "{why}");
        assert!(!gone.dir.exists(), "check made a folder in the volume's place");

        let settings = This::settings(
            (FIXED.facts)().expect("facts"),
            cf_budget::Mode::Dedicated,
            false,
            cf_budget::Sandbox::Vm,
        );
        let off = disk_line(&settings, (10 * cf_budget::GIB, None), None);
        assert!(off.ends_with("; its file system has 10.00 GiB"), "{off}");
        let both = disk_line(&settings, (10 * cf_budget::GIB, Some(200 * cf_budget::GIB)), None);
        assert!(
            both.ends_with(
                "; both file systems: the state folder's has 10.00 GiB, the job disks' has 200.00 GiB"
            ),
            "{both}"
        );
        let unread = disk_line(&settings, (10 * cf_budget::GIB, Some(0)), None);
        assert!(unread.ends_with("the job disks' cannot be read"), "{unread}");
    }

    /// [`end_on_signal`] on a thread, with `stop` set: whether the service was asked to end, and whether the program
    /// was ended, once the thread is done.
    fn after_signal(ends_within: Option<Duration>, wait: Duration) -> (bool, bool, Duration) {
        let stop = Arc::new(AtomicBool::new(false));
        let ended = Arc::new(AtomicBool::new(false));
        let triggered = Arc::new(AtomicBool::new(false));
        let killed = Arc::new(AtomicBool::new(false));
        let watcher = {
            let (stop, ended, triggered, killed) =
                (stop.clone(), ended.clone(), triggered.clone(), killed.clone());
            std::thread::spawn(move || {
                end_on_signal(
                    &stop,
                    &ended,
                    wait,
                    || triggered.store(true, Ordering::Relaxed),
                    || killed.store(true, Ordering::Relaxed),
                );
            })
        };
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !triggered.load(Ordering::Relaxed),
            "asked to end before any signal"
        );
        let began = std::time::Instant::now();
        stop.store(true, Ordering::Relaxed);
        if let Some(after) = ends_within {
            std::thread::sleep(after);
            ended.store(true, Ordering::Relaxed);
        }
        watcher.join().expect("the watcher");
        (
            triggered.load(Ordering::Relaxed),
            killed.load(Ordering::Relaxed),
            began.elapsed(),
        )
    }

    /// A service held up after the signal (its loop in a call that never returns) does not keep the program from
    /// ending: it ends once the wait is over, not before.
    #[test]
    fn a_runner_held_up_after_a_signal_ends_once_the_wait_is_over() {
        let (triggered, killed, took) = after_signal(None, Duration::from_millis(600));
        assert!(triggered, "the service was not asked to end");
        assert!(killed, "a Runner held up after the signal was left running");
        assert!(
            took >= Duration::from_millis(600),
            "ended before its wait: {took:?}"
        );
    }

    /// A service that ends in time after the signal ends as it always did: the program is not ended for it.
    #[test]
    fn a_runner_that_ends_in_time_after_a_signal_is_not_ended_for_it() {
        let (triggered, killed, took) =
            after_signal(Some(Duration::from_millis(100)), Duration::from_secs(5));
        assert!(triggered, "the service was not asked to end");
        assert!(!killed, "a Runner that ended in time was ended");
        assert!(took < Duration::from_secs(5), "waited the whole wait: {took:?}");
    }

    /// A folder a Runner could start in: its state folder with image `2026.10.1` installed and a token for the
    /// console, and `config.json`, which `write` writes with the mode a settings file must have.
    struct Startable {
        folder: tempfile::TempDir,
        state: PathBuf,
        path: PathBuf,
    }

    impl Startable {
        fn new() -> Startable {
            use std::os::unix::fs::PermissionsExt as _;
            let folder = tempfile::tempdir().expect("folder");
            let (state, path) = (folder.path().join("state"), folder.path().join("config.json"));
            let installed = state.join("images").join("2026.10.1");
            std::fs::create_dir_all(&installed).expect("an image's folder");
            std::fs::write(installed.join(cf_image::store::ROOTFS_NAME), b"").expect("an image");
            std::fs::write(state.join("console-token"), TOKEN).expect("a token");
            std::fs::set_permissions(
                state.join("console-token"),
                std::fs::Permissions::from_mode(0o600),
            )
            .expect("a mode");
            Startable { folder, state, path }
        }

        fn token(&self) -> PathBuf {
            self.state.join("console-token")
        }

        fn text(&self, image: &str, more: &str) -> String {
            format!(
                r#"{{"machine": "settings-test-vm", "state_dir": "{}", "console": "https://console.example", "image": "{image}", "use": "dedicated"{more}}}"#,
                self.state.display(),
            )
        }

        fn write(&self, text: &str) {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::write(&self.path, text).expect("written");
            std::fs::set_permissions(&self.path, std::fs::Permissions::from_mode(0o600)).expect("a mode");
        }

        /// Names the App's folder in the settings, with the App and its key in it, as a host that still holds the
        /// key has them; the key file's path.
        fn holding_key(&self) -> PathBuf {
            use std::os::unix::fs::PermissionsExt as _;
            let key = self.folder.path().join("app").join("app.pem");
            let folder = key.parent().expect("a folder");
            std::fs::create_dir_all(folder).expect("the App's folder");
            std::fs::write(folder.join("app.json"), r#"{"client_id":"Iv23abc"}"#).expect("the App");
            std::fs::write(&key, &cf_fake_github::test_key().private_pem).expect("a key");
            std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).expect("a mode");
            let mut settings: serde_json::Value =
                serde_json::from_str(&self.text("2026.10.1", "")).expect("JSON");
            settings["app_dir"] = folder.display().to_string().into();
            self.write(&settings.to_string());
            key
        }

        /// The settings file of a Runner started on what the file holds now.
        fn file(&self) -> ConfigFile {
            self.start().expect("a Runner starts on it").settings
        }

        /// A Runner started on what the files hold now, as `daemon` starts one, once the state folder's lock is free.
        fn start(&self) -> Result<Starting, String> {
            once_free(|| start_on(FIXED, &self.path))
        }
    }

    /// What `take` gives once the state folder's lock is free. A process another test starts the moment a Runner
    /// ends holds a copy of the lock from its fork until it has become its program, so the Runner seems to run on for
    /// that moment. A lock still held after 5 seconds, and any other refusal, is said as it is.
    fn once_free<T>(mut take: impl FnMut() -> Result<T, String>) -> Result<T, String> {
        let began = std::time::Instant::now();
        loop {
            match take() {
                Err(why)
                    if why.starts_with("another Runner runs over")
                        && began.elapsed() < Duration::from_secs(5) =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                taken => return taken,
            }
        }
    }

    /// A process forked the moment a Runner ends holds the lock until it becomes its program: a Runner started then
    /// is refused, and one started once the copy is gone runs. Forked by hand and held on purpose, on Linux and macOS
    /// alike.
    #[test]
    fn a_runner_starts_once_a_process_forked_meanwhile_lets_go_of_the_lock() {
        use std::io::Read as _;
        use std::os::fd::AsRawFd as _;
        use std::os::unix::process::CommandExt as _;
        let here = Startable::new();
        here.write(&here.text("2026.10.1", ""));
        let started = here.start().expect("a Runner starts");
        let (mut forked, says) = std::io::pipe().expect("a pipe");
        let said = says.as_raw_fd();
        let child = std::thread::spawn(move || {
            let mut command = std::process::Command::new("/usr/bin/true");
            // SAFETY: write(2) and nanosleep(2) only, both async-signal-safe, between the fork and the program.
            unsafe {
                command.pre_exec(move || {
                    libc::write(said, b"f".as_ptr().cast(), 1);
                    let hold = libc::timespec {
                        tv_sec: 2,
                        tv_nsec: 0,
                    };
                    libc::nanosleep(&hold, std::ptr::null_mut());
                    Ok(())
                });
            }
            let status = command.status();
            drop(says);
            status
        });
        forked.read_exact(&mut [0u8]).expect("forked");
        drop(started);
        let refused = start_on(FIXED, &here.path)
            .err()
            .expect("the fork's copy holds the lock");
        assert!(refused.starts_with("another Runner runs over"), "{refused}");
        let again = here.start().expect("a Runner starts once the copy is gone");
        assert!(child.join().expect("the fork").expect("ran").success());
        drop(again);
    }

    /// The console's settings are checked by a Runner that holds its state folder's lock: no check takes or lets go of
    /// it, however many run in a row or at once, so none is refused as if another Runner ran, and the Runner keeps
    /// the folder.
    #[test]
    fn checks_in_a_row_and_at_once_never_touch_the_state_folders_lock() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "max_jobs": 3"#));
        let started = here.start().expect("a Runner starts");
        let file = &started.settings;
        for round in 0..200u32 {
            let jobs = 1 + round % 2;
            assert!(
                file.change(&change(&[("max_jobs", jobs.into())])).is_ok(),
                "round {round}"
            );
        }
        std::thread::scope(|threads| {
            for thread in 0..4u32 {
                threads.spawn(move || {
                    for round in 0..50u32 {
                        let jobs = 1 + (thread + round) % 3;
                        let changed = file.change(&change(&[("max_jobs", jobs.into())]));
                        assert!(changed.is_ok(), "thread {thread}, round {round}: {changed:?}");
                        assert!(
                            !matches!(file.look(), SettingsLook::Unusable { .. }),
                            "thread {thread}, round {round}"
                        );
                    }
                });
            }
        });
        let refused = start_on(FIXED, &here.path)
            .err()
            .expect("the Runner still holds the folder");
        assert!(refused.starts_with("another Runner runs over"), "{refused}");
    }

    #[test]
    fn the_settings_file_is_new_when_its_bytes_are_and_usable_when_a_runner_could_start_on_it() {
        use std::os::unix::fs::PermissionsExt as _;
        let here = Startable::new();
        let (folder, state, path, token) = (here.folder.path(), &here.state, &here.path, here.token());
        let text = |image: &str, more: &str| here.text(image, more);
        let write = |text: &str| here.write(text);
        let started = text("2026.10.1", "");
        write(&started);
        let file = here.file();
        assert_eq!(file.look(), SettingsLook::Same);

        write(&text("2026.10.1", r#", "docker_repos": ["org/app"]"#));
        let SettingsLook::Changed { id: first } = file.look() else {
            panic!("a setting changed: {:?}", file.look());
        };
        assert_eq!(
            file.look(),
            SettingsLook::Changed { id: first.clone() },
            "one version, one name"
        );
        write(&text("2026.10.1", r#", "docker_repos": ["org/other"]"#));
        let SettingsLook::Changed { id: second } = file.look() else {
            panic!("another setting changed");
        };
        assert_ne!(first, second);

        let unusable = |why: &str| match file.look() {
            SettingsLook::Unusable { why: said } => assert!(said.contains(why), "{said}"),
            other => panic!("{why}: {other:?}"),
        };
        write(&text("2026.10.20", ""));
        unusable("is not installed");
        // The console's token gone (`uninstall --leave`): the next Runner could not start.
        std::fs::rename(&token, token.with_extension("away")).expect("moved");
        write(&text("2026.10.1", r#", "docker_repos": ["org/app"]"#));
        unusable("run `enroll` first");
        std::fs::rename(token.with_extension("away"), &token).expect("moved back");
        // A key folder whose key file is there and does not load: the next Runner could not sign with it.
        let app = folder.join("app");
        std::fs::create_dir_all(&app).expect("the App's folder");
        std::fs::write(app.join("app.json"), r#"{"client_id":"Iv23abc"}"#).expect("the App");
        std::fs::write(app.join("app.pem"), "not a key").expect("a key file");
        write(&text(
            "2026.10.1",
            &format!(r#", "app_dir": "{}""#, app.display()),
        ));
        unusable("the GitHub App in");
        // One whose key file is gone: the console's tokens serve.
        std::fs::remove_file(app.join("app.pem")).expect("gone");
        write(&text(
            "2026.10.1",
            &format!(r#", "app_dir": "{}""#, app.display()),
        ));
        assert!(matches!(file.look(), SettingsLook::Changed { .. }));
        write(&started.replace("settings-test-vm", "other-vm"));
        unusable("change only with `uninstall` and `install`");
        let elsewhere = folder.join("elsewhere");
        std::fs::create_dir_all(elsewhere.join("images").join("2026.10.1")).expect("an image's folder");
        std::fs::write(
            elsewhere
                .join("images")
                .join("2026.10.1")
                .join(cf_image::store::ROOTFS_NAME),
            b"",
        )
        .expect("an image");
        std::fs::write(elsewhere.join("console-token"), TOKEN).expect("a token");
        write(&started.replace(&state.display().to_string(), &elsewhere.display().to_string()));
        unusable("change only with `uninstall` and `install`");
        write("{");
        unusable(&path.display().to_string());
        write(&text("2026.10.1", r#", "docker_max_jobs": "one""#));
        unusable("expected usize");
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o666)).expect("a mode");
        unusable("others can write it");
        std::fs::remove_file(path).expect("removed");
        unusable(&path.display().to_string());

        write(&started);
        assert_eq!(file.look(), SettingsLook::Same, "put back as it was");
    }

    /// The disk settings a small host's file gives reach the budget a Runner starts with, and one that no file system
    /// of the state folder's size could meet makes the file one no Runner starts on.
    #[test]
    fn the_disk_settings_reach_the_budget_and_a_hold_past_the_state_folders_disk_is_refused() {
        let here = Startable::new();
        let gib = cf_budget::GIB;
        here.write(&here.text("2026.10.1", ""));
        let file = here.file();
        let budget = |more: &str| {
            here.write(&here.text("2026.10.1", more));
            let config = Config::load(&here.path).expect("a file");
            FIXED.budget(&config).map(|(settings, _)| {
                (
                    settings.disk_hold_bytes,
                    settings.disk_evict_bytes,
                    settings.job_disk_bytes,
                )
            })
        };
        assert_eq!(budget(""), Ok((25 * gib, 5 * gib, 40 * gib)), "the defaults");
        assert_eq!(
            budget(r#", "disk_hold_gb": 3, "disk_stop_gb": 1.5, "job_disk_gb": 6"#),
            Ok((3 * gib, 3 * gib / 2, 6 * gib))
        );
        assert!(matches!(file.look(), SettingsLook::Changed { .. }));
        let unusable = |more: &str, why: &str| {
            here.write(&here.text("2026.10.1", more));
            match file.look() {
                SettingsLook::Unusable { why: said } => assert!(said.contains(why), "{more}: {said}"),
                other => panic!("{more}: {other:?}"),
            }
        };
        let past = ((FIXED.disks)(&Config::load(&here.path).expect("a file")).0 / gib + 1).to_string();
        unusable(&format!(r#", "disk_hold_gb": {past}"#), "no job would ever start");
        unusable(r#", "disk_hold_gb": 0.5"#, "no job starts is under");
        unusable(r#", "disk_stop_gb": 0.5"#, "a job is stopped is under");
        unusable(
            r#", "disk_hold_gb": 3, "disk_stop_gb": 4"#,
            "is above the one under which no job starts",
        );
        unusable(r#", "job_disk_gb": 3"#, "a job's disk of");
        unusable(r#", "disk_stop_gb": -1"#, "disk_stop_gb: more than 0");
    }

    /// A change of the console's settings, by the settings files' keys.
    fn change(values: &[(&'static str, serde_json::Value)]) -> SettingsChange {
        SettingsChange::of(
            values
                .iter()
                .map(|(key, value)| (*key, (!value.is_null()).then(|| value.clone()))),
        )
    }

    /// The console's file as it is now, `None` without one.
    fn console_now(here: &Startable) -> Option<serde_json::Value> {
        std::fs::read(console_settings::path(&here.state))
            .ok()
            .map(|bytes| serde_json::from_slice(&bytes).expect("JSON"))
    }

    /// The files of the state folder that are the console's.
    fn console_files(here: &Startable) -> Vec<String> {
        let mut files: Vec<String> = std::fs::read_dir(&here.state)
            .expect("listed")
            .map(|entry| entry.expect("entry").file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("console-settings"))
            .collect();
        files.sort();
        files
    }

    /// The budget's numbers a Runner started on `config` runs with.
    fn budget_for(config: &Config) -> Settings {
        FIXED.budget(config).expect("a budget").0
    }

    /// The console's `settings` command, as the daemon takes it: read, then written by the settings file.
    fn command(file: &ConfigFile, args: serde_json::Value) -> Result<(), String> {
        file.change(&SettingsChange::from_args(Some(&args))?).map(|_| ())
    }

    /// An empty list of repositories serves every private repository in the host's file, so the console may not send
    /// one: refused, neither file is touched. `null` gives the host's own list back, and a list of one serves that one.
    #[test]
    fn the_console_may_not_send_an_empty_list_of_repositories_and_null_gives_the_hosts_back() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "repos": ["org/host"]"#));
        let file = here.file();
        command(&file, serde_json::json!({"maxJobs": 2})).expect("taken");
        let repos = || here.start().expect("a Runner starts on them").config.repos;
        let (host, console) = (
            std::fs::read(&here.path).expect("read"),
            std::fs::read(console_settings::path(&here.state)).expect("read"),
        );
        assert_eq!(
            command(&file, serde_json::json!({"repos": []})),
            Err("repositories: an empty list would serve every private repository; send null for the host's own".into())
        );
        assert_eq!(std::fs::read(&here.path).expect("read"), host, "the host's file");
        assert_eq!(
            std::fs::read(console_settings::path(&here.state)).expect("read"),
            console,
            "the console's file"
        );
        assert_eq!(repos(), ["org/host"]);

        command(&file, serde_json::json!({"repos": ["org/app"]})).expect("taken");
        assert_eq!(repos(), ["org/app"]);
        command(&file, serde_json::json!({"repos": null})).expect("taken");
        assert_eq!(repos(), ["org/host"], "the host's own again");
        assert_eq!(console_now(&here), Some(serde_json::json!({"max_jobs": 2})));
        assert_eq!(
            std::fs::read(&here.path).expect("read"),
            host,
            "the host's file is never written"
        );
    }

    /// The console's settings go into their own file in the state folder, for this user alone, never into the host's;
    /// a Runner started again runs with them, the budget's apply at once, and `null` puts the host's back.
    #[test]
    fn the_consoles_settings_go_into_their_own_file_apply_at_once_and_null_puts_the_hosts_back() {
        use std::os::unix::fs::PermissionsExt as _;
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "max_jobs": 3, "docker_repos": ["org/app"]"#));
        let host = std::fs::read(&here.path).expect("read");
        let file = here.file();
        let applied = file
            .change(&change(&[
                ("max_jobs", 2.into()),
                ("min_free_memory_percent", 30.into()),
            ]))
            .expect("taken");
        let started = here.start().expect("a Runner starts on them");
        assert_eq!(
            (started.config.max_jobs, started.config.min_free_memory_percent),
            (Some(2), Some(30))
        );
        assert_eq!(
            started.config.docker_repos,
            vec!["org/app".to_string()],
            "the host's other settings stay"
        );
        assert_eq!(
            applied,
            Changed::Live(Box::new(budget_for(&started.config))),
            "the numbers a start would have"
        );
        drop(started);
        assert_eq!(
            std::fs::read(&here.path).expect("read"),
            host,
            "the host's file is never written"
        );
        assert_eq!(
            console_now(&here),
            Some(serde_json::json!({"max_jobs": 2, "min_free_memory_percent": 30}))
        );
        let mode = std::fs::metadata(console_settings::path(&here.state))
            .expect("there")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "only its owner reads it");
        assert_eq!(
            file.look(),
            SettingsLook::Same,
            "applied at once: no start is waited for"
        );

        let said = file.said();
        assert_eq!(said.sources["maxJobs"], "console");
        assert_eq!(said.sources["minFreeMemoryPercent"], "console");
        assert_eq!(said.sources["idleMinutes"], "default");
        assert_eq!(said.sources["repos"], "default");
        assert_eq!(
            said.sources.len(),
            SETTINGS.len(),
            "every setting the console can set"
        );
        assert_eq!(
            said.host_values,
            [
                ("maxJobs".to_string(), serde_json::json!(3)),
                ("minFreeMemoryPercent".to_string(), serde_json::Value::Null)
            ]
            .into(),
            "the host's own, null for its default"
        );
        assert_eq!(said.not_applied, None);

        let again = here.file();
        assert_eq!(
            again.change(&change(&[("max_jobs", 2.into())])),
            Ok(Changed::Unchanged),
            "the same again changes nothing"
        );
        let applied = again
            .change(&change(&[("max_jobs", serde_json::Value::Null)]))
            .expect("taken");
        assert_eq!(
            here.start().expect("starts").config.max_jobs,
            Some(3),
            "the host's again"
        );
        assert!(matches!(applied, Changed::Live(_)));
        assert_eq!(
            console_now(&here),
            Some(serde_json::json!({"min_free_memory_percent": 30}))
        );
        again
            .change(&change(&[("min_free_memory_percent", serde_json::Value::Null)]))
            .expect("taken");
        assert_eq!(console_now(&here), None, "nothing set: no file");
        assert_eq!(again.said().sources["maxJobs"], "host");
        assert_eq!(std::fs::read(&here.path).expect("read"), host);
        assert_eq!(console_files(&here), Vec::<String>::new());
    }

    /// Labels, kept labels, repositories and the longest job take a start: they are kept, the files then say other
    /// settings, and a Runner started again has them.
    #[test]
    fn settings_only_a_start_takes_up_are_kept_and_the_runner_starts_again_on_them() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "repos": ["org/app"]"#));
        let host = std::fs::read(&here.path).expect("read");
        let file = here.file();
        assert_eq!(
            file.change(&change(&[
                ("labels", serde_json::json!(["cf-linux", "cf-ops"])),
                ("only_labels", serde_json::json!(["cf-ops"])),
                ("repos", serde_json::json!(["org/app", "org/ops"])),
                ("deadline_minutes", 90.into()),
                ("max_jobs", 2.into()),
            ])),
            Ok(Changed::AtStart)
        );
        assert!(
            matches!(file.look(), SettingsLook::Changed { .. }),
            "{:?}",
            file.look()
        );
        let config = here.start().expect("starts").config;
        assert_eq!(
            (
                config.labels,
                config.only_labels,
                config.repos,
                config.deadline_minutes,
                config.max_jobs
            ),
            (
                vec!["cf-linux".to_string(), "cf-ops".to_string()],
                vec!["cf-ops".to_string()],
                vec!["org/app".to_string(), "org/ops".to_string()],
                90,
                Some(2)
            )
        );
        // A budget's setting while a start is still waited for is kept for that start too.
        assert_eq!(
            file.change(&change(&[("max_jobs", 1.into())])),
            Ok(Changed::AtStart)
        );
        assert_eq!(std::fs::read(&here.path).expect("read"), host);
    }

    /// A host's file edited under a running Runner is taken up at its next start, so a budget's change of the
    /// console's waits for that start too: the host's new values never apply half.
    #[test]
    fn a_change_while_the_hosts_file_waits_for_a_start_applies_at_that_start() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "max_jobs": 3"#));
        let file = here.file();
        here.write(&here.text("2026.10.1", r#", "max_jobs": 3, "repos": ["org/app"]"#));
        assert_eq!(
            file.change(&change(&[("max_jobs", 2.into())])),
            Ok(Changed::AtStart)
        );
        let config = here.start().expect("starts").config;
        assert_eq!(
            (config.max_jobs, config.repos),
            (Some(2), vec!["org/app".to_string()])
        );
    }

    /// Settings the budget refused to take at once are owed a start: the files say other settings from then on, and a
    /// later change of the budget's waits for that start too.
    #[test]
    fn settings_the_budget_did_not_take_at_once_are_owed_a_start() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", ""));
        let file = here.file();
        assert!(matches!(
            file.change(&change(&[("max_jobs", 2.into())])),
            Ok(Changed::Live(_))
        ));
        assert_eq!(file.look(), SettingsLook::Same);
        file.not_taken_live();
        assert!(
            matches!(file.look(), SettingsLook::Changed { .. }),
            "{:?}",
            file.look()
        );
        assert_eq!(
            file.change(&change(&[("max_jobs", 3.into())])),
            Ok(Changed::AtStart)
        );
        assert_eq!(here.start().expect("starts").config.max_jobs, Some(3));
    }

    /// Clearing a setting the console no longer holds, after its file was kept aside, is a fresh start too: the report
    /// stops saying why the old file does not apply.
    #[test]
    fn a_clear_after_a_file_was_kept_aside_stops_saying_why() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", ""));
        std::fs::write(console_settings::path(&here.state), b"{").expect("written");
        let started = here.start().expect("starts");
        assert!(started.settings.said().not_applied.is_some());
        assert_eq!(
            started
                .settings
                .change(&change(&[("max_jobs", serde_json::Value::Null)])),
            Ok(Changed::Unchanged)
        );
        assert_eq!(started.settings.said().not_applied, None);
        drop(started);
        assert_eq!(here.start().expect("starts").settings.said().not_applied, None);
        assert!(
            here.state.join(console_settings::SET_ASIDE).exists(),
            "the old file stays kept"
        );
    }

    /// A pipe in place of the console's file never holds up a start, and is no file of settings.
    #[test]
    fn a_pipe_in_place_of_the_consoles_file_never_holds_up_a_start() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "max_jobs": 3"#));
        let path = console_settings::path(&here.state);
        let name = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).expect("a path");
        // SAFETY: a valid, NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0, "a pipe");
        let started = here.start().expect("starts");
        assert_eq!(started.config.max_jobs, Some(3));
        assert!(
            started
                .console_said
                .as_deref()
                .is_some_and(|said| said.ends_with("no file")),
            "{:?}",
            started.console_said
        );
        assert_eq!(started.settings.look(), SettingsLook::Same);
        assert!(!here.state.join(console_settings::SET_ASIDE).exists());
    }

    /// A console's file the Runner cannot read now says nothing of what it holds: the Runner starts on the host's file
    /// alone, says why, and leaves the file where it is.
    #[test]
    fn a_consoles_file_that_cannot_be_read_stays_where_it_is() {
        use std::os::unix::fs::PermissionsExt as _;
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "max_jobs": 3"#));
        let path = console_settings::path(&here.state);
        std::fs::write(&path, br#"{"max_jobs": 2}"#).expect("written");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).expect("closed");
        if std::fs::read(&path).is_ok() {
            return; // root reads it anyway
        }
        let started = here.start().expect("starts");
        assert_eq!(started.config.max_jobs, Some(3));
        let said = started.console_said.clone().expect("said");
        assert!(
            said.starts_with("the console's settings are not applied this time: "),
            "{said}"
        );
        assert!(started.settings.said().not_applied.is_some());
        assert_eq!(
            started.settings.look(),
            SettingsLook::Same,
            "no start again for it"
        );
        drop(started);
        assert!(!here.state.join(console_settings::SET_ASIDE).exists());
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).expect("open");
        assert_eq!(
            here.start().expect("starts").config.max_jobs,
            Some(2),
            "used once it can be read"
        );
    }

    /// What no Runner could start on is refused with the reason, nothing written and the files as they were.
    #[test]
    fn a_change_no_runner_could_start_on_is_refused_and_nothing_is_written() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "max_jobs": 3"#));
        let host = std::fs::read(&here.path).expect("read");
        let file = here.file();
        file.change(&change(&[("max_jobs", 2.into())])).expect("taken");
        let console = std::fs::read(console_settings::path(&here.state)).expect("read");
        let refused = |values: &[(&'static str, serde_json::Value)], why: &str| {
            let said = file.change(&change(values)).expect_err("refused");
            assert!(said.contains(why), "{values:?}: {said}");
            assert!(
                said.contains(&here.path.display().to_string()),
                "names the settings file: {said}"
            );
            assert_eq!(std::fs::read(&here.path).expect("read"), host, "{values:?}");
            assert_eq!(
                std::fs::read(console_settings::path(&here.state)).expect("read"),
                console,
                "{values:?}"
            );
            assert_eq!(
                console_files(&here),
                vec![console_settings::FILE.to_string()],
                "{values:?}"
            );
        };
        refused(&[("max_jobs", 0.into())], "max_jobs: between 1 and 32");
        refused(&[("max_jobs", 33.into())], "max_jobs: between 1 and 32");
        refused(
            &[("idle_minutes", 20.into())],
            "only a workstation waits for its person",
        );
        refused(
            &[("min_free_memory_percent", 0.into())],
            "min_free_memory_percent",
        );
        refused(
            &[("min_free_memory_percent", 91.into())],
            "min_free_memory_percent",
        );
        refused(&[("deadline_minutes", 0.into())], "deadline_minutes");
        refused(&[("deadline_minutes", 1441.into())], "deadline_minutes");
        refused(
            &[("only_labels", serde_json::json!(["cf-gpu"]))],
            "only_labels: `cf-gpu` is not one of the host's labels",
        );
        refused(
            &[("labels", serde_json::json!(["../../etc/passwd"]))],
            "is no host label",
        );
        refused(
            &[("vcpus", serde_json::json!({"cf-9g": 2}))],
            "vcpus: `cf-9g` is no size",
        );
        refused(
            &[("vcpus", serde_json::json!({"cf-4g": 65}))],
            "vcpus: cf-4g between 1 and 64",
        );
        refused(&[("ci_cpus", 0.into())], "ci_cpus: between 1 and");
        refused(&[("ci_memory_gb", 0.into())], "ci_memory_gb: more than 0");
        refused(
            &[("ci_memory_gb", serde_json::json!(1e300))],
            "ci_memory_gb: more than 0",
        );
        for percent in [0, 99, 201, u32::MAX] {
            refused(
                &[("cpu_overcommit_percent", percent.into())],
                "cpu_overcommit_percent: a whole number from 100 (none) to 200",
            );
        }
        #[cfg(target_os = "macos")]
        for percent in [101, 150, 200] {
            refused(
                &[("cpu_overcommit_percent", percent.into())],
                &format!(
                    "a CPU overcommit of {percent}% on a host that books vCPUs 1:1 (a Mac, or a trusted host)"
                ),
            );
        }
        // One setting that fails refuses the whole change.
        refused(
            &[("max_jobs", 1.into()), ("deadline_minutes", 0.into())],
            "deadline_minutes",
        );
        assert_eq!(file.look(), SettingsLook::Same);
        assert_eq!(file.said().sources["maxJobs"], "console");
    }

    /// A trusted host runs one machine on its CPUs: the console may not overcommit it either.
    #[test]
    fn a_trusted_host_refuses_a_cpu_overcommit_from_the_console() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "class": "trusted""#));
        let file = here.file();
        for percent in [101, 150, 200] {
            let said = file
                .change(&change(&[("cpu_overcommit_percent", percent.into())]))
                .expect_err("refused");
            assert!(
                said.contains("cpu_overcommit_percent: a trusted host runs one machine on its CPUs"),
                "{said}"
            );
        }
        assert_eq!(console_now(&here), None);
    }

    /// On a headless Linux host that is not trusted the console turns CPU overcommit on, changes it and takes it out.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_headless_linux_host_takes_a_cpu_overcommit_from_the_console() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", ""));
        let file = here.file();
        assert!(matches!(
            file.change(&change(&[("cpu_overcommit_percent", 150.into())])),
            Ok(Changed::Live(settings)) if settings.cpu_overcommit_percent == 150
        ));
        assert_eq!(
            here.start().expect("starts").config.cpu_overcommit_percent,
            Some(150)
        );
        assert_eq!(
            file.change(&change(&[("cpu_overcommit_percent", 150.into())])),
            Ok(Changed::Unchanged)
        );
        assert!(matches!(
            file.change(&change(&[("cpu_overcommit_percent", 200.into())])),
            Ok(Changed::Live(settings)) if settings.cpu_overcommit_percent == 200
        ));
        file.change(&change(&[("cpu_overcommit_percent", serde_json::Value::Null)]))
            .expect("taken");
        assert_eq!(here.start().expect("starts").config.cpu_overcommit_percent, None);
    }

    /// The console may lower CI's memory and CPUs freely, and raise them only up to the host's ceiling: its
    /// `console_limits`, else its own values, else its budget's defaults.
    #[test]
    fn the_console_raises_cis_memory_and_cpus_only_up_to_the_hosts_ceiling() {
        let here = Startable::new();
        let refused = |file: &ConfigFile, values: &[(&'static str, serde_json::Value)], why: &str| {
            let before = console_now(&here);
            let said = file.change(&change(values)).expect_err("refused");
            assert!(said.contains(why), "{values:?}: {said}");
            assert_eq!(console_now(&here), before, "{values:?}");
        };
        let taken = |file: &ConfigFile, values: &[(&'static str, serde_json::Value)]| {
            assert!(
                matches!(
                    file.change(&change(values)),
                    Ok(Changed::Live(_) | Changed::Unchanged)
                ),
                "{values:?}"
            );
        };

        // The host's own values are the ceiling.
        here.write(&here.text("2026.10.1", r#", "ci_cpus": 3, "ci_memory_gb": 5"#));
        let file = here.file();
        taken(&file, &[("ci_cpus", 2.into()), ("ci_memory_gb", 4.into())]);
        taken(&file, &[("ci_cpus", 3.into()), ("ci_memory_gb", 5.into())]);
        refused(
            &file,
            &[("ci_cpus", 4.into())],
            "ci_cpus: the console may give CI at most 3 CPUs here",
        );
        refused(
            &file,
            &[("ci_memory_gb", serde_json::json!(5.01))],
            "ci_memory_gb: the console may give CI at most 5 GB here",
        );
        let config = here.start().expect("starts").config;
        assert_eq!(config.ci_cpus, Some(3));

        // `console_limits` raises it.
        file.change(&change(&[
            ("ci_cpus", serde_json::Value::Null),
            ("ci_memory_gb", serde_json::Value::Null),
        ]))
        .expect("taken");
        here.write(&here.text(
            "2026.10.1",
            r#", "ci_cpus": 2, "console_limits": {"ci_cpus": 4, "ci_memory_gb": 6}"#,
        ));
        let file = here.file();
        taken(&file, &[("ci_cpus", 4.into())]);
        refused(&file, &[("ci_cpus", 5.into())], "at most 4 CPUs");
        taken(&file, &[("ci_memory_gb", 6.into())]);
        refused(&file, &[("ci_memory_gb", 7.into())], "at most 6 GB");

        // Neither: the budget's defaults are.
        file.change(&change(&[
            ("ci_cpus", serde_json::Value::Null),
            ("ci_memory_gb", serde_json::Value::Null),
        ]))
        .expect("taken");
        here.write(&here.text("2026.10.1", ""));
        let file = here.file();
        let defaults = budget_for(&here.start().expect("starts").config);
        let most = defaults.away.cpus;
        if most > 1 {
            taken(&file, &[("ci_cpus", (most - 1).into())]);
        }
        taken(&file, &[("ci_cpus", most.into())]);
        refused(
            &file,
            &[("ci_cpus", (most + 1).into())],
            &format!("at most {most} CPUs"),
        );
    }

    /// A Runner whose state folder has no console's file starts exactly as before: the same settings, nothing written
    /// in the state folder, every setting from the host's file or the defaults, nothing said of the console.
    #[test]
    fn without_a_consoles_file_a_runner_starts_on_the_hosts_file_as_before() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "max_jobs": 3"#));
        let started = here.start().expect("starts");
        assert_eq!(started.config, startable(FIXED, &here.path).expect("startable"));
        assert_eq!(started.console_said, None);
        assert_eq!(console_files(&here), Vec::<String>::new());
        let said = started.settings.said();
        assert_eq!(said.not_applied, None);
        assert!(said.host_values.is_empty());
        assert_eq!(said.sources["maxJobs"], "host");
        assert!(
            said.sources
                .iter()
                .all(|(_, from)| from == "host" || from == "default"),
            "{said:?}"
        );
        assert_eq!(started.settings.look(), SettingsLook::Same);
    }

    /// The console's file is never a reason not to start: one a Runner cannot use is kept aside as it was, the
    /// Runner starts on the host's file alone, says why, and a later change writes a fresh one.
    #[test]
    fn a_consoles_file_no_runner_can_use_is_kept_aside_and_the_runner_starts_on_the_hosts_alone() {
        let big = format!(r#"{{"repos": ["{}"]}}"#, "x".repeat(70 * 1024));
        for (bytes, why) in [
            (br#"{"max_jobs": 2"#.to_vec(), "EOF while parsing"),
            (Vec::new(), "EOF while parsing"),
            (b"max_jobs=2".to_vec(), "expected value"),
            (b"[2]".to_vec(), "no JSON object"),
            (br#"{"max_jobs": "two"}"#.to_vec(), "max_jobs"),
            (br#"{"max_jobs": null}"#.to_vec(), "max_jobs: null"),
            (
                br#"{"cpu_admission": "measured"}"#.to_vec(),
                "`cpu_admission` is no setting this Runner takes",
            ),
            (big.into_bytes(), "more than 64 KiB"),
            (br#"{"max_jobs": 40}"#.to_vec(), "max_jobs: between 1 and 32"),
            (br#"{"ci_cpus": 100000}"#.to_vec(), "ci_cpus"),
        ] {
            let here = Startable::new();
            here.write(&here.text("2026.10.1", r#", "max_jobs": 3"#));
            std::fs::write(console_settings::path(&here.state), &bytes).expect("written");
            let started = here
                .start()
                .expect("a Runner starts whatever the console's file says");
            assert_eq!(
                started.config,
                startable(FIXED, &here.path).expect("startable"),
                "{why}"
            );
            assert_eq!(started.config.max_jobs, Some(3), "{why}");
            assert!(
                started
                    .console_said
                    .as_ref()
                    .is_some_and(|said| said.contains(why)),
                "{why}: {:?}",
                started.console_said
            );
            let not_applied = started.settings.said().not_applied.expect("said");
            assert!(
                not_applied.contains(why) || why == "more than 64 KiB" && not_applied.contains("64 KiB"),
                "{why}: {not_applied}"
            );
            assert!(not_applied.chars().count() <= 300);
            assert_eq!(
                std::fs::read(here.state.join(console_settings::SET_ASIDE)).expect("kept aside"),
                bytes,
                "{why}"
            );
            assert!(!console_settings::path(&here.state).exists());
            drop(started);
            // Said again by the Runner that starts next, until a change writes a fresh file.
            let next = here.start().expect("starts");
            assert_eq!(next.console_said, None, "kept aside once");
            assert!(
                next.settings
                    .said()
                    .not_applied
                    .is_some_and(|said| said.contains(why) || why.contains("KiB"))
            );
            next.settings
                .change(&change(&[("max_jobs", 2.into())]))
                .expect("a fresh file");
            assert_eq!(next.settings.said().not_applied, None, "{why}");
            drop(next);
            assert_eq!(here.start().expect("starts").config.max_jobs, Some(2));
            assert_eq!(here.start().expect("starts").settings.said().not_applied, None);
        }
    }

    /// The host's file changed under the console's settings so that the two no longer go together: the next Runner
    /// starts on the host's file alone and says so.
    #[test]
    fn a_hosts_file_that_no_longer_allows_the_consoles_settings_starts_without_them() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "ci_cpus": 2, "console_limits": {"ci_cpus": 4}"#));
        here.file()
            .change(&change(&[("ci_cpus", 4.into())]))
            .expect("taken");
        let file = here.file();
        // The ceiling comes down.
        here.write(&here.text("2026.10.1", r#", "ci_cpus": 2, "console_limits": {"ci_cpus": 3}"#));
        assert!(
            matches!(file.look(), SettingsLook::Changed { .. }),
            "the host's file alone starts"
        );
        let started = here.start().expect("starts");
        assert_eq!(started.config.ci_cpus, Some(2));
        assert!(
            started
                .settings
                .said()
                .not_applied
                .is_some_and(|why| why.contains("at most 3 CPUs")),
            "{:?}",
            started.settings.said()
        );
        assert_eq!(
            std::fs::read(here.state.join(console_settings::SET_ASIDE)).expect("kept"),
            console_settings::text(
                &serde_json::json!({"ci_cpus": 4})
                    .as_object()
                    .expect("object")
                    .clone()
            )
        );
    }

    /// Whether this host takes a CPU overcommit of `percent` from its file: a headless Linux host from 100 to 200, a
    /// Mac only 100, which is none.
    fn takes_overcommit(percent: u32) -> bool {
        if cfg!(target_os = "linux") {
            cf_budget::Settings::CPU_OVERCOMMIT.contains(&percent)
        } else {
            percent == 100
        }
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(32))]

        /// Any run of the console's changes: each is taken, and a Runner started then runs with the host's file and
        /// every setting the console's file holds over it; or it is refused and both files are byte for byte as
        /// they were. The host's file is never written.
        #[test]
        fn every_change_gives_files_a_runner_starts_on_or_changes_nothing(
            changes in proptest::collection::vec(
                (
                    proptest::option::of(proptest::option::of(0u32..=34)),
                    proptest::option::of(proptest::option::of(proptest::sample::select(
                        vec![0u32, 99, 100, 101, 150, 200, 201],
                    ))),
                    proptest::option::of(proptest::option::of(0u32..=3)),
                ),
                1..4,
            ),
        ) {
            let here = Startable::new();
            here.write(&here.text("2026.10.1", r#", "max_jobs": 3, "ci_cpus": 2"#));
            let host = std::fs::read(&here.path).expect("read");
            let file = here.file();
            for (jobs, percent, cpus) in changes {
                let mut values = Vec::new();
                for (key, value) in [("max_jobs", jobs), ("cpu_overcommit_percent", percent), ("ci_cpus", cpus)] {
                    if let Some(value) = value {
                        values.push((key, value.map_or(serde_json::Value::Null, Into::into)));
                    }
                }
                if values.is_empty() {
                    continue;
                }
                let before = std::fs::read(console_settings::path(&here.state)).ok();
                let takes = jobs.flatten().is_none_or(|jobs| (1..=32).contains(&jobs))
                    && percent.flatten().is_none_or(takes_overcommit)
                    && cpus.flatten().is_none_or(|cpus| (1..=2).contains(&cpus));
                match file.change(&change(&values)) {
                    Ok(_) => {
                        proptest::prop_assert!(takes, "{values:?}");
                        let started = here.start().expect("a Runner starts on them");
                        proptest::prop_assert_eq!(started.console_said, None);
                        let console = console_now(&here).unwrap_or_else(|| serde_json::json!({}));
                        proptest::prop_assert_eq!(
                            started.config.max_jobs,
                            console.get("max_jobs").and_then(serde_json::Value::as_u64).map(|v| v as u32).or(Some(3))
                        );
                        proptest::prop_assert_eq!(
                            started.config.ci_cpus,
                            console.get("ci_cpus").and_then(serde_json::Value::as_u64).map(|v| v as u32).or(Some(2))
                        );
                        proptest::prop_assert_eq!(
                            started.config.cpu_overcommit_percent,
                            console.get("cpu_overcommit_percent").and_then(serde_json::Value::as_u64).map(|v| v as u32)
                        );
                    }
                    Err(why) => {
                        proptest::prop_assert!(!takes, "{values:?}: {why}");
                        proptest::prop_assert_eq!(std::fs::read(console_settings::path(&here.state)).ok(), before);
                    }
                }
                proptest::prop_assert_eq!(std::fs::read(&here.path).expect("read"), host.clone());
            }
        }
    }

    /// A key-holding Runner needs the console's token when its settings name a console, as the service it starts
    /// does: settings without it are no settings it starts on, and a change of the console's is refused.
    #[test]
    fn a_key_holding_runner_starts_only_with_the_token_of_the_console_its_settings_name() {
        let here = Startable::new();
        here.holding_key();
        startable(FIXED, &here.path).expect("with its token");
        let file = here.file();
        std::fs::remove_file(here.token()).expect("the token gone");
        let refused = startable(FIXED, &here.path).expect_err("no token");
        assert!(refused.ends_with("run `enroll` first"), "{refused}");
        assert!(file.change(&change(&[("max_jobs", 1.into())])).is_err());
        assert_eq!(console_now(&here), None);
    }

    /// A token of the console's shape, made up.
    const TOKEN: &str = "cfr_AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n";

    fn config(state: &Path) -> Config {
        Config::parse(&format!(
            r#"{{"machine": "mac-a-vm", "state_dir": "{}", "console": "https://console.example", "image": "2026.10.1", "use": "dedicated"}}"#,
            state.display(),
        ))
        .expect("a configuration")
    }

    /// A dedicated 16 GB Mac (floor 2 GiB) that reads this much available memory.
    fn memory_line(mode: cf_budget::Mode, available_bytes: u64, idle: cf_budget::Millis) -> String {
        let facts = cf_budget::HostFacts {
            total_bytes: 16 * cf_budget::GIB,
            cores: 8,
        };
        let mut host = cf_budget::FakeHost::new(facts);
        host.set(|reading| {
            reading.available_bytes = available_bytes;
            reading.idle = idle;
        });
        memory_now(&Settings::for_host(facts, mode), &host.read().expect("a reading"))
    }

    #[test]
    fn the_memory_line_of_a_check_says_what_is_there_now_against_the_floor_and_what_fits() {
        use cf_budget::{GIB, MIB, Millis, Mode};
        // A Mac laptop on 2026-10-11: 0.3 GiB above the floor, and `check` still read "2 cf-4g side by side".
        assert_eq!(
            memory_line(Mode::Dedicated, 2 * GIB + 307 * MIB, Millis::ZERO),
            "2.30 GiB of memory available, 0.30 GiB above the floor of 2.00 GiB; no machine fits beside what runs"
        );
        assert_eq!(
            memory_line(Mode::Dedicated, GIB + 512 * MIB, Millis::ZERO),
            "1.50 GiB of memory available, 0.50 GiB under the floor of 2.00 GiB; no machine fits beside what runs"
        );
        // A machine is counted as its size and the vm-host's own 192 MiB, on top of the floor: one byte less than
        // that is no room.
        let needs = |size: Size| 2 * GIB + size.vm_bytes() + 192 * MIB;
        assert!(
            memory_line(Mode::Dedicated, needs(Size::G2) - 1, Millis::ZERO)
                .ends_with("no machine fits beside what runs")
        );
        assert!(
            memory_line(Mode::Dedicated, needs(Size::G2), Millis::ZERO)
                .ends_with("a machine fits beside what runs: cf-2g")
        );
        assert!(
            memory_line(Mode::Dedicated, needs(Size::G4), Millis::ZERO)
                .ends_with("a machine fits beside what runs: cf-2g, cf-4g")
        );
        // Someone's own Mac keeps more free while the person is there, and all of it at the floor of a Mac nobody
        // is at once they are away.
        let there = memory_line(Mode::Workstation, 16 * GIB, Millis::ZERO);
        let away = memory_line(Mode::Workstation, 16 * GIB, Millis::mins(15));
        assert!(there.contains("above the floor of 4.00 GiB"), "{there}");
        assert!(away.contains("above the floor of 3.00 GiB"), "{away}");
    }

    #[test]
    fn the_room_line_gives_memory_in_gib_as_the_memory_line_does() {
        use cf_budget::{GIB, Mode};
        // Both amounts in GiB with two decimals: neither the budget's cap unrounded nor the whole memory cut down
        // to whole GiB, which on the 8 GB board would be 7.
        let board = HostFacts {
            // Its MemTotal.
            total_bytes: 8_129_820 * 1024,
            cores: 8,
        };
        assert_eq!(
            room_line(board, &Settings::for_headless(board, 4), "nobody sits at it", ""),
            "7.75 GiB and 8 cores, nobody sits at it: 5.64 GiB and 4 CPUs for machines; cf-2g with 2 CPUs, cf-4g with 4 CPUs; \
             1 cf-4g side by side"
        );
        let mac = HostFacts {
            total_bytes: 16 * GIB,
            cores: 8,
        };
        assert_eq!(
            room_line(
                mac,
                &Settings::for_host(mac, Mode::Workstation),
                "someone's own Mac",
                " while the person is away, none otherwise"
            ),
            "16.00 GiB and 8 cores, someone's own Mac: 9.60 GiB and 6 CPUs for machines while the person is away, none \
             otherwise; cf-2g with 2 CPUs, cf-4g with 3 CPUs, cf-6g with 4 CPUs, cf-8g with 4 CPUs; \
             2 cf-4g side by side"
        );
    }

    #[test]
    fn in_container_mode_an_image_is_installed_without_a_root_file_system_on_the_disk() {
        let folder = tempfile::tempdir().expect("folder");
        let state = folder.path().join("state");
        let mut config = config(&state);
        config.sandbox = cf_budget::Sandbox::Container;
        let said = installed_image(&config).unwrap_err();
        assert!(said.ends_with("run `image install` with `--engine`"), "{said}");
        // What `image install --engine` leaves: the verified release's files, the root file system in the engine.
        let image = state.join("images").join(&config.image);
        std::fs::create_dir_all(&image).expect("the image's folder");
        std::fs::write(image.join(cf_image::MANIFEST_NAME), "{}").expect("its manifest");
        assert_eq!(installed_image(&config), Ok(image));
        config.sandbox = cf_budget::Sandbox::Vm;
        let said = installed_image(&config).unwrap_err();
        assert!(
            said.ends_with("run `image install`"),
            "a machine boots from the file: {said}"
        );
    }

    #[test]
    fn a_check_names_everything_that_is_missing_and_changes_nothing() {
        let folder = tempfile::tempdir().expect("folder");
        let state = folder.path().join("state");
        #[cfg(target_os = "macos")]
        let home = folder.path().join("home");
        let config = config(&state);
        let unsigned = folder.path().join("program");
        std::fs::write(&unsigned, "#!/bin/sh\n").expect("a program");
        let lines = common_needs(&config, &unsigned);
        let missing: Vec<&String> = lines.iter().filter_map(|line| line.as_ref().err()).collect();
        assert_eq!(missing.len(), 3, "{lines:?}");
        assert!(
            missing[0].starts_with("image 2026.10.1 is not installed"),
            "{}",
            missing[0]
        );
        assert!(missing[1].ends_with("run `enroll` first"), "{}", missing[1]);
        let unfit = if cfg!(target_os = "macos") {
            "is not signed with the com.apple.security.virtualization"
        } else {
            "did not say which cloud-hypervisor it carries"
        };
        assert!(missing[2].contains(unfit), "{}", missing[2]);
        assert!(lines[3].is_ok(), "the room is a look: {lines:?}");
        #[cfg(target_os = "macos")]
        assert!(
            needs(&config, &home, "Build-Mac-2.local", &unsigned)[0].is_ok(),
            "no cf-runners manager in this home"
        );
        assert!(!state.exists(), "a check makes no folder");
    }

    #[test]
    fn github_tokens_come_from_the_console_the_host_is_enrolled_with_and_nowhere_else() {
        let folder = tempfile::tempdir().expect("folder");
        let state = folder.path().join("state");
        std::fs::create_dir_all(&state).expect("the state folder");
        let config = config(&state);
        let error = app(&config).expect_err("not enrolled");
        assert!(error.ends_with("run `enroll` first"), "{error}");
        std::fs::write(config.console_token(), TOKEN).expect("a token");
        app(&config).expect("the console's");
        assert_eq!(
            common_needs(&config, Path::new("/nonexistent"))[1],
            Ok(
                "a token for the console at https://console.example, which holds the GitHub App's key"
                    .to_string()
            )
        );
        let mut nowhere = config.clone();
        nowhere.console = None;
        assert!(app(&nowhere).expect_err("nothing").contains("no GitHub tokens"));
        assert!(common_needs(&nowhere, Path::new("/nonexistent"))[1].is_err());
    }

    #[test]
    fn an_uninstall_with_no_way_to_github_still_goes() {
        let folder = tempfile::tempdir().expect("folder");
        let state = folder.path().join("state");
        std::fs::create_dir_all(&state).expect("the state folder");
        // Its token gone: nothing here reaches GitHub, and nothing stops the uninstall.
        let config = config(&state);
        assert!(
            github_for_uninstall(&as_enrolled(config.clone()))
                .expect("goes")
                .is_none()
        );
        // Its settings still name the App's folder, whose key file is gone: nothing reaches GitHub either.
        let mut keyless = config.clone();
        keyless.app_dir = Some(folder.path().join("app"));
        std::fs::create_dir_all(folder.path().join("app")).expect("the App's folder");
        assert!(
            github_for_uninstall(&as_enrolled(keyless))
                .expect("goes")
                .is_none()
        );
        // With its token, the console's tokens remove the Actions runners.
        std::fs::write(config.console_token(), TOKEN).expect("a token");
        assert!(
            github_for_uninstall(&as_enrolled(config))
                .expect("the console")
                .is_some()
        );
    }

    #[test]
    fn a_runner_signs_with_a_key_the_host_holds_until_it_is_taken_out_then_goes_through_the_console() {
        let here = Startable::new();
        let key = here.holding_key();

        // As a Runner starts: the key that is there stays and signs.
        assert_eq!(crate::app_key::take_out(&here.path, When::KeyGone), Ok(None));
        let config = startable(FIXED, &here.path).expect("a Runner starts on it");
        let (_, signs) = app_and_key(&config).expect("an App");
        assert!(signs.is_some(), "the key signs");
        let (_, looked) = looking(app_and_key(&config).expect("an App"));
        let looked = looked.expect("the key");
        assert!((looked.take_out)().is_err(), "a look never takes it out");
        assert!(key.exists());

        // Once the console's scale set calls answered: the key goes, and the console's tokens serve.
        let took = held(
            &config,
            &here.path,
            app_and_key(&config).expect("an App").1.expect("a key"),
        );
        assert_eq!(took.file, key);
        let said = (took.take_out)().expect("taken out");
        assert!(said.contains("is deleted"), "{said}");
        assert!(!key.exists());
        let config = startable(FIXED, &here.path).expect("a Runner starts on it");
        assert_eq!(config.app_dir, None);
        assert!(
            app_and_key(&config).expect("an App").1.is_none(),
            "through the console"
        );
        assert_eq!(crate::app_key::remembered(&config.state_dir), Some(key.clone()));
        assert_eq!(
            (took.take_out)().expect("again"),
            "the settings name no key folder any more"
        );
    }

    /// A Runner started while another runs over the same state folder is refused before it changes anything, the
    /// settings file included: the one that runs may be changing it.
    #[test]
    fn a_runner_started_beside_one_that_runs_changes_nothing() {
        let here = Startable::new();
        let key = here.holding_key();
        // Its take-out deleted the key, and the settings file still names the folder.
        std::fs::remove_file(&key).expect("deleted");
        std::fs::write(here.state.join("app-key-file"), format!("{}\n", key.display())).expect("remembered");
        let before = std::fs::read_to_string(&here.path).expect("read");
        let runs = only_runner(&Config::load(&here.path).expect("settings")).expect("the Runner that runs");
        let refused = start_on(FIXED, &here.path).err().expect("refused");
        assert!(refused.starts_with("another Runner runs over"), "{refused}");
        assert_eq!(std::fs::read_to_string(&here.path).expect("read"), before);
        drop(runs);
        let started = here.start().unwrap_or_else(|why| panic!("starts: {why}"));
        assert_eq!(started.config.app_dir, None);
        assert_eq!(started.settings.read, std::fs::read(&here.path).expect("read"));
    }

    /// The key deleted and the settings file not written: the service hears that the key is gone, so it starts
    /// again through the console, in words that name the key file and say the file still names its folder. The
    /// Runner that starts next goes on through the console and says so too.
    #[test]
    fn a_take_out_that_could_not_write_the_settings_says_the_key_is_gone_and_the_runner_goes_on() {
        use std::os::unix::fs::PermissionsExt as _;
        let here = Startable::new();
        let key = here.holding_key();
        let config = startable(FIXED, &here.path).expect("a Runner starts on it");
        let took = held(
            &config,
            &here.path,
            app_and_key(&config).expect("an App").1.expect("a key"),
        );
        let folder = here.folder.path();
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o500)).expect("a mode");
        let said = (took.take_out)();
        let started = start_on(FIXED, &here.path);
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o700)).expect("a mode");
        let said = said.expect("the key is gone");
        assert!(
            said.starts_with(&format!(
                "the key file {} is deleted; the settings still name its folder (`app_dir`): ",
                key.display()
            )),
            "{said}"
        );
        assert!(!key.exists());
        let started = started.unwrap_or_else(|why| panic!("it goes on: {why}"));
        assert_eq!(started.config.app_dir.as_deref(), key.parent());
        assert!(
            app_and_key(&started.config).expect("an App").1.is_none(),
            "through the console"
        );
        let taken = started.key_taken_out.expect("said");
        assert!(
            said_of(&taken).starts_with(&format!(
                "no key file is at {}; the settings still name its folder (`app_dir`): ",
                key.display()
            )),
            "{}",
            said_of(&taken)
        );
    }

    #[test]
    fn a_token_file_that_is_empty_is_no_token() {
        let folder = tempfile::tempdir().expect("folder");
        let with = config(folder.path());
        assert!(console(&with).is_err(), "no file");
        std::fs::write(with.console_token(), "\n").expect("a file");
        assert!(console(&with).is_err());
        std::fs::write(with.console_token(), " the-token\n").expect("a file");
        let (address, token) = console(&with).expect("a token").expect("a console");
        assert_eq!(address, "https://console.example");
        assert_eq!(token.expose(), "the-token");
        let mut none = config(folder.path());
        none.console = None;
        assert!(console(&none).expect("no console is no error").is_none());
    }

    #[test]
    fn a_host_without_a_token_it_can_use_is_uninstalled_without_the_console() {
        let folder = tempfile::tempdir().expect("folder");
        let with = || config(folder.path());
        assert_eq!(as_enrolled(with()).console, None, "it never enrolled");
        // An enrolment that was cut off, or a token removed by hand.
        std::fs::write(with().console_token(), "\n").expect("a file");
        assert_eq!(as_enrolled(with()).console, None, "an empty file is no token");
        std::fs::write(with().console_token(), "the-token\n").expect("a file");
        assert_eq!(
            as_enrolled(with()).console.as_deref(),
            Some("https://console.example"),
            "an enrolled host tells the console"
        );
    }

    #[test]
    fn a_state_folder_has_one_runner_at_a_time() {
        let folder = tempfile::tempdir().expect("folder");
        let config = config(&folder.path().join("state"));
        let first = only_runner(&config).expect("the first Runner");
        let refused = only_runner(&config).expect_err("a second Runner over the same folder");
        assert!(
            refused.contains("another Runner") && refused.contains(&config.state_dir.display().to_string()),
            "{refused}"
        );
        drop(first);
        once_free(|| only_runner(&config)).expect("the folder is free once its Runner is gone");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_state_folder_is_marked_for_time_machine_once_and_a_failure_is_only_a_line_to_say() {
        let folder = tempfile::tempdir().expect("folder");
        let state = folder.path().join("state");
        std::fs::create_dir(&state).expect("folder");
        for _ in 0..2 {
            assert_eq!(This::keep_state(&state), None);
        }
        let mark = std::process::Command::new("/usr/bin/xattr")
            .args(["-px", cf_host_macos::ATTRIBUTE])
            .arg(&state)
            .output()
            .expect("xattr runs");
        assert!(mark.status.success(), "the folder carries the mark");

        let gone = folder.path().join("gone");
        let said = This::keep_state(&gone).expect("a folder that is not there cannot be marked");
        assert!(
            said.contains(&gone.display().to_string()) && said.contains("Time Machine"),
            "{said}"
        );
    }

    #[test]
    fn a_program_is_placed_only_when_it_can_start_machines() {
        let folder = tempfile::tempdir().expect("folder");
        let unsigned = folder.path().join("program");
        std::fs::write(&unsigned, "#!/bin/sh\n").expect("a program");
        let at = folder.path().join("bin/codefusion-runner");
        std::fs::create_dir_all(at.parent().expect("a folder")).expect("folder");
        std::fs::write(&at, "the one before").expect("a program");
        assert!(crate::update::place(&unsigned, &at, This::fit).is_err());
        assert_eq!(
            std::fs::read_to_string(&at).expect("the program"),
            "the one before",
            "the program that runs is not replaced by one that cannot start a machine"
        );
        let left: Vec<_> = std::fs::read_dir(at.parent().expect("a folder"))
            .expect("the folder")
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert_eq!(left, ["codefusion-runner"], "the copy that was refused is gone");
    }

    #[test]
    fn what_stands_is_counted_from_the_records_and_the_look_changes_nothing() {
        let folder = tempfile::tempdir().expect("folder");
        let config = config(folder.path());
        assert_eq!(crate::update::standing(&config.records()), 0, "no folder yet");
        std::fs::create_dir_all(config.records()).expect("folder");
        assert_eq!(crate::update::standing(&config.records()), 0);
        std::fs::write(config.records().join("j1.json"), "{}").expect("a record");
        std::fs::write(config.records().join("j2.json"), "not a record").expect("a record");
        std::fs::write(config.records().join("j3.json.tmp"), "half written").expect("a file");
        assert_eq!(crate::update::standing(&config.records()), 2);
        assert!(config.records().join("j2.json").exists());
    }

    #[test]
    fn a_runner_that_cannot_start_holds_until_its_time_or_until_it_is_asked_to_end() {
        use std::time::Instant;
        let stop = AtomicBool::new(false);
        let began = Instant::now();
        hold_until(began + Duration::from_millis(300), &stop);
        assert!(began.elapsed() >= Duration::from_millis(300));
        // Asked to end meanwhile: at once.
        stop.store(true, Ordering::Relaxed);
        let began = Instant::now();
        hold_until(began + Duration::from_secs(30), &stop);
        assert!(began.elapsed() < Duration::from_secs(1), "{:?}", began.elapsed());
        // A time that is past already is no wait.
        let stop = AtomicBool::new(false);
        let began = Instant::now();
        hold_until(began - Duration::from_secs(1), &stop);
        assert!(began.elapsed() < Duration::from_millis(100));
    }

    #[test]
    fn only_a_program_in_a_bin_folder_has_a_state_folder() {
        assert_eq!(
            installed_state(Path::new("/s/state/bin/codefusion-runner")),
            Some(Path::new("/s/state"))
        );
        assert_eq!(
            installed_state(Path::new("/s/target/release/codefusion-runner")),
            None
        );
        assert_eq!(installed_state(Path::new("/bin")), None);
        assert_eq!(installed_state(Path::new("codefusion-runner")), None);
    }
}
