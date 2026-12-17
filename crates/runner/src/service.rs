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
use cf_daemon::update::{STAYS_UP, SelfUpdate, SettingsChange, SettingsFile, SettingsLook, UpdateFile};
use cf_daemon::{
    HostMachines, HostService, HostSetup, Lines, Platform, ROLL_AT, This, host_service, state_disk_bytes,
};
use cf_ghapp::{AppCredentials, GitHubApp, Http, KeyTokens, RetryPolicy, SystemClock, SystemMonotonic};
use cf_secret::Secret;

use crate::app_key::When;
use crate::commands::VERSION;
use crate::config::{Class, Config};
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

/// The settings in `path`, when a Runner can start on them: the file is one it takes, its limits are ones the budget
/// takes on this host, the image it names is installed (no job is taken from GitHub to fail for a missing image),
/// and the host holds a token for the console it names, a host that signs with the App's key it still holds too, as
/// [`service`] needs it.
fn startable(path: &Path) -> Result<Config, String> {
    let config = Config::load(path)?;
    #[cfg(target_os = "macos")]
    crate::config::check_beside_old_manager(&config, &home()?, &hostname())?;
    let facts = This::host(Path::new("/"), &[])
        .and_then(|host| host.facts())
        .map_err(|error| format!("{}: {error}", This::SYSTEM))?;
    budget_of(facts, &config, disks_of(&config))?;
    installed_image(&config)?;
    app(&config)?;
    console(&config)?;
    Ok(config)
}

/// The Runner's settings file as it started with it, which the service looks at for changes.
struct ConfigFile {
    path: PathBuf,
    read: Vec<u8>,
    /// The state folder and the name the Runner started with, which only `install` changes: the service manager
    /// runs the program in that folder, and the machines, records and scale sets go by that name.
    started: (PathBuf, String),
}

impl SettingsFile for ConfigFile {
    fn look(&self) -> SettingsLook {
        match std::fs::read(&self.path) {
            Ok(now) if now == self.read => SettingsLook::Same,
            Ok(now) => match startable(&self.path) {
                Ok(config) if (&config.state_dir, &config.machine) != (&self.started.0, &self.started.1) => {
                    SettingsLook::Unusable {
                        why: "`state_dir` and `machine` change only with `uninstall` and `install`".into(),
                    }
                }
                Ok(_) => SettingsLook::Changed { id: version_of(&now) },
                Err(why) => SettingsLook::Unusable { why },
            },
            Err(error) => SettingsLook::Unusable {
                why: format!("{}: {error}", self.path.display()),
            },
        }
    }

    /// Sets the console's keys in the file as it is now and keeps every other one; a key put back to its default
    /// is taken out. The new text is checked as a Runner that starts would check it, in a file of its own beside
    /// this one, which then takes this one's place in one step.
    fn change(&self, change: &SettingsChange) -> Result<bool, String> {
        // From the read to the write: the key's take-out changes the same file on a thread of its own.
        let _one = crate::app_key::one_change();
        let said = |error: &dyn std::fmt::Display| format!("{}: {error}", self.path.display());
        let text = std::fs::read_to_string(&self.path).map_err(|error| said(&error))?;
        let was: serde_json::Value = serde_json::from_str(&text).map_err(|error| said(&error))?;
        let mut file = was.clone();
        let keys = file.as_object_mut().ok_or_else(|| said(&"no JSON object"))?;
        let mut set = |key: &str, value: Option<Option<serde_json::Value>>| match value {
            None => {}
            Some(None) => {
                keys.remove(key);
            }
            Some(Some(value)) => {
                keys.insert(key.to_string(), value);
            }
        };
        set("max_jobs", change.max_jobs.map(|v| v.map(Into::into)));
        set("idle_minutes", change.idle_minutes.map(|v| v.map(Into::into)));
        set(
            "min_free_memory_percent",
            change.min_free_memory_percent.map(|v| v.map(Into::into)),
        );
        set(
            "deadline_minutes",
            change.deadline_minutes.map(|v| v.map(Into::into)),
        );
        set("labels", change.labels.clone().map(|v| v.map(Into::into)));
        set(
            "only_labels",
            change.only_labels.clone().map(|v| v.map(Into::into)),
        );
        set("repos", change.repos.clone().map(|v| v.map(Into::into)));
        if file == was {
            // Rewritten, the same settings would read as new ones, and the Runner would start again for nothing.
            return Ok(false);
        }
        crate::app_key::write_settings(&self.path, &file, |next| {
            let config = startable(next)?;
            if (&config.state_dir, &config.machine) == (&self.started.0, &self.started.1) {
                Ok(())
            } else {
                Err("`state_dir` and `machine` change only with `uninstall` and `install`".into())
            }
        })?;
        Ok(true)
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
        only: _only,
    } = start_on(config)?;
    let path_of_settings = settings.path.clone();
    tracing::subscriber::set_global_default(Lines::new(&config.log(), ROLL_AT))
        .map_err(|error| format!("the log: {error}"))?;
    if let Some(said) = This::keep_state(&config.state_dir) {
        tracing::warn!("{said}");
    }
    if let Some(taken) = &key_taken_out {
        log_key_taken_out(taken);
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

/// What a Runner starts on: its settings, as [`startable`] took them, what became of the App's key folder they named,
/// and the state folder's lock, which it holds for as long as it runs.
struct Starting {
    config: Config,
    settings: ConfigFile,
    key_taken_out: Option<crate::app_key::TakenOut>,
    only: std::fs::File,
}

/// Reads the settings file at `path` as a Runner starts on it.
fn start_on(path: &Path) -> Result<Starting, String> {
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
    let config = startable(path)?;
    if config.state_dir != named.state_dir {
        return Err(format!(
            "{}: `state_dir` changed while the Runner started; start it again",
            path.display()
        ));
    }
    let settings = ConfigFile {
        path: path.to_path_buf(),
        read,
        started: (config.state_dir.clone(), config.machine.clone()),
    };
    Ok(Starting {
        config,
        settings,
        key_taken_out,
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
    use cf_budget::Limits;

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
            This::host(Path::new("/"), &[])
                .and_then(|host| host.facts())
                .expect("facts"),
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
            ConfigFile {
                path: self.path.clone(),
                read: std::fs::read(&self.path).expect("read"),
                started: (self.state.clone(), "settings-test-vm".into()),
            }
        }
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
        let facts = This::host(Path::new("/"), &[])
            .and_then(|host| host.facts())
            .expect("facts");
        let budget = |more: &str| {
            here.write(&here.text("2026.10.1", more));
            let config = Config::load(&here.path).expect("a file");
            budget_of(facts, &config, disks_of(&config)).map(|(settings, _)| {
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
        let disk = This::disk_bytes(&here.state).expect("the state folder's disk");
        let past = (disk / gib + 1).to_string();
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

    /// The console's `settings` command, written by the Runner into its settings file: each setting is set or
    /// taken out, everything else stays as it was, and a Runner started on the file runs with those limits.
    #[test]
    fn a_settings_change_is_written_into_the_file_and_a_runner_started_on_it_has_those_limits() {
        let here = Startable::new();
        here.write(&here.text(
            "2026.10.1",
            r#", "docker_repos": ["org/app"], "deadline_minutes": 360"#,
        ));
        let file = here.file();
        let wrote = file
            .change(&SettingsChange {
                max_jobs: Some(Some(2)),
                min_free_memory_percent: Some(Some(30)),
                deadline_minutes: Some(Some(90)),
                ..SettingsChange::default()
            })
            .expect("written");
        assert!(wrote);
        assert!(
            matches!(file.look(), SettingsLook::Changed { .. }),
            "{:?}",
            file.look()
        );
        let config = startable(&here.path).expect("a Runner starts on it");
        assert_eq!(
            (
                config.max_jobs,
                config.idle_minutes,
                config.min_free_memory_percent,
                config.deadline_minutes
            ),
            (Some(2), None, Some(30), 90)
        );
        assert_eq!(
            config.docker_repos,
            vec!["org/app".to_string()],
            "the other settings stay"
        );
        assert_eq!(
            config.limits(),
            Limits {
                max_machines: Some(2),
                idle_after: None,
                floor_percent: Some(30),
                ..Limits::default()
            }
        );
        let written = std::fs::read_to_string(&here.path).expect("read");
        assert!(written.ends_with("}\n"), "{written}");
        use std::os::unix::fs::PermissionsExt as _;
        assert_eq!(
            std::fs::metadata(&here.path).expect("there").permissions().mode() & 0o777,
            0o600,
            "only its owner reads the file"
        );

        // A Runner started on the file: these limits are what it would run with.
        let restarted = here.file();
        assert_eq!(restarted.look(), SettingsLook::Same);
        let wrote = restarted
            .change(&SettingsChange {
                max_jobs: Some(None),
                min_free_memory_percent: Some(None),
                deadline_minutes: Some(None),
                ..SettingsChange::default()
            })
            .expect("written");
        assert!(wrote);
        let config = startable(&here.path).expect("a Runner starts on it");
        assert_eq!(config.limits(), Limits::default(), "null takes a setting out");
        assert_eq!(
            config.deadline_minutes,
            Config::parse(&here.text("2026.10.1", ""))
                .expect("parsed")
                .deadline_minutes
        );
        let keys: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&here.path).expect("read")).expect("JSON");
        for key in ["max_jobs", "min_free_memory_percent", "deadline_minutes"] {
            assert!(keys.get(key).is_none(), "{key} is out: {keys}");
        }
        assert!(!here.path.with_extension("json.next").exists());
    }

    /// The console's labels, kept labels and repositories go into the file as the config's own lists, and null takes
    /// each out again; a kept label the host does not have is refused before the file changes.
    #[test]
    fn labels_and_repositories_are_written_into_the_file_and_taken_out_with_null() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "repos": ["org/app"]"#));
        let file = here.file();
        let names = |list: &[&str]| Some(Some(list.iter().map(|name| name.to_string()).collect::<Vec<_>>()));
        let wrote = file
            .change(&SettingsChange {
                labels: names(&["cf-linux", "cf-ops"]),
                only_labels: names(&["cf-ops"]),
                repos: names(&["org/app", "org/ops"]),
                ..SettingsChange::default()
            })
            .expect("written");
        assert!(wrote);
        let config = startable(&here.path).expect("a Runner starts on it");
        assert_eq!(
            (config.labels, config.only_labels, config.repos),
            (
                vec!["cf-linux".to_string(), "cf-ops".to_string()],
                vec!["cf-ops".to_string()],
                vec!["org/app".to_string(), "org/ops".to_string()]
            )
        );

        let before = std::fs::read(&here.path).expect("read");
        let refused = here.file().change(&SettingsChange {
            only_labels: names(&["cf-gpu"]),
            ..SettingsChange::default()
        });
        assert!(
            refused
                .as_ref()
                .is_err_and(|why| why.contains("only_labels: `cf-gpu` is not one of the host's labels")),
            "{refused:?}"
        );
        assert_eq!(
            std::fs::read(&here.path).expect("read"),
            before,
            "the file is as it was"
        );

        let wrote = here
            .file()
            .change(&SettingsChange {
                labels: Some(None),
                only_labels: Some(None),
                repos: Some(None),
                ..SettingsChange::default()
            })
            .expect("written");
        assert!(wrote);
        let keys: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&here.path).expect("read")).expect("JSON");
        for key in ["labels", "only_labels", "repos"] {
            assert!(keys.get(key).is_none(), "{key} is out: {keys}");
        }
        let config = startable(&here.path).expect("a Runner starts on it");
        assert_eq!(config.only_labels, Vec::<String>::new());
        assert_eq!(
            config.repos,
            Vec::<String>::new(),
            "every private repository again"
        );
    }

    /// A value the Runner could not start on is refused before the file changes, so the Runner keeps running
    /// on the file as it was.
    #[test]
    fn a_settings_change_the_runner_could_not_start_on_leaves_the_file_as_it_was() {
        let here = Startable::new();
        here.write(&here.text("2026.10.1", r#", "max_jobs": 3"#));
        let before = std::fs::read(&here.path).expect("read");
        let file = here.file();
        let change = |change: SettingsChange| file.change(&change).expect_err("refused");
        for (refused, why) in [
            (
                SettingsChange {
                    max_jobs: Some(Some(0)),
                    ..SettingsChange::default()
                },
                "max_jobs",
            ),
            (
                SettingsChange {
                    max_jobs: Some(Some(33)),
                    ..SettingsChange::default()
                },
                "max_jobs",
            ),
            (
                SettingsChange {
                    idle_minutes: Some(Some(20)),
                    ..SettingsChange::default()
                },
                "only a workstation waits for its person",
            ),
            (
                SettingsChange {
                    min_free_memory_percent: Some(Some(0)),
                    ..SettingsChange::default()
                },
                "min_free_memory_percent",
            ),
            (
                SettingsChange {
                    min_free_memory_percent: Some(Some(91)),
                    ..SettingsChange::default()
                },
                "min_free_memory_percent",
            ),
            (
                SettingsChange {
                    deadline_minutes: Some(Some(0)),
                    ..SettingsChange::default()
                },
                "deadline_minutes",
            ),
            (
                SettingsChange {
                    deadline_minutes: Some(Some(1441)),
                    ..SettingsChange::default()
                },
                "deadline_minutes",
            ),
        ] {
            let said = change(refused.clone());
            assert!(said.contains(why), "{refused:?}: {said}");
            assert!(
                said.contains(&here.path.display().to_string()),
                "names the settings file: {said}"
            );
            assert!(!said.contains("json.next"), "{said}");
            assert_eq!(std::fs::read(&here.path).expect("read"), before, "{refused:?}");
            assert!(!here.path.with_extension("json.next").exists(), "{refused:?}");
        }
        assert_eq!(file.look(), SettingsLook::Same);

        // The settings the file has already: written again in another layout, they would read as new ones.
        assert_eq!(
            file.change(&SettingsChange {
                max_jobs: Some(Some(3)),
                idle_minutes: Some(None),
                ..SettingsChange::default()
            }),
            Ok(false)
        );
        assert_eq!(
            std::fs::read(&here.path).expect("read"),
            before,
            "the same settings are not written again"
        );
        assert_eq!(file.look(), SettingsLook::Same);

        here.write("[]");
        assert!(
            change(SettingsChange {
                max_jobs: Some(Some(2)),
                ..SettingsChange::default()
            })
            .contains("no JSON object")
        );
        std::fs::remove_file(&here.path).expect("removed");
        assert!(
            change(SettingsChange {
                max_jobs: Some(Some(2)),
                ..SettingsChange::default()
            })
            .contains(&here.path.display().to_string())
        );
        assert!(!here.path.exists(), "a settings file is never made");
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
        // The Air on 2026-10-11: 0.3 GiB above the floor, and `check` still read "2 cf-4g side by side".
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
        let config = startable(&here.path).expect("a Runner starts on it");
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
        let config = startable(&here.path).expect("a Runner starts on it");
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

    /// The console's settings and the key's take-out each change the settings file, on two threads of one Runner,
    /// at once: both changes are in the file whatever their order, and neither fails for the other.
    #[test]
    fn a_settings_change_and_the_keys_take_out_at_once_both_stay() {
        for round in 0..20 {
            let here = Startable::new();
            let key = here.holding_key();
            let file = here.file();
            let both = std::sync::Barrier::new(2);
            let (took, changed) = std::thread::scope(|threads| {
                let took = threads.spawn(|| {
                    both.wait();
                    crate::app_key::take_out(&here.path, When::Answered)
                });
                let changed = threads.spawn(|| {
                    both.wait();
                    file.change(&SettingsChange {
                        max_jobs: Some(Some(1)),
                        ..SettingsChange::default()
                    })
                });
                (
                    took.join().expect("the take-out"),
                    changed.join().expect("the change"),
                )
            });
            assert!(took.as_ref().is_ok_and(Option::is_some), "{round}: {took:?}");
            assert_eq!(changed, Ok(true), "{round}");
            let config = Config::load(&here.path).expect("a Runner starts on it");
            assert_eq!((config.app_dir, config.max_jobs), (None, Some(1)), "{round}");
            assert!(!key.exists(), "{round}");
        }
    }

    /// A key-holding Runner needs the console's token when its settings name a console, as the service it starts
    /// does: settings without it are no settings it starts on, and a change to them is refused.
    #[test]
    fn a_key_holding_runner_starts_only_with_the_token_of_the_console_its_settings_name() {
        let here = Startable::new();
        here.holding_key();
        startable(&here.path).expect("with its token");
        let file = here.file();
        std::fs::remove_file(here.token()).expect("the token gone");
        let refused = startable(&here.path).expect_err("no token");
        assert!(refused.ends_with("run `enroll` first"), "{refused}");
        let before = std::fs::read(&here.path).expect("read");
        assert!(
            file.change(&SettingsChange {
                max_jobs: Some(Some(1)),
                ..SettingsChange::default()
            })
            .is_err()
        );
        assert_eq!(std::fs::read(&here.path).expect("read"), before);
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
        let refused = start_on(&here.path).err().expect("refused");
        assert!(refused.starts_with("another Runner runs over"), "{refused}");
        assert_eq!(std::fs::read_to_string(&here.path).expect("read"), before);
        drop(runs);
        let started = start_on(&here.path).unwrap_or_else(|why| panic!("starts: {why}"));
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
        let config = startable(&here.path).expect("a Runner starts on it");
        let took = held(
            &config,
            &here.path,
            app_and_key(&config).expect("an App").1.expect("a key"),
        );
        let folder = here.folder.path();
        std::fs::set_permissions(folder, std::fs::Permissions::from_mode(0o500)).expect("a mode");
        let said = (took.take_out)();
        let started = start_on(&here.path);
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
        // A process another test starts at this moment holds a copy of the lock until it has become its program.
        let began = std::time::Instant::now();
        while only_runner(&config).is_err() && began.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(10));
        }
        only_runner(&config).expect("the folder is free once its Runner is gone");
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
