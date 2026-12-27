//! The Runner's service: it finds the repositories and sizes to serve, keeps one listener per scale set, lets the
//! machines see the time pass, removes the registrations at GitHub that have to go, and reports to the console.
//!
//! Every round is a method of its own ([`Service::discover`], [`Service::sweep`], [`Service::report`]) so that a
//! test drives them one at a time; [`Service::run`] is the loop that calls them until it is told to stop.

mod central;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant, SystemTime};

use cf_budget::{Battery, Host, Pressure, Size};
use cf_console_client::{
    Activity, Answer, Client, Command, CommandResult, CpuWait, DeployReserve, DockerStatus, GithubCallTotals,
    GithubRateLimit, HeldJobs, HostStatus, JobCache, JobCacheEvent, JobKind, JobLimits, JobRef, MAX_HOLDS,
    MAX_JOB_CACHE_EVENTS, MAX_JOB_CACHES, MAX_RATE_LIMITS, MAX_RUNNERS, MAX_SCALE_SETS, MAX_WAITING_JOBS,
    MachineHold, MachineInfo, Os, Outbox, Power, Report, RunnerJob, RunnerStatus, RunnerUsage,
    ScaleSetStatus, Share, SizeStatus, Stalls, Status, Update, WaitingJob,
};
use cf_ghapp::{Clock, GitHubApp, KeyTokens, Repo};
use cf_scaleset::{
    Backoff, MessageSession, ScaleSetClient, Shutdown, ShutdownTrigger, Statistics, listen_nudged, supervise,
};
use cf_workflows::{LabelSet, TRUSTED_LABEL, self_hosted_with};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tokio::sync::{Mutex as AsyncMutex, Notify};
use tokio::task::JoinHandle;

use crate::adapters::SetRegistry;
use crate::caches::{CacheRepo, CacheTerms};
use crate::first::{self, First};
use crate::github_cache::Kept;
use crate::held::{self, ChaseWord, Chasing, HeldSet, OwnRunners, QueueLooks, SetView};
use crate::holds::{self as local, Hold, LocalStatus, StatusKept, StatusMachine, StatusSize, StatusWaiting};
use crate::log_tail;
use crate::machines::{self, JobReport, Machines, Reports, Snapshot};
use crate::names::{ServePolicy, scale_set_name};
use crate::probes::{self, Probes};
use crate::queued::{Bounds, Look, Queued, QueuedSet};
use crate::rate_limit::{Limit, Limits};
use crate::roster::{Roster, Runner};
use crate::scaler::{Room, Scaler, ScalerConfig, Start, reconcile, start_runner};
use crate::secs;
use crate::sessions::{Recorded, SessionBook, SessionRecord};
use crate::test_run::{self, Admission, TestRun, Waited};
use crate::traits::{Capped, Claim, EventKind, Hosts, Reach, Slots, Ticket};
use crate::update::{
    Changed, Pending, SelfUpdate, SettingsChange, SettingsFile, SettingsLook, commit_from_args,
};
use crate::vms::Vms;

/// Wakes every listener, so that each asks its scaler again: a slot opened, or a job that waited may start.
#[derive(Debug, Default)]
pub struct Nudge(Mutex<Vec<Weak<Notify>>>);

impl Nudge {
    /// A listener's own bell. One ring is kept for a listener that is busy when it comes.
    pub fn subscribe(&self) -> Arc<Notify> {
        let bell = Arc::new(Notify::new());
        let mut bells = self.0.lock().expect("nudge");
        bells.retain(|bell| bell.strong_count() > 0);
        bells.push(Arc::downgrade(&bell));
        bell
    }

    /// Rings every bell.
    pub fn fire(&self) {
        for bell in self.0.lock().expect("nudge").iter().filter_map(Weak::upgrade) {
            bell.notify_one();
        }
    }
}

/// How the service runs on one Mac.
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// This Mac's name: the start of every Actions runner's and scale set's name.
    pub machine: String,
    /// The Mac's host name, for the console.
    pub hostname: String,
    /// The Mac's model, for the console.
    pub model: String,
    /// The Runner's version.
    pub version: String,
    /// The system the Runner runs on, for the console.
    pub os: Option<Os>,
    /// Which repositories are served.
    pub policy: ServePolicy,
    /// How long one long poll may take in all.
    pub poll_timeout: Duration,
    /// How often repositories and workflows are read again.
    pub discover_every: Duration,
    /// How often registrations that have to go are removed.
    pub sweep_every: Duration,
    /// How long a registration GitHub would not remove is left alone.
    pub sweep_again: Duration,
    /// How often the machines look at the Mac.
    pub tick_every: Duration,
    /// How often the console hears from the Mac when it names no other time.
    pub report_every: Duration,
    /// The largest workflow file that is read.
    pub max_workflow_bytes: u64,
    /// The first and the longest wait after a listener failed, and how long one must work for the wait to start
    /// small again.
    pub backoff: (Duration, Duration, Duration),
    /// The longest an update may take from the console's command to the install, the wait for the machines that
    /// stand included. Under the hour the console waits for a command's result. New settings wait as long for the
    /// machines that stand.
    pub update_limit: Duration,
    /// How often the settings file is looked at.
    pub settings_every: Duration,
    /// How often the jobs GitHub has queued are read, for the label sets the default branch's workflows do not
    /// name (a pull request's new workflow or labels) and the jobs GitHub holds back, while the host could act on
    /// them ([`crate::held::QueueLooks`]).
    pub queue_every: Duration,
    /// How long one read of every repository's queue may take in all; a repository not read in time keeps what it
    /// has.
    pub queue_budget: Duration,
    /// How long a label set only queued jobs ask for is served after a job of it was last seen queued or running.
    pub queued_keep: Duration,
    /// The most label sets of queued jobs served for one repository, and for the host: the newest are.
    pub queued_bounds: (usize, usize),
    /// Where a GitHub App key this host held before the console held it would be (`<the old app_dir>/app.pem`), as
    /// the update that deleted it remembered: reported to the console while a file is there (`appKeyFile`).
    pub app_key_file: Option<PathBuf>,
    /// What the report says of the GitHub App's key from the start (`appKeyKept`) on a host that holds no key it
    /// signs with: why its settings still name the key's folder (its key file is missing and no take-out of this
    /// Runner deleted it, or the settings file could not be written once one did).
    pub app_key_said: Option<String>,
    /// How often a trusted host asks the console for an Actions runner while it has none: the console answers
    /// that no trusted job waits, with a time to ask again, until one does.
    pub trusted_every: Duration,
    /// Where other volumes are mounted, and this Mac's macOS version: what decides whether the macOS store is there
    /// and its image runs here ([`cf_vmhost::macos::check`]).
    pub macos_host: (PathBuf, Option<String>),
    /// How often the macOS store and the job disks' own folder are looked at again: whether this host runs macOS
    /// jobs, and Linux jobs.
    pub look_every: Duration,
    /// How long a look at the macOS store or the job disks' folder, on a thread of its own, may go without ending:
    /// macOS may hold every open on a volume (a privacy prompt nobody answers at the Mac's screen, a disk that hangs).
    /// Past it the folder does not answer until the look ends. Well over a disk waking up or a left machine ended.
    pub look_answer: Duration,
    /// A number from 0 to 1 at random: where in [`crate::RETRY_SPREAD`] after a rate limit's reset this host asks
    /// GitHub again, so hosts that share the limit do not ask together.
    pub jitter: fn() -> f64,
}

impl ServiceConfig {
    /// The times the Runner keeps in service.
    pub fn new(machine: &str, hostname: &str, model: &str, version: &str) -> ServiceConfig {
        ServiceConfig {
            machine: machine.to_string(),
            hostname: hostname.to_string(),
            model: model.to_string(),
            version: version.to_string(),
            os: Os::this(),
            policy: ServePolicy::default(),
            poll_timeout: Duration::from_secs(70),
            discover_every: Duration::from_secs(300),
            sweep_every: Duration::from_secs(5),
            sweep_again: Duration::from_secs(30),
            tick_every: Duration::from_secs(1),
            report_every: Duration::from_secs(60),
            max_workflow_bytes: 1 << 20,
            backoff: (
                Duration::from_secs(5),
                Duration::from_secs(300),
                Duration::from_secs(300),
            ),
            update_limit: Duration::from_secs(50 * 60),
            settings_every: Duration::from_secs(30),
            queue_every: Duration::from_secs(60),
            queue_budget: Duration::from_secs(45),
            queued_keep: Duration::from_secs(30 * 60),
            queued_bounds: (8, 32),
            app_key_file: None,
            app_key_said: None,
            trusted_every: Duration::from_secs(15),
            macos_host: (
                PathBuf::from(cf_vmhost::macos::VOLUMES),
                cf_vmhost::macos::host_version(),
            ),
            look_every: Duration::from_secs(30),
            look_answer: Duration::from_secs(30),
            jitter: rand::random::<f64>,
        }
    }
}

/// The Runners App's key a host still holds from before the console held it (rollout step 3 of the console's
/// `docs/RUNNERS.md`). While it does, the Runner reads GitHub and makes its scale set calls with the key, as before
/// the console made them, and asks the console's scale set calls at each discovery whether they answer this host:
/// once one did, it takes the key out ([`HeldKey::take_out`]) and starts again, and from then on goes through the
/// console. Until then its report says why it keeps the key (`appKeyKept`).
pub struct HeldKey {
    /// The key's tokens, which the service's GitHub App client signs for too.
    pub tokens: Arc<KeyTokens>,
    /// The key file, which the report names while the host holds it (`appKeyFile`).
    pub file: PathBuf,
    /// Deletes the key file and takes its folder out of the settings, so that the Runner that starts next goes
    /// through the console: what it did once the key is gone (the settings may still name its folder, and say why),
    /// or why the key stays. Called only right after a call of the console's scale set calls that this host made was
    /// answered.
    pub take_out: Arc<dyn Fn() -> Result<String, String> + Send + Sync>,
}

impl std::fmt::Debug for HeldKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldKey")
            .field("file", &self.file)
            .finish_non_exhaustive()
    }
}

/// The most characters of `appKeyKept` the console reads.
const KEY_KEPT_MAX: usize = 300;

/// What the report says while a host keeps the key because the console's scale set calls were not asked yet.
pub const KEY_NOT_ASKED: &str = "the console's scale set calls were not asked yet";

/// The console and the job events that wait for it.
pub struct Console {
    /// The client, with this Mac's token.
    pub client: Client,
    /// The job events that wait.
    pub outbox: Arc<Outbox>,
}

/// What the Mac reads beside the budget's reading, for the console's page.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HostExtras {
    /// The load averages of 1, 5 and 15 minutes.
    pub load: [f64; 3],
    /// The size of the disk the machines' files are on.
    pub disk_total_bytes: u64,
    /// The swap space the system has made.
    pub swap_total_bytes: u64,
    /// The CPU in use, in percent; -1 when it is not known.
    pub cpu_percent: f64,
    /// When the Mac started, in seconds since 1970, when it is known.
    pub boot: Option<i64>,
    /// The battery, on a Mac that has one.
    pub battery: Option<Battery>,
    /// How long the host's tasks waited for its disks over the last 10 s; `None` on a Mac and on a kernel without
    /// pressure stall information.
    pub io_pressure: Option<cf_guest_proto::Psi>,
}

/// One scale set the Mac serves, as a report shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetState {
    /// `owner/name`.
    pub repo: String,
    /// The scale set's name.
    pub name: String,
    /// GitHub's number for it; 0 until GitHub made it.
    pub id: i64,
    /// Its labels.
    pub labels: Vec<String>,
    /// The size of its machines.
    pub size: Size,
    /// The kind its jobs are of when the host runs only so many of them at once: Docker (`cf-docker`) or macOS
    /// (`cf-macos-gpu`).
    pub capped: Option<Capped>,
    /// What its jobs need to get the repository's cache now; none when they get none ([`CacheRepo::of`]).
    pub cache: CacheTerms,
    /// Why its listener is not listening, when it is not.
    pub error: Option<String>,
    /// Since when, in seconds since 1970.
    pub error_at: Option<i64>,
    /// GitHub's counts, as the listener last heard them.
    pub statistics: Option<Statistics>,
    /// Why a job assigned to it can never start on this Mac, when one cannot.
    pub never: Option<String>,
    /// Since when every poll of its listener offered GitHub room beyond the jobs GitHub counts as assigned to it, or
    /// found the room offered by another scale set's poll; none while the last found none, or none listens.
    pub room_since: Option<SystemTime>,
}

/// One look's reading of GitHub.
struct Read {
    /// The scale sets to serve, by name.
    wanted: BTreeMap<String, Wanted>,
    /// Repositories that could not be read: nothing is concluded about them.
    unread: BTreeSet<String>,
    problems: Vec<String>,
    /// The repositories this Mac serves, with the installation that gives each.
    repos: Vec<(Repo, i64)>,
    /// The installations whose repositories come from the list kept on disk ([`crate::github_cache`]), with when it
    /// was read: no later look stands on them as on a list it read.
    kept: BTreeMap<i64, SystemTime>,
}

/// One look's reading of the jobs GitHub has queued: the sets this host would serve for them that main does not
/// name, the repositories whose queue could not be read, and what went wrong.
#[derive(Default)]
struct QueueRead {
    seen: Vec<(String, QueuedSet)>,
    queued: QueuedNow,
    unread: BTreeSet<String>,
    problems: Vec<String>,
}

/// The console's word on held jobs in force at `now`, said in the log when it lapsed just now.
fn chase_in_force(word: &mut ChaseWord, now: SystemTime) -> Chasing {
    let (chasing, lapsed) = word.in_force(now);
    if lapsed {
        tracing::info!(
            after_s = held::CHASE_KEPT.as_secs(),
            "this host chases every group of held jobs it sees again: the console has not answered for as long"
        );
    }
    chasing
}

/// The jobs the REST view calls queued in the repositories one look read.
#[derive(Debug, Default)]
struct QueuedNow {
    /// By the scale set this host would serve them with; a set none of whose jobs is queued is not named.
    jobs: BTreeMap<String, QueuedJobs>,
    /// The repositories whose queue was read.
    read: BTreeSet<String>,
}

/// The queued jobs of one label set of a repository.
#[derive(Debug, Default)]
struct QueuedJobs {
    repo: String,
    labels: Vec<String>,
    /// When each was queued and its ID, the oldest first.
    jobs: Vec<(i64, i64)>,
}

/// The jobs GitHub holds back from scale sets with room, as the last look at the queue found them, the Actions
/// runners of their own the scale sets got, and which of them the console's word says this host chases
/// ([`crate::held`]).
#[derive(Debug, Default)]
struct Held {
    sets: Vec<HeldSet>,
    own: OwnRunners,
    chase: ChaseWord,
}

#[derive(Clone)]
struct Wanted {
    repo: String,
    client: ScaleSetClient,
    labels: Vec<String>,
    size: Size,
    capped: Option<Capped>,
}

struct Serving {
    stop: ShutdownTrigger,
    task: JoinHandle<()>,
    state: Arc<Mutex<SetState>>,
}

/// Why a public repository gets no deploy set, and the report's line for one whose workflows or queue name one.
const PUBLIC_DEPLOYS: &str = "deploy jobs run for private repositories only";

/// The same of `cf-gate` ([`cf_workflows::GATE_LABEL`]), whose jobs go before every other one too.
const PUBLIC_GATE: &str = "cf-gate jobs run for private repositories only";

/// The label sets of the deploy sizes, which every served private repository has: `[cf-deploy]` and
/// `[cf-deploy-4g]`.
fn deploy_sets() -> impl Iterator<Item = LabelSet> {
    Size::DEPLOY.into_iter().map(|size| LabelSet::new([size.label()]))
}

/// Everything the service is made of.
pub struct ServiceParts<H, V> {
    /// The GitHub App.
    pub app: GitHubApp,
    /// The machines. Their `nudge` rings [`ServiceParts::nudge`].
    pub machines: Arc<Machines<H, V>>,
    /// The Actions runners, shared with the machines.
    pub roster: Arc<Roster>,
    /// The wall clock.
    pub clock: Arc<dyn Clock>,
    /// The bell the machines ring.
    pub nudge: Arc<Nudge>,
    /// The console; none on a Mac that is not enrolled.
    pub console: Option<Console>,
    /// How the service runs.
    pub config: ServiceConfig,
    /// Reads what the console's page shows beside the budget's reading.
    pub extras: Box<dyn Fn() -> HostExtras + Send + Sync>,
    /// How the Runner updates itself; none where it cannot.
    pub updates: Option<Arc<dyn SelfUpdate>>,
    /// Where what came of the console's commands is kept until the console has it, so that a Runner that starts
    /// again still says it, and does not do a command twice; none to keep it in memory only.
    pub results: Option<PathBuf>,
    /// The settings file the Runner started with, whose changes it takes up by starting again; none to take up
    /// none.
    pub settings: Option<Arc<dyn SettingsFile>>,
    /// Where the console's last word on the pause is kept, so that a Runner that starts again (after an update, a
    /// crash) takes no job on a paused host before the console says so again; none to keep it in memory only.
    pub pause: Option<PathBuf>,
    /// The folder of the holds set on the machine itself ([`crate::holds`]), read at the start and on every tick;
    /// none for a service that has none.
    pub holds: Option<PathBuf>,
    /// Where the service writes what it sees for the commands on the machine ([`LocalStatus`]); none to write
    /// nothing.
    pub status: Option<PathBuf>,
    /// The Runners App's key the host still holds, until the console's scale set calls answered it; none on a host
    /// that goes through the console alone. `app` signs with it too.
    pub held_key: Option<HeldKey>,
    /// Where the installations' lists of repositories are kept across starts ([`crate::github_cache`]); none to
    /// keep them in memory only.
    pub github_cache: Option<PathBuf>,
    /// The folder where each open message session is recorded ([`crate::sessions`]), so that the Runner that starts
    /// next ends one this Runner could not; none to record nothing.
    pub sessions: Option<PathBuf>,
    /// The service's own log ([`crate::log_tail::log_file`]), whose newest lines the console's `log-tail` reads;
    /// none for a service that offers no `log-tail`.
    pub log: Option<PathBuf>,
}

struct Shared<H, V> {
    app: GitHubApp,
    machines: Arc<Machines<H, V>>,
    roster: Arc<Roster>,
    clock: Arc<dyn Clock>,
    nudge: Arc<Nudge>,
    console: Option<Console>,
    config: ServiceConfig,
    extras: Box<dyn Fn() -> HostExtras + Send + Sync>,
    serving: Mutex<BTreeMap<String, Serving>>,
    /// The message sessions open at GitHub, by scale set name, from their opening until one ends them: the listener
    /// that opened one, or the stop ([`Service::end_sessions`]), whichever takes it out of here first.
    open: Mutex<BTreeMap<String, MessageSession>>,
    /// Where the open sessions are recorded for the Runner that starts next.
    sessions: SessionBook,
    /// A scale set client per repository that was ever served, for removing what is left there.
    clients: Mutex<BTreeMap<String, ScaleSetClient>>,
    discovery_error: Mutex<Option<String>>,
    not_serving: Mutex<Option<String>>,
    /// The last look at the default branches, which a look at the queue alone builds on; none before the first
    /// and once the Mac wants no scale sets.
    main: Mutex<Option<Arc<Read>>>,
    /// Only freshly confirmed private repositories may supply disks, even when older sets stay open.
    cache_repos: Mutex<BTreeMap<String, CacheRepo>>,
    /// The label sets of queued jobs that are served beside main's.
    queued: Mutex<Queued>,
    /// Where the next look at the queues starts among the repositories: the first one the last look had no time
    /// for, so that no repository is late every time.
    queue_cursor: AtomicUsize,
    /// When the queue was read, or a read left out while the host could act on nothing it found.
    queue_looks: Mutex<QueueLooks>,
    /// The installations GitHub refused for its rate limit, whose calls wait for its reset.
    limits: Mutex<Limits>,
    /// The installations' lists of repositories as last read, kept across starts.
    kept: Kept,
    /// What GitHub answered about the repositories of a kept list when asked with no token.
    strangers: Mutex<Strangers>,
    /// GitHub's clock less this host's, in seconds, by the last answer that carried a `Date`: the age of a kept list
    /// is measured on GitHub's clock also when a refusal has none (a dropped connection, the console out of reach).
    github_offset: Mutex<Option<i64>>,
    /// What the last look said of the kept lists it served from, for the status on the machine.
    kept_said: Mutex<Option<String>>,
    results: Mutex<Vec<CommandResult>>,
    /// Registrations GitHub would not remove, and when each is tried again.
    refused: Mutex<BTreeMap<String, Instant>>,
    /// Held through a sweep: the service's own and an uninstall's take turns, so no removal is sent twice.
    sweeping: AsyncMutex<()>,
    console_paused: Mutex<bool>,
    /// The holds set on the machine itself, as last read.
    local_holds: Mutex<Vec<Hold>>,
    holds_dir: Option<PathBuf>,
    status_file: Option<PathBuf>,
    /// The status last written, but for its time, and when: written again when it changes, and at least every
    /// [`local::STATUS_EVERY`] so a reader can tell a Runner that writes from one that stopped.
    status_written: Mutex<Option<(LocalStatus, Instant)>>,
    /// The outbox's count of queued events as of the last report, and whether the console took that report: news
    /// goes to a console that answers at once, and to one that does not with the next report in its turn.
    told: Mutex<(u64, bool)>,
    /// Reports in a row the console did not answer: past [`NAME_KEPT_UNANSWERED`] the size it named this host to make
    /// room for is dropped, for no console can name another host meanwhile.
    unanswered: AtomicUsize,
    /// Jobs that wait while the Mac could run them, since the first look that saw them.
    stall: Mutex<Option<Stall>>,
    held: Mutex<Held>,
    central: Mutex<central::Queue>,
    polling: AsyncMutex<()>,
    updates: Option<Arc<dyn SelfUpdate>>,
    results_file: Option<PathBuf>,
    pause_file: Option<PathBuf>,
    log_file: Option<PathBuf>,
    update: Mutex<Updating>,
    settings: Option<Arc<dyn SettingsFile>>,
    applying: Mutex<Applying>,
    /// Set when the Runner is to end so that the service manager starts it again: a restart, or an update installed.
    restart: AtomicBool,
    restarting: Notify,
    /// Set while the Runner ends: the last report says so instead of serving nothing.
    ending: AtomicBool,
    /// Set once the first look at GitHub ended, read or not: until then the reports say the Runner starts.
    looked: AtomicBool,
    /// Whether the last look at the Docker check found Docker refused: a change reads the label sets again.
    docker_refused: AtomicBool,
    /// Whether this host runs macOS jobs, as last looked at ([`Service::look_at_macos`]).
    macos: Mutex<VolumeLook>,
    /// Whether the job disks' own folder takes Linux jobs' disks, as last looked at ([`Service::look_at_job_disks`]).
    job_disks: Mutex<VolumeLook>,
    /// The key the host still holds, and why it keeps it (for the report): none once taken out.
    held_key: Option<HeldKey>,
    key_kept: Mutex<Option<String>>,
    /// The game servers the console asks this host to look at, and what the looks found until a report carried it.
    probes: Probes,
    /// Keep a second report from copying results before the first report's answer retires them.
    reporting: AsyncMutex<()>,
    /// Rung when the label sets are to be read again before the next discovery in its turn: the looks at GitHub
    /// take it one at a time with the others.
    rediscover: Notify,
    /// The command of the test run that waits for its turn, which is not done again while it waits, and whether the
    /// console still sends it.
    test_run: Mutex<Option<(String, Arc<AtomicBool>)>>,
}

/// What the console's page says of a settings file no Runner could start on.
fn unusable(why: &str) -> String {
    format!("the settings file changed and is not used: {why}")
}

/// What new settings have come to.
#[derive(Debug, Default)]
struct Applying {
    /// Whether the Runner waits for its machines to end, to start again on new settings.
    under_way: bool,
    /// The version of the file whose wait ran out: not waited for again.
    gave_up: Option<String>,
    /// Why the file is unusable, once said.
    told: Option<String>,
    /// What the console's page shows until the file changes, and since when: a file no Runner could start on, or a
    /// wait that ran out.
    warning: Option<(String, i64)>,
}

/// What the Runner's updates have come to.
#[derive(Debug, Default)]
struct Updating {
    /// The command of the update under way, which is not done again while it is.
    command: Option<String>,
    /// What it does now, for the console, while new jobs wait for it.
    doing: Option<String>,
    /// When the console last asked for one.
    asked_at: Option<i64>,
    /// The last failure, and when, while updates keep failing.
    error: Option<(String, i64)>,
    failures: u32,
}

/// Jobs this Mac serves that wait while it could run them.
#[derive(Debug)]
struct Stall {
    since: SystemTime,
    /// Whether the log warned of them.
    warned: bool,
}

/// How long jobs handed to this Mac may wait while nothing runs here before the log warns. A machine starts within
/// seconds when one fits; a minute is far past that.
pub const STALL_WARN_AFTER: Duration = Duration::from_secs(60);

/// The Runner's service on one Mac.
pub struct Service<H, V> {
    shared: Arc<Shared<H, V>>,
}

/// The longest `discoveryError`, scale set `error` and command result `message` the console reads (it takes four
/// times the bound of a text and cuts it; over that it refuses the whole report).
/// Reports in a row the console may leave unanswered before this host stops making room for the size it named.
pub const NAME_KEPT_UNANSWERED: usize = 3;

const STATUS_TEXT_MAX: usize = 1000;
/// The longest `hostError` the console keeps.
const HOST_ERROR_MAX: usize = 300;
/// The most labels a scale set lists to the console.
const MAX_LABELS: usize = 30;
/// How many repositories' queues are read at once.
const QUEUE_READS: usize = 4;

/// Whether this host runs the jobs a folder on another volume is for (the macOS store, the job disks' own folder), as
/// last looked at.
#[derive(Debug, Default)]
struct VolumeLook {
    /// When it was looked at.
    at: Option<SystemTime>,
    /// What the jobs run with (`v1 (macOS 26.1)`), or why none can.
    found: Option<Result<String, String>>,
    /// When the look under way began on its thread: no other starts until it ends.
    under_way: Option<Instant>,
    /// Whether the look under way has its answer: its own, once it ended, or that the folder does not answer.
    answered: bool,
}

/// What a look is of, for its thread and the log.
struct LookOf {
    /// What is looked at, in a message (`the macOS store`).
    what: &'static str,
    /// The thread's name.
    thread: &'static str,
    /// The log's line when the jobs run.
    runs: &'static str,
    /// The log's line when they do not.
    not: &'static str,
}

/// The look at the macOS store.
const MACOS_LOOK: LookOf = LookOf {
    what: "the macOS store",
    thread: "macos-look",
    runs: "macOS jobs run here: cf-macos-gpu is offered",
    not: "macOS jobs do not run here: cf-macos-gpu is not offered",
};

/// The look at the job disks' own folder.
const JOB_DISKS_LOOK: LookOf = LookOf {
    what: "the job disks' folder",
    thread: "job-disks-look",
    runs: "Linux jobs run here: their disks' folder is ready",
    not: "Linux jobs do not run here: their disks' folder is not ready",
};

/// Why a folder on another volume may not answer.
const HELD_BY_MACOS: &str = "macOS may be asking at this Mac's screen to let codefusion-runner reach the volume \
                             (Privacy & Security, Files and Folders)";

/// Ends the look under way when dropped, on any way out of the look's thread.
struct LookEnds<'a>(&'a Mutex<VolumeLook>);

impl Drop for LookEnds<'_> {
    fn drop(&mut self) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .under_way = None;
    }
}

impl VolumeLook {
    /// Takes an answer of the look under way: whether it changed what the host offers. The log says when it does.
    fn take(&mut self, found: Result<String, String>, of: &LookOf) -> bool {
        self.answered = true;
        if self.found.as_ref() == Some(&found) {
            return false;
        }
        match &found {
            Ok(what) => tracing::info!(%what, "{}", of.runs),
            Err(why) => tracing::warn!(%why, "{}", of.not),
        }
        self.found = Some(found);
        true
    }

    /// Why the jobs do not run: not looked at yet, or what the last look found missing. None while they run.
    fn refused(&self) -> Option<String> {
        match &self.found {
            Some(Ok(_)) => None,
            Some(Err(why)) => Some(why.clone()),
            None => Some("not looked at yet".into()),
        }
    }
}

/// Why a `cf-macos-gpu` label set is not offered: the report's `macosGpu` says what is missing.
pub const MACOS_NOT_READY: &str = "macOS jobs do not run here now (see the report's macosGpu)";
/// Why a Linux label set is not offered while the job disks' own folder is not ready: the report's discovery error
/// says what is missing.
const JOB_DISKS_NOT_READY: &str = "Linux jobs do not run here now";
/// The longest reason the report gives for macOS jobs not running.
const MACOS_WHY_MAX: usize = 300;

/// `text` cut to `max` characters, with an ellipsis where it was cut: one long error must not make the console
/// refuse the Mac's whole report.
pub(crate) fn cut(text: String, max: usize) -> String {
    if text.chars().count() <= max {
        return text;
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('\u{2026}');
    cut
}

/// The results a Runner before kept for the console. A file that cannot be read keeps nothing: the console sends
/// its commands again until it has their results.
fn kept_results(path: Option<&std::path::Path>) -> Vec<CommandResult> {
    let Some(path) = path else {
        return Vec::new();
    };
    let read = match std::fs::read(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        read => read.map_err(|error| error.to_string()),
    };
    read.and_then(|bytes| serde_json::from_slice(&bytes).map_err(|error| error.to_string()))
        .unwrap_or_else(|error| {
            tracing::warn!(%error, "the results kept for the console cannot be read");
            Vec::new()
        })
}

/// Why a host held on the machine takes no job, as the console shows it: `held on the machine: bots (bot run 42),
/// stress`.
fn held_reason(holds: &[Hold]) -> String {
    let each: Vec<String> = holds
        .iter()
        .map(|hold| match &hold.reason {
            Some(reason) => format!("{} ({reason})", hold.name),
            None => hold.name.clone(),
        })
        .collect();
    format!("held on the machine: {}", each.join(", "))
}

/// Whether the host takes new jobs and why not, by the holds on the machine first and the machines' own word next.
fn openness(holds: &[Hold], snapshot: &Snapshot) -> (bool, Option<String>) {
    if holds.is_empty() {
        (snapshot.open, (!snapshot.open).then(|| snapshot.reason.clone()))
    } else {
        (false, Some(held_reason(holds)))
    }
}

/// Logs the holds on the machine the host now takes no job for.
fn log_holds(holds: &[Hold]) {
    tracing::info!(holds = %local::names(holds), "held on the machine: no new job until every hold is lifted");
}

/// The console's last word on the pause, as a Runner before kept it. None kept, or a file that cannot be read, is no
/// pause: the console's first answer says it again within a report.
fn kept_pause(path: Option<&std::path::Path>) -> bool {
    let Some(path) = path else {
        return false;
    };
    match std::fs::read(path) {
        Ok(bytes) => bytes == b"paused",
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => {
            tracing::warn!(%error, "the pause kept for the console cannot be read");
            false
        }
    }
}

/// What a look says of `what` while a rate limit holds its calls back: when it is asked again, and GitHub's refusal.
fn held_back(what: &str, limit: &Limit) -> String {
    format!(
        "{what}: not read until {}, after GitHub's rate limit resets ({})",
        iso(secs(limit.until)),
        limit.error
    )
}

/// GitHub's clock at `now`: the `Date` of its `refusal`, which came at `at` by this host's clock, moved on by the time
/// since. When the refusal had none, this host's clock moved by `offset`, GitHub's clock less this host's by the last
/// answer that had one; this host's clock alone when none had.
fn github_now(refusal: &cf_ghapp::Error, at: SystemTime, now: SystemTime, offset: Option<i64>) -> SystemTime {
    match refusal.server_time() {
        Some(then) => crate::time_of(then.saturating_add(secs(now).saturating_sub(secs(at)))),
        None => crate::time_of(secs(now).saturating_add(offset.unwrap_or(0))),
    }
}

/// Why a kept list read at `read_at` no longer starts anything at GitHub's `now`: its age, or a date after `now`.
fn past_its_age(read_at: SystemTime, now: SystemTime) -> String {
    if now < read_at {
        "is dated after GitHub's now".into()
    } else {
        format!(
            "is older than {} minutes",
            crate::github_cache::KEPT_FOR.as_secs() / 60
        )
    }
}

/// A moment as a person reads it within the hour: `17:02Z`.
pub fn clock_time(seconds: i64) -> String {
    OffsetDateTime::from_unix_timestamp(seconds)
        .map(|at| format!("{:02}:{:02}Z", at.hour(), at.minute()))
        .unwrap_or_else(|_| "00:00Z".to_string())
}

/// What GitHub answered when asked with no token ([`Service::still_private`]).
#[derive(Debug, Default)]
struct Strangers {
    /// Whether each repository of a kept list was public when last asked, and when.
    answers: BTreeMap<String, (bool, SystemTime)>,
    /// Until when the address's limit for such calls holds further questions back, once it refused one.
    until: Option<SystemTime>,
    /// Until when each repository whose question failed otherwise is not asked again.
    failed: BTreeMap<String, SystemTime>,
}

/// How long a repository's visibility, asked of GitHub with no token, stands for a kept list
/// ([`Service::still_private`]).
const VISIBILITY_KEEP: Duration = Duration::from_secs(30 * 60);

/// The most repositories one look asks the visibility of: GitHub allows an address 60 calls an hour with no token,
/// and the Runner's updates ask for releases on the same allowance.
const VISIBILITY_ASKS: usize = 10;

/// How long a repository whose visibility question failed, for anything but the limit, waits to be asked again when
/// GitHub named no wait: its repository is not served meanwhile.
const VISIBILITY_FAILED_HOLD: Duration = Duration::from_secs(5 * 60);

/// How long one such question may take.
const VISIBILITY_WAIT: Duration = Duration::from_secs(10);

/// A moment as the console reads it.
pub fn iso(seconds: i64) -> String {
    OffsetDateTime::from_unix_timestamp(seconds)
        .ok()
        .and_then(|at| at.format(&Rfc3339).ok())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

/// A job report as the console takes it. The console's `result` is GitHub's word when there is one and the
/// Runner's own end otherwise; `end` is always the Runner's own.
pub fn job_event(report: &JobReport) -> cf_console_client::JobEvent {
    let text = |value: &str| (!value.is_empty()).then(|| value.to_string());
    let github = &report.github;
    let machine = &report.machine;
    cf_console_client::JobEvent {
        id: report.id.clone(),
        kind: match report.kind {
            EventKind::Started => JobKind::Started,
            EventKind::Completed => JobKind::Completed,
        },
        runner: report.runner.clone(),
        repo: text(&github.repo),
        job: text(&github.job),
        workflow: text(&github.workflow),
        run_id: u64::try_from(github.run_id).ok().filter(|id| *id > 0),
        event: text(&github.event),
        queued_at: github.queued_at.map(iso),
        started_at: github.started_at.map(iso),
        at: iso(report.at),
        result: report
            .end
            .map(|end| github.result.clone().unwrap_or_else(|| end.name().to_string())),
        out_of_memory: report.out_of_memory,
        end: report.end.map(|end| end.name().to_string()),
        machine: Some(MachineInfo {
            size: machine.size.clone(),
            memory_bytes: machine.memory_bytes,
            limit_bytes: machine.limit_bytes,
            cpus: machine.cpus,
            origin: machine.origin.clone(),
            boot_ms: machine.boot_ms,
            memory_peak_bytes: machine.memory_peak_bytes,
            memory_peak_no_cache_bytes: machine.memory_peak_no_cache_bytes,
            disk_peak_bytes: machine.disk_peak_bytes,
            cpu_usec: machine.cpu_usec,
            wall_ms: machine.wall_ms,
            stalls_peak: machine.pressure_peak.map(stalls),
            host_cpu_peak: machine.host_cpu_peak.map(share),
            host_io_peak: machine.host_io_peak.map(share),
            disk_read_bytes: machine.disk_read_bytes,
            disk_written_bytes: machine.disk_written_bytes,
        }),
    }
}

/// The machines' wait for the host's CPUs (hundredths of a percent) as the console takes it, against the limit in
/// force (percent): while the wait is over it, only deploys and jobs put first start past the CPUs until it falls to
/// `reopen_percent`, and `why` says so with the owner's limit (`owner_percent`). The limit in force is under the
/// owner's while the wait closed the host.
fn cpu_wait(wait: u32, in_force_percent: u32, owner_percent: u32, reopen_percent: u32) -> CpuWait {
    let shown = format!("{}.{:02}%", wait / 100, wait % 100);
    CpuWait {
        wait,
        why: (wait > in_force_percent.saturating_mul(100)).then(|| {
            if in_force_percent < owner_percent {
                format!(
                    "the machines waited {shown} of the last 30 s for the host's CPUs: since they went over \
                     {owner_percent}%, only deploys and jobs put first start past the CPUs until that falls to {reopen_percent}%"
                )
            } else {
                format!(
                    "the machines waited {shown} of the last 30 s for the host's CPUs, more than {owner_percent}%: \
                     only deploys and jobs put first start past the CPUs until that falls to {reopen_percent}%"
                )
            }
        }),
    }
}

/// A pressure share as the console takes it.
fn share(psi: cf_guest_proto::Psi) -> Share {
    Share {
        some: psi.some,
        full: psi.full,
    }
}

/// A job's stalls as the console takes them.
fn stalls(pressure: cf_guest_proto::Pressure) -> Stalls {
    Stalls {
        memory: share(pressure.memory),
        cpu: share(pressure.cpu),
        io: share(pressure.io),
    }
}

/// Puts job reports into the console's outbox.
pub struct OutboxReports(pub Arc<Outbox>);

impl Reports for OutboxReports {
    fn job(&self, report: JobReport) {
        if !self.0.push(job_event(&report)) {
            tracing::debug!(id = %report.id, "a job report that waits or went already was not queued again");
        }
    }
}

/// Job reports on a Mac without a console: they are logged.
pub struct LoggedReports;

impl Reports for LoggedReports {
    fn job(&self, report: JobReport) {
        tracing::info!(
            id = %report.id, repo = %report.github.repo, job = %report.github.job,
            end = report.end.map_or("", crate::EndKind::name), "job"
        );
    }
}

impl<H, V> Shared<H, V> {
    /// The scale set client of `repo` (`owner/name`, whose page is `page`), made once and kept for removing what is
    /// left there: through the console, or with the key a host still holds; none on a Runner that is neither enrolled
    /// nor holds the key, which has no scale sets.
    fn client_of(&self, installation: i64, repo: &str, page: &str) -> Option<ScaleSetClient> {
        let make = || match (&self.held_key, &self.console) {
            (Some(key), _) => Some(ScaleSetClient::with_key(
                self.app.clone(),
                key.tokens.clone(),
                &self.config.machine,
                installation,
                repo,
                page,
                self.config.poll_timeout,
            )),
            (None, Some(console)) => Some(ScaleSetClient::new(
                self.app.clone(),
                console.client.clone(),
                &self.config.machine,
                installation,
                repo,
                page,
                self.config.poll_timeout,
            )),
            (None, None) => None,
        };
        let mut clients = self.clients.lock().expect("clients");
        if let Some(client) = clients.get(repo) {
            return Some(client.clone());
        }
        let client = make()?;
        clients.insert(repo.to_string(), client.clone());
        Some(client)
    }
}

impl<H: Host + Send + 'static, V: Vms + 'static> Service<H, V> {
    /// Another handle on this service, for a task of its own.
    fn handle(&self) -> Service<H, V> {
        Service {
            shared: self.shared.clone(),
        }
    }

    /// A service that does nothing until its rounds are called.
    pub fn new(parts: ServiceParts<H, V>) -> Service<H, V> {
        // Only an enrolled Runner keeps the console's pause: one that left the console takes its own way.
        let paused = parts.console.is_some() && kept_pause(parts.pause.as_deref());
        let holds = parts.holds.as_deref().map(local::read).unwrap_or_default();
        if !holds.is_empty() {
            log_holds(&holds);
        }
        // Before any listener opens: a host the console paused, or held on the machine, stays closed.
        parts.machines.pause(paused || !holds.is_empty());
        let app_key_said = parts.config.app_key_said.clone();
        let kept = Kept::open(parts.github_cache, parts.app.api());
        Service {
            shared: Arc::new(Shared {
                app: parts.app,
                machines: parts.machines,
                roster: parts.roster,
                clock: parts.clock,
                nudge: parts.nudge,
                console: parts.console,
                config: parts.config,
                extras: parts.extras,
                serving: Mutex::new(BTreeMap::new()),
                open: Mutex::new(BTreeMap::new()),
                sessions: parts.sessions.map_or_else(SessionBook::none, SessionBook::in_dir),
                clients: Mutex::new(BTreeMap::new()),
                discovery_error: Mutex::new(None),
                not_serving: Mutex::new(None),
                main: Mutex::new(None),
                cache_repos: Mutex::new(BTreeMap::new()),
                queued: Mutex::new(Queued::default()),
                queue_cursor: AtomicUsize::new(0),
                queue_looks: Mutex::new(QueueLooks::default()),
                limits: Mutex::new(Limits::default()),
                kept,
                strangers: Mutex::new(Strangers::default()),
                github_offset: Mutex::new(None),
                kept_said: Mutex::new(None),
                refused: Mutex::new(BTreeMap::new()),
                sweeping: AsyncMutex::new(()),
                console_paused: Mutex::new(paused),
                local_holds: Mutex::new(holds),
                holds_dir: parts.holds,
                status_file: parts.status,
                status_written: Mutex::new(None),
                told: Mutex::new((0, false)),
                unanswered: AtomicUsize::new(0),
                stall: Mutex::new(None),
                held: Mutex::new(Held::default()),
                central: Mutex::default(),
                polling: AsyncMutex::default(),
                updates: parts.updates,
                update: Mutex::new(Updating::default()),
                settings: parts.settings,
                applying: Mutex::new(Applying::default()),
                restart: AtomicBool::new(false),
                restarting: Notify::new(),
                ending: AtomicBool::new(false),
                looked: AtomicBool::new(false),
                test_run: Mutex::new(None),
                docker_refused: AtomicBool::new(false),
                macos: Mutex::new(VolumeLook::default()),
                job_disks: Mutex::new(VolumeLook::default()),
                key_kept: Mutex::new(match &parts.held_key {
                    Some(_) => Some(KEY_NOT_ASKED.to_string()),
                    None => app_key_said.map(|said| cut(said, KEY_KEPT_MAX)),
                }),
                held_key: parts.held_key,
                probes: Probes::default(),
                reporting: AsyncMutex::new(()),
                rediscover: Notify::new(),
                results: Mutex::new(kept_results(parts.results.as_deref())),
                results_file: parts.results,
                pause_file: parts.pause,
                log_file: parts.log,
            }),
        }
    }

    /// Says what came of a command that is not one of a report's answer: an update the Runner that starts finishes.
    /// Kept until the console has it.
    pub fn said(&self, id: &str, ok: bool, message: &str) {
        // The result is in before the command is no longer under way, as [`Service::answered`] reads them.
        let mut update = self.shared.update.lock().expect("update");
        self.push_result(id.to_string(), ok, message.to_string());
        if update.command.as_deref() == Some(id) {
            update.command = None;
        }
    }

    /// Takes on an update a Runner before installed, which this one finishes: its command is not done again
    /// meanwhile.
    pub fn take_up(&self, pending: &Pending) {
        self.shared.update.lock().expect("update").command = Some(pending.id.clone());
    }

    /// Whether an update is under way: it starts the Runner again itself.
    fn update_under_way(&self) -> bool {
        self.shared.update.lock().expect("update").command.is_some()
    }

    /// Whether the Runner is to end so that the service manager starts it again.
    pub fn restart_requested(&self) -> bool {
        self.shared.restart.load(Ordering::SeqCst)
    }

    /// Ends [`Service::run`] so that the service manager starts the Runner again.
    fn restart(&self) {
        self.shared.restart.store(true, Ordering::SeqCst);
        self.shared.restarting.notify_one();
    }

    fn push_result(&self, id: String, ok: bool, message: String) {
        self.push_result_with(id, ok, message, None);
    }

    /// [`Service::push_result`] with the lines of a `log-tail`, which are not logged: a log that held its own tail
    /// would grow by it with every command.
    fn push_result_with(&self, id: String, ok: bool, message: String, log: Option<String>) {
        let shared = &self.shared;
        tracing::info!(%id, ok, %message, "a result for the console");
        let mut results = shared.results.lock().expect("results");
        // One command, one result: a Runner that starts again may come to say it once more.
        if results.iter().any(|result| result.id == id) {
            return;
        }
        // Never dropped: the console would send the command again, and it would be done again. Only the results that
        // come later by themselves (an update's, a test run's that waited for room) come while a report's worth
        // wait (see `answered`).
        results.push(CommandResult {
            id,
            ok,
            message: cut(message, STATUS_TEXT_MAX),
            at: iso(secs(shared.clock.now())),
            log,
        });
        self.keep(&results);
    }

    /// Whether a hold set on the machine holds the host.
    fn held(&self) -> bool {
        !self.shared.local_holds.lock().expect("holds").is_empty()
    }

    /// Takes new jobs or not: not while the console paused the host or a hold on the machine holds it.
    fn apply_pause(&self) {
        let shared = &self.shared;
        let paused = *shared.console_paused.lock().expect("paused") || self.held();
        shared.machines.pause(paused);
    }

    /// Reads the holds set on the machine, takes new jobs or not by them, and then writes the status the commands
    /// on the machine read: a status that names a hold is written only once the host takes no new job for it.
    /// Gives back the snapshot of the machines it wrote, taken after the pause, for the tick's other looks.
    pub fn look_at_holds(&self) -> Snapshot {
        let shared = &self.shared;
        if let Some(dir) = &shared.holds_dir {
            let now = local::read(dir);
            let mut holds = shared.local_holds.lock().expect("holds");
            if *holds != now {
                if now.is_empty() {
                    tracing::info!("every hold on the machine is lifted");
                } else {
                    log_holds(&now);
                }
                *holds = now;
                drop(holds);
                self.apply_pause();
            }
        }
        let snapshot = self.shared.machines.snapshot();
        self.write_status(&snapshot);
        snapshot
    }

    /// Writes [`LocalStatus`] when it changed, or [`local::STATUS_EVERY`] after it was last written.
    fn write_status(&self, snapshot: &Snapshot) {
        let shared = &self.shared;
        let Some(path) = &shared.status_file else {
            return;
        };
        let holds = shared.local_holds.lock().expect("holds").clone();
        let console_paused = *shared.console_paused.lock().expect("paused");
        let (open, reason) = openness(&holds, snapshot);
        let mut status = LocalStatus {
            at: String::new(),
            pid: std::process::id(),
            version: shared.config.version.clone(),
            open,
            reason,
            console_paused,
            holds,
            machines: snapshot
                .machines
                .iter()
                .map(|machine| StatusMachine {
                    runner: machine.runner.clone(),
                    size: machine.size.map(|size| size.label().to_string()),
                    state: machine.state.to_string(),
                    started: iso(machine.started),
                })
                .collect(),
            coming: shared.machines.coming(),
            github: shared.kept_said.lock().expect("kept said").clone(),
            sizes: snapshot
                .every_room()
                .filter(|room| self.says_room_of(room.size))
                .map(|room| StatusSize {
                    size: room.size.label().to_string(),
                    free: room.free,
                    why: room.why.map(str::to_string),
                })
                .collect(),
            kept_for_deploys: snapshot
                .budget
                .kept
                .iter()
                .map(|kept| StatusKept {
                    size: kept.size.label().to_string(),
                    kept: kept.count,
                    free: kept.free,
                })
                .collect(),
            line: snapshot
                .line
                .iter()
                .map(|job| StatusWaiting {
                    size: job.size.label().to_string(),
                    since: local::moment(job.since),
                    lacks: job.lacks.map(str::to_string),
                    holds: job.holds,
                })
                .collect(),
        };
        let mut written = shared.status_written.lock().expect("status");
        let due = written
            .as_ref()
            .is_none_or(|(last, at)| *last != status || at.elapsed() >= local::STATUS_EVERY);
        if !due {
            return;
        }
        let at = status.clone();
        status.at = local::moment(shared.clock.now());
        match local::write_status(path, &status) {
            Ok(()) => *written = Some((at, Instant::now())),
            Err(error) => {
                tracing::warn!(%error, "the status for the commands on the machine could not be written")
            }
        }
    }

    /// Writes the console's word on the pause to its file, when there is one. A write that fails is logged: a Runner
    /// that starts again then takes jobs until the console's first answer.
    fn keep_pause(&self, paused: bool) {
        let Some(path) = &self.shared.pause_file else {
            return;
        };
        let word: &[u8] = if paused { b"paused" } else { b"taking" };
        if let Err(error) = cf_secret::replace_private(path, word) {
            tracing::warn!(%error, "the pause could not be kept; a Runner that starts again takes jobs until the console answers");
        }
    }

    /// Writes the results that wait for the console to their file, when there is one.
    fn keep(&self, results: &[CommandResult]) {
        let Some(path) = &self.shared.results_file else {
            return;
        };
        let written = serde_json::to_vec(results)
            .map_err(|error| error.to_string())
            .and_then(|bytes| cf_secret::replace_private(path, &bytes).map_err(|error| error.to_string()));
        if let Err(error) = written {
            tracing::warn!(%error, "the results for the console could not be kept; a Runner that starts again does not say them");
        }
    }

    /// When the queue was last read, by the service's clock: what a test measures the reads' spacing with.
    #[doc(hidden)]
    pub fn queue_read_at(&self) -> Option<SystemTime> {
        self.shared.queue_looks.lock().expect("queue looks").last_read()
    }

    /// The scale sets that are served, by name.
    pub fn sets(&self) -> Vec<SetState> {
        let serving = self.shared.serving.lock().expect("serving");
        serving
            .values()
            .map(|s| s.state.lock().expect("set").clone())
            .collect()
    }

    /// Ends the listeners as a process that dies does: no session is closed, nothing is given back at GitHub.
    #[doc(hidden)]
    pub fn kill(&self) {
        for (_, serving) in std::mem::take(&mut *self.shared.serving.lock().expect("serving")) {
            serving.task.abort();
        }
    }

    /// What kept the last look at GitHub from being whole, when something did.
    pub fn discovery_error(&self) -> Option<String> {
        self.shared.discovery_error.lock().expect("discovery").clone()
    }

    /// When the next look at GitHub comes before its turn: once the soonest rate limit GitHub refused a read for
    /// resets ([`crate::retry_at`]). None while no limit holds a call back.
    pub fn next_retry(&self) -> Option<SystemTime> {
        self.shared.limits.lock().expect("limits").next()
    }

    /// The rate limit that holds the calls of `of` (an installation, or `None` for the App's list of them) back now.
    fn limit_of(&self, of: Option<i64>) -> Option<Limit> {
        let now = self.shared.clock.now();
        self.shared
            .limits
            .lock()
            .expect("limits")
            .holding(of, now)
            .cloned()
    }

    /// Holds the calls of `of` back until GitHub's rate limit resets, when `error` is one.
    fn note_limit(&self, of: Option<i64>, error: &cf_ghapp::Error) {
        let shared = &self.shared;
        let now = shared.clock.now();
        let unit = (shared.config.jitter)();
        let noted =
            shared
                .limits
                .lock()
                .expect("limits")
                .note(of, error, now, shared.config.discover_every, unit);
        // Said once for each limit, not for every read that met it, and again when it moved later.
        if let Some(until) = noted {
            tracing::warn!(installation = ?of, until = %iso(secs(until)), %error, "GitHub's rate limit: no call until it resets");
        }
    }

    /// Reads the repositories the App serves, their workflows and their variables, and serves one scale set per
    /// repository and set of labels whose size this Mac can run. A repository that could not be read keeps the
    /// scale sets it has; a scale set no workflow asks for any more is closed and, once no Actions runner of it
    /// is left, deleted.
    pub async fn discover(&self) {
        self.select_queue().await;
        self.look(true).await;
        self.ask_for_the_key().await;
    }

    /// Why the host keeps the Runners App's key, while it holds one.
    pub fn key_kept(&self) -> Option<String> {
        self.shared.key_kept.lock().expect("key kept").clone()
    }

    /// On a host that still holds the Runners App's key: asks the console's scale set calls for this host's scale
    /// sets of each repository it serves in turn, until they answered about one; then takes the key out and starts
    /// again, through the console. Otherwise the key stays and serves, and the report says why the last one asked
    /// was not answered: one repository the console refuses keeps no key. A console that cannot be reached, is busy
    /// or has no such calls would answer the same about every repository, and is asked about one.
    async fn ask_for_the_key(&self) {
        let shared = &self.shared;
        let Some(key) = &shared.held_key else {
            return;
        };
        let keep = |why: String| {
            let why = cut(why, KEY_KEPT_MAX);
            let mut kept = shared.key_kept.lock().expect("key kept");
            if kept.as_deref() != Some(why.as_str()) {
                tracing::warn!(file = %key.file.display(), %why, "the GitHub App's key stays on this host and serves");
            }
            *kept = Some(why);
        };
        let Some(console) = &shared.console else {
            return keep("this Runner is not enrolled with a console".into());
        };
        let repos: Vec<String> = shared
            .main
            .lock()
            .expect("main")
            .as_ref()
            .map(|read| {
                read.repos
                    .iter()
                    .map(|(repo, _)| repo.full_name.clone())
                    .collect()
            })
            .unwrap_or_default();
        let mut not_answered = None;
        let mut answered = None;
        for repo in repos {
            match console.client.scaleset_list(&repo).await {
                Ok(_) => {
                    answered = Some(repo);
                    break;
                }
                Err(error) => {
                    let of_this_repo = matches!(
                        &error,
                        cf_console_client::Error::Refused { status, code, .. } if !(*status == 404 && code.is_none())
                    );
                    not_answered = Some(error);
                    if !of_this_repo {
                        break;
                    }
                }
            }
        }
        let Some(repo) = answered else {
            return keep(match not_answered {
                Some(error) => format!(
                    "the console's scale set calls did not answer: {}",
                    why_not(&error)
                ),
                None => "no repository is served yet to ask the console's scale set calls about".into(),
            });
        };
        let take_out = key.take_out.clone();
        match tokio::task::spawn_blocking(move || take_out()).await {
            Ok(Ok(done)) => {
                tracing::warn!(%repo, %done, "the console's scale set calls answered: the GitHub App's key is taken out, and the Runner starts again through the console");
                *shared.key_kept.lock().expect("key kept") = None;
                self.restart();
            }
            Ok(Err(why)) => keep(format!(
                "the console's scale set calls answer, and the key could not be taken out: {why}"
            )),
            Err(error) => keep(format!("the key's take-out stopped: {error}")),
        }
    }

    /// Reads the jobs GitHub has queued and serves the label sets of those no workflow on a default branch names,
    /// as [`Service::discover`] does, on the repositories and workflows the last discovery read. Only a change of
    /// those sets reaches GitHub: one more to serve, one that expired. While the host could act on nothing it found
    /// ([`Service::could_act`]) the queue is not read, and the sets served stay as they are.
    pub async fn look_at_queue(&self) {
        self.poll_console().await;
        if !self.through_console() {
            self.look_at_queue_as(self.could_act()).await;
        }
    }

    /// [`Service::look_at_queue`], with [`Service::could_act`] as it was found.
    async fn look_at_queue_as(&self, could_act: bool) {
        if self.shared.config.policy.trusted.is_some() {
            return;
        }
        let Some(read) = self.shared.main.lock().expect("main").clone() else {
            return;
        };
        if !self.reads_queue(could_act) {
            // No held job is named, and no scale set counts as having none queued: nobody knows.
            self.held_jobs(&QueuedNow::default()).await;
            return;
        }
        let before: BTreeMap<String, String> = self
            .shared
            .queued
            .lock()
            .expect("queued")
            .sets()
            .iter()
            .map(|(name, q)| (name.clone(), q.repo.clone()))
            .collect();
        let (queued, queue_problems, now_queued) = self.queued_wanted(&read, true).await;
        let mut problems = read.problems.clone();
        problems.extend(queue_problems);
        // Only the repositories whose sets changed need their scale sets listed.
        let mut changed: BTreeSet<String> = before
            .iter()
            .filter(|(name, _)| !queued.contains_key(*name))
            .map(|(_, repo)| repo.clone())
            .collect();
        changed.extend(
            queued
                .iter()
                .filter(|(name, _)| !before.contains_key(*name))
                .map(|(_, want)| want.repo.clone()),
        );
        if changed.is_empty() {
            self.say(problems, read.repos.len(), false);
        } else {
            let mut wanted = read.wanted.clone();
            wanted.extend(queued);
            self.apply(wanted, &read.unread, Some(&changed), problems, read.repos.len())
                .await;
        }
        self.held_jobs(&now_queued).await;
    }

    /// [`Service::look_at_queue`] when its turn came ([`QueueLooks::due`]): every [`ServiceConfig::queue_every`] while
    /// the host could act on what it finds, at once when it can again unless a read came less than that before, and
    /// every as long while it cannot. The service asks every [`ServiceConfig::tick_every`].
    pub async fn look_at_queue_if_due(&self) {
        self.retire_unused_queue();
        self.poll_console().await;
        if self.through_console() {
            return;
        }
        let shared = &self.shared;
        if shared.config.policy.trusted.is_some() {
            return;
        }
        let now = shared.clock.now();
        let could_act = self.could_act();
        let kept_only = !could_act && self.room_kept_alone();
        let due = {
            let looks = shared.queue_looks.lock().expect("queue looks");
            if kept_only {
                looks.due_for_kept(now)
            } else {
                looks.due(now, could_act, shared.config.queue_every)
            }
        };
        if due {
            self.look_at_queue_as(could_act || kept_only).await;
        }
    }

    /// Whether the host's only room is a machine kept for deploys, which a deploy set's polls offer: the queue is
    /// then read once in [`held::KEPT_ROOM_EVERY`], not every minute.
    fn room_kept_alone(&self) -> bool {
        let shared = &self.shared;
        shared.machines.room_now() == Some(false)
            && shared.serving.lock().expect("serving").values().any(|serving| {
                let state = serving.state.lock().expect("set");
                state.room_since.is_some() && state.size.is_deploy()
            })
    }

    /// Whether the host could act on what a read of the queue finds: it takes jobs (no pause, no hold closes it) and
    /// one more machine of some size fits, or a scale set's polls offer GitHub room (one whose jobs go first offers
    /// its own beyond the counts). A held job then gets an Actions runner of its own, and the label set of a queued
    /// job a scale set whose polls GitHub hands it to. A host that is paused, closed or full could do neither. One
    /// with an Actions runner of its own that waits for a job reads too, whatever its room: a read that finds no job
    /// it could take retires it ([`Service::retire_own`]) and gives its slot back, which waiting out
    /// [`held::OWN_WAIT`] would hold for minutes.
    fn could_act(&self) -> bool {
        let shared = &self.shared;
        let has_room = match shared.machines.room_now() {
            None => false,
            Some(true) => true,
            Some(false) => shared.serving.lock().expect("serving").values().any(|serving| {
                // A deploy set whose room is a kept machine alone reads less often ([`Service::room_kept_alone`]): a
                // deploy goes to its polls without a read, and no other job could start beside it.
                let state = serving.state.lock().expect("set");
                state.room_since.is_some() && !state.size.is_deploy()
            }),
        };
        has_room || {
            let repos: BTreeSet<String> = shared
                .serving
                .lock()
                .expect("serving")
                .values()
                .map(|serving| serving.state.lock().expect("set").repo.clone())
                .collect();
            repos
                .iter()
                .any(|repo| shared.roster.runners(repo, held::OWN).iter().any(Runner::waits))
        }
    }

    /// Whether this look reads the queue: `could_act`, as [`Service::could_act`] found it once for the look, kept for
    /// [`QueueLooks::due`] and logged when it changes.
    fn reads_queue(&self, could_act: bool) -> bool {
        let shared = &self.shared;
        let now = shared.clock.now();
        let mut looks = shared.queue_looks.lock().expect("queue looks");
        if could_act {
            if looks.read(now) {
                tracing::info!("the host could take a job GitHub holds back: its queue is read again");
            }
        } else if looks.left_out(now) {
            tracing::info!(
                "the host takes no job or has no room: GitHub's queue is not read until it could take one"
            );
        }
        could_act
    }

    /// Refresh cache access before waiting on any scale set. A failed look can keep listeners and queue
    /// entries alive, but cannot keep their previous permissions or grant them to new listeners.
    fn refresh_cache_repos(&self, read: Option<&Read>) {
        let mut confirmed = BTreeMap::new();
        if let Some(read) = read {
            for (repo, _) in &read.repos {
                if !read.unread.contains(&repo.full_name)
                    && let Some(cache) = CacheRepo::of(repo)
                {
                    confirmed.insert(repo.full_name.clone(), cache);
                }
            }
        }
        let serving = self.shared.serving.lock().expect("serving");
        for set in serving.values() {
            let state = set.state.lock().expect("set");
            state.cache.set(confirmed.get(&state.repo).cloned());
        }
        *self.shared.cache_repos.lock().expect("cache repos") = confirmed;
    }

    /// One look at GitHub. `wants`: whether this Mac still wants scale sets; when not, every one of its own goes.
    /// Says which scale sets of this Mac it could not delete.
    async fn look(&self, wants: bool) -> Vec<String> {
        let shared = &self.shared;
        let central = wants && self.through_console();
        let read = match self.read(wants, central).await {
            Ok(read) => read,
            Err(error) => {
                // Keep the listeners, but no cache access until GitHub confirms the repositories again.
                if central {
                    *shared.main.lock().expect("main") = None;
                }
                self.refresh_cache_repos(None);
                tracing::warn!(%error, "the App's installations could not be read");
                *shared.discovery_error.lock().expect("discovery") =
                    self.with_job_disks_refused(&[format!("GitHub: {error}")]);
                shared.looked.store(true, Ordering::SeqCst);
                return vec!["GitHub could not be asked for this host's scale sets".into()];
            }
        };
        self.refresh_cache_repos(wants.then_some(&read));
        if central {
            let problems = self.say(read.problems.clone(), read.repos.len(), true);
            *shared.main.lock().expect("main") = Some(Arc::new(read));
            return problems;
        }
        let mut wanted = read.wanted.clone();
        if wants {
            wanted.extend(self.standing(&read).await);
        }
        let mut problems = read.problems.clone();
        let now_queued = if wants && shared.config.policy.trusted.is_none() {
            // Read only while the host could act on it; the sets of queued jobs served stay as they are otherwise.
            let fresh = self.reads_queue(self.could_act());
            let (queued, queue_problems, queued_now) = self.queued_wanted(&read, fresh).await;
            wanted.extend(queued);
            problems.extend(queue_problems);
            queued_now
        } else {
            shared.queued.lock().expect("queued").clear();
            QueuedNow::default()
        };
        let read = Arc::new(read);
        *shared.main.lock().expect("main") = wants.then(|| read.clone());
        let kept = self
            .apply(wanted, &read.unread, None, problems, read.repos.len())
            .await;
        self.held_jobs(&now_queued).await;
        kept
    }

    /// What a host stands on for the repositories a rate limit kept this look from reading, which no look of this
    /// run has read and it serves nothing of, a Runner that started again or a host made again under its name while
    /// GitHub's rate limit is used up: its scale sets GitHub still has, with the names this host gives and sizes it
    /// runs now. They are served until a look reads the repository, which closes and deletes those its workflows no
    /// longer ask for. A repository a look of this run read keeps what that look decided, and costs no call here.
    /// It needs the list of the installation's repositories: one refused at the start of a run has none to stand on.
    async fn standing(&self, read: &Read) -> BTreeMap<String, Wanted> {
        let shared = &self.shared;
        let machine = &shared.config.machine;
        let mut standing = BTreeMap::new();
        if read.unread.is_empty() || shared.config.policy.trusted.is_some() {
            return standing;
        }
        let read_before: BTreeSet<String> = shared
            .main
            .lock()
            .expect("main")
            .as_ref()
            .map(|last| {
                last.repos
                    .iter()
                    .map(|(repo, _)| repo.full_name.clone())
                    .filter(|name| !last.unread.contains(name))
                    .collect()
            })
            .unwrap_or_default();
        let serves: BTreeSet<String> = shared
            .serving
            .lock()
            .expect("serving")
            .values()
            .map(|s| s.state.lock().expect("set").repo.clone())
            .collect();
        let settings = shared.machines.settings();
        for (repo, installation) in &read.repos {
            let name = &repo.full_name;
            if !read.unread.contains(name)
                || serves.contains(name)
                || read_before.contains(name)
                || self.limit_of(Some(*installation)).is_none()
            {
                continue;
            }
            let Some(client) = shared.clients.lock().expect("clients").get(name).cloned() else {
                continue;
            };
            let sets = match client.list_scale_sets().await {
                Ok(sets) => sets,
                Err(error) => {
                    tracing::info!(repo = %name, %error, "the scale sets this host had could not be listed");
                    continue;
                }
            };
            for set in sets {
                let labels = LabelSet::new(set.label_names());
                if set.name != scale_set_name(machine, name, &labels) {
                    continue;
                }
                let Ok(size) = self.size_here(repo, &labels, &settings) else {
                    continue;
                };
                tracing::info!(repo = %name, set = %set.name, "a scale set this host had is served while its repository cannot be read");
                standing.insert(
                    set.name,
                    Wanted {
                        repo: name.clone(),
                        client: client.clone(),
                        labels: labels.labels().to_vec(),
                        size,
                        capped: Capped::of(&labels),
                    },
                );
            }
        }
        standing
    }

    /// Serves the scale sets `wanted` and closes, and once no Actions runner of it is left deletes, every other of
    /// this Mac at GitHub, but for those of a repository that could not be read. Says which it could not delete.
    async fn apply(
        &self,
        wanted: BTreeMap<String, Wanted>,
        unread: &BTreeSet<String>,
        only: Option<&BTreeSet<String>>,
        problems: Vec<String>,
        served: usize,
    ) -> Vec<String> {
        let shared = &self.shared;
        let machine = &shared.config.machine;

        // Listeners first, so a set one made at GitHub before it stopped is listed below and deleted with the rest. One
        // whose size changed is served anew: a merge set of a repository made public goes before nobody any more.
        let unwanted: Vec<String> = shared
            .serving
            .lock()
            .expect("serving")
            .iter()
            .filter(|(name, serving)| {
                let state = serving.state.lock().expect("set");
                wanted.get(*name).is_none_or(|want| want.size != state.size)
                    && !unread.contains(&state.repo)
                    && only.is_none_or(|only| only.contains(&state.repo))
            })
            .map(|(name, _)| name.clone())
            .collect();
        for name in unwanted {
            self.close(&name).await;
        }

        // Scale sets of this Mac that nothing asks for any more, from this run of the Runner or one before.
        let clients: Vec<(String, ScaleSetClient)> = shared
            .clients
            .lock()
            .expect("clients")
            .iter()
            .map(|(repo, client)| (repo.clone(), client.clone()))
            .collect();
        let prefix = format!("{machine}--");
        let mut kept: Vec<String> = Vec::new();
        for (repo, client) in clients {
            if unread.contains(&repo) || only.is_some_and(|only| !only.contains(&repo)) {
                continue;
            }
            let sets = match client.list_scale_sets().await {
                Ok(sets) => sets,
                Err(error) => {
                    kept.push(format!("{repo}: its scale sets could not be listed ({error})"));
                    continue;
                }
            };
            for set in sets {
                if !set.name.starts_with(&prefix) || wanted.contains_key(&set.name) {
                    continue;
                }
                if shared.roster.active(&repo, set.id) == 0 {
                    match client.delete_scale_set(set.id).await {
                        Ok(_) => {
                            tracing::info!(%repo, set = %set.name, "a scale set nothing asks for was deleted")
                        }
                        Err(error) => {
                            tracing::debug!(%repo, set = %set.name, %error, "a scale set could not be deleted yet");
                            kept.push(format!("{repo}: scale set {} ({error})", set.name));
                        }
                    }
                } else {
                    kept.push(format!(
                        "{repo}: scale set {} still has Actions runners",
                        set.name
                    ));
                }
            }
        }
        for (name, want) in wanted {
            let mut serving = shared.serving.lock().expect("serving");
            if serving.contains_key(&name) {
                continue;
            }
            let state = Arc::new(Mutex::new(SetState {
                repo: want.repo.clone(),
                name: name.clone(),
                id: 0,
                labels: want.labels.clone(),
                size: want.size,
                capped: want.capped,
                cache: CacheTerms::new(
                    shared
                        .cache_repos
                        .lock()
                        .expect("cache repos")
                        .get(&want.repo)
                        .cloned(),
                ),
                error: None,
                error_at: None,
                statistics: None,
                never: None,
                room_since: None,
            }));
            let (stop, stopped) = cf_scaleset::shutdown();
            let task = tokio::spawn(serve(shared.clone(), want.client.clone(), state.clone(), stopped));
            serving.insert(name, Serving { stop, task, state });
        }
        kept.extend(self.say(problems, served, true));
        kept
    }

    /// What the console's page says a look found wrong: `problems`, and why Linux sets are not served while the job
    /// disks' folder is not ready, which is no problem the caller waits on. None when nothing is wrong.
    fn with_job_disks_refused(&self, problems: &[String]) -> Option<String> {
        let refused = self
            .job_disks_refused()
            .map(|why| format!("{JOB_DISKS_NOT_READY}: {why}"));
        let said: Vec<String> = problems.iter().cloned().chain(refused).collect();
        (!said.is_empty()).then(|| said.join("; "))
    }

    /// Keeps what a look found wrong for the console, and logs it: `always`, or when it is news.
    fn say(&self, problems: Vec<String>, served: usize, always: bool) -> Vec<String> {
        let shared = &self.shared;
        shared.looked.store(true, Ordering::SeqCst);
        *shared.not_serving.lock().expect("not serving") = (served == 0 && problems.is_empty())
            .then(|| "the App is installed on no repository this host serves".to_string());
        let said = self.with_job_disks_refused(&problems);
        let before = std::mem::replace(
            &mut *shared.discovery_error.lock().expect("discovery"),
            said.clone(),
        );
        if always || before != said {
            for problem in &problems {
                tracing::warn!(%problem, "discovery");
            }
        }
        problems
    }

    /// The scale sets of queued jobs to serve beside main's, from a new look at the queue (`fresh`) and those seen
    /// before, and what went wrong or was left out. Without a new look none expires (none was seen again), but those
    /// of a repository no longer served or that main names go.
    async fn queued_wanted(
        &self,
        read: &Read,
        fresh: bool,
    ) -> (BTreeMap<String, Wanted>, Vec<String>, QueuedNow) {
        let shared = &self.shared;
        let QueueRead {
            seen,
            queued: now_queued,
            unread,
            mut problems,
        } = if fresh {
            self.read_queue(read).await
        } else {
            QueueRead::default()
        };
        let unread: BTreeSet<String> = read.unread.iter().cloned().chain(unread).collect();
        let served: BTreeSet<String> = read
            .repos
            .iter()
            .map(|(repo, _)| repo.full_name.clone())
            .collect();
        let main: BTreeSet<String> = read.wanted.keys().cloned().collect();
        let (per_repo, per_host) = shared.config.queued_bounds;
        let bounds = Bounds {
            keep: shared.config.queued_keep,
            per_repo,
            per_host,
        };
        let look = Look {
            now: shared.clock.now(),
            served: &served,
            unread: &unread,
            main: &main,
        };
        let settings = shared.machines.settings();
        let mut queued = shared.queued.lock().expect("queued");
        for (name, set) in seen {
            queued.seen(name, set);
        }
        // What the settings or the policy stopped serving since a set was seen goes now, as main's would.
        queued.retain(
            |q| match read.repos.iter().find(|(repo, _)| repo.full_name == q.repo) {
                Some((repo, _)) => self.size_here(repo, &q.set, &settings) == Ok(q.size),
                None => true,
            },
        );
        // Without a new look none expires, but a set of a repository the App no longer serves, or one main names
        // now, goes as it would.
        let bounds = if fresh {
            bounds
        } else {
            Bounds {
                keep: Duration::MAX,
                ..bounds
            }
        };
        problems.extend(queued.select(&look, bounds));
        let clients = shared.clients.lock().expect("clients");
        let wanted = queued
            .sets()
            .iter()
            .filter_map(|(name, q)| {
                let want = Wanted {
                    repo: q.repo.clone(),
                    client: clients.get(&q.repo)?.clone(),
                    labels: q.set.labels().to_vec(),
                    size: q.size,
                    capped: Capped::of(&q.set),
                };
                Some((name.clone(), want))
            })
            .collect();
        (wanted, problems, now_queued)
    }

    /// Reads the jobs GitHub has queued or runs in the repositories `read` served and read, for the label sets this
    /// host would serve that main does not name. It only reads, [`QUEUE_READS`] repositories at once. The whole
    /// look takes at most [`ServiceConfig::queue_budget`]: a repository not read by then counts as not read, and
    /// the next look starts with it.
    async fn read_queue(&self, read: &Read) -> QueueRead {
        let shared = &self.shared;
        let machine = &shared.config.machine;
        let settings = shared.machines.settings();
        let now = shared.clock.now();
        let deadline = tokio::time::Instant::now() + shared.config.queue_budget;
        let repos: Vec<&(Repo, i64)> = read
            .repos
            .iter()
            .filter(|(repo, _)| !read.unread.contains(&repo.full_name))
            .collect();
        let first = shared.queue_cursor.load(Ordering::Relaxed) % repos.len().max(1);
        let order: Vec<usize> = (0..repos.len()).map(|k| (first + k) % repos.len()).collect();
        let mut answers: Vec<Option<Result<cf_ghapp::Waiting, cf_ghapp::Error>>> =
            repos.iter().map(|_| None).collect();
        let mut next = order.iter().copied();
        let mut reads = tokio::task::JoinSet::new();
        let mut held: BTreeMap<usize, Limit> = BTreeMap::new();
        loop {
            while reads.len() < QUEUE_READS
                && let Some(i) = next.next()
            {
                let (app, installation, name) =
                    (shared.app.clone(), repos[i].1, repos[i].0.full_name.clone());
                if let Some(limit) = self.limit_of(Some(installation)) {
                    // Not asked until GitHub's rate limit resets.
                    held.insert(i, limit);
                    continue;
                }
                reads.spawn(async move { (i, app.waiting_jobs(installation, &name).await) });
            }
            match tokio::time::timeout_at(deadline, reads.join_next()).await {
                Ok(Some(Ok((i, answer)))) => {
                    if let Err(error) = &answer {
                        self.note_limit(Some(repos[i].1), error);
                    }
                    answers[i] = Some(answer);
                }
                // A read that panicked counts as one not made in time.
                Ok(Some(Err(error))) => tracing::error!(%error, "a read of a queue failed"),
                Ok(None) | Err(_) => break,
            }
        }
        // Out of time: the reads still going end here.
        drop(reads);
        // What a repository no longer served last read as is not needed again.
        shared
            .app
            .forget_repos(|name| read.repos.iter().any(|(repo, _)| repo.full_name == name));
        if let Some(&i) = order
            .iter()
            .find(|&&i| answers[i].is_none() && !held.contains_key(&i))
        {
            shared.queue_cursor.store(i, Ordering::Relaxed);
        }
        let mut queue = QueueRead::default();
        let mut late: Vec<String> = Vec::new();
        for (i, ((repo, _), answer)) in repos.into_iter().zip(answers).enumerate() {
            let name = &repo.full_name;
            if let Some(limit) = held.get(&i) {
                queue
                    .problems
                    .push(held_back(&format!("{name}: its queued jobs"), limit));
                queue.unread.insert(name.clone());
                continue;
            }
            let waiting = match answer {
                Some(Ok(waiting)) => waiting,
                Some(Err(cf_ghapp::Error::Status(refused))) if refused.is_refused_access() => {
                    queue.problems.push(format!(
                        "{name}: its queued jobs could not be read ({refused}); only the label sets of the \
                         workflows on its default branch are served (the App needs \"Actions: read\")"
                    ));
                    queue.unread.insert(name.clone());
                    continue;
                }
                Some(Err(error)) => {
                    queue
                        .problems
                        .push(format!("{name}: its queued jobs could not be read ({error})"));
                    queue.unread.insert(name.clone());
                    continue;
                }
                None => {
                    late.push(name.clone());
                    queue.unread.insert(name.clone());
                    continue;
                }
            };
            for why in &waiting.left_out {
                tracing::info!(repo = %name, %why, "a queued job's labels were not read");
            }
            queue.queued.read.insert(name.clone());
            for job in waiting.jobs {
                let set = job.set;
                let set_name = scale_set_name(machine, name, &set);
                // A fork's job too: it runs on main's sets. But it never puts a deploy or a merge set first: a deploy
                // holds the repository's deploy tokens, and no stranger's job may go before every other one.
                let fork_ahead = job.from_fork
                    && set.labels().iter().any(|label| {
                        cf_workflows::is_deploy_label(label) || cf_workflows::is_merge_label(label)
                    });
                if !job.queued.is_empty() && !fork_ahead {
                    let queued = queue
                        .queued
                        .jobs
                        .entry(set_name.clone())
                        .or_insert_with(|| QueuedJobs {
                            repo: name.clone(),
                            labels: set.labels().to_vec(),
                            jobs: Vec::new(),
                        });
                    queued.jobs.extend(job.queued);
                }
                // A public repository's pull request from a fork is a stranger's code: it runs on main's sets, if
                // its labels are theirs, but makes none of its own.
                if job.from_fork && !repo.private {
                    tracing::debug!(repo = %name, job = job.id, "a fork's queued job makes no set on a public repository");
                    continue;
                }
                if read.wanted.contains_key(&set_name) {
                    continue;
                }
                match self.size_here(repo, &set, &settings) {
                    Ok(size) => queue.seen.push((
                        set_name,
                        QueuedSet {
                            repo: name.clone(),
                            set,
                            size,
                            last_seen: now,
                            newest: (job.created, job.id),
                        },
                    )),
                    Err(Some(why @ (PUBLIC_DEPLOYS | PUBLIC_GATE))) => {
                        let line = format!("{name}: {why}");
                        if !queue.problems.contains(&line) {
                            queue.problems.push(line);
                        }
                    }
                    Err(why) => {
                        tracing::debug!(repo = %name, labels = %set.key(), why = why.unwrap_or("no size"), "a queued job's set is not served")
                    }
                }
            }
        }
        if !late.is_empty() {
            queue.problems.push(format!(
                "the queued jobs of {} were not read in time",
                late.join(", ")
            ));
        }
        for queued in queue.queued.jobs.values_mut() {
            queued.jobs.sort_unstable();
        }
        queue
    }

    /// Whether the reports list the room of `size`: a host that serves no deploy sets says nothing of them, and none
    /// says it of a merge size, whose room is its twin's. The console takes a size for the number of its label, which
    /// `cf-merge-4g` has none of, and would count it as a smaller one than any.
    fn says_room_of(&self, size: Size) -> bool {
        !size.is_merge() && (self.shared.config.policy.deploy_sets || !size.is_deploy())
    }

    /// The size of the machines this host serves a repository's label set with, or why it serves none: none when
    /// the set names no size, which needs no word.
    fn size_here(
        &self,
        repo: &Repo,
        set: &LabelSet,
        settings: &cf_budget::Settings,
    ) -> Result<Size, Option<&'static str>> {
        let policy = &self.shared.config.policy;
        if set.macos_gpu() {
            if set.docker() {
                // A macOS machine gets no Docker daemon: left to no host, as a set nobody serves.
                return Err(Some("a macOS machine gets no Docker"));
            }
            if self.macos_refused().is_some() {
                return Err(Some(MACOS_NOT_READY));
            }
        }
        if !set.macos_gpu() && self.job_disks_refused().is_some() {
            // Not offered to GitHub while the job disks' folder takes no disk: its volume gone, or a folder others
            // could change. The report's discovery error says why.
            return Err(Some(JOB_DISKS_NOT_READY));
        }
        if set.docker() && self.docker_refused().is_some() {
            // Not offered to GitHub while the host's own check says its machines start no Docker daemon.
            return Err(Some(crate::docker_check::REFUSAL));
        }
        if set.docker() && !policy.serves_docker(repo) {
            // Not offered to GitHub: the job waits for a Mac that gives this repository Docker. A Mac left out on
            // purpose is no problem of discovery.
            return Err(Some("Docker is only for the repositories in docker_repos"));
        }
        if let Some(why) = policy.labels_refusal(set) {
            // Pinned to hosts of another kind, or this host is kept for others: left to them, as a size this host
            // never runs.
            return Err(Some(why));
        }
        if !repo.private
            && set
                .labels()
                .iter()
                .any(|label| cf_workflows::is_deploy_label(label))
        {
            // A public repository's deploy set would take a fork's pull request too, ahead of every other job.
            return Err(Some(PUBLIC_DEPLOYS));
        }
        if !repo.private && set.labels().iter().any(|label| label == cf_workflows::GATE_LABEL) {
            // So would a set of the label every shared host has and starts first.
            return Err(Some(PUBLIC_GATE));
        }
        // `cf-docker` alone is a machine of the size `self-hosted` means.
        let size = Size::of_labels(set.labels().iter().map(String::as_str))
            .or_else(|| set.docker().then_some(Size::G4))
            .or_else(|| set.macos_gpu().then_some(Size::G8))
            .ok_or(None)?;
        // Not offered to GitHub at all: a job nobody here can run is left to the other Macs.
        settings.can_run(size).map_err(|refusal| Some(refusal.name()))?;
        // A public repository's merge job is one of its twin's size: a fork's pull request could name the label too, and
        // no stranger's job goes before every ordinary one.
        Ok(if repo.private { size } else { size.started() })
    }

    /// The repositories of a kept list as they may be served now, and the names of those whose sets close. Every one
    /// that was private when the list was read and that this host serves is asked of GitHub with no token, on no
    /// installation's rate limit, since more than whether it is served hangs on that (Docker is for private
    /// repositories alone). One public now is left out of this look, and its sets close: the host's rules judge it
    /// once a look reads its list again. One GitHub does not say of is left out of this look, and said; sets it has
    /// already keep running, as GitHub last said it was private.
    ///
    /// A list older than [`KEPT_FOR`](crate::github_cache::KEPT_FOR) (`stale`, which says why in words) confirms
    /// nothing by itself: every repository of it the host serves, public ones too, is served only while an answer of
    /// GitHub's from the last [`VISIBILITY_KEEP`] says what the list says, and one GitHub does not answer about has
    /// its sets closed. One not asked in this look for the bound alone keeps its sets while GitHub's last answer about
    /// it is at most [`VISIBILITY_KEEP`] and one look (`discover_every`) old.
    ///
    /// Each answer stands for [`VISIBILITY_KEEP`]; one look asks [`VISIBILITY_ASKS`] at most across its
    /// installations (`asked`), those with the oldest answer (or none) first, so the questions go round every
    /// repository over the looks. A failed question is held for the wait GitHub named, else
    /// [`VISIBILITY_FAILED_HOLD`]; once GitHub refused one for its limit, none is asked until that limit resets.
    async fn still_private(
        &self,
        repos: Vec<Repo>,
        stale: Option<&str>,
        asked: &mut usize,
        problems: &mut Vec<String>,
    ) -> (Vec<Repo>, Vec<String>) {
        let shared = &self.shared;
        let policy = &shared.config.policy;
        let now = shared.clock.now();
        // What is known of each repository asked about, and of those to ask, when GitHub last answered.
        let mut known: Vec<Option<Result<bool, String>>> = Vec::with_capacity(repos.len());
        let mut to_ask: Vec<(Option<SystemTime>, usize)> = Vec::new();
        let mut answered_at: Vec<Option<SystemTime>> = Vec::with_capacity(repos.len());
        {
            let strangers = shared.strangers.lock().expect("strangers");
            let held = strangers.until.filter(|until| *until > now);
            for (at, repo) in repos.iter().enumerate() {
                if !(policy.serves(repo) && (repo.private || stale.is_some())) {
                    known.push(Some(Ok(!repo.private)));
                    answered_at.push(None);
                    continue;
                }
                let answer = strangers.answers.get(&repo.full_name);
                answered_at.push(answer.map(|(_, at)| *at));
                let fresh = answer
                    .filter(|(_, at)| now.duration_since(*at).is_ok_and(|age| age < VISIBILITY_KEEP))
                    .map(|(public, _)| *public);
                let failed = strangers
                    .failed
                    .get(&repo.full_name)
                    .filter(|until| **until > now);
                known.push(match (fresh, held, failed) {
                    (Some(public), _, _) => Some(Ok(public)),
                    (None, Some(until), _) => Some(Err(format!(
                        "GitHub's limit for calls with no token holds until {}",
                        clock_time(secs(until))
                    ))),
                    (None, None, Some(until)) => Some(Err(format!(
                        "GitHub did not answer the last question; asked again after {}",
                        clock_time(secs(*until))
                    ))),
                    (None, None, None) => {
                        to_ask.push((answer.map(|(_, at)| *at), at));
                        None
                    }
                });
            }
        }
        to_ask.sort();
        for (_, at) in to_ask {
            if *asked >= VISIBILITY_ASKS {
                break;
            }
            *asked += 1;
            known[at] = Some(self.ask_visibility(&repos[at].full_name, now).await);
        }

        let mut kept = Vec::with_capacity(repos.len());
        let mut closing = Vec::new();
        // Past the list's age, one the bound kept from being asked keeps its sets only while GitHub's last answer is
        // at most one look past its time: the bound defers a question, never the close.
        let unasked_until = VISIBILITY_KEEP + shared.config.discover_every;
        for ((repo, known), answered_at) in repos.into_iter().zip(known).zip(answered_at) {
            let name = repo.full_name.clone();
            match (known, stale) {
                (Some(Ok(public)), _) if public != repo.private => kept.push(repo),
                (Some(Ok(true)), _) => {
                    let said = format!(
                        "{name}: private in the kept list and public now, not served until a list is read"
                    );
                    tracing::warn!(repo = %name, "{said}");
                    problems.push(said);
                    closing.push(name);
                }
                (Some(Ok(false)), _) => {
                    problems.push(format!(
                        "{name}: public in the kept list and not shown public now, not served until a list is read"
                    ));
                    closing.push(name);
                }
                (Some(Err(why)), Some(stale)) => {
                    let said = format!(
                        "{name}: its scale sets are closed: {stale}, and GitHub did not say it is still private ({why})"
                    );
                    tracing::warn!(repo = %name, "{said}");
                    problems.push(said);
                    closing.push(name);
                }
                (Some(Err(why)), None) => problems.push(format!(
                    "{name}: not served until GitHub shows it is still private ({why})"
                )),
                (None, Some(stale))
                    if answered_at
                        .is_none_or(|at| now.duration_since(at).is_ok_and(|age| age > unasked_until)) =>
                {
                    let said = format!(
                        "{name}: its scale sets are closed: {stale}, and GitHub was not asked in time whether it is \
                         still private"
                    );
                    tracing::warn!(repo = %name, "{said}");
                    problems.push(said);
                    closing.push(name);
                }
                (None, _) => problems.push(format!(
                    "{name}: not served until GitHub shows it is still private (not asked in this look)"
                )),
            }
        }
        (kept, closing)
    }

    /// Asks GitHub with no token whether `repo` is public, and keeps the answer, or holds the question back after a
    /// failure ([`Service::still_private`]).
    async fn ask_visibility(&self, repo: &str, now: SystemTime) -> Result<bool, String> {
        let shared = &self.shared;
        let asking = async {
            cf_ghapp::Releases::new(
                shared.app.api(),
                repo,
                cf_ghapp::RetryPolicy {
                    retries: 0,
                    ..Default::default()
                },
            )?
            .is_public()
            .await
        };
        let answer = match tokio::time::timeout(VISIBILITY_WAIT, asking).await {
            Ok(Err(error)) if error.is_rate_limited() => {
                // The address's allowance for strangers, which the Runner's updates share: no more questions until
                // it resets.
                let until = crate::retry_at(
                    now,
                    error.retry_after(),
                    shared.config.discover_every,
                    (shared.config.jitter)(),
                );
                shared.strangers.lock().expect("strangers").until = Some(until);
                Err(error.to_string())
            }
            Ok(Ok(public)) => Ok(public),
            failed => {
                // Not asked again for a while, so failures do not spend the allowance at every look: the wait GitHub
                // named, else `VISIBILITY_FAILED_HOLD`.
                let (named, why) = match failed {
                    Ok(Err(error)) => (error.retry_after(), error.to_string()),
                    _ => (None, "GitHub did not answer".to_string()),
                };
                let until = crate::retry_at(now, named, VISIBILITY_FAILED_HOLD, (shared.config.jitter)());
                shared
                    .strangers
                    .lock()
                    .expect("strangers")
                    .failed
                    .insert(repo.to_string(), until);
                Err(why)
            }
        };
        if let Ok(public) = answer {
            let mut strangers = shared.strangers.lock().expect("strangers");
            strangers.failed.remove(repo);
            strangers.answers.insert(repo.to_string(), (public, now));
        }
        answer
    }

    /// What GitHub shows of the repositories this Mac serves: the scale sets their workflows ask for (none when
    /// the Mac wants none), the repositories that could not be read, and what went wrong. It only reads. An
    /// error: GitHub did not even list the App's installations.
    async fn read(&self, wants: bool, central: bool) -> Result<Read, cf_ghapp::Error> {
        let shared = &self.shared;
        let machine = &shared.config.machine;
        let settings = shared.machines.settings();
        let mut wanted: BTreeMap<String, Wanted> = BTreeMap::new();
        let mut unread: BTreeSet<String> = BTreeSet::new();
        let mut problems: Vec<String> = Vec::new();
        let mut served: Vec<(Repo, i64)> = Vec::new();
        shared.limits.lock().expect("limits").expire(shared.clock.now());
        let listing = match self.limit_of(None) {
            Some(limit) => Err((limit.error, limit.at)),
            None => shared.app.installations().await.map_err(|error| {
                self.note_limit(None, &error);
                (error, shared.clock.now())
            }),
        };
        // The App's installations refused: nothing is known and everything stays as it is, but for the sets served
        // from a kept list, which are judged by its age as when their own list is refused. The installations of the
        // last look are looked at again, with that refusal for each.
        let (installations, refused_all) = match listing {
            Ok(installations) => (installations, None),
            Err((error, at)) => {
                let last_installations: BTreeSet<i64> = match shared.main.lock().expect("main").as_ref() {
                    Some(last) if !last.kept.is_empty() => last
                        .kept
                        .keys()
                        .copied()
                        .chain(last.repos.iter().map(|(_, of)| *of))
                        .collect(),
                    _ => return Err(error),
                };
                let installations = last_installations
                    .into_iter()
                    .map(|id| cf_ghapp::Installation { id })
                    .collect();
                (installations, Some((error, at)))
            }
        };
        let listed_ids: BTreeSet<i64> = installations.iter().map(|i| i.id).collect();
        let mut kept: BTreeMap<i64, SystemTime> = BTreeMap::new();
        let mut kept_said: Vec<String> = Vec::new();
        let mut visibility_asked = 0;
        // Repositories of kept lists whose sets close: public now, or unconfirmed past the list's age. Taken out of the unread ones once every installation was
        // looked at: a later installation's refusal puts every repository with a set being served back in.
        let mut closing: BTreeSet<String> = BTreeSet::new();
        for installation in installations {
            // With GitHub's refusal and when it came: only its rate-limit signature lets a kept list stand in, and its
            // `Date` says how old that list is by GitHub's clock.
            let listed = match (&refused_all, self.limit_of(Some(installation.id))) {
                (Some((error, at)), _) => Err((
                    format!("installation {}: GitHub: {error}", installation.id),
                    error.clone(),
                    *at,
                )),
                (None, Some(limit)) => Err((
                    held_back(&format!("installation {}", installation.id), &limit),
                    limit.error,
                    limit.at,
                )),
                (None, None) => shared
                    .app
                    .repositories_dated(installation.id)
                    .await
                    .map_err(|error| {
                        self.note_limit(Some(installation.id), &error);
                        (
                            format!("installation {}: {error}", installation.id),
                            error,
                            shared.clock.now(),
                        )
                    }),
            };
            let repos = match listed {
                Ok((repos, dated)) => {
                    // Kept as read at GitHub's clock (its `Date`), as its age is measured, so a host whose clock
                    // runs ahead does not make it look fresher; at this host's when the answer had no `Date`.
                    let read_at = dated.map_or_else(|| shared.clock.now(), crate::time_of);
                    if let Some(dated) = dated {
                        *shared.github_offset.lock().expect("offset") =
                            Some(dated.saturating_sub(secs(shared.clock.now())));
                    }
                    shared.kept.keep(installation.id, &repos, read_at, &listed_ids);
                    repos
                }
                Err((problem, refusal, refused_at)) => {
                    // Whichever repositories it has keep their scale sets, and those the last look found keep
                    // their place.
                    unread.extend(
                        shared
                            .serving
                            .lock()
                            .expect("serving")
                            .values()
                            .map(|s| s.state.lock().expect("set").repo.clone()),
                    );
                    let mut read_before = false;
                    let mut was_kept = false;
                    if let Some(last) = shared.main.lock().expect("main").as_ref() {
                        was_kept = last.kept.contains_key(&installation.id);
                        for (repo, of) in last
                            .repos
                            .iter()
                            .filter(|(_, of)| *of == installation.id && !was_kept)
                        {
                            unread.insert(repo.full_name.clone());
                            served.push((repo.clone(), *of));
                            read_before = true;
                        }
                    }
                    // With no list of this run, the list kept on disk, for GitHub's rate-limit signature alone: any
                    // other refusal says nothing of when GitHub answers, or that the repositories are still the
                    // App's, and one that refuses access on the call that used the last unit is no rate limit. Once
                    // the last look served it from the kept list, though, any refusal goes on with it, so its age
                    // and GitHub's answers bound the sets it keeps whatever GitHub answers for the list: it then
                    // starts nothing and only keeps or closes the sets served.
                    let signature = refusal.is_rate_limit_signature();
                    let offset = {
                        let mut offset = shared.github_offset.lock().expect("offset");
                        if let Some(then) = refusal.server_time() {
                            *offset = Some(then.saturating_sub(secs(refused_at)));
                        }
                        *offset
                    };
                    let github_now = github_now(&refusal, refused_at, shared.clock.now(), offset);
                    let from_disk = if read_before || !(signature || was_kept) {
                        Err(None)
                    } else {
                        shared.kept.list(installation.id, github_now)
                    };
                    let until = self.limit_of(Some(installation.id)).map(|limit| limit.until);
                    let resets = until.map_or_else(|| "its next look".into(), |at| clock_time(secs(at)));
                    // Too old to start anything, a kept list still names the repositories whose sets close unless
                    // GitHub confirms them: a set it started is not served on it for ever.
                    let (repos, read_at, stale) = match from_disk {
                        Ok((repos, read_at)) => (repos, read_at, None),
                        Err(why) => match shared
                            .kept
                            .too_old(installation.id, github_now, was_kept)
                            .filter(|_| why.is_some())
                        {
                            Some((repos, read_at)) => {
                                problems.push(format!("{problem}; {}", why.unwrap_or_default()));
                                let stale = format!(
                                    "its last confirmation, the list read at {}, {}; GitHub's limit resets at {resets}",
                                    clock_time(secs(read_at)),
                                    past_its_age(read_at, github_now),
                                );
                                (repos, read_at, Some(stale))
                            }
                            None => {
                                problems.push(match why {
                                    Some(why) => format!("{problem}; {why}"),
                                    None => problem,
                                });
                                continue;
                            }
                        },
                    };
                    let said = match &stale {
                        None => format!(
                            "installation {}: serving from a list read at {}; GitHub's limit resets at {resets}",
                            installation.id,
                            clock_time(secs(read_at)),
                        ),
                        Some(_) => format!(
                            "installation {}: the list read at {} {}, so it starts nothing and keeps only the sets \
                             of what GitHub showed still private in the last {} minutes; GitHub's limit resets at \
                             {resets}",
                            installation.id,
                            clock_time(secs(read_at)),
                            past_its_age(read_at, github_now),
                            VISIBILITY_KEEP.as_secs() / 60,
                        ),
                    };
                    tracing::warn!(installation = installation.id, "{said}");
                    problems.push(said.clone());
                    kept_said.push(said);
                    kept.insert(installation.id, read_at);
                    // Past its age, or once a refusal other than the rate limit came, a kept list starts nothing: it
                    // only keeps the sets GitHub confirms, and asks about no other repository.
                    let keeps_only = stale.is_some() || !signature;
                    let repos = match keeps_only {
                        false => repos,
                        true => {
                            let serving: BTreeSet<String> = shared
                                .serving
                                .lock()
                                .expect("serving")
                                .values()
                                .map(|s| s.state.lock().expect("set").repo.clone())
                                .collect();
                            repos
                                .into_iter()
                                .filter(|repo| serving.contains(&repo.full_name))
                                .collect()
                        }
                    };
                    let (repos, closed) = self
                        .still_private(repos, stale.as_deref(), &mut visibility_asked, &mut problems)
                        .await;
                    closing.extend(closed);
                    // Those it keeps stay unread with the sets they have: none is read or started here.
                    if keeps_only { Vec::new() } else { repos }
                }
            };
            for repo in repos {
                if !shared.config.policy.serves(&repo) {
                    continue;
                }
                served.push((repo.clone(), installation.id));
                let name = repo.full_name.clone();
                let Some(client) = shared.client_of(installation.id, &name, &repo.html_url) else {
                    problems.push(format!(
                        "{name}: scale sets need the console, and this Runner is not enrolled"
                    ));
                    continue;
                };
                if central || shared.config.policy.trusted.is_some() {
                    // What its workflows ask for does not matter: its jobs come to Actions runners of its own.
                    continue;
                }
                if let Some(limit) = self.limit_of(Some(installation.id)) {
                    // Asked once GitHub's rate limit reset: until then nothing is concluded about it.
                    problems.push(held_back(&name, &limit));
                    unread.insert(name);
                    continue;
                }
                let files = match shared
                    .app
                    .workflow_files(installation.id, &name, shared.config.max_workflow_bytes)
                    .await
                {
                    Ok(files) => files,
                    Err(error) => {
                        self.note_limit(Some(installation.id), &error);
                        problems.push(format!("{name}: its workflows could not be read ({error})"));
                        unread.insert(name);
                        continue;
                    }
                };
                // Needs the App's "Variables: read" permission. Without it a label that comes from a variable
                // is not known and stands for the pool's label, as any value does that names no size.
                let variables = match shared.app.variables(installation.id, &name).await {
                    Ok(variables) => variables,
                    // Refused, not limited: empty variables for a rate limit would serve the wrong labels.
                    Err(cf_ghapp::Error::Status(refused)) if refused.is_refused_access() => {
                        problems.push(format!(
                            "{name}: its variables could not be read ({refused}); a `runs-on` that takes its \
                             label from a variable counts as `self-hosted`"
                        ));
                        BTreeMap::new()
                    }
                    // GitHub did not answer, which says nothing of the variables: the scale sets made from them
                    // stay as they are until it does.
                    Err(error) => {
                        self.note_limit(Some(installation.id), &error);
                        problems.push(format!("{name}: its variables could not be read ({error})"));
                        unread.insert(name);
                        continue;
                    }
                };
                if !wants {
                    continue;
                }
                let asked = self_hosted_with(&files, &variables);
                // Every served private repository has its deploy sets, whether its workflows name them yet or not:
                // they must stand before a workflow moves its deploys onto them, or those would wait for no host.
                // A public one has none ([`Service::size_here`]).
                let deploys: Vec<LabelSet> = deploy_sets()
                    .filter(|set| shared.config.policy.deploy_sets && !asked.contains(set))
                    .collect();
                let deploys = deploys.into_iter().map(|set| (set, false));
                for (set, named) in asked.into_iter().map(|set| (set, true)).chain(deploys) {
                    let size = match self.size_here(&repo, &set, &settings) {
                        Ok(size) => size,
                        Err(Some(why @ (PUBLIC_DEPLOYS | PUBLIC_GATE))) if named => {
                            let line = format!("{name}: {why}");
                            if !problems.contains(&line) {
                                problems.push(line);
                            }
                            continue;
                        }
                        Err(Some(why)) if named => {
                            tracing::info!(repo = %name, labels = %set.key(), %why, "a label set is not served");
                            continue;
                        }
                        Err(_) => continue,
                    };
                    wanted.insert(
                        scale_set_name(machine, &name, &set),
                        Wanted {
                            repo: name.clone(),
                            client: client.clone(),
                            labels: set.labels().to_vec(),
                            size,
                            capped: Capped::of(&set),
                        },
                    );
                }
            }
        }
        // No longer standing as unread, so the sets they have close in this look.
        for name in &closing {
            unread.remove(name);
        }
        *shared.kept_said.lock().expect("kept said") = (!kept_said.is_empty()).then(|| kept_said.join("; "));
        Ok(Read {
            wanted,
            unread,
            problems,
            repos: served,
            kept,
        })
    }

    /// What this Mac would serve, read from GitHub and nothing else: no scale set is made, no session opened, no
    /// Actions runner registered. Each line is a repository and the labels of one scale set with its size; the
    /// second list is what could not be read. For a check before the service is installed: a missing permission
    /// of the App (its variables, its workflows) shows here.
    pub async fn survey(&self) -> (Vec<String>, Vec<String>) {
        let read = match self.read(true, false).await {
            Ok(read) => read,
            Err(error) => return (Vec::new(), vec![format!("GitHub: {error}")]),
        };
        let queue = self.read_queue(&read).await;
        let mut lines: Vec<String> = read
            .wanted
            .values()
            .map(|want| {
                format!(
                    "{}: [{}] as {}",
                    want.repo,
                    want.labels.join(", "),
                    want.size.label()
                )
            })
            .collect();
        let queued: BTreeMap<&String, &QueuedSet> = queue.seen.iter().map(|(name, q)| (name, q)).collect();
        lines.extend(queued.values().map(|q| {
            format!(
                "{}: [{}] as {}, for queued jobs",
                q.repo,
                q.set.labels().join(", "),
                q.size.label()
            )
        }));
        let mut problems = read.problems;
        problems.extend(queue.problems);
        (lines, problems)
    }

    /// The client of a repository no look at GitHub has shown since the Runner started: a registration of before
    /// may be all that is left of it here.
    async fn client_for(&self, repo: &str) -> Option<ScaleSetClient> {
        let shared = &self.shared;
        if let Some(client) = shared.clients.lock().expect("clients").get(repo) {
            return Some(client.clone());
        }
        if shared.console.is_none() && shared.held_key.is_none() {
            return None;
        }
        let installation = shared.app.repo_installation(repo).await.ok()?;
        let found = shared
            .app
            .repositories(installation)
            .await
            .ok()?
            .into_iter()
            .find(|found| found.full_name.eq_ignore_ascii_case(repo))?;
        shared.client_of(installation, &found.full_name, &found.html_url)
    }

    /// Finds the jobs GitHub holds back from this host's scale sets while they have room ([`crate::held`]), keeps
    /// them for the report, retires the Actions runners of their own that have nothing left to take, and gives
    /// each scale set with held jobs the console's word lets this host chase ([`Chasing`]) one of its own when a
    /// slot of its size is free. A paused host (the console's
    /// pause is [`Machines::pause`]) and a full one give no slot, so they start none.
    async fn held_jobs(&self, queued: &QueuedNow) {
        let shared = &self.shared;
        let now = shared.clock.now();
        let sets = self.sets();
        let views: Vec<SetView> = sets
            .iter()
            .filter(|set| queued.read.contains(&set.repo))
            .map(|set| SetView {
                name: set.name.clone(),
                repo: set.repo.clone(),
                labels: set.labels.clone(),
                room_since: set.room_since,
                assigned_unstarted: set.statistics.as_ref().map_or(0, Statistics::unstarted),
                queued: queued
                    .jobs
                    .get(&set.name)
                    .map(|queued| queued.jobs.clone())
                    .unwrap_or_default(),
            })
            .collect();
        // The room the polls offer goes first to the scale sets with jobs queued.
        shared.machines.set_queues(
            views
                .iter()
                .filter_map(|view| {
                    let set = sets.iter().find(|set| set.name == view.name)?;
                    (set.id != 0).then(|| ((set.repo.clone(), set.id), view.queued.last().copied()))
                })
                .collect(),
        );
        let found = held::held(now, &views);
        // The slots are taken, and the tries counted, under the lock: a look at the same time starts none twice.
        let starts: Vec<(&SetState, &HeldSet, Ticket)> = {
            let mut held = shared.held.lock().expect("held");
            held.own.retain(|name| sets.iter().any(|set| set.name == name));
            self.retire_own(&held.own, &sets, &views, now);
            held.sets.clone_from(&found);
            let chasing = chase_in_force(&mut held.chase, now);
            let mut starts = Vec::new();
            // One that took a job waits for none: the jobs held behind it get another.
            let waits = |runner: &str| shared.roster.get(runner).is_some_and(|runner| runner.waits());
            for set in &found {
                let Some(state) = sets.iter().find(|state| state.name == set.name) else {
                    continue;
                };
                if !chasing.allows(&set.repo, &set.labels) || !held.own.due(now, &set.name, waits) {
                    continue;
                }
                // It carries all the set's labels, so GitHub could give it a job that asks for only some of them
                // and that this host serves not, or with a machine of another size. One whose jobs go first runs in
                // the room beyond the counts ([`First`]), which no such job may take, served here or not.
                let first = first::goes_first(&shared.config.policy.first_labels, &set.labels);
                let others = queued.jobs.iter().map(|(name, other)| {
                    let served = sets
                        .iter()
                        .find(|served| served.name == *name)
                        .map(|served| served.size)
                        .filter(|_| !first);
                    (other.repo.as_str(), other.labels.as_slice(), served)
                });
                if held::narrower_waits(&set.repo, &set.labels, state.size, others) {
                    held.own.tried(now, &set.name, String::new());
                    tracing::info!(
                        repo = %set.repo,
                        labels = %set.labels.join(","),
                        job = set.oldest,
                        "GitHub holds a job back from a scale set with room, but no Actions runner of its own is \
                         started for it: a queued job of the repository with only some of its labels, which this host \
                         serves not or at another size, could go to it"
                    );
                    continue;
                }
                if let Some(ticket) = self.own_slot(state.size, state.capped, first) {
                    held.own.tried(now, &set.name, String::new());
                    starts.push((state, set, ticket));
                }
            }
            starts
        };
        for (state, set, ticket) in starts {
            if let Some(runner) = self.own_runner(state, set, ticket).await {
                shared.machines.evidence().own_started(
                    &runner,
                    &state.repo,
                    &state.labels,
                    shared.clock.now(),
                );
                shared
                    .held
                    .lock()
                    .expect("held")
                    .own
                    .tried(now, &set.name, runner);
            }
        }
    }

    /// Asks for the removal of the Actions runners of their own that wait for a job when their scale set's queue
    /// holds none they could take, or they waited [`held::OWN_WAIT`]. One that took a job is refused by GitHub, and
    /// one that is not idle any more is left as it is (`Hosts::retire`).
    fn retire_own(&self, own: &OwnRunners, sets: &[SetState], views: &[SetView], now: SystemTime) {
        let shared = &self.shared;
        let repos: BTreeSet<&str> = sets.iter().map(|set| set.repo.as_str()).collect();
        for repo in repos {
            let idle: Vec<String> = shared
                .roster
                .runners(repo, held::OWN)
                .into_iter()
                .filter(Runner::waits)
                .filter(|runner| {
                    let unassigned = own
                        .set_of(&runner.name)
                        .and_then(|set| views.iter().find(|view| view.name == set))
                        .map(|view| view.unassigned().len());
                    let waited = now.duration_since(runner.started).unwrap_or_default();
                    let done = held::own_done(waited, unassigned);
                    if done {
                        // For the report only: what it was retired for.
                        shared
                            .machines
                            .evidence()
                            .own_asked(&runner.name, held::own_done_why(waited, unassigned));
                    }
                    done
                })
                .map(|runner| runner.name)
                .collect();
            // Every one of them: those of the repository's other scale sets that already ask are no surplus of these,
            // and would hold them back if counted against them.
            if !idle.is_empty() {
                Hosts::retire(&*shared.machines, repo, held::OWN, usize::MAX, &idle);
            }
        }
    }

    /// A slot for an Actions runner of a scale set's own, as the budget gives one to any job it is offered, or to
    /// a job put first when `first` says so ([`Machines::reserve_with`]): none while the host is paused, full, or
    /// someone works on it.
    fn own_slot(&self, size: Size, capped: Option<Capped>, first: bool) -> Option<Ticket> {
        let machines = &*self.shared.machines;
        let promised = machines.reserve_with(size, capped, first).ok()?;
        match machines.claim(size, Some(promised)) {
            Claim::Start(ticket) => {
                if let Some(kind) = capped {
                    machines.mark_capped(ticket, kind);
                }
                Some(ticket)
            }
            Claim::Waits { ticket, .. } => {
                machines.withdraw(ticket);
                None
            }
            Claim::Never(_) => None,
        }
    }

    /// Starts an Actions runner of its own for a scale set's held jobs in the slot `ticket`, registered outside the
    /// scale set with exactly its labels. Says its name; none when GitHub would not register it, and the slot is
    /// then given back.
    async fn own_runner(&self, state: &SetState, set: &HeldSet, ticket: Ticket) -> Option<String> {
        let shared = &self.shared;
        let machines = &*shared.machines;
        let Some(client) = self.client_for(&state.repo).await else {
            machines.release(ticket);
            return None;
        };
        let registry = SetRegistry::own(client, state.labels.clone());
        let at = Start {
            machine: &shared.config.machine,
            repo: &state.repo,
            scale_set_id: held::OWN,
            size: state.size,
            cache: Some(&state.cache),
        };
        match start_runner(&registry, machines, &shared.roster, &*shared.clock, at, ticket).await {
            Ok(runner) => {
                tracing::info!(
                    %runner, repo = %set.repo, labels = %set.labels.join(","), job = set.oldest, jobs = set.jobs,
                    waited = shared.clock.now().duration_since(set.queued).unwrap_or_default().as_secs(),
                    room = set.room.as_secs(),
                    "GitHub holds a job back from a scale set with room: an Actions runner of its own takes it"
                );
                Some(runner)
            }
            Err(error) => {
                machines.release(ticket);
                tracing::warn!(
                    repo = %set.repo, labels = %set.labels.join(","), %error,
                    "an Actions runner of its own for a held job could not start"
                );
                None
            }
        }
    }

    /// A trusted host's one Actions runner: when nothing stands here, it asks for one with the trusted label, in a
    /// machine of the largest size it runs and with the host's rules for the gate. The console registers it only
    /// while a trusted job waits, and otherwise answers when to ask again. One that waited [`held::OWN_WAIT`]
    /// without a job is removed, as its job went elsewhere or was cancelled.
    pub async fn ask_trusted(&self) {
        let shared = &self.shared;
        let Some(policy) = &shared.config.policy.trusted else {
            return;
        };
        let Ok(repo) = policy.repository() else {
            return;
        };
        let machines = &*shared.machines;
        let now = shared.clock.now();
        let idle: Vec<String> = shared
            .roster
            .runners(&repo, held::OWN)
            .into_iter()
            .filter(|runner| {
                runner.waits() && now.duration_since(runner.started).unwrap_or_default() >= held::OWN_WAIT
            })
            .map(|runner| runner.name)
            .collect();
        if !idle.is_empty() {
            Hosts::retire(machines, &repo, held::OWN, usize::MAX, &idle);
        }
        // One at a time: a machine, a registration under way or one to remove waits for its end. None while the job
        // disks' folder takes no disk: its job would fail there.
        if machines.unsettled() > 0
            || machines.coming() > 0
            || shared.roster.active(&repo, held::OWN) > 0
            || self.job_disks_refused().is_some()
        {
            return;
        }
        let settings = machines.settings();
        let Some(size) = Size::ALL
            .into_iter()
            .rev()
            .find(|size| settings.can_run(*size).is_ok())
        else {
            return;
        };
        let Some(ticket) = self.own_slot(size, None, false) else {
            return;
        };
        let Some(client) = self.client_for(&repo).await else {
            machines.release(ticket);
            tracing::warn!(%repo, "a trusted host cannot reach its repository at GitHub");
            return;
        };
        let registry = SetRegistry::own(client, vec![TRUSTED_LABEL.to_string()]);
        let at = Start {
            cache: None,
            machine: &shared.config.machine,
            repo: &repo,
            scale_set_id: held::OWN,
            size,
        };
        match start_runner(&registry, machines, &shared.roster, &*shared.clock, at, ticket).await {
            Ok(runner) => tracing::info!(%runner, %repo, "a trusted job waits: an Actions runner takes it"),
            Err(error) => {
                machines.release(ticket);
                // Only the console's 409 says no trusted job waits; a 429 or a 5xx says when to ask again too.
                if error.is_no_job_yet() {
                    tracing::debug!(%repo, %error, "no trusted job waits yet");
                } else {
                    tracing::warn!(%repo, %error, "an Actions runner for a trusted job could not start");
                }
            }
        }
    }

    /// Ends everything this Mac has, for an uninstall: no new job is taken, every machine is stopped, every
    /// registration and scale set of this Mac is removed at GitHub, and the console hears of the jobs that ended
    /// (and, with `leave`, that the Mac is gone: its token is void after). Waits at most `wait` for the machines
    /// to go and for GitHub to take the registrations back. How GitHub calls the end of a job that was stopped is
    /// not waited for: the sessions are closed, so its word cannot come, and the job is reported as `stopped`.
    /// Says what is left; nothing when all went.
    ///
    /// The machines' tick is the caller's, as in [`Service::run`]: without it no machine is seen to go.
    pub async fn retire(&self, wait: Duration, leave: bool) -> Vec<String> {
        let shared = &self.shared;
        shared.machines.drain();
        self.end_sessions().await;
        shared.machines.hear_no_more();
        shared.machines.stop_all();
        let deadline = Instant::now() + wait;
        loop {
            self.sweep().await;
            // Until nothing is left to stop, to unregister or to report.
            if shared.machines.unsettled() == 0 || Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(shared.config.sweep_again.min(Duration::from_millis(500))).await;
        }
        let mut left: Vec<String> = Vec::new();
        for machine in shared.machines.snapshot().machines {
            left.push(format!("the machine of {} still stands", machine.runner));
        }
        for registration in shared.machines.registrations_to_remove() {
            left.push(format!(
                "{}: the Actions runner {} is still registered",
                registration.repo, registration.runner
            ));
        }
        if left.is_empty() && shared.machines.unsettled() > 0 {
            left.push(format!(
                "{} jobs whose end is not reported yet",
                shared.machines.unsettled()
            ));
        }
        left.extend(self.look(false).await);
        if let Some(console) = &shared.console {
            // One report carries one batch of the outbox: go on while the console takes them.
            let drained = tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    self.report().await;
                    let taken = shared.told.lock().expect("told").1;
                    if console.outbox.is_empty() || !taken {
                        break;
                    }
                }
            })
            .await;
            if drained.is_err() || !console.outbox.is_empty() {
                left.push(format!(
                    "{} job events the console has not heard",
                    console.outbox.len()
                ));
            }
            if leave && let Err(error) = console.client.leave().await {
                left.push(format!(
                    "the console was not told that the host is gone ({error})"
                ));
            }
        }
        left
    }

    /// Ends a scale set's listener and waits for its session to be closed.
    async fn close(&self, name: &str) {
        let serving = self.shared.serving.lock().expect("serving").remove(name);
        if let Some(serving) = serving {
            serving.stop.trigger();
            if tokio::time::timeout(Duration::from_secs(10), serving.task)
                .await
                .is_err()
            {
                tracing::warn!(set = %name, "a listener did not end in time");
            }
        }
    }

    /// Removes at GitHub the registrations the machines name: of machines that are gone and of Actions runners
    /// that never got one. One GitHub would not remove (its job is still GitHub's to end, or GitHub is away) is
    /// tried again later, for as long as it takes.
    pub async fn sweep(&self) {
        let shared = &self.shared;
        let _turn = shared.sweeping.lock().await;
        for registration in shared.machines.registrations_to_remove() {
            let waits = shared
                .refused
                .lock()
                .expect("refused")
                .get(&registration.runner)
                .is_some_and(|until| Instant::now() < *until);
            if waits {
                continue;
            }
            let Some(client) = self.client_for(&registration.repo).await else {
                // The App no longer reads its repository, or GitHub is away: asked again later.
                tracing::debug!(runner = %registration.runner, repo = %registration.repo, "no client for a registration yet");
                self.sweep_later(registration.runner);
                continue;
            };
            // Removed by its name, which the console checks is this machine's: an ID heard or not, the name is the
            // registration's. GitHub's answer is what proves anything (`Machines::answered`); no answer (a 5xx, a
            // timeout, a dropped connection) proves nothing, and the removal is sent again at a later sweep.
            let answer = match client.remove_runner_named(&registration.runner).await {
                Ok(true) => Ok(machines::Answer::Removed),
                Ok(false) => Ok(machines::Answer::Gone),
                Err(error) if error.status() == Some(422) => Ok(machines::Answer::Refused),
                Err(error) => Err(error),
            };
            match answer {
                Ok(answer) => {
                    if answer == machines::Answer::Refused {
                        // The job holds it until it is over: asked again later.
                        self.sweep_later(registration.runner.clone());
                    } else {
                        shared
                            .refused
                            .lock()
                            .expect("refused")
                            .remove(&registration.runner);
                    }
                    shared.machines.answered(&registration.runner, answer);
                }
                Err(error) => {
                    tracing::warn!(runner = %registration.runner, %error, "a registration could not be removed; it is tried again");
                    self.sweep_later(registration.runner);
                }
            }
        }
        self.read_runs().await;
    }

    /// Reads the workflow runs of jobs with a cache copy ([`Machines::runs_to_read`]), and whether each run's commit
    /// is on the repository's default branch as GitHub names it now: a branch renamed since the job started is no
    /// longer the one whose code may be kept. A run that cannot be read is asked again at the next sweep; one never
    /// read keeps its job's copy from becoming the cache.
    async fn read_runs(&self) {
        let shared = &self.shared;
        for (job, repo, run_id, branch) in shared.machines.runs_to_read() {
            let Some(client) = self.client_for(&repo).await else {
                continue;
            };
            let mut run = match client.workflow_run(run_id).await {
                Ok(Some(run)) => run,
                Ok(None) => {
                    tracing::debug!(%job, %repo, run_id, "GitHub has no such run yet");
                    continue;
                }
                Err(error) => {
                    tracing::debug!(%job, %repo, run_id, %error, "a run was not read; asked again");
                    continue;
                }
            };
            let now = self.default_branch_now(&repo);
            run.on_default_branch = match (run.head_sha.as_deref(), now) {
                (Some(sha), Some(now)) if now == branch => {
                    match client.commit_on_branch(&branch, sha).await {
                        Ok(on) => on,
                        Err(error) => {
                            tracing::debug!(%job, %repo, run_id, %error, "a run's commit was not checked; asked again");
                            continue;
                        }
                    }
                }
                _ => false,
            };
            shared.machines.run_read(&job, run);
        }
    }

    /// A repository's default branch as the newest look at GitHub named it, while its jobs get a cache.
    fn default_branch_now(&self, repo: &str) -> Option<String> {
        self.shared
            .cache_repos
            .lock()
            .expect("cache repos")
            .get(repo)
            .map(|cache| cache.default_branch.clone())
    }

    /// Leaves a registration to a later sweep.
    fn sweep_later(&self, runner: String) {
        let again = Instant::now() + self.shared.config.sweep_again;
        self.shared.refused.lock().expect("refused").insert(runner, again);
    }

    /// Why jobs GitHub handed to this Mac wait while nothing runs here, when they do. Jobs GitHub still holds are
    /// not seen: its counts never name them (`totalAvailableJobs` is 0 in every count the probes of 2026-10-12 saw),
    /// and only it decides when to hand them over (`docs/github-protocol.md`).
    fn stall_reason(&self, sets: &[SetState], snapshot: &Snapshot) -> Option<String> {
        let shared = &self.shared;
        if *shared.console_paused.lock().expect("paused") || self.held() {
            return None;
        }
        if snapshot.waiting == 0 || !snapshot.machines.is_empty() {
            return None;
        }
        // A Mac with jobs in line is closed to the next one for them; what keeps the first of them, which goes before
        // the others, is what the console needs: memory, or room made for another size.
        let why = match snapshot.budget.closed_by {
            None | Some(cf_budget::Refusal::AssignedFirst { .. }) => snapshot
                .budget
                .waiting
                .first()
                .and_then(|waiter| waiter.why)
                .map(|why| why.name())
                .or_else(|| sets.iter().find_map(|set| snapshot.short_of(set.size)))
                .unwrap_or("no machine of their size fits"),
            Some(closed) => closed.name(),
        };
        Some(format!("nothing runs and no job starts: {why}"))
    }

    /// For how long jobs have waited while the Mac could run them, and why it believes they do: warns once when
    /// that passes [`STALL_WARN_AFTER`], and says when it is over.
    fn watch_stall(&self, sets: &[SetState], snapshot: &Snapshot) -> (u64, Option<String>) {
        let now = self.shared.clock.now();
        let reason = self.stall_reason(sets, snapshot);
        let mut stall = self.shared.stall.lock().expect("stall");
        let Some(reason) = reason else {
            if let Some(over) = stall.take().filter(|over| over.warned) {
                let seconds = now.duration_since(over.since).unwrap_or_default().as_secs();
                tracing::info!(
                    seconds,
                    "the jobs that waited while the host was idle are under way or gone"
                );
            }
            return (0, None);
        };
        let stall = stall.get_or_insert(Stall {
            since: now,
            warned: false,
        });
        let waited = now.duration_since(stall.since).unwrap_or_default();
        if waited >= STALL_WARN_AFTER && !stall.warned {
            stall.warned = true;
            tracing::warn!(seconds = waited.as_secs(), %reason, "idle with jobs waiting");
        }
        (waited.as_secs(), Some(reason))
    }

    /// What the console is told now, without the job events.
    pub fn status(&self) -> Report {
        let shared = &self.shared;
        let snapshot = shared.machines.snapshot();
        let extras = (shared.extras)();
        let sets = self.sets();
        let settings = shared.machines.settings();
        let now = secs(shared.clock.now());
        let host = snapshot.budget.reading.map(|reading| {
            let total = settings.total_bytes.max(1);
            HostStatus {
                cpus: settings.cores,
                load1: extras.load[0],
                load5: extras.load[1],
                load15: extras.load[2],
                #[allow(clippy::cast_precision_loss)]
                free_memory_percent: (reading.available_bytes.min(total) as f64 / total as f64 * 100.0),
                available_memory_bytes: reading.available_bytes,
                memory_floor_bytes: snapshot.budget.limits.floor_bytes,
                memory_pressure: match reading.pressure {
                    Pressure::Normal => 1,
                    Pressure::Warning => 2,
                    Pressure::Critical => 4,
                },
                memory_bytes: settings.total_bytes,
                swap_used_bytes: reading.swap_used_bytes,
                swap_total_bytes: extras.swap_total_bytes.max(reading.swap_used_bytes),
                disk_free_bytes: reading.disk_free_bytes,
                disk_total_bytes: extras.disk_total_bytes.max(reading.disk_free_bytes),
                boot_time: extras.boot.map(iso),
                #[allow(clippy::cast_precision_loss)]
                idle_seconds: reading.idle.0 as f64 / 1000.0,
                cpu_wait: snapshot.budget.cpu_wait.map(|wait| {
                    cpu_wait(
                        wait,
                        snapshot.budget.cpu_wait_limit_percent,
                        settings.overcommit_wait_percent,
                        settings.overcommit_reopen_percent(),
                    )
                }),
                io_pressure: extras.io_pressure.map(share),
            }
        });
        let paused = *shared.console_paused.lock().expect("paused");
        let (idle_with_jobs_waiting_seconds, idle_with_jobs_waiting_reason) =
            self.watch_stall(&sets, &snapshot);
        // A Mac the budget calls open takes no job while what runs on it leaves no memory for even the smallest
        // size it serves: the console hears that it is closed and what for, in the budget's word.
        let no_room = sets
            .iter()
            .map(|set| set.size)
            // A deploy size may fit in the room kept for deploys while no other job does: the smallest of the others.
            .min_by_key(|size| (size.is_deploy(), size.vm_bytes()))
            .and_then(|smallest| snapshot.short_of(smallest));
        let updating = shared.update.lock().expect("update");
        let holds = shared.local_holds.lock().expect("holds").clone();
        let (open, reason) = match (&updating.doing, no_room) {
            (Some(doing), _) => (false, Some(doing.clone())),
            (None, Some(why)) if holds.is_empty() => (false, Some(why.to_string())),
            (None, _) => {
                let (open, reason) = openness(&holds, &snapshot);
                (open, reason.map(|reason| cut(reason, STATUS_TEXT_MAX)))
            }
        };
        let update = shared.updates.as_ref().map(|updates| Update {
            source: updates.source(),
            moved_from: None,
            checked_at: updating.asked_at.map(iso),
            error: updating
                .error
                .as_ref()
                .map(|(error, _)| cut(error.clone(), STATUS_TEXT_MAX)),
            error_at: updating.error.as_ref().map(|(_, at)| iso(*at)),
            failures: updating.failures,
        });
        drop(updating);
        let settings_error = shared.applying.lock().expect("applying").warning.clone();
        let not_serving = if shared.ending.load(Ordering::SeqCst) {
            // Only a Runner that ends to start again knows another follows: one stopped from outside, as its machine
            // shuts down or Google takes a spot VM back, may be the last for good.
            Some(if shared.restart.load(Ordering::SeqCst) {
                ENDS_TO_START_AGAIN.to_string()
            } else {
                STOPS.to_string()
            })
        } else {
            shared.not_serving.lock().expect("not serving").clone()
        };
        Report {
            status: Status {
                machine: shared.config.machine.clone(),
                version: shared.config.version.clone(),
                updated_at: iso(now),
                open,
                reason,
                // Of the commonest size, under the limits in force, for consoles that do not read the memory.
                max_jobs: settings.side_by_side(&snapshot.budget.limits, Size::G4),
                memory_for_jobs_bytes: Some(snapshot.budget.limits.cap_bytes),
                paused,
                host,
                host_error: snapshot
                    .host_error
                    .clone()
                    .or_else(|| {
                        (!snapshot.stuck.is_empty())
                            .then(|| format!("a vm-host does not end: {}", snapshot.stuck.join(", ")))
                    })
                    .map(|error| cut(error, HOST_ERROR_MAX)),
                discovery_error: self.discovery_error().map(|error| cut(error, STATUS_TEXT_MAX)),
                update,
                not_serving,
                queue: self.through_console(),
                starting: !shared.looked.load(Ordering::SeqCst),
                app_key_file: held_key_file(
                    shared
                        .held_key
                        .as_ref()
                        .map(|key| key.file.as_path())
                        .or(shared.config.app_key_file.as_deref()),
                ),
                app_key_kept: self.key_kept(),
                settings_error: settings_error
                    .as_ref()
                    .map(|(error, _)| cut(error.clone(), STATUS_TEXT_MAX)),
                settings_error_at: settings_error.as_ref().map(|(_, at)| iso(*at)),
                idle_with_jobs_waiting_seconds,
                idle_with_jobs_waiting_reason: idle_with_jobs_waiting_reason
                    .map(|reason| cut(reason, STATUS_TEXT_MAX)),
                sizes: snapshot
                    .every_room()
                    .filter(|room| self.says_room_of(room.size))
                    .map(|room| SizeStatus {
                        size: room.size.label().to_string(),
                        free: room.free.map_or(-1, i64::from),
                        why: room.why.map(str::to_string),
                        need_bytes: room.need_bytes,
                        short_bytes: room.short_bytes,
                    })
                    .collect(),
                deploy_reserve: snapshot
                    .budget
                    .kept
                    .iter()
                    .map(|kept| DeployReserve {
                        size: kept.size.label().to_string(),
                        kept: kept.count,
                        free: kept.free,
                    })
                    .collect(),
                commands: self.commands(),
                held_jobs: self.held_report(),
                waiting_jobs: snapshot
                    .line
                    .iter()
                    .take(MAX_WAITING_JOBS)
                    .map(|job| WaitingJob {
                        size: job.size.label().to_string(),
                        since: iso(secs(job.since)),
                        lacks: job.lacks.map(str::to_string),
                        holds: job.holds,
                        job: job.job.clone(),
                    })
                    .collect(),
                left_jobs: shared.machines.evidence().left_jobs(shared.clock.now()),
                own_runner_ends: shared
                    .machines
                    .evidence()
                    .own_runner_ends(shared.clock.now())
                    .into_iter()
                    .map(|mut end| {
                        end.labels.truncate(MAX_LABELS);
                        end
                    })
                    .collect(),
                github_rate_limits: shared
                    .app
                    .rate_budgets()
                    .into_iter()
                    // A reset no date can name is no answer to repeat, nor is one that passed: the calls it counted
                    // are back, whatever it said.
                    .filter(|(_, budget)| {
                        OffsetDateTime::from_unix_timestamp(budget.reset).is_ok()
                            && budget.reset > crate::secs(shared.clock.now())
                    })
                    .take(MAX_RATE_LIMITS)
                    .map(|(installation, budget)| GithubRateLimit {
                        installation,
                        remaining: budget.remaining,
                        limit: budget.limit,
                        reset_at: iso(budget.reset),
                    })
                    .collect(),
                cpu_overcommit_percent: Some(settings.cpu_overcommit_percent),
                // Rounded up as the settings' own refusal says it: a hold of part of a second is not "none".
                hold_seconds: Some(settings.hold_wait.0.div_ceil(1000)),
                // Where the host does not overcommit, the wait stops nothing: 100.
                overcommit_wait_percent: Some(if settings.overcommits() {
                    settings.overcommit_wait_percent
                } else {
                    *cf_budget::Settings::OVERCOMMIT_WAIT_LIMITS.end()
                }),
                github_calls: {
                    let calls = shared.app.http().calls();
                    GithubCallTotals::of(iso(calls.since()), &calls.counts())
                },
                holds: holds
                    .iter()
                    .take(MAX_HOLDS)
                    .map(|hold| MachineHold {
                        name: hold.name.clone(),
                        reason: hold.reason.clone(),
                        since: (!hold.since.is_empty()).then(|| hold.since.clone()),
                    })
                    .collect(),
                macos_gpu: self.macos_status(),
                docker: shared.machines.docker_check().map(|check| DockerStatus {
                    ok: check.ok,
                    checked_at: iso(check.at),
                    why: check.why.map(|why| cut(why, crate::docker_check::WHY_MAX)),
                }),
                scale_sets: sets
                    .iter()
                    .take(MAX_SCALE_SETS)
                    .map(|set| ScaleSetStatus {
                        repo: set.repo.clone(),
                        name: set.name.clone(),
                        id: set.id,
                        labels: set.labels.iter().take(MAX_LABELS).cloned().collect(),
                        capacity: snapshot.room(set.size).free.unwrap_or(0),
                        waiting: set.statistics.as_ref().map_or(0, |s| {
                            u32::try_from(s.total_available_jobs.max(0)).unwrap_or(u32::MAX)
                        }),
                        error: set
                            .error
                            .clone()
                            .or_else(|| {
                                set.never.as_ref().map(|why| {
                                    format!(
                                        "a job of {} can never start on this host: {why}",
                                        set.size.label()
                                    )
                                })
                            })
                            .map(|error| cut(error, STATUS_TEXT_MAX)),
                        error_at: set.error_at.map(iso),
                    })
                    .collect(),
                job_caches: snapshot
                    .caches
                    .iter()
                    .take(MAX_JOB_CACHES)
                    .map(|cache| JobCache {
                        repo: cut(cache.repo.clone(), STATUS_TEXT_MAX),
                        bytes: cache.bytes,
                        written_at: iso(cache.written_at),
                        used_at: iso(cache.used_at),
                    })
                    .collect(),
                job_cache_events: snapshot
                    .cache_events
                    .iter()
                    .take(MAX_JOB_CACHE_EVENTS)
                    .map(|event| JobCacheEvent {
                        at: iso(event.at),
                        repo: cut(event.repo.clone(), STATUS_TEXT_MAX),
                        kind: event.kind.name().to_string(),
                        why: event.why.clone().map(|why| cut(why, STATUS_TEXT_MAX)),
                    })
                    .collect(),
                runners: snapshot
                    .machines
                    .iter()
                    .take(MAX_RUNNERS)
                    .map(|machine| RunnerStatus {
                        name: machine.runner.clone(),
                        scale_set: machine.scale_set_id,
                        state: machine.state.to_string(),
                        started: iso(machine.started),
                        job: machine.github.as_ref().map(|job| RunnerJob {
                            repo: job.repo.clone(),
                            name: job.job.clone(),
                            workflow: job.workflow.clone(),
                            run_id: u64::try_from(job.run_id).unwrap_or(0),
                            started: iso(job.started_at.unwrap_or(machine.started)),
                        }),
                        usage: machine.used_bytes.map(|memory_bytes| RunnerUsage {
                            cpu_percent: machine.cpu_percent.map_or(-1.0, f64::from),
                            memory_bytes,
                            file_bytes: machine.file_bytes,
                            stalls: machine.pressure.map(stalls),
                            host_cpu: machine.host_cpu.map(share),
                            disk_read_bytes: machine.disk_read_bytes,
                            disk_written_bytes: machine.disk_written_bytes,
                        }),
                        size: machine.size.map(|size| size.label().to_string()),
                        counted_bytes: machine.counted_bytes,
                    })
                    .collect(),
            },
            activity: Activity {
                cpu_percent: extras.cpu_percent,
                power: extras.battery.map(|battery| Power {
                    on_battery: battery.on_battery,
                    percent: battery.percent,
                    charging: battery.charging,
                }),
            },
            hostname: shared.config.hostname.clone(),
            model: shared.config.model.clone(),
            os: shared.config.os,
            class: shared
                .config
                .policy
                .trusted
                .as_ref()
                .map(|_| "trusted".to_string()),
            settings: None,
            limits: self.limits(&settings),
            image: None,
            jobs: Vec::new(),
            results: Vec::new(),
            probe_results: Vec::new(),
        }
    }

    /// The jobs GitHub held back as the last look found them, each wait as of now. A look that leaves the read out
    /// names none, and one comes the moment the host could no longer act ([`QueueLooks::due`]).
    fn held_report(&self) -> Vec<HeldJobs> {
        let held = self.shared.held.lock().expect("held");
        let now = self.shared.clock.now();
        held.sets
            .iter()
            .map(|set| HeldJobs {
                repo: set.repo.clone(),
                labels: set.labels.iter().take(MAX_LABELS).cloned().collect(),
                jobs: u32::try_from(set.jobs).unwrap_or(u32::MAX),
                oldest_wait_seconds: now.duration_since(set.queued).unwrap_or_default().as_secs(),
                oldest_job: Some(JobRef::of_rest(set.repo.clone(), set.oldest)),
            })
            .collect()
    }

    /// Reports to the console, with the job events that wait, and does what its answer says. Returns when the
    /// console wants to hear again. A console that is away loses nothing: the job events wait in the outbox.
    pub async fn report(&self) -> Duration {
        let shared = &self.shared;
        let Some(console) = &shared.console else {
            return shared.config.report_every;
        };
        let reporting = shared.reporting.lock().await;
        let mut report = self.status();
        // Kept until the console has them, so that one said meanwhile is written down beside them. The oldest go
        // first, as many as a report carries; the rest go with the next.
        // At most one with a `log-tail`'s lines: two would come near the most the console reads in one report.
        let mut with_log = false;
        let results: Vec<CommandResult> = shared
            .results
            .lock()
            .expect("results")
            .iter()
            .filter(|result| result.log.is_none() || !std::mem::replace(&mut with_log, true))
            .take(cf_console_client::MAX_RESULTS)
            .cloned()
            .collect();
        report.results.clone_from(&results);
        let probed = shared.probes.pending();
        report.probe_results.clone_from(&probed);
        // Read before the events are taken for the report: one queued meanwhile is news after it.
        let queued = console.outbox.queued();
        let delivered = console.client.deliver(&console.outbox, report).await;
        *shared.told.lock().expect("told") = (queued, delivered.is_ok());
        if delivered.is_ok() {
            shared.unanswered.store(0, Ordering::SeqCst);
        } else {
            if shared.unanswered.fetch_add(1, Ordering::SeqCst) + 1 >= NAME_KEPT_UNANSWERED {
                shared.machines.make_room_for(None);
            }
            // The word on held jobs goes by time, not by reports: said here as soon as it lapses.
            let now = shared.clock.now();
            chase_in_force(&mut shared.held.lock().expect("held").chase, now);
        }
        match delivered {
            Ok(answer) => {
                if !results.is_empty() {
                    // The console has them: they are kept no longer.
                    let mut kept = shared.results.lock().expect("results");
                    kept.retain(|result| !results.iter().any(|said| said.id == result.id));
                    self.keep(&kept);
                }
                shared.probes.sent(&probed);
                drop(reporting);
                self.answered(answer).await
            }
            Err(error) => {
                // What was done for the console is said again with the next report.
                match error {
                    cf_console_client::Error::Unauthorized => {
                        tracing::error!("the console does not know this host's token; enrol it again");
                        shared.config.report_every * 5
                    }
                    error => {
                        tracing::warn!(%error, waiting = console.outbox.len(), "the console could not be told");
                        shared.config.report_every
                    }
                }
            }
        }
    }

    /// Keeps the console's word on which held jobs this host chases, and says in the log when it changed.
    fn heard_chase(&self, chase: Option<&cf_console_client::Chase>) {
        let now = self.shared.clock.now();
        let heard = self.shared.held.lock().expect("held").chase.answered(now, chase);
        if heard.unreadable
            && let Some(cf_console_client::Chase::Unreadable(raw)) = chase
        {
            tracing::warn!(
                chase = %cut(raw.get().replace(['\r', '\n'], " "), 200),
                "the console's word on which held jobs this host chases cannot be read: this host chases every \
                 group it sees held"
            );
        }
        if !heard.changed {
            return;
        }
        match chase {
            Some(cf_console_client::Chase::Group(group)) => tracing::info!(
                repo = %group.repo,
                labels = %group.labels.join(","),
                size = %group.size.as_deref().unwrap_or(""),
                job = %group.job.as_ref().and_then(|job| job.job_id).map(|id| id.to_string()).unwrap_or_default(),
                "this host chases one group of held jobs, the one the console names: Actions runners of their own \
                 start for it alone"
            ),
            Some(cf_console_client::Chase::Nothing) => tracing::info!(
                "this host chases no held jobs: the console names it for none, and no Actions runner of their own \
                 starts here"
            ),
            None => tracing::info!(
                "this host chases every group of held jobs it sees: the console names no host for them"
            ),
            // Said at WARN above.
            Some(cf_console_client::Chase::Unreadable(_)) => {}
        }
    }

    /// Whether a job event was queued since the last report, for a console that took that one. A console that
    /// did not is told in its turn, not once for every event.
    fn has_news(&self) -> bool {
        let Some(console) = &self.shared.console else {
            return false;
        };
        let (queued, taken) = *self.shared.told.lock().expect("told");
        taken && console.outbox.queued() != queued
    }

    async fn answered(&self, answer: Answer) -> Duration {
        let shared = &self.shared;
        let was = std::mem::replace(&mut *shared.console_paused.lock().expect("paused"), answer.paused);
        if was != answer.paused {
            self.keep_pause(answer.paused);
        }
        // The console sends a command until it has its result, and stops for a test run that ended or was cancelled
        // there: one that waits for room and is not in this answer is not wanted any more.
        if let Some((id, wanted)) = shared.test_run.lock().expect("test run").as_ref()
            && !answer.commands.iter().any(|command| &command.id == id)
        {
            wanted.store(false, Ordering::SeqCst);
        }
        self.apply_pause();
        self.request_queue(answer.queue);
        shared
            .machines
            .make_room_for(answer.make_room_for.as_deref().and_then(Size::from_label));
        // A misdirected probe list must never make a trusted host or a Mac contact a game server.
        if shared.config.os == Some(Os::Linux)
            && shared.config.policy.trusted.is_none()
            && let Some(targets) = shared.probes.answered(&answer, Instant::now())
        {
            let service = self.handle();
            let at = iso(secs(shared.clock.now()));
            tokio::spawn(async move {
                let results = probes::look(targets, cf_a2s::TIMEOUT, at).await;
                service.shared.probes.finished(results);
            });
        }
        self.heard_chase(answer.chase.as_ref());
        for command in answer.commands {
            // A result names its command by the id. One the console would not read back cannot be answered, and a
            // result it refuses would hold up every report after it: such a command is not done at all.
            if command.id.is_empty() || command.id.encode_utf16().count() > cf_console_client::RESULT_ID_MAX {
                tracing::warn!(kind = %cut(command.kind, 50), "a command of the console has no id a result can name");
                continue;
            }
            // Under way first: a command's result is in before it is no longer under way, so a command that was
            // taken is one or the other whenever the update ends meanwhile.
            let under_way = shared.update.lock().expect("update").command.as_deref() == Some(&command.id)
                || shared
                    .test_run
                    .lock()
                    .expect("test run")
                    .as_ref()
                    .is_some_and(|(id, _)| id == &command.id);
            let (done, full) = {
                let results = shared.results.lock().expect("results");
                (
                    results.iter().any(|result| result.id == command.id),
                    results.len() >= cf_console_client::MAX_RESULTS,
                )
            };
            if done || under_way || self.restart_requested() {
                continue;
            }
            // Taken only while its result fits in the next report: the console sends the command again with the
            // answer to that report, which takes the results that wait.
            if full {
                tracing::info!(id = %command.id, "a command of the console waits for room for its result");
                continue;
            }
            tracing::info!(id = %command.id, kind = %command.kind, "a command of the console");
            if command.kind == log_tail::KIND
                && let Some(path) = &shared.log_file
            {
                let (ok, message, log) = log_tail::answer(path.clone(), command.args.as_ref()).await;
                self.push_result_with(command.id, ok, message, log);
                continue;
            }
            // An update says what came of it when it is over.
            let Some((ok, message)) = self.command(&command).await else {
                continue;
            };
            self.push_result(command.id, ok, message);
            if command.kind == "restart" && ok {
                // Said and kept first: the Runner that starts reports it, and does not restart again.
                self.restart();
            }
        }
        Duration::from_secs(answer.report_every.clamp(1, 600))
    }

    /// Does one command of the console's, and says what came of it; an update says so when it is over. Only what
    /// this Runner can do today is done; the rest is answered as not done, so that the console's page says so
    /// instead of waiting.
    async fn command(&self, command: &Command) -> Option<(bool, String)> {
        Some(match command.kind.as_str() {
            "restart" if self.update_under_way() => (
                false,
                "an update is under way; it starts the Runner again itself".into(),
            ),
            "restart" if self.shared.applying.lock().expect("applying").under_way => (
                false,
                "the Runner waits for its machines to end to start again on new settings; it starts again itself"
                    .into(),
            ),
            "restart" => (
                true,
                format!(
                    "{} ends and its service manager starts it again",
                    self.shared.config.version
                ),
            ),
            "update" => return self.update(&command.id, Ok(None)),
            "update-to" => {
                return self.update(&command.id, commit_from_args(command.args.as_ref()).map(Some));
            }
            "stop-runner" => {
                let name = command
                    .args
                    .as_ref()
                    .and_then(|args| args.get("name").or_else(|| args.get("runner")))
                    .and_then(|name| name.as_str());
                let Some(name) = name else {
                    return Some((false, "the command names no Actions runner".into()));
                };
                let stands = self
                    .shared
                    .machines
                    .snapshot()
                    .machines
                    .iter()
                    .any(|machine| machine.runner == name);
                if !stands {
                    return Some((false, format!("{name} is not on this host")));
                }
                self.shared.machines.stop(crate::names::job_name(name));
                (true, format!("{name} is being stopped"))
            }
            "settings" => return Some(self.change_settings(command)),
            "test-run" => return self.test_run(command),
            kind => (false, format!("this Runner does not do `{kind}` yet")),
        })
    }

    /// The kinds of command this Runner does, for the console to offer no other. `pause` and `resume` are the
    /// console's `paused` in each answer, which every Runner on every system takes: no new job, running ones finish.
    fn commands(&self) -> Vec<String> {
        let shared = &self.shared;
        let mut kinds = vec!["pause", "resume", "restart", "stop-runner"];
        if let Some(updates) = &shared.updates {
            if updates.updates_from().takes_head() {
                kinds.push("update");
            }
            kinds.push("update-to");
        }
        if shared.settings.is_some() {
            kinds.push("settings");
        }
        if shared.log_file.is_some() {
            kinds.push(log_tail::KIND);
        }
        // A trusted host runs main's own jobs and nothing else, a test run neither.
        if shared.console.is_some() && shared.config.policy.trusted.is_none() {
            kinds.push("test-run");
        }
        kinds.into_iter().map(str::to_string).collect()
    }

    /// Starts a test run's machine ([`crate::test_run`]), or says at once why none starts. One that waits for room says
    /// what came of it when its wait is over: the report loop never waits with it.
    fn test_run(&self, command: &Command) -> Option<(bool, String)> {
        let shared = &self.shared;
        let console = shared
            .console
            .as_ref()
            .map_or("", |console| console.client.base());
        let run = match TestRun::from_args(command.args.as_ref(), console) {
            Ok(run) => run,
            Err(why) => return Some((false, why)),
        };
        let runner = run.runner();
        // The console sends a command again until it has its result: a Runner that died between the start and the
        // result finds the machine it started, even once a check since refuses Docker.
        if shared.machines.knows(&runner) {
            return Some((true, format!("started {runner}")));
        }
        if shared.config.policy.trusted.is_some() {
            return Some((
                false,
                "never: a trusted host runs main's own jobs and no test run".into(),
            ));
        }
        if run.docker
            && let Some(why) = self.docker_refused()
        {
            // The console hands the run on to another machine.
            return Some((false, format!("never: {why}")));
        }
        let busy = if let Some(why) = self.job_disks_refused() {
            // A volume that comes back takes runs again.
            Some(format!("{JOB_DISKS_NOT_READY}: {why}"))
        } else if self.update_under_way() {
            Some("an update is under way".to_string())
        } else if shared.applying.lock().expect("applying").under_way {
            Some("the Runner waits to start again on new settings".to_string())
        } else {
            shared
                .test_run
                .lock()
                .expect("test run")
                .is_some()
                .then(|| "a test run waits for room on this host".to_string())
        };
        if let Some(why) = busy {
            return Some((false, format!("busy: {why}")));
        }
        if let Err(why) = run.timeout_within(shared.machines.deadline()) {
            return Some((false, format!("never: {why}")));
        }
        let other = shared.machines.test_run_on();
        match test_run::admit(&*shared.machines, &run, other.as_deref()) {
            Admission::Start(ticket) => Some(self.start_test_run(ticket, &run)),
            Admission::Busy(why) => Some((false, format!("busy: {why}"))),
            Admission::Never(why) => Some((false, format!("never: {why}"))),
            Admission::Waits(ticket) => {
                tracing::info!(%runner, wait_s = run.wait_s, "a test run waits for room");
                let wanted = Arc::new(AtomicBool::new(true));
                *shared.test_run.lock().expect("test run") = Some((command.id.clone(), wanted.clone()));
                let service = self.handle();
                let id = command.id.clone();
                tokio::spawn(async move {
                    let wait = Duration::from_secs(run.wait_s);
                    let waited = test_run::wait_turn(&*service.shared.machines, ticket, wait, || {
                        wanted.load(Ordering::SeqCst)
                    })
                    .await;
                    let result = match waited {
                        Waited::Ready => Some(service.start_test_run(ticket, &run)),
                        Waited::RanOut => Some((false, format!("busy: no room within {}s", run.wait_s))),
                        // The console asks no more: nothing is said to it of this run.
                        Waited::Withdrawn => {
                            tracing::info!(%id, "the console no longer sends a test run that waited; its place is given back");
                            None
                        }
                    };
                    // The result is in before the run no longer waits, as `answered` reads them.
                    let mut waiting = service.shared.test_run.lock().expect("test run");
                    if let Some((ok, message)) = result {
                        service.push_result(id, ok, message);
                    }
                    *waiting = None;
                });
                None
            }
        }
    }

    /// Why no macOS job comes to this host now: no macOS settings, not looked at yet, or what the last look found
    /// missing. None while it runs them.
    fn macos_refused(&self) -> Option<String> {
        self.shared.config.policy.macos.as_ref()?;
        self.shared.macos.lock().expect("macos").refused()
    }

    /// Why no Linux job comes to this host now: its job disks' own folder not looked at yet, or what the last look
    /// found wrong with it. None while it is ready, and on a host whose job disks are in the state folder.
    fn job_disks_refused(&self) -> Option<String> {
        self.shared.config.policy.job_disks.as_ref()?;
        self.shared.job_disks.lock().expect("job disks").refused()
    }

    /// What the report says of macOS jobs: none on a host without macOS settings.
    fn macos_status(&self) -> Option<cf_console_client::MacOsStatus> {
        self.shared.config.policy.macos.as_ref()?;
        let look = self.shared.macos.lock().expect("macos");
        Some(match look.found.as_ref()? {
            Ok(image) => cf_console_client::MacOsStatus {
                ok: true,
                image: Some(image.clone()),
                why: None,
            },
            Err(why) => cf_console_client::MacOsStatus {
                ok: false,
                image: None,
                why: Some(cut(why.clone(), MACOS_WHY_MAX)),
            },
        })
    }

    /// Looks whether this host runs macOS jobs ([`cf_vmhost::macos::check`]): the store's volume mounted, the store
    /// there, its image installed, verified and no newer than this Mac. Each look, whatever the image, what macOS jobs
    /// whose vm-host is gone left is ended and removed first, so a machine left running holds none of Apple's two
    /// places and no registration outlives its job. See [`Service::look_on_thread`] for when and how.
    pub fn look_at_macos(&self) -> Option<std::thread::JoinHandle<()>> {
        let macos = self.shared.config.policy.macos.as_ref()?;
        let settings = macos.clone();
        self.look_on_thread(
            |shared| &shared.macos,
            &MACOS_LOOK,
            &macos.store,
            move |shared| {
                // First, whatever the image: a vm-host killed while its Runner runs leaves its machine, its clones
                // and its registration, which may hold one of Apple's two places; no macOS set is offered before
                // they are gone. The sweep leaves a store that is not there or not this user's alone.
                for said in cf_vmhost::macos::sweep(&cf_vmhost::macos::MacStore::new(&settings.store)) {
                    tracing::warn!(%said, "what a macOS job left");
                }
                let (volumes, host) = &shared.config.macos_host;
                cf_vmhost::macos::check(&settings, volumes, host.as_deref())
                    .map(|manifest| format!("{} (macOS {})", manifest.version, manifest.macos_version))
            },
        )
    }

    /// Looks whether the job disks' own folder takes Linux jobs' disks now ([`cf_vmhost::JobDisks::ready`]): its
    /// volume mounted, the folder there, this user's alone, on APFS. While it does not, no Linux label set is offered
    /// and the report's discovery error says why; once it does again, they are, without a restart. Each look that
    /// finds it ready marks it as skipped by Time Machine and removes what jobs whose vm-host is gone left there. See
    /// [`Service::look_on_thread`] for when and how.
    pub fn look_at_job_disks(&self) -> Option<std::thread::JoinHandle<()>> {
        let job_disks = self.shared.config.policy.job_disks.as_ref()?;
        let disks = job_disks.clone();
        self.look_on_thread(
            |shared| &shared.job_disks,
            &JOB_DISKS_LOOK,
            &job_disks.dir,
            move |shared| {
                disks.ready()?;
                // Skipped by Time Machine, as the state folder is: every job rewrites its disk.
                #[cfg(target_os = "macos")]
                if let Err(error) = cf_host_macos::exclude_from_backup(&disks.dir) {
                    tracing::warn!(%error, folder = %disks.dir.display(), "the job disks' folder stays in Time Machine's backups");
                }
                for said in shared.machines.vms().sweep_job_disks() {
                    tracing::warn!(%said, "what a Linux job left");
                }
                Ok(disks.dir.display().to_string())
            },
        )
    }

    /// A look of `which` with `work` on a thread of its own, which this returns, when one is due: at most every
    /// [`ServiceConfig::look_every`]. When the answer changes, the label sets are read again and the log says why.
    ///
    /// The caller does not wait for the thread: macOS may hold an open on a volume for good, and the loop that calls
    /// this also reports, looks at GitHub and ends on a signal. A look with no answer
    /// [`ServiceConfig::look_answer`] after it began is a `folder` that does not answer, which a call
    /// meanwhile says, and no other look starts until it ends.
    fn look_on_thread(
        &self,
        which: fn(&Shared<H, V>) -> &Mutex<VolumeLook>,
        of: &'static LookOf,
        folder: &Path,
        work: impl FnOnce(&Shared<H, V>) -> Result<String, String> + Send + 'static,
    ) -> Option<std::thread::JoinHandle<()>> {
        let shared = &self.shared;
        let now = shared.clock.now();
        let mut look = which(shared).lock().expect("look");
        if let Some(began) = look.under_way {
            let answer = shared.config.look_answer;
            let silent = || {
                format!(
                    "{} {} does not answer within {answer:?}: {HELD_BY_MACOS}",
                    of.what,
                    folder.display()
                )
            };
            if !look.answered && began.elapsed() >= answer && look.take(Err(silent()), of) {
                shared.rediscover.notify_one();
            }
            return None;
        }
        if look
            .at
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|since| since < shared.config.look_every)
        {
            return None;
        }
        look.at = Some(now);
        look.under_way = Some(Instant::now());
        look.answered = false;
        drop(look);
        let looking = Arc::clone(shared);
        let spawned = std::thread::Builder::new().name(of.thread.into()).spawn(move || {
            let shared = &*looking;
            // However the thread ends, a panic included, the look is no longer under way: the next one starts.
            let _ended = LookEnds(which(shared));
            let found = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| work(shared)))
                .unwrap_or_else(|_| Err(format!("the look at {} failed: see the Runner's log", of.what)));
            if which(shared).lock().expect("look").take(found, of) {
                shared.rediscover.notify_one();
            }
        });
        match spawned {
            Ok(thread) => Some(thread),
            Err(error) => {
                let mut look = which(shared).lock().expect("look");
                look.under_way = None;
                if look.take(
                    Err(format!("{} is not looked at: no thread ({error})", of.what)),
                    of,
                ) {
                    shared.rediscover.notify_one();
                }
                None
            }
        }
    }

    /// Why nothing Docker comes to this host: its last Docker check failed. None while it passed, and before the
    /// first one ended: Docker is unknown then, not refused.
    fn docker_refused(&self) -> Option<String> {
        self.shared.machines.docker_refusal()
    }

    /// Boots the Docker check's machine when one is due ([`crate::docker_check`]): at the start, once the budget gives
    /// it a slot, and every six hours while it fails. Not while one stands, nor while an update or new settings wait
    /// to start the Runner again; the budget refuses its slot while the host is paused or draining. When the check's
    /// answer changes what the host serves, the label sets are read again.
    pub fn look_at_docker(&self) {
        let shared = &self.shared;
        let machines = &shared.machines;
        let refused = self.docker_refused().is_some();
        if shared.docker_refused.swap(refused, Ordering::SeqCst) != refused {
            shared.rediscover.notify_one();
        }
        // A trusted host gives no job Docker, so it has nothing to check.
        // Nor while the job disks' folder takes no disk: the check's machine would fail for that, not for Docker.
        if shared.config.policy.trusted.is_some()
            || self.job_disks_refused().is_some()
            || machines.probing()
            || self.restart_requested()
            || self.update_under_way()
            || shared.applying.lock().expect("applying").under_way
            || !machines.docker_check_due(secs(shared.clock.now()))
        {
            return;
        }
        let settings = machines.settings();
        let Some(size) = Size::ALL.into_iter().find(|&size| settings.can_run(size).is_ok()) else {
            return;
        };
        if let Err(why) = machines.start_docker_probe(size) {
            tracing::debug!(%why, "the Docker check waits for a slot");
        }
    }

    /// Starts a test run's machine on its slot, which goes back when none starts.
    fn start_test_run(&self, ticket: crate::traits::Ticket, run: &TestRun) -> (bool, String) {
        let machines = &self.shared.machines;
        // A run that waited for room may find that a check failed meanwhile.
        if run.docker
            && let Some(why) = self.docker_refused()
        {
            machines.release(ticket);
            return (false, format!("never: {why}"));
        }
        match machines.start_test_run(ticket, run) {
            Ok(runner) => (true, format!("started {runner}")),
            Err(error) => {
                machines.release(ticket);
                match error {
                    test_run::StartError::Closed => (false, format!("busy: {error}")),
                    test_run::StartError::Failed(_) => (false, error.to_string()),
                }
            }
        }
    }

    /// Writes the console's new settings into the settings file, which the Runner then takes up as it does any
    /// change of the file: no new job until the machines that stand are gone, then it starts again on them.
    fn change_settings(&self, command: &Command) -> (bool, String) {
        let Some(file) = self.shared.settings.clone() else {
            return (false, "this Runner has no settings file to write them to".into());
        };
        if self.update_under_way() {
            return (
                false,
                "an update is under way; send the settings once it is over".into(),
            );
        }
        let change = match SettingsChange::from_args(command.args.as_ref()) {
            Ok(change) => change,
            Err(why) => return (false, why),
        };
        match file.change(&change) {
            Err(why) => (false, crate::update::plain(&why)),
            Ok(Changed::Unchanged) => (true, "the Runner runs with these settings already".into()),
            Ok(Changed::Live(settings)) => match self.shared.machines.set_settings(*settings) {
                Ok(()) => {
                    tracing::info!(?change, "the console's new settings apply now");
                    (
                        true,
                        "the new settings apply now; machines that run keep what they were given".into(),
                    )
                }
                Err(error) => {
                    // The files took them, so the next start does: they now say other settings than run.
                    tracing::warn!(%error, "the budget refused the console's new settings; the Runner starts again on them");
                    file.not_taken_live();
                    self.look_at_settings();
                    (
                        true,
                        format!(
                            "the new settings are kept; the Runner starts again on them once no machine stands, as they could not apply at once: {error}"
                        ),
                    )
                }
            },
            Ok(Changed::AtStart) => {
                tracing::info!(
                    ?change,
                    "the console's new settings are kept; the Runner starts again on them"
                );
                self.look_at_settings();
                (
                    true,
                    "the new settings are kept; the Runner starts again on them once no machine stands"
                        .into(),
                )
            }
        }
    }

    /// The limits the `settings` command changes, as they are now; none without a settings file to change them in.
    fn limits(&self, settings: &cf_budget::Settings) -> Option<JobLimits> {
        let said = self.shared.settings.as_ref()?.said();
        let floor = settings.away.floor_bytes as f64 / settings.total_bytes.max(1) as f64 * 100.0;
        Some(JobLimits {
            max_jobs: settings.max_machines,
            idle_minutes: (settings.mode == cf_budget::Mode::Workstation)
                .then(|| u32::try_from(settings.idle_after.0 / 60_000).unwrap_or(u32::MAX)),
            min_free_memory_percent: (floor * 100.0).round() / 100.0,
            // Not rounded: hours that come back as they went are whole minutes again.
            max_job_hours: self.shared.machines.deadline().as_secs_f64() / 3600.0,
            labels: self.shared.config.policy.host_labels.clone(),
            only_labels: self.shared.config.policy.only_labels.clone(),
            repos: self.served_repos(),
            cpu_overcommit_percent: settings.can_overcommit.then_some(settings.cpu_overcommit_percent),
            ci_memory_gb: settings
                .ci_bytes
                .map(|bytes| (bytes as f64 / cf_budget::GIB as f64 * 100.0).round() / 100.0),
            ci_cpus: Some(settings.away.cpus),
            vcpus: cf_budget::Size::ALL
                .into_iter()
                .map(|size| (size.label().to_string(), settings.vcpus_of(size)))
                .collect(),
            sources: said.sources,
            host_values: said.host_values,
            console_settings_not_applied: said.not_applied,
        })
    }

    /// The repositories the report says the host serves: a trusted host's one repository, else the config's list
    /// (empty for every private repository the Runners App sees).
    fn served_repos(&self) -> Vec<String> {
        let policy = &self.shared.config.policy;
        match &policy.trusted {
            Some(trusted) => trusted.repository().map(|name| vec![name]).unwrap_or_default(),
            None => policy.repos.clone(),
        }
    }

    /// Starts an update in the background, to the head of the branch or to the commit asked for, or says at once
    /// why none starts, also when the command asks for no commit the Runner takes.
    fn update(&self, id: &str, commit: Result<Option<String>, String>) -> Option<(bool, String)> {
        let Some(updates) = self.shared.updates.clone() else {
            return Some((false, "this Runner has nowhere to update from".into()));
        };
        let commit = match commit {
            Ok(None) if !updates.updates_from().takes_head() => {
                return Some((false, crate::update::NO_HEAD.into()));
            }
            Ok(commit) => commit,
            Err(why) => return Some((false, why)),
        };
        if self.shared.applying.lock().expect("applying").under_way {
            return Some((
                false,
                "the Runner waits to start again on new settings; update once it has".into(),
            ));
        }
        {
            let mut update = self.shared.update.lock().expect("update");
            update.asked_at = Some(secs(self.shared.clock.now()));
            if update.command.is_some() {
                return Some((false, "an update is under way already".into()));
            }
            update.command = Some(id.to_string());
            let step = updates.updates_from().first_step();
            update.doing = Some(match &commit {
                Some(commit) => format!("updating to {commit}: {step}"),
                None => format!("updating: {step}"),
            });
        }
        let service = self.handle();
        let id = id.to_string();
        tokio::spawn(async move {
            let outcome = service.updating(&id, updates, commit).await;
            let mut update = service.shared.update.lock().expect("update");
            update.doing = None;
            match outcome {
                // Installed: the Runner that starts next says how it went.
                Ok(None) => {}
                // The result is in before the command is no longer under way, as `answered` reads them.
                Ok(Some(message)) => {
                    service.push_result(id, true, message);
                    update.command = None;
                    update.error = None;
                    update.failures = 0;
                }
                Err(message) => {
                    tracing::warn!(%message, "the update did not take; the Runner goes on as it was");
                    service.push_result(id, false, message.clone());
                    // Lifted before the update is no longer under way: new settings that waited for it may hold next.
                    service.shared.machines.hold_for_restart(false);
                    update.command = None;
                    update.error = Some((message, secs(service.shared.clock.now())));
                    update.failures = update.failures.saturating_add(1);
                }
            }
        });
        None
    }

    /// Builds, waits for the machines that stand to end, installs and ends the Runner. Answers what to tell the
    /// console when it is over without an install, `None` once the new program is in place.
    async fn updating(
        &self,
        id: &str,
        updates: Arc<dyn SelfUpdate>,
        commit: Option<String>,
    ) -> Result<Option<String>, String> {
        let shared = &self.shared;
        let began = Instant::now();
        let running = shared.config.version.clone();
        let asked_for_one = commit.is_some();
        let built = {
            let updates = updates.clone();
            tokio::task::spawn_blocking(move || updates.build(commit.as_deref()))
                .await
                .map_err(|error| format!("the build stopped: {error}"))??
        };
        let shares_contract = built.shares_contract();
        let built = built.version;
        if built == running {
            return Ok(Some(if asked_for_one {
                format!("{running} runs already: it is the commit asked for")
            } else {
                format!("{running} runs already: there is nothing newer")
            }));
        }
        // Every update waits for the machines to end, whether or not the build shares the contract (logged).
        tracing::info!(from = %running, to = %built, shares_contract, "an update is built; no new job until the machines that stand are gone");
        self.drained(&format!("updating to {built}"), began)
            .await
            .map_err(|waited| format!("{built} was not installed: {waited}"))?;
        shared.update.lock().expect("update").doing = Some(format!("updating to {built}: installing"));
        let pending = Pending {
            id: id.to_string(),
            from: running,
            to: built,
            starts: 0,
            failed: None,
        };
        tokio::task::spawn_blocking(move || updates.install(&pending))
            .await
            .map_err(|error| format!("the install stopped: {error}"))??;
        self.restart();
        Ok(None)
    }

    /// Takes no new job and waits for the machines that stand, and the jobs promised a slot, to be gone; the
    /// console's page says what it waits for, after `doing`. An error says what was still waited for when
    /// [`ServiceConfig::update_limit`] after `began` had passed. The hold stays: whoever asked lifts it.
    async fn drained(&self, doing: &str, began: Instant) -> Result<(), String> {
        let shared = &self.shared;
        shared.machines.hold_for_restart(true);
        loop {
            // A job promised a slot before the hold may still get a machine: it is waited for too, until it comes
            // or the promise runs out.
            let (standing, coming) = (shared.machines.unsettled(), shared.machines.coming());
            if standing + coming == 0 {
                break;
            }
            let plural = |n: usize, one: &str, more: &str| format!("{n} {}", if n == 1 { one } else { more });
            let machines = plural(standing, "machine to end", "machines to end");
            let jobs = plural(coming, "job that may still come", "jobs that may still come");
            let waits_for = match (standing, coming) {
                (_, 0) => machines,
                (0, _) => jobs,
                _ => format!("{machines} and {jobs}"),
            };
            if began.elapsed() >= shared.config.update_limit {
                return Err(format!(
                    "still waiting for {waits_for} after {}",
                    crate::update::spoken(shared.config.update_limit),
                ));
            }
            shared.update.lock().expect("update").doing = Some(format!("{doing}: waiting for {waits_for}"));
            tokio::time::sleep(shared.config.tick_every).await;
        }
        Ok(())
    }

    /// Looks at the settings file, and takes new settings up: no new job until the machines that stand are gone,
    /// then the Runner ends so that its service manager starts it again on them. Settings no Runner could start on
    /// are said once and change nothing; a wait that runs out gives up on that version of the file. Not while an
    /// update is under way, which starts the Runner again itself.
    pub fn look_at_settings(&self) {
        let Some(settings) = self.shared.settings.clone() else {
            return;
        };
        if self.restart_requested() || self.update_under_way() {
            return;
        }
        let mut applying = self.shared.applying.lock().expect("applying");
        if applying.under_way {
            return;
        }
        match settings.look() {
            SettingsLook::Same => *applying = Applying::default(),
            SettingsLook::Unusable { why } => {
                if applying.told.as_ref() != Some(&why) {
                    tracing::warn!(%why, "the settings file changed and no Runner could start on it; this one goes on as it is");
                    applying.warning = Some((unusable(&why), secs(self.shared.clock.now())));
                    applying.told = Some(why);
                }
            }
            SettingsLook::Changed { id } => {
                if applying.gave_up.as_ref() == Some(&id) {
                    return;
                }
                applying.under_way = true;
                applying.told = None;
                applying.warning = None;
                drop(applying);
                tracing::info!(
                    "new settings; no new job until the machines that stand are gone, then the Runner starts again on them"
                );
                let service = self.handle();
                tokio::spawn(async move { service.apply_settings(id, settings).await });
            }
        }
    }

    async fn apply_settings(&self, id: String, settings: Arc<dyn SettingsFile>) {
        let shared = &self.shared;
        let waited = self.drained("applying new settings", Instant::now()).await;
        // The file once more: what the next Runner reads is what it is now.
        let now = secs(shared.clock.now());
        let left = match (waited, settings.look()) {
            (Ok(()), SettingsLook::Changed { .. }) => {
                tracing::info!("the machines are gone; the Runner starts again on the new settings");
                self.restart();
                return;
            }
            (Ok(()), SettingsLook::Same) => {
                tracing::info!("the settings are as the Runner started with again; it goes on");
                Applying::default()
            }
            (Ok(()), SettingsLook::Unusable { why }) => {
                tracing::warn!(%why, "the settings file changed again and no Runner could start on it; this one goes on as it is");
                Applying {
                    warning: Some((unusable(&why), now)),
                    told: Some(why),
                    ..Applying::default()
                }
            }
            (Err(waited), _) => {
                tracing::warn!(%waited, "new settings were not taken up; the Runner goes on with the ones it has until the file changes again");
                Applying {
                    gave_up: Some(id),
                    warning: Some((format!("new settings were not taken up: {waited}"), now)),
                    ..Applying::default()
                }
            }
        };
        shared.update.lock().expect("update").doing = None;
        shared.machines.hold_for_restart(false);
        *shared.applying.lock().expect("applying") = left;
    }

    /// Runs the service until `stop` is set: the machines' tick every second, a look at GitHub's repositories now
    /// and then, the sweep of registrations, the reports. Then it stops taking jobs and closes its sessions; the
    /// machines that stand go on and are found by the Runner that starts next.
    pub async fn run(&self, mut stop: Shutdown) {
        let config = &self.shared.config;
        let machines = self.shared.machines.clone();
        let (tick_stop, mut ticking) = cf_scaleset::shutdown();
        let every = config.tick_every;
        let ticks = tokio::spawn(async move {
            let mut timer = tokio::time::interval(every);
            timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                tokio::select! {
                    () = ticking.wait() => return,
                    _ = timer.tick() => {}
                }
                // A look at every vm-host: it may wait on a socket, so it has a thread of its own.
                let machines = machines.clone();
                if let Err(error) = tokio::task::spawn_blocking(move || machines.tick()).await {
                    tracing::error!(%error, "a tick failed");
                }
            }
        });
        // The looks at GitHub go on beside the loop: one that waits on GitHub holds up no report and no stop.
        // Before the first look at GitHub: no macOS set is offered before the store is known to be there, nor a Linux
        // one before the job disks' folder is, and what jobs of a Runner before left there is gone.
        self.look_at_macos();
        self.look_at_job_disks();
        let (looks_stop, looking) = cf_scaleset::shutdown();
        let (initial, first_report) = tokio::sync::oneshot::channel();
        let mut initial = Some(initial);
        let service = self.handle();
        let looks = tokio::spawn(async move {
            // Let the first report select the source of jobs before discovery opens any listeners.
            // A console that does not answer cannot hold up the direct path indefinitely.
            if service.shared.console.is_some() && service.shared.config.policy.trusted.is_none() {
                let _ = tokio::time::timeout(Duration::from_secs(3), first_report).await;
            }
            service.look_now_and_then(looking).await;
        });
        let mut sweep = tokio::time::interval(config.sweep_every);
        let mut settings = tokio::time::interval(config.settings_every);
        settings.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut report = Box::pin(tokio::time::sleep(Duration::ZERO));
        let mut news = tokio::time::interval(config.tick_every);
        news.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                () = stop.wait() => break,
                () = self.shared.restarting.notified() => {
                    tracing::info!("the Runner ends to start again");
                    break;
                }
                _ = sweep.tick() => self.sweep().await,
                _ = settings.tick() => self.look_at_settings(),
                () = &mut report => {
                    let next = self.report().await;
                    if let Some(sent) = initial.take() { let _ = sent.send(()); }
                    report.as_mut().reset(tokio::time::Instant::now() + next);
                }
                // A job that was queued, started or ended is on the console's page within a moment, not with
                // the next report in its turn.
                _ = news.tick() => {
                    let snapshot = self.look_at_holds();
                    self.look_at_docker();
                    self.look_at_macos();
                    self.look_at_job_disks();
                    self.watch_stall(&self.sets(), &snapshot);
                    if self.has_news() {
                        let next = self.report().await;
                        report.as_mut().reset(tokio::time::Instant::now() + next);
                    }
                }
            }
        }
        looks_stop.trigger();
        if let Err(error) = looks.await {
            tracing::error!(%error, "the looks at GitHub failed");
        }
        self.shutdown().await;
        tick_stop.trigger();
        let _ = ticks.await;
    }

    /// [`Service::discover`] every [`ServiceConfig::discover_every`] and [`Service::look_at_queue`] in its turn
    /// ([`Service::look_at_queue_if_due`]), one at a time, until `stop`. A look under way when it comes is given up:
    /// the shutdown that follows closes every scale set anyway.
    async fn look_now_and_then(self, mut stop: Shutdown) {
        let config = &self.shared.config;
        let mut discover = tokio::time::interval(config.discover_every);
        let mut queue = tokio::time::interval(config.tick_every);
        queue.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let trusted = config.policy.trusted.is_some();
        let mut ask = tokio::time::interval(config.trusted_every);
        ask.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let looks = async {
            loop {
                // Once a rate limit GitHub refused a read for resets, the next discovery comes then.
                let retry = self
                    .next_retry()
                    .map(|at| at.duration_since(self.shared.clock.now()).unwrap_or_default());
                tokio::select! {
                    () = tokio::time::sleep(retry.unwrap_or_default()), if retry.is_some() => {
                        self.discover().await;
                        discover.reset();
                    }
                    // A discovery reads the queue too, when it reads it: the next read is a whole interval away.
                    _ = discover.tick() => self.discover().await,
                    () = self.shared.rediscover.notified() => {
                        self.discover().await;
                        discover.reset();
                    }
                    _ = queue.tick() => self.look_at_queue_if_due().await,
                    _ = ask.tick(), if trusted => self.ask_trusted().await,
                }
            }
        };
        tokio::select! {
            () = stop.wait() => {}
            () = looks => {}
        }
    }

    /// Ends every scale set's listener and every open session at GitHub, all at once. The sessions are ended here,
    /// not left to the listeners: one busy with a message, stuck, or gone after a panic would otherwise keep its
    /// session open, and GitHub refuses the next Runner's for some 25 minutes. Every end is given
    /// [`SESSIONS_END_WITHIN`] in all, however slow GitHub or the console is, so a stop with 30 s to go (a spot VM's
    /// notice) always gets that far; a session not ended by then stays recorded, and the Runner that starts next
    /// ends it. The listeners are then given [`LISTENERS_END_WITHIN`] to end; one in the middle of a message finds
    /// its session gone, and the jobs it had not yet acquired stay queued at GitHub for the next session.
    async fn end_sessions(&self) {
        let serving = std::mem::take(&mut *self.shared.serving.lock().expect("serving"));
        for serving in serving.values() {
            serving.stop.trigger();
        }
        let open = std::mem::take(&mut *self.shared.open.lock().expect("open"));
        let began = tokio::time::Instant::now();
        let ends: Vec<_> = open
            .into_iter()
            .map(|(name, session)| {
                let id = session.session_id();
                (name, id, tokio::spawn(async move { session.close().await }))
            })
            .collect();
        for (name, id, mut end) in ends {
            match tokio::time::timeout_at(began + SESSIONS_END_WITHIN, &mut end).await {
                Ok(Ok(result)) => forget_ended(&self.shared.sessions, &name, &id, result),
                Ok(Err(error)) => {
                    tracing::warn!(set = %name, %error, "the session's end failed; the Runner that starts next ends it");
                }
                Err(_) => {
                    end.abort();
                    tracing::warn!(
                        set = %name, within = ?SESSIONS_END_WITHIN,
                        "GitHub did not end the session in time; the Runner that starts next ends it"
                    );
                }
            }
        }
        for (name, serving) in serving {
            if tokio::time::timeout_at(began + LISTENERS_END_WITHIN, serving.task)
                .await
                .is_err()
            {
                tracing::warn!(set = %name, "a listener did not end in time");
            }
        }
    }

    /// Stops taking jobs, ends every session at GitHub and tells the console once more. Machines are left as
    /// they are.
    pub async fn shutdown(&self) {
        self.shared.machines.drain();
        self.shared.ending.store(true, Ordering::SeqCst);
        self.end_sessions().await;
        self.sweep().await;
        if self.shared.console.is_some() {
            let _ = tokio::time::timeout(Duration::from_secs(10), self.report()).await;
        }
    }
}

/// How long a stop waits in all for GitHub to end the Runner's sessions, all at once: a delete takes about a second
/// through the console, and a spot VM's notice is 30 s, in which the sweep and the last report come after.
pub const SESSIONS_END_WITHIN: Duration = Duration::from_secs(5);

/// How long a stop waits in all for the listeners to finish the message each has in hand.
const LISTENERS_END_WITHIN: Duration = Duration::from_secs(10);

/// How long a start waits for GitHub to end a session a Runner before left recorded, retries included, before it
/// opens a new one anyway.
pub const RECORDED_END_WITHIN: Duration = Duration::from_secs(10);

/// Forgets the record of the session of the scale set `name` once GitHub ended it or had it no more; else keeps it,
/// so that the next try, or the Runner that starts next, ends it.
fn forget_ended(book: &SessionBook, name: &str, session_id: &str, result: Result<(), cf_scaleset::Error>) {
    match result {
        Ok(()) => tracing::info!(set = %name, "the session is closed"),
        Err(error) if error.is_not_found() => {
            tracing::info!(set = %name, "the session was closed already");
        }
        Err(error) => {
            tracing::info!(set = %name, %error, "the session could not be closed; it stays recorded and expires by itself");
            return;
        }
    }
    if let Err(error) = book.remove_session(name, session_id) {
        tracing::warn!(set = %name, %error, "the closed session's record stays");
    }
}

/// Ends the session of the scale set `name` (GitHub's `set_id`) that a Runner before recorded and could not end,
/// before a new one opens: GitHub refuses a new one while it lasts. Bounded by [`RECORDED_END_WITHIN`]; whatever
/// GitHub answers, the start goes on. Says why when the recorded session may still be open.
async fn end_recorded(
    book: &SessionBook,
    client: &ScaleSetClient,
    name: &str,
    repo: &str,
    set_id: i64,
) -> Option<String> {
    let record = match book.read(name) {
        Recorded::Nothing => return None,
        Recorded::Unusable(why) => {
            // Left as it is, for a newer build that may read it after a step back; the next session's replaces it.
            tracing::warn!(set = %name, %why, "a session record this Runner cannot use is passed over");
            return None;
        }
        Recorded::Session(record) => record,
    };
    if record.scale_set_id != set_id || record.repo != repo {
        // The scale set was made anew: its sessions went with the one before.
        tracing::info!(set = %name, "a session recorded of a scale set GitHub has no more is forgotten");
        if let Err(error) = book.remove_session(name, &record.session_id) {
            tracing::warn!(set = %name, %error, "the forgotten session's record stays");
        }
        return None;
    }
    tracing::info!(set = %name, "a session a Runner before left open is ended before a new one opens");
    match tokio::time::timeout(
        RECORDED_END_WITHIN,
        client.delete_session(set_id, &record.session_id),
    )
    .await
    {
        Ok(result) => {
            let why = match &result {
                Err(error) if !error.is_not_found() => Some(format!(
                    "the session a Runner before left open could not be ended: {error}"
                )),
                _ => None,
            };
            forget_ended(book, name, &record.session_id, result);
            why
        }
        Err(_) => {
            tracing::info!(set = %name, "the recorded session stays recorded");
            Some(format!(
                "GitHub did not end the session a Runner before left open within {} s",
                RECORDED_END_WITHIN.as_secs()
            ))
        }
    }
}

/// What a scale set's listener remembers between its tries to open a session, for the console's page.
#[derive(Default)]
struct Waiting {
    /// Since when it tries while GitHub refuses it a session because one of before is open.
    since: Option<i64>,
    /// Why the session a Runner before recorded may still be open.
    unended: Option<String>,
}

/// Words for how long a session of before has been waited for.
fn waited_words(secs: i64) -> String {
    match secs.max(0) {
        s if s < 120 => format!("{s} s"),
        s => format!("{} min", s / 60),
    }
}

/// What the last report of a Runner that ends to start again says it serves.
const ENDS_TO_START_AGAIN: &str = "the Runner ends; the one that starts next serves them again";

/// What the last report of a Runner stopped from outside says it serves: its machine shuts down, or its service
/// manager stopped it, and nothing here says another Runner follows.
const STOPS: &str = "the Runner stopped: its machine shuts down or its service was stopped";

/// One scale set's listener, for as long as it is wanted: the scale set is made, a session opened, and the scaler
/// hears its messages; a session that fails is opened again after a wait.
async fn serve<H: Host + Send + 'static, V: Vms + 'static>(
    shared: Arc<Shared<H, V>>,
    client: ScaleSetClient,
    state: Arc<Mutex<SetState>>,
    stop: Shutdown,
) {
    let bell = shared.nudge.subscribe();
    let (name, labels, size, capped, cache, repo) = {
        let state = state.lock().expect("set");
        (
            state.name.clone(),
            state.labels.clone(),
            state.size,
            state.capped,
            state.cache.clone(),
            state.repo.clone(),
        )
    };
    let (first, longest, healthy) = shared.config.backoff;
    let session_stop = stop.clone();
    let waiting: Arc<Mutex<Waiting>> = Arc::default();
    // A session whose close failed (the console's limit, a network gone) is still open at GitHub, which opens no other
    // for the scale set until it drops that one by itself: it is closed before the next one opens.
    let unclosed: Arc<Mutex<Option<MessageSession>>> = Arc::default();
    supervise(
        stop,
        Backoff::new(first, longest, healthy),
        || {
            let (shared, client, state, bell) = (shared.clone(), client.clone(), state.clone(), bell.clone());
            let (name, labels, repo, stop) = (name.clone(), labels.clone(), repo.clone(), session_stop.clone());
            let cache = cache.clone();
            let waiting = waiting.clone();
            let unclosed = unclosed.clone();
            async move {
                let leftover = unclosed.lock().expect("unclosed").take();
                if let Some(old) = leftover {
                    match old.close().await {
                        Ok(()) | Err(cf_scaleset::Error::SessionLost(_)) => {
                            forget_ended(&shared.sessions, &name, &old.session_id(), Ok(()));
                        }
                        // GitHub would refuse the next session while this one is open: closing it is tried again
                        // after the wait.
                        Err(error) if error.is_transient() => {
                            *unclosed.lock().expect("unclosed") = Some(old);
                            return Err(error);
                        }
                        Err(error) => {
                            tracing::info!(
                                set = %name, %error,
                                "the session of before could not be closed; it expires by itself"
                            );
                        }
                    }
                }
                let set = client.ensure_scale_set(&name, &labels).await?;
                state.lock().expect("set").id = set.id;
                tracing::info!(
                    set = %name, id = set.id, %repo, labels = %labels.join(","), size = size.label(),
                    "a scale set at GitHub"
                );
                let registry = SetRegistry::of_set(client.clone(), set.id);
                let machines = shared.machines.clone();
                reconcile(&registry, &shared.roster, &repo, set.id, |runner, answer| {
                    machines.answered(runner, answer);
                })
                .await;
                let tried = secs(shared.clock.now());
                waiting.lock().expect("waiting").since.get_or_insert(tried);
                let unended = end_recorded(&shared.sessions, &client, &name, &repo, set.id).await;
                waiting.lock().expect("waiting").unended = unended;
                let session = client.open_session(set.id).await?;
                *waiting.lock().expect("waiting") = Waiting::default();
                let session_id = session.session_id();
                // Recorded before anything else, so that a Runner that dies from here on leaves it to the next one.
                if let Err(error) = shared.sessions.write(&name, &SessionRecord::new(&repo, set.id, &session_id)) {
                    tracing::warn!(set = %name, %error, "the open session could not be recorded");
                }
                shared.open.lock().expect("open").insert(name.clone(), session.clone());
                tracing::info!(set = %name, "a session is open: the Runner listens for this scale set's jobs");
                let slots: Arc<dyn Slots> = if first::goes_first(&shared.config.policy.first_labels, &labels) {
                    tracing::info!(
                        set = %name, labels = %labels.join(","),
                        "this scale set's jobs go first: before every other job in line, with room for one machine \
                         beyond the counts"
                    );
                    Arc::new(First::new(machines.clone()))
                } else {
                    machines.clone()
                };
                let mut scaler = Scaler::new(
                    ScalerConfig {
                        scale_set_id: set.id,
                        repo,
                        machine: shared.config.machine.clone(),
                        size,
                        capped,
                        reach: Reach::of(&LabelSet::new(&labels)),
                        first_labels: shared.config.policy.first_labels.clone(),
                        cache,
                    },
                    session.clone(),
                    registry,
                    machines.clone(),
                    slots,
                    shared.roster.clone(),
                    shared.clock.clone(),
                )
                .with_events(machines.clone())
                .with_out_of_memory_check({
                    let machines = machines.clone();
                    Arc::new(move |runner| machines.was_out_of_memory(runner))
                });
                let (statistics, never, room) =
                    (scaler.statistics_handle(), scaler.never_handle(), scaler.room_handle());
                {
                    let mut state = state.lock().expect("set");
                    state.error = None;
                    state.error_at = None;
                }
                let watch = {
                    let (state, clock) = (state.clone(), shared.clock.clone());
                    move |capacity: Option<usize>| {
                        let mut state = state.lock().expect("set");
                        state.statistics.clone_from(&statistics.lock().expect("statistics"));
                        state.never.clone_from(&never.lock().expect("never"));
                        // The room the next poll offers GitHub beyond the jobs it counts as assigned here, or the
                        // room another scale set's poll offers while this one waits its turn: the offer goes round the
                        // scale sets with jobs queued, and a clock that began again at each turn would never reach
                        // [`held::HELD_AFTER`]. A place in line is none, so a full host names no job held back from it.
                        let assigned = state.statistics.as_ref().map_or(0, Statistics::assigned);
                        let room = *room.lock().expect("room");
                        state.room_since = match (capacity, room) {
                            (Some(capacity), Room::Offered) if capacity > assigned => {
                                state.room_since.or_else(|| Some(clock.now()))
                            }
                            (Some(_), Room::Elsewhere) => state.room_since.or_else(|| Some(clock.now())),
                            _ => None,
                        };
                    }
                };
                let listened = listen_nudged(&session, &mut Watched(&mut scaler, &watch), stop, &bell).await;
                drop(scaler);
                // No poll offers room until the next session's first.
                state.lock().expect("set").room_since = None;
                // Unless the stop took it to end it with the others.
                let ours = {
                    let mut open = shared.open.lock().expect("open");
                    match open.get(&name) {
                        Some(listed) if listed.session_id() == session_id => open.remove(&name),
                        _ => None,
                    }
                };
                if ours.is_some() {
                    let result = session.close().await;
                    if result.as_ref().is_err_and(|e| !e.is_not_found()) {
                        *unclosed.lock().expect("unclosed") = Some(session);
                    }
                    forget_ended(&shared.sessions, &name, &session_id, result);
                }
                listened
            }
        },
        |error, wait| {
            tracing::warn!(set = %name, %error, wait = ?wait, "a listener failed; it starts again");
            let now = secs(shared.clock.now());
            let mut waiting = waiting.lock().expect("waiting");
            let said = if matches!(error, cf_scaleset::Error::SessionExists) {
                // Counted from the first try to open one, the end of a recorded session included.
                let since = *waiting.since.get_or_insert(now);
                let mut said = format!("{error} (waited {} so far)", waited_words(now - since));
                if let Some(why) = &waiting.unended {
                    said.push_str(&format!("; {why}"));
                }
                said
            } else {
                waiting.since = None;
                error.to_string()
            };
            let mut state = state.lock().expect("set");
            state.error = Some(said);
            state.error_at = Some(now);
        },
    )
    .await;
}

/// A scaler whose counts, and the room it offers GitHub next (none after a failure), are copied to the scale set's
/// state after every message.
struct Watched<'a, S, F>(&'a mut S, &'a F);

impl<S: cf_scaleset::Scaler, F: Fn(Option<usize>) + Send + Sync> cf_scaleset::Scaler for Watched<'_, S, F> {
    async fn scale(&mut self, message: Option<&cf_scaleset::Message>) -> Result<usize, cf_scaleset::Error> {
        let capacity = self.0.scale(message).await;
        (self.1)(capacity.as_ref().ok().copied());
        capacity
    }

    fn not_sent(&mut self) {
        self.0.not_sent();
    }

    fn heard_nothing(&mut self) {
        self.0.heard_nothing();
    }
}

/// Why the console's scale set calls did not answer, in words for the owner: an older console without them, GitHub
/// through the console off for the host, or the console's own failure.
fn why_not(error: &cf_console_client::Error) -> String {
    use cf_console_client::Error;
    match error {
        Error::Refused {
            status: 404,
            code: None,
            ..
        } => "the console has no such calls yet (404)".into(),
        Error::GithubOff(_) => "GitHub through the console is off for this host".into(),
        other => other.to_string(),
    }
}

/// The key file a host still holds where its App's key was, as the report names it: an absolute path of at most
/// [`cf_console_client::KEY_FILE_PATH_MAX`] bytes that is there (a link included, which is not followed), or none.
fn held_key_file(path: Option<&Path>) -> Option<String> {
    let path = path?;
    let text = path.to_str()?;
    if !path.is_absolute() || text.len() > cf_console_client::KEY_FILE_PATH_MAX {
        return None;
    }
    std::fs::symlink_metadata(path).ok().map(|_| text.to_string())
}

#[cfg(test)]
mod tests {
    use super::cpu_wait;

    #[test]
    fn the_cpu_wait_says_in_plain_words_what_it_stops_only_over_its_limit() {
        // Just over the owner's 40%: the plain sentence.
        let over = cpu_wait(5230, 40, 40, 35);
        assert_eq!(over.wait, 5230);
        assert_eq!(
            over.why.as_deref(),
            Some(
                "the machines waited 52.30% of the last 30 s for the host's CPUs, more than 40%: only deploys and \
                 jobs put first start past the CPUs until that falls to 35%"
            )
        );
        // Closed, the limit in force is the reopen figure: the text names the owner's limit and where it opens.
        for (wait, shown) in [(6000, "60.00%"), (3800, "38.00%")] {
            assert_eq!(
                cpu_wait(wait, 35, 40, 35).why,
                Some(format!(
                    "the machines waited {shown} of the last 30 s for the host's CPUs: since they went over 40%, only \
                     deploys and jobs put first start past the CPUs until that falls to 35%"
                ))
            );
        }
        for (wait, in_force, owner) in [(4000, 40, 40), (3500, 35, 40), (0, 40, 40), (10_000, 100, 100)] {
            assert_eq!(
                cpu_wait(wait, in_force, owner, in_force).why,
                None,
                "{wait} at {in_force}%"
            );
        }
        assert_eq!(
            cpu_wait(4001, 40, 40, 35).why.map(|why| why.contains("40.01%")),
            Some(true)
        );
        assert_eq!(
            cpu_wait(1005, 10, 10, 5)
                .why
                .map(|why| why.contains("10.05%") && why.ends_with("to 5%")),
            Some(true)
        );
    }
}
