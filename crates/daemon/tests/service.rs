//! The whole service against a fake GitHub and a fake console, with real sockets and the real clients: a job from
//! GitHub's queue to the console's page, what GitHub and the console do when they fail, and a Runner that starts
//! again. Only the vm-hosts and the Mac's readings are stand-ins.

mod support;

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use cf_budget::{Battery, FakeHost, GIB, Host as _, Millis, Mode, Settings, Size};
use cf_console_client::{Client, Enroll, JobEvent, MAX_RESULTS, OUTBOX_CAPACITY, Outbox, enroll};
use cf_daemon::names::job_name;
use cf_daemon::testing::{
    CrashingStore, FakeSettings, FakeUpdate, FakeVms, ReportLog, TestMachines, TestParts, pass, settings_for,
};
use cf_daemon::update::{Changed, SettingsChange, SettingsLook};
use cf_daemon::{
    Claim, Console, HeldKey, HostExtras, JobReport, KEY_NOT_ASKED, Nudge, OutboxReports, RESULT_WAIT,
    Reports, Roster, Service, ServiceConfig, ServiceParts, Slots,
};
use cf_fake_console::FakeConsole;
use cf_fake_github::httpd::Reply;
use cf_fake_github::{FakeGithub, JobState, Options};
use cf_ghapp::{Clock as _, GithubCalls, Http, RetryPolicy};
use cf_guest_proto::{Pressure as Stalls, Psi, StopReason};
use cf_harness::{
    REPO, TestClock, Ticks, admin_requests_from_machines, app_on, enrolled, fast, key_app, key_tokens, until,
    until_empty,
};
use cf_scaleset::ScaleSetClient;
use cf_secret::Secret;
use cf_vmhost::End;
use proptest::prelude::*;
use serde_json::{Value, json};
use support::pick;

const MACHINE: &str = "mac-b";
const WORKFLOW: &str = "on: push\njobs:\n  build:\n    runs-on: [self-hosted, cf-2g]\n    steps: []\n";

type TestService = Service<FakeHost, FakeVms>;

struct Rig {
    github: FakeGithub,
    console: FakeConsole,
    parts: TestParts,
    /// The Runner's wall clock, which the scalers read.
    clock: Arc<TestClock>,
    /// The records, at which the Runner can be made to die ([`Rig::crash_at`]).
    store: Arc<CrashingStore>,
    /// Whether the Runner died at a write: nothing it reports after that reaches the outbox.
    dead: Arc<AtomicBool>,
    machines: Arc<TestMachines>,
    service: Arc<TestService>,
    outbox: Arc<Outbox>,
    token: Secret<String>,
    folder: tempfile::TempDir,
    /// The battery the Mac says it has.
    battery: Arc<Mutex<Option<Battery>>>,
    /// How the Runner updates itself.
    updates: Arc<FakeUpdate>,
    /// The Runner's settings file.
    settings: Arc<FakeSettings>,
    /// How long an update waits for the machines that stand, in wall time.
    update_limit: Duration,
    /// Lets time pass on the Mac and runs the service's rounds, as its loop does, and counts them.
    pump: Option<(Arc<AtomicBool>, tokio::task::JoinHandle<()>, Arc<AtomicUsize>)>,
    /// The pump's pause between rounds: a loaded Mac's rounds are slower ([`Rig::slow_rounds`]).
    round_pause: Duration,
    /// What the Runner's configuration holds beyond [`parts_with`]'s, for every start ([`Rig::configure`]).
    tweak: Tweak,
    /// Whether the Runner starts with no console to report to ([`Rig::without_console`]).
    no_console: bool,
    /// How long the console has to answer one call when not as long as in [`http`] ([`Rig::answered_within`]).
    answer: Option<Duration>,
}

/// A change to the Runner's configuration that each of its starts makes.
type Tweak = Arc<dyn Fn(&mut ServiceConfig) + Send + Sync>;

/// The rounds of the Runner within which [`Rig::settles`] wants what it waits for: on an idle Mac a round takes some
/// 20 ms and the slowest wait some 30 rounds. A loaded Mac makes each round slower, not more of them needed.
const ROUNDS: usize = 400;
/// How long one round may take before [`Rig::settles`] calls the Runner stuck.
const ROUND_STALL: Duration = Duration::from_secs(30);
/// The pump's pause between rounds on an idle Mac.
const ROUND_PAUSE: Duration = Duration::from_millis(15);

/// How long GitHub's long poll waits for a message before it answers with none, on an idle Mac.
const POLL_TIMEOUT: Duration = Duration::from_millis(150);

/// How long GitHub's tokens and sessions last in [`Rig::lasting`]: longer than any script's hours (at most 40 steps of
/// at most 11 minutes, and 16 minutes more). [`Rig::later`] moves GitHub's clock by minutes at once, while calls are
/// under way: a token GitHub took as a call began is expired by the time it answers, and a long poll whose token was
/// just refreshed can find it expired again within the same call, which fails its listener. A real clock moves 50
/// seconds in a long poll, not an hour. A token that expires during a poll and is refreshed is the scale set client's
/// own test (`a_token_that_expires_during_a_poll_is_replaced_and_the_wait_goes_on`).
const LASTING: Duration = Duration::from_secs(30 * 24 * 3600);

/// How long a real Mac's update waits for the machines that stand.
fn default_update_limit() -> Duration {
    ServiceConfig::new(MACHINE, "", "", RUNNING).update_limit
}

/// A test that fails while a build waits ([`FakeUpdate::hold_builds`]) ends: the runtime waits for the build.
impl Drop for Rig {
    fn drop(&mut self) {
        self.updates.release_builds();
    }
}

fn http() -> Http {
    http_within(Duration::from_secs(5))
}

/// [`http`], whose calls have `answer` to be answered.
fn http_within(answer: Duration) -> Http {
    Http::new(answer, fast()).counting_into(GithubCalls::new())
}

impl Rig {
    /// A rig whose scale set has its session, with the pump stopped: the tests pass the time.
    async fn with_session() -> Rig {
        Rig::new(2).await.opened().await
    }

    /// The rig once its scale set has its session, with the pump stopped.
    async fn opened(self) -> Rig {
        let mut rig = self;
        rig.service.discover().await;
        // Recorded just after GitHub opened it: a test that reads the record must not race the write.
        until("the scale set's session, open and recorded", || {
            rig.github
                .scale_sets()
                .iter()
                .any(|s| s.has_session && recorded_session(&rig, &s.name).is_some())
        })
        .await;
        rig.stop_pump().await;
        rig
    }

    /// The report to the console a second on.
    fn report(&self) -> Value {
        pass(&self.machines, 1);
        serde_json::to_value(self.service.status()).expect("a report")
    }

    /// A Mac with room for `machines` machines, enrolled at the console, serving [`REPO`] with one workflow. An
    /// update waits as long for the machines that stand as on a real Mac: a loaded Mac does not cut it short.
    async fn new(machines: u32) -> Rig {
        Rig::with(settings_for(machines), default_update_limit()).await
    }

    /// A host with these budget numbers, enrolled at the console, serving [`REPO`] with one workflow.
    async fn with_settings(settings: Settings) -> Rig {
        Rig::with(settings, default_update_limit()).await
    }

    /// [`Rig::new`], whose updates wait `update_limit` for the machines that stand.
    async fn limited(machines: u32, update_limit: Duration) -> Rig {
        Rig::with(settings_for(machines), update_limit).await
    }

    /// [`Rig::new`], whose GitHub's tokens and sessions outlast every hour [`Rig::later`] lets pass ([`LASTING`]).
    async fn lasting(machines: u32) -> Rig {
        Rig::with_tokens(settings_for(machines), default_update_limit(), Some(LASTING)).await
    }

    async fn with(settings: Settings, update_limit: Duration) -> Rig {
        Rig::with_tokens(settings, update_limit, None).await
    }

    /// [`Rig::with`], whose GitHub's tokens and sessions last `tokens` of GitHub's clock, or as long as GitHub's
    /// own defaults say.
    async fn with_tokens(settings: Settings, update_limit: Duration, tokens: Option<Duration>) -> Rig {
        Rig::keeping(settings, update_limit, tokens, None).await
    }

    /// [`Rig::new`] whose jobs' caches are kept in `dir`.
    async fn caching(machines: u32, dir: &std::path::Path) -> Rig {
        Rig::keeping(
            settings_for(machines),
            default_update_limit(),
            None,
            Some((dir.to_path_buf(), 100 << 30)),
        )
        .await
    }

    async fn keeping(
        settings: Settings,
        update_limit: Duration,
        tokens: Option<Duration>,
        cache: Option<(std::path::PathBuf, u64)>,
    ) -> Rig {
        let defaults = Options::default();
        let github = FakeGithub::start(Options {
            poll_timeout: POLL_TIMEOUT,
            auto_assign: true,
            installation_token_ttl: tokens.unwrap_or(defaults.installation_token_ttl),
            admin_token_ttl: tokens.unwrap_or(defaults.admin_token_ttl),
            session_token_ttl: tokens.unwrap_or(defaults.session_token_ttl),
            ..defaults
        })
        .await;
        github.add_repo(REPO, true);
        github.set_workflow(REPO, "ci.yml", WORKFLOW);
        let console = FakeConsole::start().await;
        console.add_code("one-time-code");
        let enrolled = enroll(
            &Http::new(Duration::from_secs(5), RetryPolicy { retries: 0, ..fast() }),
            &console.url(),
            &Enroll {
                code: Secret::new("one-time-code".to_string()),
                machine: MACHINE.into(),
                hostname: "Build-Mac-2.local".into(),
                model: "Mac16,12".into(),
                version: "0.1.0".into(),
                cpus: 16,
                memory_bytes: 64 << 30,
                os: cf_console_client::Os::this(),
            },
        )
        .await
        .expect("enrolled");
        // The console holds the Runners App and asks GitHub for the Mac.
        console.serve_github(github.clone());
        // GitHub fails on purpose here, and names no wait: the console's 30 seconds would outlast every wait below.
        console.github_busy_wait(1);
        assert!(console.set_broker(MACHINE, true));
        let folder = tempfile::tempdir().expect("folder");
        let outbox = Arc::new(Outbox::open(folder.path().join("outbox.json"), OUTBOX_CAPACITY));
        let clock = Arc::new(TestClock::default());
        let store = Arc::new(CrashingStore::default());
        let dead = Arc::new(AtomicBool::new(false));
        let parts = TestParts {
            vms: FakeVms::default(),
            store: store.clone(),
            roster: Arc::new(Roster::new()),
            clock: clock.clone(),
            reports: Arc::new(ReportLog::default()),
            settings,
            nudges: Arc::new(AtomicUsize::new(0)),
            boot: "start-1".into(),
            cache,
            bell: Arc::new(Nudge::default()),
        };
        parts
            .reports
            .forward_to(Arc::new(Gated(dead.clone(), OutboxReports(outbox.clone()))));
        let machines = parts.machines(None);
        let battery = Arc::new(Mutex::new(None));
        let updates = Arc::new(FakeUpdate::default());
        let settings = Arc::new(FakeSettings::default());
        let mut rig = Rig {
            service: Arc::new(service(
                &github,
                &console,
                &parts,
                &machines,
                &enrolled.token,
                &battery,
                (&outbox, Some(&updates), &settings, folder.path(), update_limit),
            )),
            github,
            console,
            parts,
            clock,
            store,
            dead,
            machines,
            outbox,
            token: enrolled.token,
            folder,
            battery,
            updates,
            settings,
            update_limit,
            pump: None,
            round_pause: ROUND_PAUSE,
            tweak: Arc::new(|_| {}),
            no_console: false,
            answer: None,
        };
        rig.pump();
        rig
    }

    /// The Runner starts again at once with `tweak` on its configuration, as at every later start.
    async fn configure(&mut self, tweak: impl Fn(&mut ServiceConfig) + Send + Sync + 'static) {
        self.stop_pump().await;
        self.tweak = Arc::new(tweak);
        self.service = Arc::new(self.made_service());
        self.pump();
    }

    /// The Runner starts again at once with no console, on the App's key as a host from before the console.
    async fn without_console(&mut self) {
        self.stop_pump().await;
        self.no_console = true;
        self.service = Arc::new(self.made_service());
        self.pump();
    }

    /// The Runner starts again at once, giving the console `answer` for each call.
    async fn answered_within(&mut self, answer: Duration) {
        self.stop_pump().await;
        self.answer = Some(answer);
        self.service = Arc::new(self.made_service());
        self.pump();
    }

    /// The Runner's service as it starts now, with its configuration's [`Rig::tweak`].
    fn made_service(&self) -> TestService {
        let tweak = self.tweak.clone();
        let mut parts = parts_with(
            &self.github,
            &self.console,
            &self.parts,
            &self.machines,
            &self.token,
            &self.battery,
            (
                &self.outbox,
                Some(&self.updates),
                &self.settings,
                self.folder.path(),
                self.update_limit,
            ),
            move |config| tweak(config),
        );
        if self.no_console {
            // A host with no console still holds the App's key: GitHub's tokens are its own.
            let tokens = key_tokens(&self.github, http(), self.parts.clock.clone());
            parts.app = key_app(&self.github, &tokens, http());
            parts.held_key = Some(HeldKey {
                tokens,
                file: self.folder.path().join("app-key.pem"),
                take_out: Arc::new(|| Err("no console to go through".into())),
            });
            parts.console = None;
        }
        if let Some(answer) = self.answer {
            let token = Secret::new(self.token.expose().clone());
            let client = Client::new(&self.console.url(), token, http_within(answer));
            parts.app = app_on(
                &self.github,
                &client,
                MACHINE,
                http(),
                self.parts.clock.clone(),
                Arc::new(Ticks(self.parts.clock.clone())),
            );
            parts.console = Some(Console {
                client,
                outbox: self.outbox.clone(),
            });
        }
        Service::new(parts)
    }

    fn pump(&mut self) {
        let pause = self.round_pause;
        let stop = Arc::new(AtomicBool::new(false));
        let rounds = Arc::new(AtomicUsize::new(0));
        let (stopped, done, machines, service) = (
            stop.clone(),
            rounds.clone(),
            self.machines.clone(),
            self.service.clone(),
        );
        let task = tokio::spawn(async move {
            while !stopped.load(Ordering::Relaxed) {
                pass(&machines, 1);
                service.sweep().await;
                service.look_at_settings();
                service.look_at_holds();
                service.report().await;
                done.fetch_add(1, Ordering::Relaxed);
                tokio::time::sleep(pause).await;
            }
        });
        self.pump = Some((stop, task, rounds));
    }

    /// Waits until `condition` holds, for as many of the Runner's rounds as [`ROUNDS`]: what the rounds bring about
    /// comes within so many of them however slow a loaded Mac makes each. Without the pump it waits as [`until`].
    async fn settles(&self, what: &str, condition: impl Fn() -> bool) {
        if self.pump.is_none() {
            return until(what, condition).await;
        }
        let began = std::time::Instant::now();
        let first = self.rounds();
        let mut last = (first, began);
        while !condition() {
            let now = self.rounds();
            if now != last.0 {
                last = (now, std::time::Instant::now());
            }
            let passed = now - first;
            if passed < ROUNDS && last.1.elapsed() < ROUND_STALL {
                tokio::time::sleep(Duration::from_millis(10)).await;
                continue;
            }
            let status = self
                .console
                .reports()
                .last()
                .map_or(Value::Null, |report| report["status"].clone());
            let sets: Vec<String> = self
                .github
                .scale_sets()
                .into_iter()
                .map(|set| {
                    format!(
                        "{:?} session {} capacity {:?} assigned {}",
                        set.labels, set.has_session, set.capacity, set.assigned
                    )
                })
                .collect();
            panic!(
                "gave up waiting for {what}: {passed} rounds of the Runner in {:.1?} went by without it, the last \
                 {:.1?} ago; the console last heard the reason {}, the jobs waiting {}, the sizes {}; GitHub's scale \
                 sets {sets:?}, its jobs {:?}",
                began.elapsed(),
                last.1.elapsed(),
                status["reason"],
                status["waiting"],
                status["sizes"],
                self.github.jobs(),
            );
        }
    }

    /// From now on each of the Runner's rounds pauses `pause`, as on a Mac loaded by other work: the Runner's
    /// clock moves a second a round, so fewer seconds a wall second.
    async fn slow_rounds(&mut self, pause: Duration) {
        self.stop_pump().await;
        self.round_pause = pause;
        self.pump();
    }

    /// How many rounds the pump has done: the Runner's clock, a second a round.
    fn rounds(&self) -> usize {
        self.pump
            .as_ref()
            .map_or(0, |(_, _, rounds)| rounds.load(Ordering::Relaxed))
    }

    async fn stop_pump(&mut self) {
        if let Some((stop, task, _)) = self.pump.take() {
            stop.store(true, Ordering::Relaxed);
            task.await.expect("pump");
        }
    }

    /// The Runner's process dies and a new one starts: nothing is closed at GitHub, the vm-hosts go on. One that died
    /// at a write already ([`Rig::crash_at`]) is only started again.
    async fn restart(&mut self) {
        self.restart_after(|_| {}).await;
    }

    /// Starts again as [`Rig::restart`] does, once `edit` changed what the dead Runner left on disk.
    async fn restart_after(&mut self, edit: impl FnOnce(&Rig)) {
        self.start_again(edit).await;
        self.pump();
    }

    /// Starts again as [`Rig::restart`] does, as the program an update installed: it takes `pending` up before its
    /// first report, as the binary does, so the command the console sends again is not done again.
    async fn restart_into(&mut self, pending: &cf_daemon::update::Pending) {
        self.start_again(|_| {}).await;
        self.service.take_up(pending);
        self.pump();
    }

    /// The new Runner of [`Rig::restart_after`], not yet doing its rounds.
    async fn start_again(&mut self, edit: impl FnOnce(&Rig)) {
        // From this moment nothing the dying Runner asks reaches GitHub, itself or through the console: an answer it
        // got is the last it gets.
        self.github.set_down(true);
        let console_down = self.console.is_down();
        self.console.down(true);
        self.stop_pump().await;
        self.service.kill();
        if self.store.crashed() {
            // The listeners end at their next wait; until then GitHub and the vm-hosts keep refusing them.
            tokio::time::sleep(Duration::from_millis(50)).await;
            self.parts.vms.freeze(false);
        }
        // A call the console took from the dying Runner, a session it opens at GitHub say, ends while GitHub is down:
        // it does not land once the next Runner started.
        self.console.quiet().await;
        self.store.revive();
        edit(self);
        self.dead.store(false, Ordering::Relaxed);
        self.console.down(console_down);
        self.github.set_down(false);
        let host = self.machines.with_host(|host| host.clone());
        self.parts.roster = Arc::new(Roster::new());
        self.parts.bell = Arc::new(Nudge::default());
        self.outbox = Arc::new(Outbox::open(
            self.folder.path().join("outbox.json"),
            OUTBOX_CAPACITY,
        ));
        self.parts.reports.forward_to(Arc::new(Gated(
            self.dead.clone(),
            OutboxReports(self.outbox.clone()),
        )));
        self.machines = self.parts.restored(host);
        self.service = Arc::new(self.made_service());
        pass(&self.machines, 61);
    }

    /// The Runner dies at its `writes`th write from now, before or after it is `kept`: from that moment nothing it does
    /// reaches GitHub, the vm-hosts or the console's outbox, as for a process that is gone.
    fn crash_at(&self, writes: usize, kept: bool) {
        let (dead, github, vms) = (self.dead.clone(), self.github.clone(), self.parts.vms.clone());
        self.store.crash_at(writes, kept, move || {
            dead.store(true, Ordering::Relaxed);
            github.set_down(true);
            vms.freeze(true);
        });
    }

    /// Time passes on the Runner's clock and on GitHub's alike.
    fn later(&self, time: Duration) {
        self.clock.advance(time);
        let ahead = self
            .clock
            .now()
            .duration_since(std::time::SystemTime::now())
            .unwrap_or_default();
        self.github
            .set_clock_offset(i64::try_from(ahead.as_secs()).unwrap_or(i64::MAX));
    }

    /// Queues a job once the Mac's last two polls offered room, so GitHub hands it over at once.
    async fn queue(&self) -> i64 {
        self.queue_on(REPO).await
    }

    async fn queue_on(&self, repo: &str) -> i64 {
        // GitHub hands a job out when it is queued, and then only at its own looks: the set it may go to must offer
        // room first, not only another set of the repository, such as its deploy sets.
        let labels = ["self-hosted", "cf-2g"];
        self.settles("the Mac to offer room", || {
            self.github.offers_room_to(repo, &labels)
        })
        .await;
        self.github.queue_job(repo, &labels, "build")
    }

    /// The Actions runners whose machine stands.
    /// The Actions runners whose machine stands and has not said it is up.
    fn booting(&self) -> Vec<String> {
        self.parts
            .vms
            .booting()
            .into_iter()
            .map(|job| format!("{MACHINE}-{job}"))
            .collect()
    }

    fn standing(&self) -> Vec<String> {
        self.parts
            .vms
            .standing()
            .into_iter()
            .map(|job| format!("{MACHINE}-{job}"))
            .collect()
    }

    /// A queued job gets a machine and GitHub hands it over. Says which Actions runner has it.
    async fn job_running(&self) -> String {
        self.job_running_then(|_| {}).await
    }

    /// [`Rig::job_running`], with what the test says of the queued job (by its request) before it starts.
    async fn job_running_then(&self, queued: impl FnOnce(i64)) -> String {
        self.job_running_on(REPO, queued).await
    }

    /// [`Rig::job_running_then`] for a job of `repo`.
    async fn job_running_on(&self, repo: &str, queued: impl FnOnce(i64)) -> String {
        let before = self.standing();
        queued(self.queue_on(repo).await);
        self.settles("a machine for the job", || self.standing().len() > before.len())
            .await;
        let runner = self
            .standing()
            .into_iter()
            .find(|r| !before.contains(r))
            .expect("runner");
        self.github.start_job(&runner);
        runner
    }

    /// The job on this Actions runner ends at GitHub and its machine goes.
    fn finish(&self, runner: &str, result: &str) {
        self.parts.vms.end(job_name(runner), End::Ok);
        self.github.complete_job(runner, result);
    }

    /// The job events the console took, as `(id, end)`.
    fn events(&self) -> Vec<(String, Value)> {
        self.console
            .job_events()
            .into_iter()
            .map(|event| {
                (
                    event["id"].as_str().unwrap_or("").to_string(),
                    event["end"].clone(),
                )
            })
            .collect()
    }

    /// Nothing is left of any job on the Mac or at GitHub.
    async fn nothing_left(&self) {
        let records = || {
            self.parts
                .store
                .load()
                .into_iter()
                .map(|record| record.runner)
                .collect::<Vec<_>>()
        };
        let registered = until_empty(|| self.github.runners()).await;
        assert!(
            registered.is_empty(),
            "gave up waiting for no registration at GitHub: {registered:?} still registered, machines started {:?}, \
             standing {:?}, records {:?}",
            self.parts
                .vms
                .started()
                .iter()
                .map(|start| &start.job)
                .collect::<Vec<_>>(),
            self.standing(),
            records(),
        );
        let standing = until_empty(|| self.standing()).await;
        assert!(
            standing.is_empty(),
            "gave up waiting for no machine: {standing:?} still standing"
        );
        let slots = until_empty(|| self.machines.snapshot().budget.slots).await;
        assert!(
            slots.is_empty(),
            "gave up waiting for no slot: {slots:?} still held"
        );
        let left = until_empty(records).await;
        assert!(
            left.is_empty(),
            "gave up waiting for no record: {left:?} still recorded"
        );
        until("no report waits", || self.outbox.is_empty()).await;
        assert_eq!(self.parts.vms.files(), Vec::<String>::new());
    }
}

/// Reports that reach the outbox while the Runner lives.
struct Gated(Arc<AtomicBool>, OutboxReports);

impl Reports for Gated {
    fn job(&self, report: JobReport) {
        if !self.0.load(Ordering::Relaxed) {
            self.1.job(report);
        }
    }
}

fn service(
    github: &FakeGithub,
    console: &FakeConsole,
    parts: &TestParts,
    machines: &Arc<TestMachines>,
    token: &Secret<String>,
    battery: &Arc<Mutex<Option<Battery>>>,
    kept: (
        &Arc<Outbox>,
        Option<&Arc<FakeUpdate>>,
        &Arc<FakeSettings>,
        &std::path::Path,
        Duration,
    ),
) -> TestService {
    service_with(github, console, parts, machines, token, battery, kept, |_| {})
}

/// [`service`] with its configuration changed by `tweak`.
#[allow(clippy::too_many_arguments)]
fn service_with(
    github: &FakeGithub,
    console: &FakeConsole,
    parts: &TestParts,
    machines: &Arc<TestMachines>,
    token: &Secret<String>,
    battery: &Arc<Mutex<Option<Battery>>>,
    // What stays across a daemon's starts: the outbox, the update it builds (none for a Runner with nowhere to
    // update from), its settings file, the folder of its files, how long an update waits for the machines that
    // stand.
    kept: (
        &Arc<Outbox>,
        Option<&Arc<FakeUpdate>>,
        &Arc<FakeSettings>,
        &std::path::Path,
        Duration,
    ),
    tweak: impl FnOnce(&mut ServiceConfig),
) -> TestService {
    Service::new(parts_with(
        github, console, parts, machines, token, battery, kept, tweak,
    ))
}

/// The parts of [`service_with`]'s service, for a test that changes more than its configuration.
#[allow(clippy::too_many_arguments)]
fn parts_with(
    github: &FakeGithub,
    console: &FakeConsole,
    parts: &TestParts,
    machines: &Arc<TestMachines>,
    token: &Secret<String>,
    battery: &Arc<Mutex<Option<Battery>>>,
    (outbox, updates, settings, folder, update_limit): (
        &Arc<Outbox>,
        Option<&Arc<FakeUpdate>>,
        &Arc<FakeSettings>,
        &std::path::Path,
        Duration,
    ),
    tweak: impl FnOnce(&mut ServiceConfig),
) -> ServiceParts<FakeHost, FakeVms> {
    let battery = battery.clone();
    let mut config = ServiceConfig::new(
        MACHINE,
        "Build-Mac-2.local",
        "Apple M5 (Mac17,3)",
        "0.1.0+446125c0a1b2",
    );
    config.poll_timeout = Duration::from_secs(5);
    config.policy.host_labels = vec!["cf-macos".into()];
    config.policy.public_repos = vec![OPEN.into()];
    config.sweep_again = Duration::from_millis(50);
    config.update_limit = update_limit;
    config.backoff = (
        Duration::from_millis(20),
        Duration::from_millis(100),
        Duration::from_secs(60),
    );
    tweak(&mut config);
    let client = Client::new(&console.url(), Secret::new(token.expose().clone()), http());
    ServiceParts {
        app: app_on(
            github,
            &client,
            MACHINE,
            http(),
            parts.clock.clone(),
            Arc::new(Ticks(parts.clock.clone())),
        ),
        machines: machines.clone(),
        roster: parts.roster.clone(),
        clock: parts.clock.clone(),
        nudge: parts.bell.clone(),
        console: Some(Console {
            client,
            outbox: outbox.clone(),
        }),
        config,
        extras: Box::new(move || HostExtras {
            load: [1.5, 1.0, 0.5],
            disk_total_bytes: 2000 << 30,
            swap_total_bytes: 0,
            cpu_percent: 12.0,
            boot: Some(1_790_000_000),
            battery: *battery.lock().expect("battery"),
            io_pressure: Some(Psi {
                some: 6025,
                full: 4210,
            }),
        }),
        updates: updates.map(|updates| updates.clone() as Arc<dyn cf_daemon::update::SelfUpdate>),
        results: Some(folder.join("results.json")),
        github_cache: Some(folder.join(cf_daemon::github_cache::FILE)),
        pause: Some(folder.join("pause")),
        holds: Some(cf_daemon::holds::holds_dir(folder)),
        status: Some(cf_daemon::holds::status_file(folder)),
        settings: Some(settings.clone()),
        held_key: None,
        sessions: Some(cf_daemon::sessions::sessions_dir(folder)),

        log: Some(cf_daemon::log_tail::log_file(folder)),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_goes_from_githubs_queue_to_the_consoles_page_and_leaves_nothing() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let sets = rig.github.scale_sets();
    assert_eq!(sets.len(), 1);
    assert!(sets[0].name.starts_with("mac-b--"), "{}", sets[0].name);
    assert_eq!(sets[0].labels, ["cf-2g", "self-hosted"]);

    let runner = rig.job_running().await;
    until("the start at the console", || rig.events().len() == 1).await;
    let started = &rig.console.job_events()[0];
    assert_eq!(started["id"], json!(format!("{runner}/started")));
    assert_eq!(started["kind"], json!("started"));
    assert_eq!(started["runner"], json!(runner));
    assert_eq!(started["repo"], json!(REPO));
    assert_eq!(started["job"], json!("build"));
    assert_eq!(started["end"], Value::Null);
    assert_eq!(started["machine"]["size"], json!("cf-2g"));
    assert_eq!(started["machine"]["memoryBytes"], json!(2u64 << 30));
    assert_eq!(started["machine"]["origin"], json!("assigned"));
    // The console's page of the Mac shows the machine and its job.
    until("the machine in a report", || {
        rig.console.reports().last().is_some_and(|report| {
            report["status"]["runners"][0]["name"] == json!(runner)
                && report["status"]["runners"][0]["job"]["name"] == json!("build")
        })
    })
    .await;
    let report = rig.console.reports().last().cloned().expect("report");
    assert_eq!(report["status"]["machine"], json!(MACHINE));
    assert_eq!(report["status"]["open"], json!(true));
    assert_eq!(
        report["status"]["maxJobs"],
        json!(1),
        "4 GB of machines: one of the commonest size"
    );
    assert_eq!(report["status"]["scaleSets"][0]["repo"], json!(REPO));
    assert_eq!(report["status"]["scaleSets"][0]["id"], json!(sets[0].id));
    assert_eq!(report["status"]["host"]["memoryBytes"], json!(64u64 << 30));
    assert_eq!(report["status"]["host"]["memoryPressure"], json!(1));
    assert_eq!(report["status"]["host"]["load1"], json!(1.5));
    assert_eq!(
        report["status"]["host"]["ioPressure"],
        json!({"some": 6025, "full": 4210})
    );
    assert_eq!(
        report["status"]["host"]["bootTime"],
        json!("2026-09-21T14:13:20Z")
    );
    assert_eq!(report["activity"]["cpuPercent"], json!(12.0));
    // What the job uses and stalls on reaches the page, page cache and the host's wait for its CPUs included.
    let job = job_name(&runner).to_string();
    rig.parts.vms.usage(&job, 700 << 20, 3 << 20);
    let psi = |some, full| Psi { some, full };
    let strained = Stalls {
        memory: psi(4210, 1300),
        cpu: psi(800, 5),
        io: psi(60, 20),
    };
    rig.parts.vms.strain(&job, 40, strained, psi(2500, 300));
    rig.parts.vms.disk(&job, 3 << 30, 7 << 30);
    rig.parts.vms.host_io(&job, psi(9900, 6150));
    rig.parts.vms.host_io(&job, psi(120, 0));
    until("the job's stalls in a report", || {
        rig.console
            .reports()
            .last()
            .is_some_and(|report| report["status"]["runners"][0]["usage"]["stalls"].is_object())
    })
    .await;
    let report = rig.console.reports().last().cloned().expect("report");
    assert_eq!(
        report["status"]["runners"][0]["usage"],
        json!({
            "cpuPercent": 40.0,
            "memoryBytes": 700u64 << 20,
            "fileBytes": 0,
            "stalls": {
                "memory": {"some": 4210, "full": 1300},
                "cpu": {"some": 800, "full": 5},
                "io": {"some": 60, "full": 20},
            },
            "hostCpu": {"some": 2500, "full": 300},
            "diskReadBytes": 3u64 << 30,
            "diskWrittenBytes": 7u64 << 30,
        })
    );
    // Beside the machine that runs, its 4 GB of machines take one more cf-2g and no cf-4g; larger sizes, never.
    assert_eq!(
        report["status"]["sizes"],
        json!([
            {"size": "cf-2g", "free": 1},
            {"size": "cf-4g", "free": 0, "why": "full"},
            {"size": "cf-6g", "free": -1, "why": "never"},
            {"size": "cf-8g", "free": -1, "why": "never"},
        ])
    );

    rig.finish(&runner, "succeeded");
    until("the end at the console", || rig.events().len() == 2).await;
    let completed = &rig.console.job_events()[1];
    assert_eq!(completed["id"], json!(format!("{runner}/completed")));
    assert_eq!(completed["kind"], json!("completed"));
    assert_eq!(completed["result"], json!("succeeded"));
    assert_eq!(completed["end"], json!("success"));
    assert_eq!(
        completed["outOfMemory"],
        Value::Null,
        "left out when the job did not run out of memory"
    );
    assert_eq!(completed["machine"]["wallMs"], json!(4200));
    assert_eq!(completed["machine"]["bootMs"], json!(1200));
    assert_eq!(
        completed["machine"]["stallsPeak"],
        json!({
            "memory": {"some": 4210, "full": 1300},
            "cpu": {"some": 800, "full": 5},
            "io": {"some": 60, "full": 20},
        })
    );
    assert_eq!(
        completed["machine"]["hostCpuPeak"],
        json!({"some": 2500, "full": 300})
    );
    assert_eq!(
        completed["machine"]["hostIoPeak"],
        json!({"some": 9900, "full": 6150})
    );
    assert_eq!(completed["machine"]["diskReadBytes"], json!(3u64 << 30));
    assert_eq!(completed["machine"]["diskWrittenBytes"], json!(7u64 << 30));
    rig.nothing_left().await;
    assert_eq!(rig.events().len(), 2, "each once");
}

/// A Runner newer than the console that runs: the console answers its scale set calls a 404 without a code, as one
/// from before them does. The Runner makes them itself with the console's registration token, and the job runs,
/// reaches the console and leaves nothing at GitHub.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_newer_than_the_console_takes_a_job_through_a_console_without_scale_set_calls() {
    let rig = Rig::new(2).await;
    rig.console
        .scaleset_answer(Some(FakeConsole::no_scaleset_calls()));
    rig.service.discover().await;
    until("the scale set", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let runner = rig.job_running().await;
    until("the start at the console", || rig.events().len() == 1).await;
    assert_eq!(rig.console.job_events()[0]["kind"], json!("started"));
    rig.finish(&runner, "succeeded");
    until("the end at the console", || rig.events().len() == 2).await;
    rig.nothing_left().await;
    let routes: Vec<String> = rig
        .console
        .github_calls()
        .into_iter()
        .filter(|call| call.machine == MACHINE && call.status == 200)
        .map(|call| call.route)
        .collect();
    assert!(
        routes.iter().any(|route| route == "registration"),
        "the console's registration token: {routes:?}"
    );
    assert!(
        !routes.iter().any(|route| route.starts_with("scaleset/")),
        "no scale set call the console answered: {routes:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_size_the_mac_never_runs_gets_no_scale_set_and_a_label_from_a_variable_is_read() {
    let rig = Rig::new(3).await;
    // Room for 6 GB in all: a machine of 8 GB never fits; one of 4 GB does, and its label comes from a variable.
    rig.github.set_workflow(
        REPO,
        "big.yml",
        "on: push\njobs:\n  big:\n    runs-on: [self-hosted, cf-8g]\n    steps: []\n  sized:\n    runs-on: ${{ vars.CI_RUNNER }}\n    steps: []\n",
    );
    rig.github.set_variable(REPO, "CI_RUNNER", "cf-4g");
    rig.service.discover().await;
    until("two scale sets", || rig.github.scale_sets().len() == 2).await;
    let mut labels: Vec<Vec<String>> = rig.github.scale_sets().into_iter().map(|s| s.labels).collect();
    labels.sort();
    assert_eq!(labels, [vec!["cf-2g", "self-hosted"], vec!["cf-4g"]]);
    assert_eq!(rig.service.discovery_error(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn variables_github_could_not_show_for_a_moment_change_no_scale_set() {
    let rig = Rig::new(3).await;
    rig.github.set_workflow(
        REPO,
        "sized.yml",
        "on: push\njobs:\n  sized:\n    runs-on: ${{ vars.CI_RUNNER }}\n    steps: []\n",
    );
    rig.github.set_variable(REPO, "CI_RUNNER", "cf-4g");
    rig.service.discover().await;
    until("two scale sets", || rig.github.scale_sets().len() == 2).await;
    let before: BTreeSet<(i64, Vec<String>)> = rig
        .github
        .scale_sets()
        .into_iter()
        .map(|s| (s.id, s.labels))
        .collect();
    assert!(
        before.iter().any(|(_, labels)| labels == &["cf-4g"]),
        "{before:?}"
    );

    // GitHub is unwell for a moment: that is not a variable taken away.
    rig.github.fail(
        "actions/variables",
        Reply::status_json(503, &json!({"message": "Service unavailable"})),
        100,
    );
    rig.service.discover().await;
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("org/app: its variables could not be read"),
        "{error}"
    );
    let after: BTreeSet<(i64, Vec<String>)> = rig
        .github
        .scale_sets()
        .into_iter()
        .map(|s| (s.id, s.labels))
        .collect();
    assert_eq!(
        after, before,
        "a scale set was deleted or made for a variable nobody could read"
    );
    assert_eq!(rig.service.sets().len(), 2, "a listener was closed");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn variables_github_will_not_show_are_named_and_the_labels_written_out_are_still_served() {
    let rig = Rig::new(2).await;
    // The App was not given "Variables: read".
    rig.github.fail(
        "actions/variables",
        Reply::status_json(403, &json!({"message": "Resource not accessible by integration"})),
        100,
    );
    rig.service.discover().await;
    until("the scale set", || rig.github.scale_sets().len() == 1).await;
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("org/app: its variables could not be read"),
        "{error}"
    );
    until("the console hears of it", || {
        rig.console.reports().last().is_some_and(|r| {
            r["status"]["discoveryError"]
                .as_str()
                .is_some_and(|e| e.contains("variables"))
        })
    })
    .await;
}

/// GitHub's answer once the installation's rate limit is used up: 403, `x-ratelimit-remaining: 0`, and the reset
/// `reset` says (seconds from now, a text that is no number, or none).
fn rate_limited(reset: Option<&str>) -> Reply {
    let reply = Reply::status_json(
        403,
        &json!({"message": "API rate limit exceeded for installation ID 1."}),
    )
    .with_header("x-ratelimit-remaining", "0");
    match reset {
        Some(reset) => reply.with_header("x-ratelimit-reset", reset),
        None => reply,
    }
}

/// The reset `seconds` from now, as `x-ratelimit-reset` names it.
fn reset_in(seconds: i64) -> String {
    (epoch(std::time::SystemTime::now()) + seconds).to_string()
}

fn epoch(at: std::time::SystemTime) -> i64 {
    at.duration_since(std::time::UNIX_EPOCH)
        .expect("after 1970")
        .as_secs() as i64
}

/// How many seconds from the Runner's now its next look comes, when a rate limit moved it.
fn retry_in(rig: &Rig) -> Option<i64> {
    rig.service
        .next_retry()
        .map(|at| epoch(at) - epoch(rig.clock.now()))
}

/// The repositories GitHub has scale sets of.
fn repos_with_sets(rig: &Rig) -> BTreeSet<String> {
    rig.github.scale_sets().into_iter().map(|s| s.repo).collect()
}

/// The production case of 2026-12-05: a host made again while the installation's rate limit is used up. What it could
/// read is served at once; the repositories after the refusal wait for the reset, with no call to GitHub before it,
/// and are served once it passed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_fresh_host_serves_what_it_read_at_once_and_the_rest_after_the_reset_and_not_before() {
    let rig = Rig::new(3).await;
    for repo in ["org/later", "org/more"] {
        rig.github.add_repo(repo, true);
        rig.github.set_workflow(repo, "ci.yml", WORKFLOW);
    }
    let refused = "GET /repos/org/later/contents";
    rig.github
        .fail_until_recovered(refused, rate_limited(Some(&reset_in(61))));
    rig.service.discover().await;
    until("org/app's scale set", || {
        repos_with_sets(&rig) == BTreeSet::from([REPO.to_string()])
    })
    .await;
    assert_eq!(rig.service.sets().len(), 1);
    assert_eq!(rig.github.count("/repos/org/later/"), 1, "asked once");
    assert_eq!(rig.github.count("/repos/org/more/"), 0, "held back");
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("org/later: its workflows could not be read") && error.contains("rate limit"),
        "{error}"
    );
    assert!(error.contains("org/more: not read until"), "{error}");
    let retry = retry_in(&rig).expect("a look at the reset");
    assert!((60..=91).contains(&retry), "{retry}");

    // Before the reset no call goes to GitHub for them, whatever looks come.
    rig.github.recover(refused);
    rig.later(Duration::from_secs(30));
    rig.service.discover().await;
    rig.service.look_at_queue().await;
    let now = epoch(rig.clock.now());
    let at = epoch(rig.service.next_retry().expect("still held"));
    rig.later(Duration::from_secs(u64::try_from(at - now - 2).expect("ahead")));
    rig.service.discover().await;
    assert_eq!(
        rig.github.count("/repos/org/later/"),
        1,
        "nothing before the reset"
    );
    assert_eq!(
        rig.github.count("/repos/org/more/"),
        0,
        "nothing before the reset"
    );
    assert_eq!(repos_with_sets(&rig), BTreeSet::from([REPO.to_string()]));

    // Once it passed, both are read and served.
    rig.later(Duration::from_secs(3));
    rig.service.discover().await;
    until("every scale set", || repos_with_sets(&rig).len() == 3).await;
    assert_eq!(rig.service.sets().len(), 3);
    assert_eq!(rig.service.next_retry(), None);
    assert_eq!(rig.service.discovery_error(), None);
}

/// A case of [`each_rate_limit_answer_holds_reads_back_until_its_reset_and_a_refusal_does_not`]: its name, GitHub's
/// answer, and the wait it names in seconds, or none for a refusal that is no rate limit.
type Case = (&'static str, fn() -> Reply, Option<i64>);

/// Each way GitHub says its limit is used up holds the installation back until the reset it names, held between the
/// floor and the hour, plus the spread; a refusal that is no rate limit holds nothing back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_rate_limit_answer_holds_reads_back_until_its_reset_and_a_refusal_does_not() {
    let floor = cf_daemon::RETRY_FLOOR.as_secs() as i64;
    let spread = cf_daemon::RETRY_SPREAD.as_secs() as i64;
    let every = ServiceConfig::new(MACHINE, "", "", RUNNING)
        .discover_every
        .as_secs() as i64;
    // Each answer is made when its case starts: a reset is a moment, and the cases before take time.
    let cases: [Case; 11] = [
        // Waited out in the HTTP client (at most two seconds here), then held to the floor.
        ("reset in 1 s", || rate_limited(Some(&reset_in(1))), Some(floor)),
        ("reset in 59 s", || rate_limited(Some(&reset_in(59))), Some(59)),
        ("reset in 61 s", || rate_limited(Some(&reset_in(61))), Some(61)),
        (
            "reset in 30 min",
            || rate_limited(Some(&reset_in(30 * 60))),
            Some(30 * 60),
        ),
        (
            "reset in 3 h",
            || rate_limited(Some(&reset_in(3 * 3600))),
            Some(3600),
        ),
        ("reset past", || rate_limited(Some(&reset_in(-30))), Some(floor)),
        ("no reset", || rate_limited(None), Some(every)),
        ("malformed reset", || rate_limited(Some("soon")), Some(every)),
        (
            "429",
            || Reply::text(429, "slow down").with_header("retry-after", "120"),
            Some(120),
        ),
        (
            "secondary",
            || {
                Reply::status_json(
                    403,
                    &json!({"message": "You have exceeded a secondary rate limit."}),
                )
                .with_header("retry-after", "90")
                .with_header("x-ratelimit-remaining", "12")
            },
            Some(90),
        ),
        (
            "missing permission",
            || Reply::status_json(403, &json!({"message": "Resource not accessible by integration"})),
            None,
        ),
    ];
    for (case, reply, wait) in cases {
        let rig = Rig::new(2).await;
        rig.github
            .fail_until_recovered("GET /repos/org/app/contents", reply());
        rig.service.discover().await;
        let error = rig.service.discovery_error().expect("said");
        assert!(
            error.contains("org/app: its workflows could not be read"),
            "{case}: {error}"
        );
        assert!(rig.github.scale_sets().is_empty(), "{case}");
        match (wait, retry_in(&rig)) {
            (None, None) => {}
            // A second either way: the reset is read in whole seconds, on a clock that went on.
            (Some(wait), Some(retry)) => assert!(
                (wait - 1..=wait + spread + 1).contains(&retry),
                "{case}: in {retry} s, not {wait} s and up to {spread} s more"
            ),
            (wait, retry) => panic!("{case}: wanted a look in {wait:?} s, it comes in {retry:?} s"),
        }
        // A rate limit spends no more calls of the installation until the look it moved.
        let calls = rig.github.count("/repos/org/app/");
        rig.service.discover().await;
        let again = rig.github.count("/repos/org/app/") - calls;
        assert_eq!(again, usize::from(wait.is_none()), "{case}");
    }
}

/// Two hosts that met the same reset ask again at different moments, each within the spread after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_hosts_with_one_reset_look_again_at_different_moments() {
    let rig = Rig::new(2).await;
    rig.github
        .fail_until_recovered("GET /repos/org/app/contents", rate_limited(Some(&reset_in(61))));
    let host = |jitter: fn() -> f64| {
        service_with(
            &rig.github,
            &rig.console,
            &rig.parts,
            &rig.machines,
            &rig.token,
            &rig.battery,
            (
                &rig.outbox,
                Some(&rig.updates),
                &rig.settings,
                rig.folder.path(),
                rig.update_limit,
            ),
            move |config| config.jitter = jitter,
        )
    };
    let (early, late) = (host(|| 0.1), host(|| 0.9));
    early.discover().await;
    late.discover().await;
    let (early, late) = (
        epoch(early.next_retry().expect("early")),
        epoch(late.next_retry().expect("late")),
    );
    let reset = epoch(rig.clock.now()) + 61;
    assert!(
        (reset - 1..=reset + 4).contains(&early),
        "{early} against {reset}"
    );
    assert!(
        (reset + 26..=reset + 31).contains(&late),
        "{late} against {reset}"
    );
}

/// The running service looks again once the limit resets, not at its next discovery five minutes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_running_service_looks_again_at_the_reset() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    let listing = "GET /repos/org/app/contents";
    // Asks for longer than the HTTP client waits out: the floor holds it, ten seconds, with no spread.
    rig.github.fail_until_recovered(
        listing,
        Reply::text(429, "slow down").with_header("retry-after", "3"),
    );
    let service = Arc::new(service_with(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            Some(&rig.updates),
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
        |config| config.jitter = || 0.0,
    ));
    let began = std::time::Instant::now();
    let (stop, stopped) = cf_scaleset::shutdown();
    let running = tokio::spawn({
        let service = service.clone();
        async move { service.run(stopped).await }
    });
    until("the first look", || service.next_retry().is_some()).await;
    rig.github.recover(listing);
    let asked = rig.github.count(listing);
    tokio::time::sleep(cf_daemon::RETRY_FLOOR.saturating_sub(began.elapsed() + Duration::from_secs(2))).await;
    assert_eq!(rig.github.count(listing), asked, "not before the reset");
    assert!(rig.github.scale_sets().is_empty());
    let deadline = began + cf_daemon::RETRY_FLOOR + Duration::from_secs(5);
    while rig.github.scale_sets().is_empty() {
        assert!(std::time::Instant::now() < deadline, "no look at the reset");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(service.next_retry(), None);
    stop.trigger();
    running.await.expect("the loop ends");
}

/// A Runner that starts again while the limit is used up (every merge to main restarts the fleet) serves the scale
/// sets GitHub still has of it, rather than nothing, until the reset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_started_again_while_the_limit_is_used_up_serves_the_scale_sets_github_has_of_it() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let before: Vec<(i64, String)> = rig
        .github
        .scale_sets()
        .into_iter()
        .map(|s| (s.id, s.name))
        .collect();
    until("its session recorded", || {
        recorded_session(&rig, &before[0].1).is_some()
    })
    .await;
    let old = recorded_session(&rig, &before[0].1).expect("recorded");
    rig.restart().await;
    rig.github
        .fail_until_recovered("GET /repos/org/app/contents", rate_limited(Some(&reset_in(61))));
    rig.service.discover().await;
    let served: Vec<String> = rig.service.sets().into_iter().map(|s| s.name).collect();
    assert_eq!(served, vec![before[0].1.clone()]);
    until("its session again", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let after: Vec<(i64, String)> = rig
        .github
        .scale_sets()
        .into_iter()
        .map(|s| (s.id, s.name))
        .collect();
    assert_eq!(after, before, "the same scale set, none made or deleted");
    assert!(
        rig.service
            .discovery_error()
            .is_some_and(|e| e.contains("org/app: its workflows could not be read")),
        "still said"
    );
    // A scale set served on what it stands on records its session and ends it on a stop, as one a look read does.
    let (set, name) = &before[0];
    until("the new Runner's own session recorded", || {
        recorded_session(&rig, name).is_some_and(|now| now != old)
    })
    .await;
    let session = recorded_session(&rig, name).expect("its session recorded");
    let deletes = session_deletes(&rig, *set).len();
    rig.service.shutdown().await;
    let ended = session_deletes(&rig, *set);
    assert_eq!(ended.len(), deletes + 1, "the stop ended it: {ended:?}");
    assert!(ended[deletes].ends_with(&session), "{ended:?}");
    assert!(
        !rig.github.scale_sets()[0].has_session,
        "GitHub holds no session of it"
    );
    assert_eq!(recorded_session(&rig, name), None, "and forgot it");
}

/// A Runner started again while GitHub fails otherwise stands on nothing: only a rate limit says what it served
/// may still be asked for.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_started_again_while_github_fails_otherwise_serves_nothing_it_did_not_read() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set", || rig.github.scale_sets().len() == 1).await;
    rig.restart().await;
    rig.github
        .fail_until_recovered("GET /repos/org/app/contents", Reply::text(500, "boom"));
    rig.service.discover().await;
    assert!(rig.service.sets().is_empty(), "{:?}", rig.service.sets());
    assert_eq!(rig.service.next_retry(), None);
}

/// The list of repositories refused for the limit on a host that serves them: it keeps them, and asks again only
/// after the reset.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limited_list_of_repositories_keeps_what_the_host_serves() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set", || rig.github.scale_sets().len() == 1).await;
    let listing = "GET /installation/repositories";
    rig.github
        .fail_until_recovered(listing, rate_limited(Some(&reset_in(61))));
    let calls = rig.github.count(listing);
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 1, "kept");
    assert_eq!(rig.github.scale_sets().len(), 1, "nothing deleted");
    assert!(retry_in(&rig).is_some());
    rig.service.discover().await;
    rig.service.look_at_queue().await;
    assert_eq!(rig.github.count(listing), calls + 1, "asked once until the reset");
    assert_eq!(rig.service.sets().len(), 1, "kept");
    let error = rig.service.discovery_error().expect("said");
    assert!(error.contains("installation 1: not read until"), "{error}");
}

/// A listener can outlive the private repository information that allowed it to attach a cache.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unread_listing_revokes_cache_access_until_a_fresh_read() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let sets = rig.service.sets();
    assert_eq!(sets.len(), 1);
    let terms = &sets[0].cache;
    let original = terms.get().expect("private repository");
    rig.github
        .fail_until_recovered(LISTING, Reply::text(502, "unavailable"));
    rig.service.discover().await;
    rig.service.look_at_queue().await;
    assert_eq!(rig.service.sets().len(), 1, "the listener stays");
    assert_eq!(terms.get(), None, "no repository list");
    rig.github.recover(LISTING);
    rig.service.discover().await;
    assert_eq!(terms.get().as_ref(), Some(&original));

    // The console supplies the App installations with the tokens. Let those tokens expire.
    rig.console.down(true);
    rig.later(Duration::from_secs(90 * 60));
    rig.service.discover().await;
    assert!(
        rig.service
            .discovery_error()
            .is_some_and(|s| s.contains("GitHub:"))
    );
    assert_eq!(rig.service.sets().len(), 1, "the listener stays");
    assert_eq!(terms.get(), None, "no installation list");
    rig.console.down(false);
    rig.later(cf_console_client::FAILED_WAIT);
    rig.service.discover().await;
    assert_eq!(
        terms.get().as_ref(),
        Some(&original),
        "{:?}",
        rig.service.discovery_error()
    );
}

/// A change to public is authoritative even when the new workflow list cannot be read.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_workflow_read_cannot_keep_a_now_public_repositorys_cache() {
    let rig = Rig::new(2).await;
    rig.github.add_repo(OPEN, true);
    rig.github.set_workflow(OPEN, "ci.yml", WORKFLOW);
    rig.service.discover().await;
    let sets = rig.service.sets();
    let set = sets.iter().find(|set| set.repo == OPEN).expect("private");
    assert!(set.cache.get().is_some());
    rig.github.set_private(OPEN, false);
    rig.github
        .fail_until_recovered("GET /repos/org/open/contents", Reply::text(500, "unavailable"));
    rig.service.discover().await;
    assert!(rig.service.discovery_error().is_some_and(|s| s.contains(OPEN)));
    assert!(rig.service.sets().iter().any(|s| s.name == set.name));
    assert_eq!(set.cache.get(), None);
    assert!(sets.iter().any(|s| s.repo == REPO && s.cache.get().is_some()));
}

/// GitHub's list of the installation's repositories, the first call of every look.
const LISTING: &str = "GET /installation/repositories";

/// How a test makes one of GitHub's answers.
type ReplyOf = fn() -> Reply;

/// What a test changes on disk before the Runner starts again.
type RigEdit = fn(&Rig);

/// The repositories kept on disk across starts.
fn kept_file(rig: &Rig) -> std::path::PathBuf {
    rig.folder.path().join(cf_daemon::github_cache::FILE)
}

/// Changes the kept list as something that writes the state folder could.
fn edit_kept(rig: &Rig, edit: impl FnOnce(&mut cf_daemon::github_cache::CacheFile)) {
    let path = kept_file(rig);
    let mut file: cf_daemon::github_cache::CacheFile =
        serde_json::from_slice(&std::fs::read(&path).expect("a kept list")).expect("its JSON");
    edit(&mut file);
    cf_secret::replace_private(&path, &cf_daemon::github_cache::to_bytes(&file)).expect("written");
}

/// Sets when installation 1's list was read, `seconds` before the Runner's now (after it, when negative).
fn read_ago(rig: &Rig, seconds: i64) {
    let at = epoch(rig.clock.now()) - seconds;
    edit_kept(rig, |file| {
        file.installations.get_mut(&1).expect("installation 1").read_at = at;
    });
}

/// The names of the scale sets the Runner serves.
fn served_sets(rig: &Rig) -> Vec<String> {
    rig.service.sets().into_iter().map(|s| s.name).collect()
}

/// A host that served [`REPO`] and starts again, once `edit` changed what it left on disk, while GitHub answers its
/// list of repositories with `reply`; with the scale sets it served before.
async fn started_again(reply: Reply, edit: impl FnOnce(&Rig)) -> (Rig, Vec<String>) {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let before = served_sets(&rig);
    assert_eq!(before.len(), 1);
    rig.restart_after(edit).await;
    rig.github.fail_until_recovered(LISTING, reply);
    rig.service.discover().await;
    (rig, before)
}

/// The production case of 2026-12-05: a host that updated itself while the installation's rate limit was used up got
/// no list of repositories at its first look and served nothing for 25 minutes. With the list it kept, it serves the
/// scale sets GitHub has of it at once, says so, asks GitHub nothing more until the reset, and then reads afresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_started_again_while_its_list_of_repositories_is_rate_limited_serves_from_the_kept_one() {
    let (rig, before) = started_again(rate_limited(Some(&reset_in(61))), |rig| {
        // What was kept: this user's alone, and nothing a token or a workflow is made of.
        use std::os::unix::fs::PermissionsExt as _;
        let path = kept_file(rig);
        let mode = std::fs::metadata(&path).expect("kept").permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        let bytes = String::from_utf8(std::fs::read(&path).expect("kept")).expect("text");
        for secret in [
            "ghs_",
            "gha_",
            "ghr_",
            "Bearer",
            rig.token.expose().as_str(),
            "runs-on",
            "cf-2g",
        ] {
            assert!(!bytes.contains(secret), "{secret} in {bytes}");
        }
        assert!(bytes.contains(REPO), "{bytes}");
    })
    .await;
    let workflows = rig.github.count("/repos/org/app/contents");
    assert_eq!(served_sets(&rig), before, "served at once");
    until("its session again", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    assert_eq!(rig.github.scale_sets().len(), 1, "none made or deleted");
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("installation 1: serving from a list read at ")
            && error.contains("; GitHub's limit resets at "),
        "{error}"
    );
    until("the console hears it", || {
        rig.console.reports().last().is_some_and(|r| {
            r["status"]["discoveryError"]
                .as_str()
                .is_some_and(|e| e.contains("serving from a list read at"))
        })
    })
    .await;
    let status = rig.folder.path().join("status.json");
    until("the status on the machine says it", || {
        cf_daemon::holds::read_status(&status)
            .and_then(|s| s.github)
            .is_some_and(|said| said.starts_with("installation 1: serving from a list read at "))
    })
    .await;

    // Nothing is asked of GitHub's REST API until the reset, however many looks come.
    rig.service.discover().await;
    rig.service.look_at_queue().await;
    assert_eq!(
        rig.github.count(LISTING),
        1 + 1,
        "the first look's, and the one refused"
    );
    assert_eq!(rig.github.count("/repos/org/app/contents"), workflows);
    assert_eq!(served_sets(&rig), before);

    // After the reset the list is read again and nothing is said of a kept one.
    rig.github.recover(LISTING);
    rig.later(Duration::from_secs(120));
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before);
    assert_eq!(rig.service.discovery_error(), None);
    until("the status no longer says it", || {
        cf_daemon::holds::read_status(&status).is_some_and(|s| s.github.is_none())
    })
    .await;
}

/// A kept list is used up to 90 minutes after it was read, and not when older, nor when it says it was read after
/// the Runner's now (a clock that went back).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_list_stands_for_ninety_minutes_after_its_read_and_never_from_the_future() {
    for (ago, serves, why) in [
        (89 * 60, true, ""),
        (91 * 60, false, "older than 90 minutes"),
        (-120, false, "is from the future"),
    ] {
        let (rig, before) = started_again(rate_limited(Some(&reset_in(61))), |rig| read_ago(rig, ago)).await;
        let error = rig.service.discovery_error().expect("said");
        if serves {
            assert_eq!(served_sets(&rig), before, "{ago}");
            assert!(error.contains("serving from a list read at"), "{error}");
        } else {
            assert!(served_sets(&rig).is_empty(), "{ago}: {:?}", served_sets(&rig));
            let asked = rig
                .github
                .requests()
                .iter()
                .filter(|l| l.line == "GET /repos/org/app")
                .count();
            assert_eq!(asked, 0, "{ago}: nothing asked");
            assert!(
                error.contains("installation 1: ") && error.contains("rate limit") && error.contains(why),
                "{ago}: {error}"
            );
            assert!(!error.contains("serving from"), "{error}");
        }
    }
}

/// Only GitHub's rate limit lets a kept list stand in: a refusal of access, a token GitHub refuses, a list that is
/// not there, a fault of GitHub's and no answer at all each leave the host as it was before kept lists.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_list_refused_for_anything_but_the_rate_limit_never_uses_the_kept_one() {
    let cases: [(&str, ReplyOf); 5] = [
        ("access", || {
            Reply::status_json(403, &json!({"message": "Resource not accessible by integration"}))
        }),
        ("token", || {
            Reply::status_json(401, &json!({"message": "Bad credentials"}))
        }),
        ("missing", || {
            Reply::status_json(404, &json!({"message": "Not Found"}))
        }),
        ("fault", || Reply::text(502, "Bad gateway")),
        ("network", || Reply::Drop),
    ];
    for (case, reply) in cases {
        let (rig, _) = started_again(reply(), |_| {}).await;
        assert!(served_sets(&rig).is_empty(), "{case}: {:?}", served_sets(&rig));
        let error = rig.service.discovery_error().expect("said");
        assert!(!error.contains("serving from"), "{case}: {error}");
        assert_eq!(rig.service.next_retry(), None, "{case}");
    }

    // A refusal of access on the call that used the installation's last unit has `x-ratelimit-remaining: 0`, and is
    // no rate limit all the same: the kept list does not stand in for it.
    let access_on_the_last_unit =
        Reply::status_json(403, &json!({"message": "Resource not accessible by integration"}))
            .with_header("x-ratelimit-remaining", "0")
            .with_header("x-ratelimit-reset", &reset_in(61));
    let (rig, _) = started_again(access_on_the_last_unit, |_| {}).await;
    assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));
    let error = rig.service.discovery_error().expect("said");
    assert!(!error.contains("serving from"), "{error}");
}

/// A kept list's age is measured on GitHub's clock, the `Date` of its rate-limit refusal, when it has one: a list
/// written while this host's clock ran ahead looks fresher by this host's clock than it is, and one dated after
/// GitHub's now is not used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_lists_age_is_measured_on_githubs_clock() {
    let cases: [(&str, i64, i64, &str); 2] = [
        // Read an hour ago by this host's clock, which is 35 minutes behind GitHub's: 95 minutes old.
        ("this host behind", 60 * 60, 35 * 60, "older than 90 minutes"),
        // Read a minute ago by this host's clock, which is 5 minutes ahead of GitHub's: after GitHub's now.
        ("this host ahead", 60, -5 * 60, "is from the future"),
    ];
    for (case, ago, github_ahead, why) in cases {
        let github_now = epoch(std::time::SystemTime::now()) + github_ahead;
        let refusal = rate_limited(Some(&(github_now + 61).to_string()))
            .with_header("date", &cf_fake_github::http_date(github_now));
        let (rig, _) = started_again(refusal, |rig| read_ago(rig, ago)).await;
        assert!(served_sets(&rig).is_empty(), "{case}: {:?}", served_sets(&rig));
        let error = rig.service.discovery_error().expect("said");
        assert!(
            error.contains(why) && !error.contains("serving from"),
            "{case}: {error}"
        );
    }
}

/// With no kept list, a Runner started again under a rate-limited list serves what it did before kept lists:
/// nothing, and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn with_no_kept_list_a_rate_limited_start_serves_nothing_as_before() {
    let (rig, _) = started_again(rate_limited(Some(&reset_in(61))), |rig| {
        std::fs::remove_file(kept_file(rig)).expect("removed");
    })
    .await;
    assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("installation 1: ") && error.contains("rate limit exceeded"),
        "{error}"
    );
    assert!(!error.contains("serving from"), "{error}");
    assert!(retry_in(&rig).is_some(), "asked again at the reset");
}

/// A kept list is judged by the host's rules as a fresh one is, and serves only what GitHub's scale set service still
/// has under this host's name.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_list_goes_through_the_hosts_rules_and_the_scale_sets_github_has() {
    type Edit = fn(&mut cf_daemon::github_cache::KeptRepo);
    let cases: [(&str, Edit); 3] = [
        ("archived", |repo| repo.archived = true),
        ("public and not in public_repos", |repo| repo.private = false),
        ("disabled", |repo| repo.disabled = true),
    ];
    for (case, change) in cases {
        let (rig, _) = started_again(rate_limited(Some(&reset_in(61))), |rig| {
            edit_kept(rig, |file| {
                change(&mut file.installations.get_mut(&1).expect("one").repositories[0]);
            });
        })
        .await;
        assert!(served_sets(&rig).is_empty(), "{case}: {:?}", served_sets(&rig));
    }

    // One in the list whose workflows ask for a scale set that GitHub's scale set service has under another host's
    // name only: nothing is served or made for it, and its workflows are not read.
    let extra = "org/extra";
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let before = served_sets(&rig);
    rig.github.add_repo(extra, true);
    rig.github.set_workflow(extra, "ci.yml", WORKFLOW);
    // Another host serves it, and its scale set stands at GitHub under that host's name: the console lists it to
    // that host alone. And one under this host's name that it does not give these labels, as a Runner before it
    // could have left: listed to this host, and still not its set for the repository.
    let this_host = Client::new(
        &rig.console.url(),
        Secret::new(rig.token.expose().clone()),
        http(),
    );
    let other_host = enrolled(&rig.console, "mac-c", http()).await;
    for (machine, client, name) in [
        ("mac-c", other_host, "mac-c--cf-2g"),
        (MACHINE, this_host, "mac-b--cf-2g-00000000"),
    ] {
        let sets = ScaleSetClient::new(
            app_on(
                &rig.github,
                &client,
                machine,
                http(),
                rig.parts.clock.clone(),
                Arc::new(Ticks(rig.parts.clock.clone())),
            ),
            client,
            machine,
            1,
            extra,
            &format!("https://github.com/{extra}"),
            Duration::from_secs(5),
        );
        let labels = ["self-hosted".to_string(), "cf-2g".to_string()];
        sets.ensure_scale_set(name, &labels).await.expect("a scale set");
    }
    assert_eq!(
        rig.github
            .scale_sets()
            .iter()
            .filter(|set| set.repo == extra)
            .count(),
        2
    );
    rig.restart_after(|rig| {
        edit_kept(rig, |file| {
            let repos = &mut file.installations.get_mut(&1).expect("one").repositories;
            let mut kept = repos[0].clone();
            kept.full_name = extra.into();
            kept.html_url = format!("https://github.com/{extra}");
            repos.push(kept);
        });
    })
    .await;
    rig.github
        .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(61))));
    let read = rig.github.count("GET /repos/org/extra/contents");
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before);
    assert!(
        rig.service.sets().iter().all(|set| set.repo != extra),
        "{:?}",
        served_sets(&rig)
    );
    assert_eq!(rig.github.count("GET /repos/org/extra/contents"), read);
}

/// A repository private when the list was kept and public now could run a stranger's pull request on this host:
/// GitHub is asked with no token, and one it shows to anyone, or does not answer about, is not served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_private_in_the_kept_list_and_public_now_is_not_served() {
    let (rig, _) = started_again(rate_limited(Some(&reset_in(61))), |rig| {
        rig.github.set_private(REPO, false);
    })
    .await;
    assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));

    let (rig, _) = started_again(rate_limited(Some(&reset_in(61))), |rig| {
        rig.github
            .fail_until_recovered("GET /repos/org/app", Reply::text(502, "Bad gateway"));
    })
    .await;
    assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("org/app: not served until GitHub shows it is still private"),
        "{error}"
    );
}

/// The host's rules do not say all that hangs on a repository being private: a host that lists one in both
/// `public_repos` and `docker_repos` gives its `cf-docker` jobs a Docker daemon only while it is private. Private in
/// the kept list and public now, it is asked of GitHub all the same, and its `cf-docker` set is not served, so a
/// fork's pull request gets no Docker daemon.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_docker_set_of_a_repository_private_in_the_kept_list_and_public_now_is_not_served() {
    let mut rig = Rig::new(3).await;
    rig.stop_pump().await;
    rig.github.set_workflow(
        REPO,
        "docker.yml",
        "on: push\njobs:\n  image:\n    runs-on: [self-hosted, cf-2g, cf-docker]\n    steps: []\n",
    );
    let runner = || {
        service_with(
            &rig.github,
            &rig.console,
            &rig.parts,
            &rig.machines,
            &rig.token,
            &rig.battery,
            (
                &rig.outbox,
                None,
                &rig.settings,
                rig.folder.path(),
                rig.update_limit,
            ),
            |config| {
                config.policy.public_repos = vec![REPO.into()];
                config.policy.docker_repos = vec![REPO.into()];
            },
        )
    };
    let first = runner();
    first.discover().await;
    assert!(serves_docker(&first), "{:?}", first.sets());
    until("the cf-docker set at GitHub", || {
        rig.github
            .scale_sets()
            .iter()
            .any(|set| set.labels.iter().any(|label| label == "cf-docker"))
    })
    .await;
    first.kill();

    rig.github
        .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(61))));
    rig.github.set_private(REPO, false);
    let again = runner();
    again.discover().await;
    assert!(!serves_docker(&again), "{:?}", again.sets());
    let asked = rig
        .github
        .requests()
        .iter()
        .filter(|l| l.line == "GET /repos/org/app")
        .count();
    assert_eq!(asked, 1, "GitHub asked whether it is still private");
    again.kill();
}

/// A repository served from the kept list that GitHub then shows public has its scale sets closed at that look. One
/// GitHub gives no answer about keeps the sets it has, as GitHub last said it was private, and gets no new one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_served_from_the_kept_list_that_turns_public_is_closed_at_once() {
    let mut rig = Rig::lasting(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let before = served_sets(&rig);
    rig.restart().await;
    rig.github
        .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(3600))));
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before, "served from the kept list");

    // Past the 30 minutes an answer stands, GitHub does not answer: what is served goes on.
    rig.github
        .fail_until_recovered("GET /repos/org/app", Reply::text(502, "Bad gateway"));
    rig.later(Duration::from_secs(31 * 60));
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before, "kept while GitHub does not answer");
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("org/app: not served until GitHub shows it is still private"),
        "{error}"
    );

    // GitHub shows it public once the failed question's hold ended: its sets close in that look, long before the
    // limit resets.
    rig.github.recover("GET /repos/org/app");
    rig.github.set_private(REPO, false);
    rig.later(Duration::from_secs(5 * 60) + cf_daemon::RETRY_SPREAD + Duration::from_secs(1));
    rig.service.discover().await;
    assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("org/app: private in the kept list and public now"),
        "{error}"
    );
}

/// A visibility question GitHub refused or failed is not asked again before its hold ends, so failures do not spend
/// the address's 60 calls an hour at every look; the repository is not served meanwhile. The limit for calls with no
/// token (a 403 naming it, or a 429) holds every question until it resets; any other failure holds that repository's
/// for the wait GitHub named, else five minutes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_visibility_question_is_not_asked_again_before_its_hold_ends() {
    let five_minutes = Duration::from_secs(5 * 60);
    let cases: [(&str, ReplyOf, Option<Duration>, Duration, &str); 3] = [
        (
            "the limit, 403",
            || {
                Reply::status_json(
                    403,
                    &json!({"message": "API rate limit exceeded for 203.0.113.1."}),
                )
            },
            None,
            cf_daemon::RETRY_CEILING,
            "GitHub's limit for calls with no token holds until ",
        ),
        (
            "the limit, 429",
            || {
                Reply::status_json(429, &json!({"message": "Too many requests"}))
                    .with_header("retry-after", "120")
            },
            Some(Duration::from_secs(100)),
            Duration::from_secs(120),
            "GitHub's limit for calls with no token holds until ",
        ),
        (
            "a fault",
            || Reply::text(502, "Bad gateway"),
            Some(five_minutes - Duration::from_secs(20)),
            five_minutes,
            "GitHub did not answer the last question; asked again after ",
        ),
    ];
    for (case, reply, before, hold, why) in cases {
        let (rig, _) = started_again(rate_limited(Some(&reset_in(61))), |rig| {
            rig.github.fail_until_recovered("GET /repos/org/app", reply());
        })
        .await;
        let asks = |rig: &Rig| {
            rig.github
                .requests()
                .iter()
                .filter(|l| l.line == "GET /repos/org/app")
                .count()
        };
        assert_eq!(asks(&rig), 1, "{case}");
        assert!(served_sets(&rig).is_empty(), "{case}: {:?}", served_sets(&rig));
        for _ in 0..3 {
            rig.service.discover().await;
        }
        if let Some(before) = before {
            rig.later(before);
            rig.service.discover().await;
        }
        assert_eq!(asks(&rig), 1, "{case}: held back");
        let error = rig.service.discovery_error().expect("said");
        assert!(
            error.contains(&format!(
                "org/app: not served until GitHub shows it is still private ({why}"
            )),
            "{case}: {error}"
        );

        rig.github.recover("GET /repos/org/app");
        rig.later(hold + cf_daemon::RETRY_SPREAD + Duration::from_secs(1));
        rig.service.discover().await;
        assert_eq!(asks(&rig), 2, "{case}: asked again once its hold ended");
    }
}

/// However many private repositories a kept list holds, one look asks the visibility of ten at most, those GitHub
/// answered longest ago (or never) first, so the questions go round all of them over the looks.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_look_asks_the_visibility_of_ten_repositories_at_most_and_goes_round_them_all() {
    let (rig, _) = started_again(rate_limited(Some(&reset_in(3 * 3600))), |rig| {
        edit_kept(rig, |file| {
            let repos = &mut file.installations.get_mut(&1).expect("one").repositories;
            let first = repos[0].clone();
            for at in 0..40 {
                let mut more = first.clone();
                more.full_name = format!("org/r{at:02}");
                more.html_url = format!("https://github.com/org/r{at:02}");
                repos.push(more);
            }
        });
    })
    .await;
    let asked = |rig: &Rig| -> Vec<String> {
        rig.github
            .requests()
            .iter()
            .filter(|l| l.line.starts_with("GET /repos/org/") && l.line.matches('/').count() == 3)
            .map(|l| l.line.clone())
            .collect()
    };
    let first = asked(&rig);
    assert_eq!(first.len(), 10);
    // Every answer is past its 30 minutes: those never asked go before those asked at the first look.
    rig.later(Duration::from_secs(31 * 60));
    rig.service.discover().await;
    let second = asked(&rig)[10..].to_vec();
    assert_eq!(second.len(), 10, "{second:?}");
    assert!(
        second.iter().all(|line| !first.contains(line)),
        "{first:?} then {second:?}"
    );
}

/// A set served from a kept list is closed once the list is older than 90 minutes (by GitHub's clock) and GitHub
/// has not said within 30 minutes that its repository is still private: the job already running on it ends as
/// any job does and reaches the console. Once the list is read again, the repository is served again in that look.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_served_from_a_kept_list_closes_once_its_last_confirmation_is_older_than_ninety_minutes() {
    let mut rig = Rig::lasting(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let before = served_sets(&rig);
    // A job runs on it while the Runner starts again.
    let busy = rig.job_running().await;
    rig.restart().await;
    rig.github
        .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(3 * 3600))));
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before, "served from the kept list");

    // GitHub no longer answers the question with no token.
    rig.github
        .fail_until_recovered("GET /repos/org/app", Reply::text(502, "Bad gateway"));
    rig.later(Duration::from_secs(89 * 60));
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before, "89 minutes after the list was read");

    rig.later(Duration::from_secs(2 * 60));
    rig.service.discover().await;
    assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("org/app: its scale sets are closed: its last confirmation, the list read at ")
            && error.contains(" is older than 90 minutes; GitHub's limit resets at "),
        "{error}"
    );

    // The job that was running goes on, and ends as a job whose set is gone does: its machine ends, its end
    // reaches the console (as `finished`: the closed set no longer hears GitHub's result) and nothing is left.
    assert!(rig.standing().contains(&busy), "{:?}", rig.standing());
    rig.finish(&busy, "succeeded");
    until("the job's end at the console", || {
        rig.events()
            .iter()
            .any(|(id, _)| *id == format!("{busy}/completed"))
    })
    .await;
    assert_eq!(
        rig.events(),
        [
            (format!("{busy}/started"), Value::Null),
            (format!("{busy}/completed"), json!("finished"))
        ]
    );
    rig.nothing_left().await;

    // The list is read again: served again in that look.
    rig.github.recover(LISTING);
    rig.github.recover("GET /repos/org/app");
    rig.later(cf_daemon::RETRY_CEILING + cf_daemon::RETRY_SPREAD + Duration::from_secs(1));
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before, "served again once the list is read");
}

/// Past 90 minutes, a "still private" answer from GitHub in the last 30 minutes keeps the set served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_still_private_answer_keeps_a_set_past_ninety_minutes() {
    let mut rig = Rig::lasting(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let before = served_sets(&rig);
    rig.restart().await;
    rig.github
        .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(3 * 3600))));
    rig.service.discover().await;
    // Asked again once its first answer is past 30 minutes: a 404, still private, 81 minutes after the read.
    rig.later(Duration::from_secs(81 * 60));
    rig.service.discover().await;
    // Then GitHub stops answering: the answer of 10 minutes ago stands.
    rig.github
        .fail_until_recovered("GET /repos/org/app", Reply::text(502, "Bad gateway"));
    rig.later(Duration::from_secs(10 * 60));
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before, "91 minutes, answered 10 minutes ago");
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("older than 90 minutes, so it starts nothing"),
        "{error}"
    );
}

/// Two installations refused for the rate limit, one whose kept list is fresh and one whose list is past 90 minutes
/// with no answer from GitHub: only the second's sets close.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_the_sets_of_the_installation_whose_list_is_past_ninety_minutes_close() {
    let mut rig = Rig::lasting(3).await;
    rig.github.add_repo(SECOND, true);
    rig.github.set_workflow(SECOND, "ci.yml", WORKFLOW);
    rig.service.discover().await;
    until("both scale sets' sessions", || {
        rig.github.scale_sets().iter().filter(|s| s.has_session).count() == 2
    })
    .await;
    rig.restart_after(|rig| {
        rig.console.set_installations(&[(1, "org"), (2, "org")]);
        let hour_ago = epoch(rig.clock.now()) - 60 * 60;
        edit_kept(rig, |file| {
            let first = file.installations.get_mut(&1).expect("one");
            let at = first
                .repositories
                .iter()
                .position(|repo| repo.full_name == SECOND)
                .expect("the second");
            let second = first.repositories.remove(at);
            let mut list = first.clone();
            list.repositories = vec![second];
            list.read_at = hour_ago;
            file.installations.insert(2, list);
        });
    })
    .await;
    rig.github
        .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(3 * 3600))));
    rig.service.discover().await;
    let repos = |rig: &Rig| -> BTreeSet<String> { rig.service.sets().into_iter().map(|s| s.repo).collect() };
    assert_eq!(
        repos(&rig),
        BTreeSet::from([REPO.to_string(), SECOND.to_string()])
    );

    rig.github
        .fail_until_recovered("GET /repos/org/second", Reply::text(502, "Bad gateway"));
    rig.later(Duration::from_secs(31 * 60));
    rig.service.discover().await;
    assert_eq!(repos(&rig), BTreeSet::from([REPO.to_string()]));
}

/// A host serving from its kept list, then GitHub answering the installation's list with anything but the rate
/// limit (a fault, no answer at all): the 90-minute bound still holds. Nothing closes before it; past it, with no
/// answer about the repository, its set closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_kept_from_the_list_closes_past_ninety_minutes_whatever_github_answers_for_the_list() {
    let cases: [(&str, ReplyOf); 2] = [
        ("a fault", || Reply::text(502, "Bad gateway")),
        ("no answer", || Reply::Hang),
    ];
    for (case, reply) in cases {
        let mut rig = Rig::lasting(2).await;
        rig.service.discover().await;
        until("the scale set's session", || {
            rig.github.scale_sets().iter().any(|s| s.has_session)
        })
        .await;
        let before = served_sets(&rig);
        rig.restart().await;
        rig.github
            .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(3 * 3600))));
        rig.service.discover().await;
        assert_eq!(served_sets(&rig), before, "{case}: served from the kept list");

        rig.github.recover(LISTING);
        rig.github.fail_until_recovered(LISTING, reply());
        rig.github
            .fail_until_recovered("GET /repos/org/app", Reply::text(502, "Bad gateway"));
        rig.later(Duration::from_secs(89 * 60));
        rig.service.discover().await;
        assert_eq!(served_sets(&rig), before, "{case}: 89 minutes");
        rig.later(Duration::from_secs(2 * 60));
        rig.service.discover().await;
        assert!(served_sets(&rig).is_empty(), "{case}: {:?}", served_sets(&rig));
    }
}

/// GitHub's clock `skew` seconds ahead of this host's (negative: behind), as time passes on both.
fn github_ahead(rig: &Rig, skew: i64) {
    let host_ahead = epoch(rig.clock.now()) - epoch(std::time::SystemTime::now());
    rig.github.set_clock_offset(host_ahead + skew);
}

/// The list refused for GitHub's rate limit, with GitHub's `Date` at `github_now` and its reset 3 hours on.
fn rate_limited_at(github_now: i64) -> Reply {
    rate_limited(Some(&(github_now + 3 * 3600).to_string()))
        .with_header("date", &cf_fake_github::http_date(github_now))
}

/// A host whose clock is not GitHub's adopts a kept list on a dated refusal, then the list's calls fail with no
/// `Date` at all: the list's age goes on by GitHub's clock, through the offset of the last answer that had one. Its
/// set closes past 90 minutes by GitHub's clock, neither never (a host behind GitHub's) nor early (one ahead).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_refusal_with_no_date_ages_the_kept_list_by_githubs_last_clock() {
    for skew in [2 * 3600, 10 * 60, -2 * 3600] {
        let mut rig = Rig::lasting(2).await;
        github_ahead(&rig, skew);
        rig.service.discover().await;
        until("the scale set's session", || {
            rig.github.scale_sets().iter().any(|s| s.has_session)
        })
        .await;
        let before = served_sets(&rig);
        rig.restart().await;
        github_ahead(&rig, skew);
        rig.github
            .fail_until_recovered(LISTING, rate_limited_at(epoch(rig.clock.now()) + skew));
        rig.service.discover().await;
        assert_eq!(served_sets(&rig), before, "{skew}: served from the kept list");

        rig.github.recover(LISTING);
        rig.github.fail_until_recovered(LISTING, Reply::Drop);
        rig.github
            .fail_until_recovered("GET /repos/org/app", Reply::text(502, "Bad gateway"));
        rig.later(Duration::from_secs(89 * 60));
        github_ahead(&rig, skew);
        rig.service.discover().await;
        assert_eq!(served_sets(&rig), before, "{skew}: 89 minutes by GitHub's clock");
        rig.later(Duration::from_secs(2 * 60));
        github_ahead(&rig, skew);
        rig.service.discover().await;
        assert!(served_sets(&rig).is_empty(), "{skew}: {:?}", served_sets(&rig));
    }
}

/// Once a set was served from the kept list, a refusal whose `Date` puts the list in the future (GitHub's clock, or
/// this host's, moved back) does not make its age unknown: the list counts as past it, and the set closes with no
/// answer about its repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_list_dated_in_the_future_after_it_served_closes_its_sets() {
    let mut rig = Rig::lasting(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let before = served_sets(&rig);
    rig.restart().await;
    let read = epoch(rig.clock.now());
    // A reset a minute on, so the next look asks again.
    rig.github.fail_until_recovered(
        LISTING,
        rate_limited(Some(&(read + 120).to_string()))
            .with_header("date", &cf_fake_github::http_date(read + 60)),
    );
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before, "served from the kept list");

    rig.github.recover(LISTING);
    rig.github
        .fail_until_recovered(LISTING, rate_limited_at(read - 10 * 60));
    rig.github
        .fail_until_recovered("GET /repos/org/app", Reply::text(502, "Bad gateway"));
    // Past the answer GitHub gave at the adoption.
    rig.later(Duration::from_secs(31 * 60));
    rig.service.discover().await;
    assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));
    let error = rig.service.discovery_error().expect("said");
    assert!(error.contains("is dated after GitHub's now"), "{error}");
}

/// The App's installations refused (the console cannot be reached) while a set is served from the kept list: it
/// stays under 90 minutes, and closes past them with no answer about its repository.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_apps_installations_refused_past_ninety_minutes_close_a_set_kept_from_the_list() {
    // Tokens of an hour, so the installations are asked of the console again by then.
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let before = served_sets(&rig);
    rig.restart().await;
    rig.github
        .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(3 * 3600))));
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before, "served from the kept list");

    rig.github
        .fail_until_recovered("GET /repos/org/app", Reply::text(502, "Bad gateway"));
    rig.console.down(true);
    rig.later(Duration::from_secs(89 * 60));
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before, "89 minutes");
    rig.later(Duration::from_secs(2 * 60));
    rig.service.discover().await;
    assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));
    let error = rig.service.discovery_error().expect("said");
    assert!(error.contains("org/app: its scale sets are closed: "), "{error}");
}

/// A set served from a list read in this run of the host keeps #119's rule: refusals of the list past 90 minutes
/// and no answer about its repository do not close it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_from_a_list_read_in_this_run_is_not_closed_by_the_kept_lists_bound() {
    let rig = Rig::lasting(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let before = served_sets(&rig);
    rig.github
        .fail_until_recovered(LISTING, Reply::text(502, "Bad gateway"));
    rig.github
        .fail_until_recovered("GET /repos/org/app", Reply::text(502, "Bad gateway"));
    rig.later(Duration::from_secs(91 * 60));
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before);
}

/// Past 90 minutes the bound on questions a look never keeps a set from closing: twelve repositories whose
/// questions fail take every question of each look before it, and its set closes once GitHub's last answer about
/// it is 30 minutes and one look old. With GitHub answering, it is asked in its turn and stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_the_question_bound_never_reaches_closes_within_the_bound() {
    for answers in [true, false] {
        let mut rig = Rig::lasting(2).await;
        rig.service.discover().await;
        until("the scale set's session", || {
            rig.github.scale_sets().iter().any(|s| s.has_session)
        })
        .await;
        let before = served_sets(&rig);
        rig.restart_after(|rig| {
            // The installation of org/app is looked at first at the start, and last after it.
            rig.console.set_installations(&[(2, "org"), (1, "org")]);
            let hour_ago = epoch(rig.clock.now()) - 60 * 60;
            edit_kept(rig, |file| {
                let first = file.installations.get_mut(&1).expect("one");
                let mut second = first.clone();
                second.read_at = hour_ago;
                let template = first.repositories[0].clone();
                first.repositories = (0..12)
                    .map(|at| {
                        let mut more = template.clone();
                        more.full_name = format!("org/r{at:02}");
                        more.html_url = format!("https://github.com/org/r{at:02}");
                        more
                    })
                    .collect();
                file.installations.insert(2, second);
            });
        })
        .await;
        rig.github
            .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(3 * 3600))));
        if !answers {
            rig.github
                .fail_until_recovered("GET /repos/org/r", Reply::text(502, "Bad gateway"));
        }
        rig.service.discover().await;
        assert_eq!(served_sets(&rig), before, "{answers}: served from the kept list");
        rig.console.set_installations(&[(1, "org"), (2, "org")]);
        // Looks every five and a half minutes, past every failed question's hold: 38.5 minutes after the answer.
        for _ in 0..7 {
            rig.later(Duration::from_secs(5 * 60 + 31));
            rig.service.discover().await;
        }
        if answers {
            assert_eq!(served_sets(&rig), before, "answered in its turn");
        } else {
            assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));
            let error = rig.service.discovery_error().expect("said");
            assert!(error.contains("org/app: its scale sets are closed: "), "{error}");
        }
    }
}

/// A repository public in the kept list, which the host serves for `public_repos`, and that GitHub answers 404 for
/// past 90 minutes (private now, or gone) is no longer what the list says: its set closes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_public_in_the_kept_list_that_github_no_longer_shows_closes_past_ninety_minutes() {
    let mut rig = Rig::lasting(3).await;
    rig.stop_pump().await;
    let runner = || {
        service_with(
            &rig.github,
            &rig.console,
            &rig.parts,
            &rig.machines,
            &rig.token,
            &rig.battery,
            (
                &rig.outbox,
                None,
                &rig.settings,
                rig.folder.path(),
                rig.update_limit,
            ),
            |config| config.policy.public_repos = vec![REPO.into()],
        )
    };
    rig.github.set_private(REPO, false);
    let first = runner();
    first.discover().await;
    until("the scale set at GitHub", || !rig.github.scale_sets().is_empty()).await;
    let before: Vec<String> = first.sets().into_iter().map(|s| s.name).collect();
    first.kill();

    rig.github
        .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(3 * 3600))));
    let again = runner();
    again.discover().await;
    let served =
        |service: &TestService| -> Vec<String> { service.sets().into_iter().map(|s| s.name).collect() };
    assert_eq!(served(&again), before, "public, in public_repos: served");
    rig.github.set_private(REPO, true);
    rig.later(Duration::from_secs(91 * 60));
    again.discover().await;
    assert!(served(&again).is_empty(), "{:?}", served(&again));
    again.kill();
}

/// A repository of the first installation's kept list that is public now has its sets closed at that look, though
/// a later installation's list is refused too, which keeps every repository with a set being served unread.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_public_now_is_closed_when_a_later_installation_is_refused_too() {
    let mut rig = Rig::lasting(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let before = served_sets(&rig);
    rig.restart().await;
    let limited = || rate_limited(Some(&reset_in(3600)));
    rig.console.set_installations(&[(1, "org"), (2, "org")]);
    rig.github.fail_until_recovered(LISTING, limited());
    rig.service.discover().await;
    assert_eq!(served_sets(&rig), before, "served from the kept list");

    rig.github.set_private(REPO, false);
    rig.later(Duration::from_secs(31 * 60));
    rig.service.discover().await;
    assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));
}

/// The list is kept as read at GitHub's clock, the `Date` of its answer, so both ends of its age are GitHub's: one
/// read while this host's clock ran half an hour ahead is not taken for fresher than it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_list_is_dated_by_githubs_clock_when_it_is_read() {
    let mut rig = Rig::lasting(2).await;
    rig.github.set_clock_offset(-30 * 60);
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    rig.restart().await;
    // 65 minutes later by this host's clock, 95 by GitHub's since the read.
    let github_now = epoch(std::time::SystemTime::now()) + 65 * 60;
    rig.github.fail_until_recovered(
        LISTING,
        rate_limited(Some(&(github_now + 61).to_string()))
            .with_header("date", &cf_fake_github::http_date(github_now)),
    );
    rig.service.discover().await;
    assert!(served_sets(&rig).is_empty(), "{:?}", served_sets(&rig));
    let error = rig.service.discovery_error().expect("said");
    assert!(error.contains("older than 90 minutes"), "{error}");
}

/// A kept list that is not this user's alone, of another installation, or no file of this Runner's is not used.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_list_that_cannot_be_trusted_is_not_used() {
    let cases: [(&str, RigEdit); 3] = [
        ("others may read it", |rig| {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(kept_file(rig), std::fs::Permissions::from_mode(0o644)).expect("chmod");
        }),
        ("another installation", |rig| {
            edit_kept(rig, |file| {
                let list = file.installations.remove(&1).expect("one");
                file.installations.insert(2, list);
            });
        }),
        ("not JSON", |rig| {
            cf_secret::replace_private(&kept_file(rig), b"{\"version\": 1, \"api\"").expect("written");
        }),
    ];
    for (case, edit) in cases {
        let (rig, _) = started_again(rate_limited(Some(&reset_in(61))), edit).await;
        assert!(served_sets(&rig).is_empty(), "{case}: {:?}", served_sets(&rig));
    }
}

/// Once the limit reset, the list GitHub gives replaces the kept one: a repository taken out of the installation
/// meanwhile stops being served and its scale set goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn after_the_reset_a_repository_taken_out_meanwhile_stops_being_served() {
    let mut rig = Rig::new(3).await;
    rig.github.add_repo("org/gone", true);
    rig.github.set_workflow("org/gone", "ci.yml", WORKFLOW);
    rig.service.discover().await;
    until("both scale sets", || repos_with_sets(&rig).len() == 2).await;
    rig.restart().await;
    rig.github.remove_repo("org/gone");
    rig.github
        .fail_until_recovered(LISTING, rate_limited(Some(&reset_in(61))));
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 2, "both, from the kept list");

    rig.github.recover(LISTING);
    rig.later(Duration::from_secs(120));
    rig.service.discover().await;
    let served: Vec<String> = rig.service.sets().into_iter().map(|s| s.repo).collect();
    assert_eq!(served, [REPO]);
    until("its scale set deleted", || {
        repos_with_sets(&rig) == BTreeSet::from([REPO.to_string()])
    })
    .await;
    let kept = std::fs::read_to_string(kept_file(&rig)).expect("kept");
    assert!(!kept.contains("org/gone"), "{kept}");
}

/// Variables GitHub refused for its rate limit are no missing permission: the repository keeps the scale sets its
/// variables made, and a fresh host serves none made from empty variables.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limited_variables_keep_the_sets_they_made_and_never_serve_empty_ones() {
    let sized = "on: push\njobs:\n  sized:\n    runs-on: ${{ vars.CI_RUNNER }}\n    steps: []\n";
    for path in ["actions/variables", "actions/organization-variables"] {
        // A fresh host.
        let rig = Rig::new(3).await;
        rig.github.set_workflow(REPO, "sized.yml", sized);
        rig.github.set_variable(REPO, "CI_RUNNER", "cf-4g");
        rig.github
            .fail_until_recovered(path, rate_limited(Some(&reset_in(61))));
        rig.service.discover().await;
        let labels: Vec<Vec<String>> = rig.github.scale_sets().into_iter().map(|s| s.labels).collect();
        assert!(labels.is_empty(), "{path}: {labels:?}");
        let error = rig.service.discovery_error().expect("said");
        assert!(
            error.contains("org/app: its variables could not be read") && !error.contains("counts as"),
            "{path}: {error}"
        );
        assert!(retry_in(&rig).is_some(), "{path}");

        // A host that served them.
        let rig = Rig::new(3).await;
        rig.github.set_workflow(REPO, "sized.yml", sized);
        rig.github.set_variable(REPO, "CI_RUNNER", "cf-4g");
        rig.service.discover().await;
        until("two scale sets", || rig.github.scale_sets().len() == 2).await;
        let before: BTreeSet<Vec<String>> = rig.github.scale_sets().into_iter().map(|s| s.labels).collect();
        rig.github
            .fail_until_recovered(path, rate_limited(Some(&reset_in(61))));
        rig.service.discover().await;
        let after: BTreeSet<Vec<String>> = rig.github.scale_sets().into_iter().map(|s| s.labels).collect();
        assert_eq!(after, before, "{path}");
        assert_eq!(rig.service.sets().len(), 2, "{path}");
    }
}

/// With GitHub answering as usual, a look makes the calls it made before the ETags, asks with the ETag of each
/// listing it read, and keeps the same scale sets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_while_github_answers_makes_the_same_calls_with_etags_and_keeps_the_same_sets() {
    let rig = Rig::with_session().await;
    let rest = |from: usize| -> Vec<(String, bool)> {
        rig.github.requests()[from..]
            .iter()
            .filter(|r| {
                !r.from_console
                    && (r.line.starts_with("GET /repos/") || r.line.starts_with("GET /installation/"))
            })
            .map(|r| (r.line.clone(), r.if_none_match.is_some()))
            .collect()
    };
    let sets = rig
        .github
        .scale_sets()
        .into_iter()
        .map(|s| (s.id, s.name))
        .collect::<Vec<_>>();
    let from = rig.github.requests().len();
    let unchanged = rig.github.not_modified();
    rig.service.discover().await;
    let calls = rest(from);
    let mut lines: Vec<&str> = calls.iter().map(|(line, _)| line.as_str()).collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "GET /installation/repositories",
            "GET /repos/org/app/actions/organization-variables",
            "GET /repos/org/app/actions/runs",
            "GET /repos/org/app/actions/runs",
            "GET /repos/org/app/actions/variables",
            "GET /repos/org/app/contents/.github/workflows",
        ],
        "no blob read again"
    );
    for (line, tagged) in &calls {
        assert_eq!(*tagged, line != "GET /installation/repositories", "{line}");
    }
    assert_eq!(
        rig.github.not_modified() - unchanged,
        5,
        "every listing unchanged"
    );
    assert_eq!(
        rig.github
            .scale_sets()
            .into_iter()
            .map(|s| (s.id, s.name))
            .collect::<Vec<_>>(),
        sets
    );
    assert_eq!(rig.service.sets().len(), 1);
    assert_eq!(rig.service.next_retry(), None);
    assert_eq!(rig.service.discovery_error(), None);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_that_cannot_be_read_keeps_its_scale_sets_and_one_nothing_asks_for_is_deleted() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let runner = rig.job_running().await;

    // GitHub fails while the workflows are read: nothing is concluded from that.
    rig.github
        .fail("contents/.github/workflows", Reply::text(502, "bad gateway"), 100);
    rig.github.fail("git/trees", Reply::text(502, "bad gateway"), 100);
    rig.service.discover().await;
    assert!(rig.service.discovery_error().is_some());
    assert_eq!(rig.service.sets().len(), 1, "the scale set is still served");
    assert!(rig.github.scale_sets()[0].has_session);
    assert_eq!(rig.standing(), [runner.as_str()], "and its job goes on");
    rig.finish(&runner, "succeeded");
    rig.nothing_left().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_scale_set_no_workflow_asks_for_any_more_is_closed_and_deleted() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    rig.github.set_workflow(
        REPO,
        "ci.yml",
        "on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps: []\n",
    );
    rig.service.discover().await;
    assert_eq!(rig.service.sets(), []);
    assert_eq!(rig.github.scale_sets().len(), 0, "deleted at GitHub");
}

// A listener that fails while the console refuses every session call for its limit cannot close its session: GitHub
// keeps it, and refuses another for the scale set while it does. The session is closed before the next one opens, so
// the scale set is served again once the console takes calls, not once GitHub drops the old session by itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_whose_close_the_console_refused_is_closed_before_the_next_opens() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let set = rig.github.scale_sets()[0].id;
    let opens = format!("POST /svc/_apis/runtime/runnerscalesets/{set}/sessions");
    let closes = format!("DELETE /svc/_apis/runtime/runnerscalesets/{set}/sessions/");
    assert_eq!(rig.github.count(&opens), 1);
    rig.console.scaleset_answer(Some(
        Reply::status_json(
            429,
            &json!({"error": "Too many calls in five minutes", "code": "rate_limited"}),
        )
        .with_header("retry-after", "3"),
    ));
    // The token runs out: the refresh is refused, the listener fails, and so does its close.
    rig.github.expire_session_token(set);
    until("the listener to fail", || {
        rig.service.sets().iter().any(|s| s.error.is_some())
    })
    .await;
    assert!(
        rig.github.scale_sets()[0].has_session,
        "the session is still open at GitHub"
    );
    // The tries after the console's wait meet the same refusal; nothing reaches GitHub meanwhile.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(rig.github.count(&closes), 0);
    assert_eq!(rig.github.count(&opens), 1);
    rig.console.scaleset_answer(None);
    rig.job_running().await;
    assert_eq!(rig.github.count(&closes), 1, "the old session was closed");
    assert_eq!(
        rig.github.count(&opens),
        2,
        "and the next opened at the first try"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_repositories_that_ask_for_the_same_labels_each_get_their_jobs() {
    const OTHER: &str = "org/other";
    let rig = Rig::new(3).await;
    rig.github.add_repo(OTHER, true);
    rig.github.set_workflow(OTHER, "ci.yml", WORKFLOW);
    rig.service.discover().await;
    until("a session for each repository's scale set", || {
        let sets = rig.github.scale_sets();
        sets.len() == 2 && sets.iter().all(|s| s.has_session)
    })
    .await;
    let sets = rig.github.scale_sets();
    let repos: BTreeSet<&str> = sets.iter().map(|s| s.repo.as_str()).collect();
    assert_eq!(repos, BTreeSet::from([OTHER, REPO]));
    assert_ne!(sets[0].name, sets[1].name, "a name of its own for each");

    // A second look takes neither for a set nothing asks for.
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 2);
    assert!(rig.github.scale_sets().iter().all(|s| s.has_session));

    rig.queue().await;
    // GitHub hands a queued job only to a scale set whose polls showed room: the other repository's set too.
    until("the other repository's set to offer room", || {
        rig.github.offers_room(OTHER)
    })
    .await;
    rig.github.queue_job(OTHER, &["self-hosted", "cf-2g"], "build");
    until("a machine for the job of each", || rig.standing().len() == 2).await;
    for runner in rig.standing() {
        rig.github.start_job(&runner);
    }
    until("both starts at the console", || rig.events().len() == 2).await;
    let of: BTreeSet<String> = rig
        .console
        .job_events()
        .iter()
        .map(|event| event["repo"].as_str().unwrap_or("").to_string())
        .collect();
    assert_eq!(of, BTreeSet::from([OTHER.to_string(), REPO.to_string()]));

    // One of them stops asking: only its scale set goes, once its job is over.
    for runner in rig.standing() {
        rig.finish(&runner, "succeeded");
    }
    rig.nothing_left().await;
    rig.github.set_workflow(
        OTHER,
        "ci.yml",
        "on: push\njobs:\n  build:\n    runs-on: ubuntu-latest\n    steps: []\n",
    );
    rig.service.discover().await;
    let left = rig.github.scale_sets();
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].repo, REPO);
    assert!(left[0].has_session, "the other repository's listener goes on");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn whatever_github_answers_the_job_still_runs_and_nothing_is_left() {
    type Fault = Box<dyn Fn(&FakeGithub)>;
    let answers = |matcher: &'static str, reply: fn() -> Reply, times: usize| -> Fault {
        Box::new(move |github| github.fail(matcher, reply(), times))
    };
    // Each row: what goes wrong at GitHub.
    let faults: Vec<(&str, Fault)> = vec![
        (
            "401 as the session opens",
            answers(
                "POST /svc/_apis/runtime/runnerscalesets/10/sessions",
                || Reply::text(401, "bad credentials"),
                2,
            ),
        ),
        (
            "409: a session of before is still open",
            answers(
                "POST /svc/_apis/runtime/runnerscalesets/10/sessions",
                || Reply::status_json(409, &json!({"message": "exists"})),
                3,
            ),
        ),
        (
            "429 on the long poll",
            answers(
                "GET /svc/_apis/runtime/runnerscalesets/10/messages",
                || Reply::text(429, "slow down").with_header("retry-after", "0"),
                3,
            ),
        ),
        (
            "5xx on the long poll",
            answers(
                "GET /svc/_apis/runtime/runnerscalesets/10/messages",
                || Reply::text(503, "unavailable"),
                4,
            ),
        ),
        (
            "5xx as the Actions runner is registered",
            answers("generatejitconfig", || Reply::text(500, "boom"), 2),
        ),
        (
            "5xx as the scale set is made",
            answers(
                "POST /svc/_apis/runtime/runnerscalesets",
                || Reply::text(502, "bad gateway"),
                2,
            ),
        ),
        (
            // GitHub registered the Actions runner and the answer never came: it is found by its name.
            "the answer to a registration is lost",
            Box::new(|github| github.lose_answer("generatejitconfig", 1)),
        ),
        (
            // And GitHub fails when it is looked for: the name stays written down until GitHub answers.
            "the answer to a registration is lost and so is the look for it",
            Box::new(|github| {
                github.lose_answer("generatejitconfig", 1);
                github.fail(
                    "GET /svc/_apis/distributedtask/pools/0/agents",
                    Reply::text(500, "boom"),
                    3,
                );
            }),
        ),
        (
            "the answer to the acquired job's message is lost",
            Box::new(|github| github.lose_answer("GET /svc/_apis/runtime/runnerscalesets/10/messages", 1)),
        ),
    ];
    for (what, fault) in faults {
        let rig = Rig::new(2).await;
        fault(&rig.github);
        rig.service.discover().await;
        let runner = rig.job_running().await;
        rig.finish(&runner, "succeeded");
        until(what, || rig.events().len() == 2).await;
        assert_eq!(rig.events()[1].1, json!("success"), "{what}");
        rig.nothing_left().await;
        assert_eq!(rig.parts.vms.started().len(), 1, "{what}: one job, one machine");
        assert_eq!(
            rig.github.unspent_faults(),
            Vec::<String>::new(),
            "{what}: GitHub went wrong as often as set"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_poll_that_is_dropped_and_a_session_github_forgets_lose_no_job() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let set = rig.github.scale_sets()[0].id;
    // The answer that carries the job never arrives; then GitHub forgets the session altogether.
    rig.github.lose_answer(
        &format!("GET /svc/_apis/runtime/runnerscalesets/{set}/messages"),
        2,
    );
    let first = rig.job_running().await;
    rig.github.lose_session(set);
    let second = rig.job_running().await;
    rig.finish(&first, "succeeded");
    rig.finish(&second, "failed");
    until("both ends", || rig.events().len() == 4).await;
    rig.nothing_left().await;
    assert_eq!(rig.parts.vms.started().len(), 2, "two jobs, two machines");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registration_github_will_not_remove_yet_is_tried_again_until_it_is_gone() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    // The machine dies; GitHub still believes the job runs and will not remove its Actions runner under it.
    rig.parts.vms.die(job_name(&runner));
    until("the slot is free", || {
        rig.machines.snapshot().budget.slots.is_empty()
    })
    .await;
    until("GitHub refused twice", || {
        rig.github
            .count("DELETE /svc/_apis/distributedtask/pools/0/agents")
            >= 2
    })
    .await;
    assert_eq!(
        rig.github.runners(),
        [runner.as_str()],
        "still registered: GitHub has the say"
    );
    assert_eq!(
        rig.standing(),
        Vec::<String>::new(),
        "no machine is started in its place meanwhile"
    );
    rig.github.complete_job(&runner, "failed");
    until("the end at the console", || rig.events().len() == 2).await;
    assert_eq!(rig.events()[1].1, json!("guest-lost"));
    rig.nothing_left().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_the_console_is_away_reports_wait_and_arrive_later_in_order_each_once() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    // Its GitHub routes still answer: without them no job would start at all.
    rig.console.reports_down(true);
    let mut expected = Vec::new();
    for result in ["succeeded", "failed", "canceled"] {
        let runner = rig.job_running().await;
        until("the start waits", || rig.outbox.len() == expected.len() + 1).await;
        rig.finish(&runner, result);
        until("the end waits", || rig.outbox.len() == expected.len() + 2).await;
        expected.push(format!("{runner}/started"));
        expected.push(format!("{runner}/completed"));
    }
    assert_eq!(rig.events(), [], "the console heard nothing");
    until("GitHub is clean without the console", || {
        rig.github.runners().is_empty()
    })
    .await;

    // An answer that is lost on the way back: the console took the events and the Mac cannot know.
    rig.console.reports_down(false);
    rig.console.accept_then_drop_next_report(1);
    until("everything arrived", || rig.outbox.is_empty()).await;
    let sent = rig.console.job_event_ids();
    assert!(
        sent.len() > 6,
        "the batch whose answer was lost was sent again: {sent:?}"
    );
    let mut ids: Vec<String> = Vec::new();
    for id in sent {
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    assert_eq!(ids, expected, "in order; what was sent twice has the same id");
    let ends: Vec<Value> = rig
        .events()
        .into_iter()
        .filter(|e| !e.1.is_null())
        .map(|e| e.1)
        .collect();
    assert!(
        ends.contains(&json!("success"))
            && ends.contains(&json!("failure"))
            && ends.contains(&json!("cancelled"))
    );
    rig.nothing_left().await;
}

// added: a Runner that starts again (an update, a crash) on a host the console paused takes no job before the console
// answers: until then it goes by the pause it kept. Once the console says the pause is over, jobs start again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_host_that_starts_again_takes_no_job_before_the_console_answers() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.console.pause(true);
    until("the Mac says it is paused", || {
        rig.console
            .reports()
            .last()
            .is_some_and(|r| r["status"]["paused"] == json!(true))
    })
    .await;
    // The console makes the scale set calls, which only it can, but hears no report.
    rig.console.reports_down(true);
    rig.restart().await;
    for set in rig.github.scale_sets() {
        // GitHub lets a session that nobody polls expire.
        rig.github.lose_session(set.id);
    }
    rig.service.discover().await;
    rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    rig.settles("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    for _ in 0..3 {
        rig.later(Duration::from_secs(150));
        rig.service.look_at_queue().await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!rig.github.offers_room(REPO), "a paused host offers no room");
    assert_eq!(own_runners(&rig), Vec::<String>::new());
    assert!(
        rig.standing().is_empty(),
        "a paused host that started again starts nothing before the console answers"
    );

    rig.console.pause(false);
    rig.console.reports_down(false);
    room_again(&rig, &[&["self-hosted", "cf-2g"]]).await;
    // The job was queued while the Mac offered no room: it is held until the Runner looks at the queue again.
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    until(
        "the job gets a machine once the console says the pause is over",
        || !rig.standing().is_empty(),
    )
    .await;
}

fn hold_names(status: &cf_daemon::holds::LocalStatus) -> Vec<&str> {
    status.holds.iter().map(|hold| hold.name.as_str()).collect()
}

// added: holds set on the machine itself (a bot run, a stress run) take no new job whatever the console says; the job
// that runs finishes, the console's resume lifts no hold, and jobs start again only once every hold is lifted. The
// status the commands on the machine read names a hold only once the host takes no new job for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn holds_on_the_machine_take_no_new_job_until_every_one_is_lifted() {
    use cf_daemon::holds;
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    let (dir, status) = (
        holds::holds_dir(rig.folder.path()),
        holds::status_file(rig.folder.path()),
    );
    let now = std::time::SystemTime::now();
    holds::set(&dir, "bots", Some("bot run 42"), now).expect("set");
    holds::set(&dir, "stress", None, now).expect("set");
    rig.settles("the console hears the holds", || {
        rig.console.reports().last().is_some_and(|r| {
            r["status"]["open"] == json!(false)
                && r["status"]["reason"] == json!("held on the machine: bots (bot run 42), stress")
                && r["status"]["paused"] == json!(false)
                && r["status"]["holds"][0]["name"] == json!("bots")
                && r["status"]["holds"][0]["reason"] == json!("bot run 42")
                && r["status"]["holds"][1]["name"] == json!("stress")
                && r["status"]["holds"][1].get("reason").is_none()
        })
    })
    .await;
    let seen = holds::read_status(&status).expect("the status");
    assert_eq!(hold_names(&seen), ["bots", "stress"]);
    assert_eq!(seen.machines.len(), 1, "the job that runs goes on: {seen:?}");
    assert!(!seen.idle() && !seen.open && !seen.console_paused, "{seen:?}");

    rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        rig.standing(),
        [runner.as_str()],
        "a held host starts nothing new"
    );

    // The console pauses and resumes: the holds stay.
    rig.console.pause(true);
    rig.settles("the console's pause", || {
        rig.console
            .reports()
            .last()
            .is_some_and(|r| r["status"]["paused"] == json!(true))
    })
    .await;
    rig.console.pause(false);
    rig.settles("the console's resume", || {
        rig.console
            .reports()
            .last()
            .is_some_and(|r| r["status"]["paused"] == json!(false) && r["status"]["open"] == json!(false))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        rig.standing(),
        [runner.as_str()],
        "the console's resume lifts no hold"
    );

    rig.finish(&runner, "succeeded");
    rig.settles("nothing runs while held", || {
        holds::read_status(&status).is_some_and(|s| s.idle() && hold_names(&s) == ["bots", "stress"])
    })
    .await;
    assert_eq!(holds::lift(&dir, "bots"), Ok(true));
    rig.settles("one hold left", || {
        holds::read_status(&status).is_some_and(|s| hold_names(&s) == ["stress"])
    })
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(rig.standing().is_empty(), "one hold still holds");

    assert_eq!(holds::lift(&dir, "stress"), Ok(true));
    rig.settles("the console hears the host is open", || {
        rig.console.reports().last().is_some_and(|r| {
            r["status"].get("holds").is_none()
                && r["status"]["reason"] != json!("held on the machine: stress")
        })
    })
    .await;
    // The job was queued while the host offered no room: it is held until the Runner looks at the queue again.
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    until("the job that waited gets its machine", || {
        rig.standing().len() == 1
    })
    .await;
}

// added: a hold outlives the Runner: one that starts again on a held host takes no job, and says why at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_host_that_starts_again_takes_no_job() {
    use cf_daemon::holds;
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    let dir = holds::holds_dir(rig.folder.path());
    holds::set(&dir, "deploy", Some("world update"), std::time::SystemTime::now()).expect("set");
    rig.restart().await;
    for set in rig.github.scale_sets() {
        rig.github.lose_session(set.id);
    }
    rig.service.discover().await;
    rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    rig.settles("the first report says why", || {
        rig.console
            .reports()
            .last()
            .is_some_and(|r| r["status"]["reason"] == json!("held on the machine: deploy (world update)"))
    })
    .await;
    for _ in 0..3 {
        rig.later(Duration::from_secs(150));
        rig.service.look_at_queue().await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!rig.github.offers_room(REPO), "a held host offers no room");
    assert!(
        rig.standing().is_empty(),
        "a held host that started again starts nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_consoles_pause_takes_no_new_job_and_its_commands_are_done_or_answered() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.console.pause(true);
    until("the Mac says it is paused", || {
        rig.console
            .reports()
            .last()
            .is_some_and(|r| r["status"]["paused"] == json!(true) && r["status"]["reason"] == json!("paused"))
    })
    .await;
    // GitHub may still assign the job, to a poll that offered a second machine before the pause: it waits.
    rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        rig.standing(),
        [runner.as_str()],
        "a paused Mac starts nothing new"
    );

    let stop = rig
        .console
        .queue_command("stop-runner", Some(json!({"name": runner})));
    let update = rig.console.queue_command("rebuild-image", None);
    until("the machine is stopped", || rig.standing().is_empty()).await;
    until("both commands are answered", || {
        let results: Vec<Value> = rig
            .console
            .reports()
            .iter()
            .flat_map(|r| r["results"].as_array().cloned().unwrap_or_default())
            .collect();
        let of = |id: &str| results.iter().find(|r| r["id"] == json!(id)).cloned();
        of(&stop).is_some_and(|r| r["ok"] == json!(true))
            && of(&update).is_some_and(|r| {
                r["ok"] == json!(false)
                    && r["message"] == json!("this Runner does not do `rebuild-image` yet")
            })
    })
    .await;
    rig.github.complete_job(&runner, "canceled");
    until("the end", || rig.events().len() == 2).await;
    assert_eq!(rig.events()[1].1, json!("stopped"));

    rig.console.pause(false);
    until("the job that waited gets its machine", || {
        rig.standing().len() == 1
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_that_starts_again_adopts_the_job_reports_it_once_and_removes_what_is_left_at_github() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    let runs = rig.job_running().await;
    let dies = rig.job_running().await;
    until("both starts at the console", || rig.events().len() == 2).await;

    // The process dies with its sessions open; one vm-host dies while nobody watches.
    rig.restart().await;
    rig.parts.vms.die(job_name(&dies));
    for set in rig.github.scale_sets() {
        // GitHub lets a session that nobody polls expire.
        rig.github.lose_session(set.id);
    }
    rig.service.discover().await;
    until("the session of the new Runner", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    assert!(
        rig.standing().contains(&runs),
        "the machine that runs was left alone"
    );
    assert!(!rig.standing().contains(&dies));
    // GitHub still counts the lost job as assigned: no machine is started in its place, there is no job for one.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.parts.vms.started().len(), 2);
    assert_eq!(
        rig.github.runners().len(),
        2,
        "its registration stays while GitHub holds the job"
    );

    rig.github.complete_job(&dies, "failed");
    rig.finish(&runs, "succeeded");
    until("both ends at the console", || rig.events().len() == 4).await;
    let mut events = rig.events();
    events.sort_by(|a, b| a.0.cmp(&b.0));
    let mut expected = vec![
        (format!("{runs}/started"), Value::Null),
        (format!("{runs}/completed"), json!("success")),
        (format!("{dies}/started"), Value::Null),
        (format!("{dies}/completed"), json!("guest-lost")),
    ];
    expected.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(events, expected);
    rig.nothing_left().await;

    // And the new Runner takes new jobs.
    let next = rig.job_running().await;
    rig.finish(&next, "succeeded");
    until("the new job's end", || rig.events().len() == 6).await;
    rig.nothing_left().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_service_that_is_told_to_stop_closes_its_sessions_and_leaves_its_machines_running() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.stop_pump().await;
    rig.service.shutdown().await;
    assert!(
        rig.github.scale_sets().iter().all(|s| !s.has_session),
        "sessions are closed"
    );
    assert_eq!(
        rig.standing(),
        [runner.as_str()],
        "the job goes on without the Runner"
    );
    assert_eq!(rig.github.runners(), [runner], "and stays registered");
    let last = rig.console.reports().last().cloned().expect("a last report");
    assert_eq!(last["status"]["open"], json!(false));
    assert_eq!(last["status"]["reason"], json!("draining"));
}

/// A job event as the machines queue one.
fn started(runner: &str) -> JobEvent {
    serde_json::from_value(json!({
        "id": format!("{runner}/started"),
        "kind": "started",
        "runner": runner,
        "at": "2026-10-10T10:00:00Z",
    }))
    .expect("a job event")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_event_is_on_the_consoles_page_within_a_moment_and_a_console_that_is_away_is_not_asked_for_each()
 {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    let before = rig.console.reports().len();
    let (stop, stopped) = cf_scaleset::shutdown();
    let service = rig.service.clone();
    let running = tokio::spawn(async move { service.run(stopped).await });
    until("the loop's first report", || rig.console.reports().len() > before).await;

    // The console wants to hear again in a minute. The job's start does not wait for it.
    assert!(rig.outbox.push(started("mac-a-j1")));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        rig.console.job_event_ids(),
        ["mac-a-j1/started"],
        "the start is on the console's page within two looks"
    );
    assert!(rig.outbox.is_empty());
    // Told once: with nothing new the console hears again in its turn.
    let told = rig.console.reports().len();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        rig.console.reports().len(),
        told,
        "the console is told again with nothing new"
    );

    // A console that is away is asked once, and then in its turn: not once more for every job event.
    rig.console.down(true);
    let calls = rig.console.calls();
    assert!(rig.outbox.push(started("mac-a-j2")));
    until("the console was asked", || rig.console.calls() > calls).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let asked = rig.console.calls();
    assert!(rig.outbox.push(started("mac-a-j3")));
    assert!(rig.outbox.push(started("mac-a-j4")));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        rig.console.calls(),
        asked,
        "a console that is away was asked for every event"
    );
    assert_eq!(rig.outbox.len(), 3, "and the events wait");

    // Its next report in its turn carries them all, in order.
    rig.console.down(false);
    rig.service.report().await;
    assert_eq!(
        rig.console.job_event_ids(),
        [
            "mac-a-j1/started",
            "mac-a-j2/started",
            "mac-a-j3/started",
            "mac-a-j4/started"
        ]
    );
    // And a console that answers again hears the next event at once.
    assert!(rig.outbox.push(started("mac-a-j5")));
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(
        rig.console.job_event_ids().len(),
        5,
        "the next start is on the console's page at once"
    );
    stop.trigger();
    running.await.expect("the loop ends");
}

/// Every command result the console took, in order.
fn results(console: &FakeConsole) -> Vec<Value> {
    console
        .reports()
        .iter()
        .flat_map(|report| report["results"].as_array().cloned().unwrap_or_default())
        .collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn what_was_done_for_the_console_is_said_again_and_not_done_again() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.stop_pump().await;
    assert_eq!(
        rig.service.report().await,
        Duration::from_secs(60),
        "the console says when to report next"
    );
    let stop = rig
        .console
        .queue_command("stop-runner", Some(json!({"name": runner})));
    let other = rig.console.queue_command("rebuild-image", None);
    assert_eq!(
        rig.service.report().await,
        Duration::from_secs(5),
        "sooner while a command waits"
    );
    // The commands came with that answer and were done; the console is away when it is told.
    assert_eq!(rig.standing(), Vec::<String>::new(), "the machine was stopped");
    rig.console.down(true);
    assert_eq!(
        rig.service.report().await,
        Duration::from_secs(60),
        "the Mac's own pace while it is away"
    );
    rig.service.report().await;
    assert_eq!(results(&rig.console), Vec::<Value>::new());
    rig.console.down(false);
    rig.service.report().await;
    rig.service.report().await;
    let heard = results(&rig.console);
    assert_eq!(heard.len(), 2, "each once: {heard:?}");
    // What was done the first time is what is said: a second try would find no machine to stop.
    assert_eq!(heard[0]["id"], json!(stop));
    assert_eq!(heard[0]["ok"], json!(true));
    assert_eq!(heard[0]["message"], json!(format!("{runner} is being stopped")));
    assert_eq!(heard[1]["id"], json!(other));
    assert_eq!(heard[1]["ok"], json!(false));
    assert_eq!(
        heard[1]["message"],
        json!("this Runner does not do `rebuild-image` yet")
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_whose_answer_the_console_would_refuse_holds_up_no_report() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.stop_pump().await;
    rig.service.report().await;
    let before = rig.console.reports().len();
    // A result names its command by an id of 1 to 64 characters and says at most 4000 about it.
    rig.console.queue_command_as(&"i".repeat(65), "stop-runner", None);
    rig.console.queue_command_as("", "update", None);
    let wordy = rig.console.queue_command(&"k".repeat(5000), None);
    for _ in 0..3 {
        rig.service.report().await;
    }
    assert_eq!(
        rig.console.reports().len(),
        before + 3,
        "every report after the commands came still arrives"
    );
    let heard = results(&rig.console);
    assert_eq!(
        heard.len(),
        1,
        "only the one that can be answered, once: {heard:?}"
    );
    assert_eq!(heard[0]["id"], json!(wordy));
    assert_eq!(heard[0]["ok"], json!(false));
    let said = heard[0]["message"].as_str().expect("message");
    assert!(said.starts_with("this Runner does not do `kkkk"), "{said}");
    assert_eq!(said.chars().count(), 1000);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_mac_whose_token_the_console_does_not_know_asks_rarely_and_keeps_its_reports() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    until("the start at the console", || rig.events().len() == 1).await;
    rig.stop_pump().await;
    let stranger = service(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &Secret::new("not-this-macs-token".to_string()),
        &rig.battery,
        (
            &rig.outbox,
            Some(&rig.updates),
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
    );
    rig.finish(&runner, "succeeded");
    until("the end waits to be sent", || {
        pass(&rig.machines, 1);
        rig.outbox.len() == 1
    })
    .await;
    let reports = rig.console.reports().len();
    assert_eq!(
        stranger.report().await,
        Duration::from_secs(300),
        "five times as rarely"
    );
    assert_eq!(rig.console.reports().len(), reports, "the console took nothing");
    assert_eq!(rig.outbox.len(), 1, "and the job's end still waits");
    rig.service.report().await;
    assert_eq!(rig.events().len(), 2, "it arrives with the Mac's own token");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uninstall_stops_every_machine_and_leaves_nothing_at_github_or_the_console() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let busy = rig.job_running().await;
    rig.queue().await;
    until("a second machine", || rig.standing().len() == 2).await;

    // GitHub ends the job of an Actions runner that went away, in its own time.
    let github = rig.github.clone();
    let ends = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        github.complete_job(&busy, "failed");
    });
    let left = rig.service.retire(Duration::from_secs(8), true).await;
    ends.await.expect("ends");
    assert_eq!(left, Vec::<String>::new());
    assert_eq!(rig.standing(), Vec::<String>::new());
    assert_eq!(rig.github.runners(), Vec::<String>::new());
    assert_eq!(rig.github.scale_sets().len(), 0, "its scale set is deleted");
    assert_eq!(rig.parts.store.load().len(), 0);
    assert_eq!(rig.console.left(), [MACHINE]);
    let ends: Vec<Value> = rig
        .events()
        .into_iter()
        .map(|event| event.1)
        .filter(|end| !end.is_null())
        .collect();
    assert_eq!(ends, [json!("stopped")], "the job that was stopped is reported");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uninstall_reports_the_job_it_stopped_without_waiting_for_a_word_github_cannot_send() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    let busy = rig.job_running().await;
    until("the start at the console", || rig.events().len() == 1).await;
    rig.stop_pump().await;

    // Half a minute passes on the Mac while the uninstall runs, and then no more: far less than the time a job's
    // end waits for GitHub's word while somebody listens for it.
    let machines = rig.machines.clone();
    let ticks = tokio::spawn(async move {
        for second in 0.. {
            if second < 30 {
                pass(&machines, 1);
            } else {
                machines.tick();
            }
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
    });
    let github = rig.github.clone();
    let runner = busy.clone();
    let lets_go = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        github.complete_job(&runner, "failed");
    });
    let left = rig.service.retire(Duration::from_secs(6), true).await;
    ticks.abort();
    lets_go.await.expect("GitHub lets the job go");
    assert_eq!(left, Vec::<String>::new());
    assert_eq!(
        rig.events(),
        [
            (format!("{busy}/started"), Value::Null),
            (format!("{busy}/completed"), json!("stopped"))
        ],
        "the job that was stopped is at the console before the Mac leaves it"
    );
    assert_eq!(rig.parts.store.load().len(), 0, "and no record of it stays");
    assert_eq!(rig.console.left(), [MACHINE]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uninstall_says_what_it_could_not_remove() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    let busy = rig.job_running().await;
    rig.stop_pump().await;
    // Nobody looks at the machines and GitHub never ends the job: the machine stands, its registration stays.
    rig.parts.vms.ignore_stops(true);
    let left = rig.service.retire(Duration::from_millis(300), false).await;
    assert_eq!(left.len(), 2, "{left:?}");
    assert_eq!(left[0], format!("the machine of {busy} still stands"));
    assert!(left[1].ends_with("still has Actions runners"), "{left:?}");
    assert_eq!(
        rig.console.left(),
        Vec::<String>::new(),
        "the Mac was not asked to leave the console"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_registration_of_a_repository_no_look_has_shown_is_removed_all_the_same() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    // The Runner starts again and its machine died meanwhile; GitHub cannot be asked for the repositories.
    rig.restart().await;
    rig.parts.vms.die(job_name(&runner));
    rig.github.complete_job(&runner, "failed");
    // No look at GitHub ran in this Runner: the registration's repository is found by its name.
    until("the end at the console", || rig.events().len() == 2).await;
    rig.nothing_left().await;
    assert_eq!(rig.service.sets(), [], "no scale set was served to do it");
}

/// A job pinned to a kind of host (`[cf-4g, cf-macos]`, from a variable read with fromJSON) is served only by a
/// host whose config lists every host label it asks for; the others leave it to the hosts that have them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_that_asks_for_host_labels_is_served_only_by_a_host_that_has_them() {
    let rig = Rig::new(3).await;
    rig.github.set_workflow(
        REPO,
        "pinned.yml",
        "on: push\njobs:\n  heavy:\n    runs-on: ${{ fromJSON(vars.CI_RUNNER_HEAVY || '\"ubuntu-latest\"') }}\n    steps: []\n  linux:\n    runs-on: [cf-4g, cf-linux]\n    steps: []\n  both:\n    runs-on: [cf-4g, cf-linux, cf-macos]\n    steps: []\n",
    );
    rig.github
        .set_variable(REPO, "CI_RUNNER_HEAVY", r#"["cf-4g","cf-macos"]"#);
    let (served, problems) = rig.service.survey().await;
    assert_eq!(
        served,
        [
            "org/app: [cf-2g, self-hosted] as cf-2g",
            "org/app: [cf-4g, cf-macos] as cf-4g"
        ]
    );
    assert_eq!(problems, Vec::<String>::new());
}

/// A host kept for a label (`only_labels: ["cf-ops"]`) serves the jobs that ask for it and leaves every other one,
/// the default `[cf-2g, self-hosted]` too, to the other hosts, so its room is there when such a job comes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_kept_for_a_label_serves_only_the_jobs_that_ask_for_it() {
    let rig = Rig::new(3).await;
    rig.github.set_workflow(
        REPO,
        "ops.yml",
        "on: push\njobs:\n  plan:\n    runs-on: [cf-2g, cf-ops]\n    steps: []\n  tests:\n    runs-on: cf-4g\n    steps: []\n  linux:\n    runs-on: [cf-2g, cf-linux]\n    steps: []\n",
    );
    let ops = service_with(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            None,
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
        |config| {
            config.policy.host_labels = vec!["cf-linux".into(), "cf-ops".into()];
            config.policy.only_labels = vec!["cf-ops".into()];
        },
    );
    let (served, problems) = ops.survey().await;
    assert_eq!(served, ["org/app: [cf-2g, cf-ops] as cf-2g"]);
    assert_eq!(problems, Vec::<String>::new());
    // A host kept for nothing serves the jobs the other one left.
    let (served, _) = rig.service.survey().await;
    assert!(
        served.contains(&"org/app: [cf-4g] as cf-4g".to_string()),
        "{served:?}"
    );
}

/// The Mac host of 2026-11-30: two slots full of other jobs, and GitHub's rate limit on the App's installation keeps
/// every look at the repositories failing. With `first_labels: ["cf-ops"]` a `[cf-2g, cf-ops]` job gets a third
/// machine at once and both others go on; with no label put first its scale set offers no room and the job waits at
/// GitHub, as before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_put_first_gets_a_machine_beside_a_full_host_while_the_repositories_cannot_be_read() {
    for first in [true, false] {
        let mut rig = Rig::new(2).await;
        // Other jobs fill both slots before the hosts workflow comes: the fake's `offers_room` reads any scale set
        // of the repository, whatever labels it serves.
        let others = full_with_ops(&mut rig, first).await;
        rig.service.discover().await;
        until("a session for both scale sets", || {
            let sets = rig.github.scale_sets();
            sets.len() == 2 && sets.iter().all(|s| s.has_session)
        })
        .await;

        let limited = json!({"message": "API rate limit exceeded for installation ID 1."});
        for matcher in [
            "GET /installation/repositories",
            "contents/.github/workflows",
            "git/trees",
        ] {
            rig.github
                .fail(matcher, Reply::status_json(403, &limited), usize::MAX);
        }
        rig.service.discover().await;
        assert!(rig.service.discovery_error().is_some(), "first={first}");
        assert_eq!(
            rig.service.sets().len(),
            2,
            "first={first}: both sets are still served"
        );

        if !first {
            // Setting off: the scale set offers what any does on a full host, nothing, and its job waits at GitHub.
            let from = rig.rounds();
            rig.settles("30 rounds", || rig.rounds() >= from + 30).await;
            assert!(!rig.github.offers_room(REPO), "no room beyond the counts");
            let ops = rig.github.queue_job(REPO, &["cf-2g", "cf-ops"], "plan");
            let from = rig.rounds();
            rig.settles("30 rounds", || rig.rounds() >= from + 30).await;
            assert_eq!(
                rig.github.job_state(ops),
                Some(JobState::Available),
                "it waits at GitHub"
            );
            let mut standing = rig.standing();
            standing.sort();
            let mut others = others.to_vec();
            others.sort();
            assert_eq!(standing, others, "no third machine, nothing stopped");
            continue;
        }
        // The other scale set is full: only the one put first offers room.
        rig.settles("room for the job put first", || rig.github.offers_room(REPO))
            .await;
        let ops = rig.github.queue_job(REPO, &["cf-2g", "cf-ops"], "plan");
        rig.settles("a machine for the job put first", || rig.standing().len() == 3)
            .await;
        let standing = rig.standing();
        assert!(
            others.iter().all(|runner| standing.contains(runner)),
            "nothing stopped: {standing:?}"
        );
        let third = standing
            .iter()
            .find(|runner| !others.contains(runner))
            .expect("the third")
            .clone();
        rig.github.start_job(&third);
        assert_eq!(rig.github.job_state(ops), Some(JobState::Running(third.clone())));
        assert_eq!(
            rig.machines.snapshot().budget.slots.len(),
            3,
            "no slot lost or doubled"
        );
    }
}

/// A host with two slots and `cf-ops` put first, or no label when `first` is false, both slots taken by jobs that
/// run, and a hosts workflow that asks for `[cf-2g, cf-ops]`. Says the two that run.
async fn full_with_ops(rig: &mut Rig, first: bool) -> [String; 2] {
    rig.configure(move |config| {
        config.policy.host_labels = vec!["cf-macos".into(), "cf-ops".into()];
        config.policy.first_labels = if first { vec!["cf-ops".into()] } else { vec![] };
    })
    .await;
    rig.service.discover().await;
    let others = [rig.job_running().await, rig.job_running().await];
    rig.github.set_workflow(
        REPO,
        "hosts.yml",
        "on: push\njobs:\n  plan:\n    runs-on: [cf-2g, cf-ops]\n    steps: []\n",
    );
    others
}

/// The name this host gives the scale set of [`REPO`] for `labels`.
fn set_name(labels: &[&str]) -> String {
    cf_daemon::names::scale_set_name(MACHINE, REPO, &cf_workflows::LabelSet::new(labels))
}

/// The scale sets GitHub has, as `(name, labels)`, by name.
fn sets_at_github(rig: &Rig) -> Vec<(String, Vec<String>)> {
    let mut sets: Vec<(String, Vec<String>)> = rig
        .github
        .scale_sets()
        .into_iter()
        .map(|set| (set.name, set.labels))
        .collect();
    sets.sort();
    sets
}

/// The scale sets the Runner serves, by name.
fn served(rig: &Rig) -> Vec<String> {
    let mut names: Vec<String> = rig.service.sets().into_iter().map(|set| set.name).collect();
    names.sort();
    names
}

/// The sets of [`REPO`] on a host that serves deploys, whose one workflow names no deploy label: `(name, labels)`.
fn with_deploys() -> Vec<(String, Vec<String>)> {
    let mut sets: Vec<(String, Vec<String>)> = [
        vec!["cf-2g", "self-hosted"],
        vec!["cf-deploy"],
        vec!["cf-deploy-4g"],
    ]
    .into_iter()
    .map(|labels| (set_name(&labels), labels.into_iter().map(String::from).collect()))
    .collect();
    sets.sort();
    sets
}

async fn sessions_for(rig: &Rig, count: usize) {
    rig.settles("a session for every scale set", || {
        let sets = rig.github.scale_sets();
        sets.len() == count && sets.iter().all(|set| set.has_session)
    })
    .await;
}

/// `deploy_sets` on: every served repository gets `[cf-deploy]` and `[cf-deploy-4g]` though no workflow names them,
/// so that they stand before a workflow moves its deploys onto them. Off, the default, none is made.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_serves_deploys_gives_a_repository_both_deploy_sets_unasked_and_one_that_does_not_none() {
    for deploy_sets in [true, false] {
        let mut rig = Rig::new(2).await;
        rig.configure(move |config| config.policy.deploy_sets = deploy_sets)
            .await;
        rig.service.discover().await;
        let want = if deploy_sets {
            with_deploys()
        } else {
            vec![(
                set_name(&["cf-2g", "self-hosted"]),
                vec!["cf-2g".into(), "self-hosted".into()],
            )]
        };
        sessions_for(&rig, want.len()).await;
        assert_eq!(sets_at_github(&rig), want, "deploy_sets={deploy_sets}");
        assert_eq!(
            served(&rig),
            want.iter().map(|(name, _)| name.clone()).collect::<Vec<_>>(),
            "deploy_sets={deploy_sets}"
        );
        let sizes: Vec<Value> = rig.report()["status"]["sizes"]
            .as_array()
            .expect("sizes")
            .iter()
            .map(|size| size["size"].clone())
            .collect();
        let mut labels = vec!["cf-2g", "cf-4g", "cf-6g", "cf-8g"];
        if deploy_sets {
            labels.extend(["cf-deploy", "cf-deploy-4g"]);
        }
        assert_eq!(sizes, labels.into_iter().map(Value::from).collect::<Vec<_>>());
    }
}

/// A container host (`deploy_sets` off, kept for `cf-container`) neither makes nor serves a deploy set, not even
/// `[cf-deploy, cf-container]` that a workflow names and that its labels would otherwise take: a deploy job holds
/// deploy tokens and runs in a machine of its own.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_container_host_makes_and_serves_no_deploy_set_even_one_a_workflow_names_for_it() {
    let mut rig = Rig::new(2).await;
    rig.github.set_workflow(
        REPO,
        "deploy.yml",
        "on: push\njobs:\n  deploy:\n    runs-on: [cf-deploy, cf-container]\n    steps: []\n  big:\n    runs-on: [cf-deploy-4g, cf-container]\n    steps: []\n  test:\n    runs-on: [cf-2g, cf-container]\n    steps: []\n",
    );
    rig.configure(|config| {
        config.policy.deploy_sets = false;
        config.policy.host_labels = vec!["cf-container".into()];
        config.policy.only_labels = vec!["cf-container".into()];
    })
    .await;
    let (survey, problems) = rig.service.survey().await;
    assert_eq!(survey, ["org/app: [cf-2g, cf-container] as cf-2g"]);
    assert_eq!(problems, Vec::<String>::new());
    rig.service.discover().await;
    sessions_for(&rig, 1).await;
    let test = set_name(&["cf-2g", "cf-container"]);
    assert_eq!(
        sets_at_github(&rig),
        [(test.clone(), vec!["cf-2g".into(), "cf-container".into()])]
    );
    assert_eq!(served(&rig), [test]);
    // A deploy job queued all the same is left to the hosts that serve deploys.
    let deploy = rig
        .github
        .queue_job(REPO, &["cf-deploy", "cf-container"], "deploy");
    rig.service.discover().await;
    let from = rig.rounds();
    rig.settles("10 rounds", || rig.rounds() >= from + 10).await;
    assert_eq!(rig.github.job_state(deploy), Some(JobState::Available));
    assert_eq!(rig.github.scale_sets().len(), 1, "no set made for it");
    assert_eq!(rig.standing(), Vec::<String>::new());
}

/// A Runner started again while the rate limit is used up serves the deploy sets GitHub has of it beside the others,
/// though no workflow could be read; started so with `deploy_sets` off, it serves none of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_started_again_while_the_limit_is_used_up_serves_its_deploy_sets_only_while_it_serves_deploys()
 {
    let mut rig = Rig::new(2).await;
    rig.configure(|config| config.policy.deploy_sets = true).await;
    rig.service.discover().await;
    sessions_for(&rig, 3).await;
    let before: Vec<(i64, String)> = {
        let mut sets: Vec<(i64, String)> = rig
            .github
            .scale_sets()
            .into_iter()
            .map(|set| (set.id, set.name))
            .collect();
        sets.sort();
        sets
    };
    rig.restart().await;
    rig.github
        .fail_until_recovered("GET /repos/org/app/contents", rate_limited(Some(&reset_in(61))));
    rig.service.discover().await;
    let names: Vec<String> = with_deploys().into_iter().map(|(name, _)| name).collect();
    assert_eq!(served(&rig), names);
    sessions_for(&rig, 3).await;
    let mut after: Vec<(i64, String)> = rig
        .github
        .scale_sets()
        .into_iter()
        .map(|set| (set.id, set.name))
        .collect();
    after.sort();
    assert_eq!(after, before, "the same scale sets, none made or deleted");
    assert!(
        rig.service
            .discovery_error()
            .is_some_and(|e| e.contains("org/app: its workflows could not be read")),
        "still said"
    );

    // Started again so with deploy_sets off: the deploy sets GitHub has of it are not served.
    rig.tweak = Arc::new(|config| config.policy.deploy_sets = false);
    rig.restart().await;
    rig.service.discover().await;
    assert_eq!(served(&rig), [set_name(&["cf-2g", "self-hosted"])]);
}

/// Every shared host has `cf-gate` and starts its jobs first, so a public repository gets no such set: a fork's pull
/// request could name the label and go before every other job. It is told so, once, and a private one is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_repository_gets_no_cf_gate_set_and_is_told() {
    const GATE_WORKFLOW: &str = "on: push\njobs:\n  plan:\n    runs-on: [cf-2g, cf-gate]\n    steps: []\n";
    const PUBLIC_GATE: &str = "org/open: cf-gate jobs run for private repositories only";
    let gate = vec!["cf-2g".to_string(), "cf-gate".into()];
    let mut rig = Rig::new(2).await;
    rig.configure(|config| {
        config.policy.host_labels = vec!["cf-linux".into(), "cf-gate".into()];
        config.policy.first_labels = vec!["cf-gate".into()];
    })
    .await;
    rig.github.add_repo(OPEN, false);
    for repo in [OPEN, REPO] {
        rig.github.set_workflow(repo, "ci.yml", WORKFLOW);
        rig.github.set_workflow(repo, "gate.yml", GATE_WORKFLOW);
    }
    rig.service.discover().await;
    sessions_for(&rig, 3).await;
    assert_eq!(labels_served(&rig, OPEN), build_only());
    assert!(
        labels_served(&rig, REPO).contains(&gate),
        "{:?}",
        labels_served(&rig, REPO)
    );
    let error = rig.service.discovery_error().unwrap_or_default();
    assert_eq!(error.matches(PUBLIC_GATE).count(), 1, "{error}");

    // No workflow names it now, but such a job is queued there by a branch of its own.
    rig.github.set_workflow(OPEN, "gate.yml", WORKFLOW);
    under_way_elsewhere(&rig, OPEN, &["cf-2g", "cf-gate"]);
    rig.service.discover().await;
    assert_eq!(labels_served(&rig, OPEN), build_only());
    let error = rig.service.discovery_error().unwrap_or_default();
    assert_eq!(error.matches(PUBLIC_GATE).count(), 1, "{error}");
}

/// The labels of each set the Runner serves of `repo`, sorted.
fn labels_served(rig: &Rig, repo: &str) -> Vec<Vec<String>> {
    let mut sets: Vec<Vec<String>> = rig
        .service
        .sets()
        .into_iter()
        .filter(|set| set.repo == repo)
        .map(|set| set.labels)
        .collect();
    sets.sort();
    sets
}

/// [`labels_served`] of a repository served without its deploy sets: the one set of [`WORKFLOW`].
fn build_only() -> Vec<Vec<String>> {
    vec![vec!["cf-2g".to_string(), "self-hosted".into()]]
}

const DEPLOY_WORKFLOW: &str = "on: push\njobs:\n  deploy:\n    runs-on: cf-deploy\n    steps: []\n";

/// What the report says of a public repository that names a deploy label.
const PUBLIC_DEPLOYS: &str = "org/open: deploy jobs run for private repositories only";

/// A public repository gets no deploy set: a fork's pull request could name one and go before every other job.
/// One whose workflows name a deploy label is told so in the report, and so is one with a deploy job queued.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_repository_gets_no_deploy_set_and_one_that_names_a_deploy_label_is_told() {
    let mut rig = Rig::new(2).await;
    rig.configure(|config| config.policy.deploy_sets = true).await;
    rig.github.add_repo(OPEN, false);
    rig.github.set_workflow(OPEN, "ci.yml", WORKFLOW);
    rig.github.set_workflow(OPEN, "deploy.yml", DEPLOY_WORKFLOW);
    rig.service.discover().await;
    sessions_for(&rig, 4).await;
    assert_eq!(labels_served(&rig, OPEN), build_only());
    assert_eq!(labels_served(&rig, REPO).len(), 3, "the private one has both");
    let error = rig.service.discovery_error().unwrap_or_default();
    assert_eq!(error.matches(PUBLIC_DEPLOYS).count(), 1, "{error}");

    // No workflow names one now, but a deploy job is queued there by a branch of its own.
    rig.github.set_workflow(OPEN, "deploy.yml", WORKFLOW);
    under_way_elsewhere(&rig, OPEN, &["cf-deploy-4g"]);
    rig.service.discover().await;
    assert_eq!(labels_served(&rig, OPEN), build_only());
    let error = rig.service.discovery_error().unwrap_or_default();
    assert_eq!(error.matches(PUBLIC_DEPLOYS).count(), 1, "{error}");
}

/// A fork's queued deploy job puts no deploy set first, not even on a private repository: only the repository's own
/// deploys do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forks_queued_deploy_job_makes_no_demand() {
    let mut rig = Rig::new(2).await;
    // Queued before the sets stand, so GitHub hands them to none: they wait in the queue.
    let fork = rig
        .github
        .queue_job_at(REPO, &["cf-deploy"], "deploy", "refs/pull/7/merge");
    rig.github.from_fork(fork);
    rig.github
        .queue_job_at(REPO, &["cf-deploy-4g"], "deploy", "refs/pull/8/merge");
    rig.configure(|config| config.policy.deploy_sets = true).await;
    rig.service.discover().await;
    sessions_for(&rig, 3).await;
    rig.service.look_at_queue().await;
    let key = |label: &str| {
        let set = rig
            .github
            .scale_sets()
            .into_iter()
            .find(|set| set.labels == [label])
            .expect("the deploy set");
        (REPO.to_string(), set.id)
    };
    assert_eq!(rig.machines.queued(&key("cf-deploy")), Some(false), "the fork's");
    assert_eq!(
        rig.machines.queued(&key("cf-deploy-4g")),
        Some(true),
        "the branch's"
    );
}

/// A repository that turns public loses its deploy sets at the next look.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_that_turns_public_loses_its_deploy_sets_at_the_next_look() {
    let mut rig = Rig::new(2).await;
    rig.configure(|config| config.policy.deploy_sets = true).await;
    rig.github.add_repo(OPEN, true);
    rig.github.set_workflow(OPEN, "ci.yml", WORKFLOW);
    rig.service.discover().await;
    sessions_for(&rig, 6).await;
    assert_eq!(labels_served(&rig, OPEN).len(), 3);
    rig.github.set_private(OPEN, false);
    rig.service.discover().await;
    assert_eq!(labels_served(&rig, OPEN), build_only());
}

/// Started again while a repository that turned public cannot be read, the Runner serves the deploy sets GitHub
/// still has of it no more than a fresh look would.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_started_again_serves_no_deploy_set_of_a_repository_that_turned_public() {
    let mut rig = Rig::new(2).await;
    rig.configure(|config| config.policy.deploy_sets = true).await;
    rig.github.add_repo(OPEN, true);
    rig.github.set_workflow(OPEN, "ci.yml", WORKFLOW);
    rig.service.discover().await;
    sessions_for(&rig, 6).await;
    rig.github.set_private(OPEN, false);
    rig.tweak = Arc::new(|config| config.policy.deploy_sets = true);
    rig.restart().await;
    rig.github
        .fail_until_recovered("GET /repos/org/open/contents", rate_limited(Some(&reset_in(61))));
    rig.service.discover().await;
    assert!(
        rig.service
            .discovery_error()
            .is_some_and(|e| e.contains("org/open: its workflows could not be read")),
        "the standing path"
    );
    assert_eq!(labels_served(&rig, OPEN), build_only());
}

/// One machine kept for deploys leaves a cf-2g no room on a host of two beside one that runs: the report says
/// `kept-for-deploys` for it and how many kept machines a deploy holds, to the console and to the commands on the
/// machine alike; a deploy then takes the kept machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn machines_kept_for_deploys_keep_a_cf_2g_out_and_the_reports_say_so() {
    use cf_daemon::holds::{StatusKept, StatusSize, read_status, status_file};
    let mut settings = settings_for(2);
    settings.deploy_reserve = [1, 0];
    // A cf-4g would never fit beside the kept cf-deploy, a reserve refused at start: this host runs none.
    settings.vcpus[1] = settings.away.cpus + 1;
    let mut rig = Rig::with_settings(settings).await;
    rig.configure(|config| config.policy.deploy_sets = true).await;
    rig.service.discover().await;
    // No [cf-deploy-4g]: the host runs no cf-4g machine.
    sessions_for(&rig, 2).await;
    assert_eq!(
        served(&rig),
        [set_name(&["cf-2g", "self-hosted"]), set_name(&["cf-deploy"])]
    );
    let build = rig.job_running().await;
    let report = rig.report();
    assert_eq!(
        report["status"]["sizes"],
        json!([
            {"size": "cf-2g", "free": 0, "why": "kept-for-deploys"},
            {"size": "cf-4g", "free": -1, "why": "never"},
            {"size": "cf-6g", "free": -1, "why": "never"},
            {"size": "cf-8g", "free": -1, "why": "never"},
            {"size": "cf-deploy", "free": 1},
            {"size": "cf-deploy-4g", "free": -1, "why": "never"},
        ])
    );
    assert_eq!(
        report["status"]["deployReserve"],
        json!([{"size": "cf-deploy", "kept": 1, "free": 1}])
    );
    let local = || read_status(&status_file(rig.folder.path())).expect("the local status");
    rig.settles("the local status with the cf-2g that runs", || {
        local().machines.len() == 1
    })
    .await;
    let status = local();
    assert_eq!(
        status.sizes[0],
        StatusSize {
            size: "cf-2g".into(),
            free: Some(0),
            why: Some("kept-for-deploys".into()),
        }
    );
    assert_eq!(
        status.sizes[4],
        StatusSize {
            size: "cf-deploy".into(),
            free: Some(1),
            why: None,
        }
    );
    assert_eq!(
        status.kept_for_deploys,
        [StatusKept {
            size: "cf-deploy".into(),
            kept: 1,
            free: 1,
        }]
    );

    // The kept machine is room the deploy set alone offers: GitHub would hand a cf-2g job queued now to nobody.
    rig.settles("room for deploys alone", || {
        rig.github.offers_room(REPO) && !rig.github.offers_room_to(REPO, &["self-hosted", "cf-2g"])
    })
    .await;
    // Full but for the kept machine: only a deploy could start, and GitHub hands one to the deploy set's polls, so the
    // queue is not read.
    assert_eq!(rig.machines.room_now(), Some(false));
    let before = queue_reads(&rig);
    assert_eq!(look_each_second(&rig, 300).await, Vec::<u64>::new());
    assert_eq!(queue_reads(&rig), before);

    // A deploy comes: it takes the kept machine, and nothing is left for anyone.
    let deploy = rig.github.queue_job(REPO, &["cf-deploy"], "deploy");
    // Its set offers the kept machine, so GitHub hands it over as it is queued.
    assert!(matches!(
        rig.github.job_state(deploy),
        Some(JobState::Acquired(_))
    ));
    rig.settles("a machine for the deploy", || rig.standing().len() == 2)
        .await;
    let runner = rig
        .standing()
        .into_iter()
        .find(|runner| *runner != build)
        .expect("the deploy's runner");
    rig.github.start_job(&runner);
    assert_eq!(rig.github.job_state(deploy), Some(JobState::Running(runner)));
    let report = rig.report();
    assert_eq!(
        report["status"]["deployReserve"],
        json!([{"size": "cf-deploy", "kept": 1, "free": 0}])
    );
    assert_eq!(
        report["status"]["sizes"][0],
        json!({"size": "cf-2g", "free": 0, "why": "full"})
    );
    assert_eq!(
        report["status"]["sizes"][4],
        json!({"size": "cf-deploy", "free": 0, "why": "full"})
    );
}

/// A `[cf-2g, cf-ops]` job GitHub holds back while its scale set offers the room beyond the counts of a full host
/// gets an Actions runner of its own in that room, as a held job of a host with a free slot does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_put_first_that_github_holds_from_a_full_host_gets_an_actions_runner_of_its_own() {
    let mut rig = Rig::new(2).await;
    let others = full_with_ops(&mut rig, true).await;
    let ops = held_jobs(&rig, &[&["cf-2g", "cf-ops"]]).await[0];
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    let own: Vec<String> = rig
        .github
        .plain_runners()
        .into_iter()
        .map(|(name, _, labels)| {
            assert_eq!(labels, ["cf-2g", "cf-ops"], "{name}");
            name
        })
        .collect();
    assert_eq!(own.len(), 1, "one Actions runner of its own: {own:?}");
    rig.settles("its machine beside the two", || rig.standing().len() == 3)
        .await;
    // Its slot rang the listeners' bells, and their next polls tell GitHub the room beyond the counts is taken. A
    // guest boots for many seconds, so its Actions runner comes online after them: before they land, GitHub's look
    // would hand the job to the scale set, as in probe N, and the test would see whichever came first.
    rig.settles("the scale set's polls offer no more room", || {
        !rig.github.offers_room(REPO)
    })
    .await;
    rig.github.runner_online(&own[0]);
    rig.github.start_job(&own[0]);
    assert_eq!(rig.github.job_state(ops), Some(JobState::Running(own[0].clone())));
    let standing = rig.standing();
    assert!(
        others.iter().all(|runner| standing.contains(runner)),
        "nothing stopped: {standing:?}"
    );
}

/// The same, with a `[cf-2g]` job of the repository queued too: an Actions runner with all the set's labels could take
/// that one, which this host serves, and the room beyond the counts is for jobs put first alone. None starts.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_job_put_first_gets_none_of_its_own_while_a_job_with_fewer_labels_waits() {
    let mut rig = Rig::new(2).await;
    full_with_ops(&mut rig, true).await;
    held_jobs(&rig, &[&["cf-2g", "cf-ops"], &["cf-2g"]]).await;
    for _ in 0..2 {
        rig.later(Duration::from_secs(130));
        rig.service.look_at_queue().await;
    }
    assert_eq!(rig.github.plain_runners(), vec![], "none of its own");
    assert_eq!(rig.standing().len(), 2, "no machine beyond the counts");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_survey_says_what_would_be_served_and_what_cannot_be_read_and_changes_nothing_at_github() {
    let rig = Rig::new(3).await;
    rig.github.set_workflow(
        REPO,
        "sized.yml",
        "on: push\njobs:\n  sized:\n    runs-on: ${{ vars.CI_RUNNER }}\n    steps: []\n",
    );
    rig.github.set_variable(REPO, "CI_RUNNER", "cf-4g");
    let (served, problems) = rig.service.survey().await;
    assert_eq!(
        served,
        [
            "org/app: [cf-2g, self-hosted] as cf-2g",
            "org/app: [cf-4g] as cf-4g"
        ]
    );
    assert_eq!(problems, Vec::<String>::new());

    // The App may not read variables: the survey says so, which is what an install is checked with.
    rig.github.fail(
        "actions/variables",
        Reply::status_json(403, &json!({"message": "Resource not accessible by integration"})),
        100,
    );
    let (served, problems) = rig.service.survey().await;
    // A label that comes from a variable is not known then: it stands for the pool's label, at its size.
    assert_eq!(
        served,
        [
            "org/app: [self-hosted] as cf-4g",
            "org/app: [cf-2g, self-hosted] as cf-2g"
        ]
    );
    assert_eq!(problems.len(), 1);
    assert!(
        problems[0].starts_with("org/app: its variables could not be read"),
        "{problems:?}"
    );

    assert_eq!(rig.github.scale_sets().len(), 0, "no scale set was made");
    let writes: Vec<String> = rig
        .github
        .requests()
        .into_iter()
        .map(|request| request.line)
        .filter(|line| !line.starts_with("GET ") && !line.contains("/access_tokens"))
        .collect();
    assert_eq!(writes, Vec::<String>::new(), "GitHub was only read");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_list_of_problems_with_the_repositories_does_not_make_the_console_refuse_the_report() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    // Forty repositories whose variables the App may not read: the problems together are far over a text the
    // console takes (4000 characters), and it refuses the whole report that carries one.
    for n in 0..40 {
        let repo = format!("org/repository-with-a-long-name-{n:02}");
        rig.github.add_repo(&repo, true);
        rig.github.set_workflow(&repo, "ci.yml", WORKFLOW);
    }
    rig.github.fail(
        "actions/variables",
        Reply::status_json(403, &json!({"message": "Resource not accessible by integration"})),
        1000,
    );
    rig.service.discover().await;
    let said = rig.service.discovery_error().expect("said");
    assert!(
        said.chars().count() > 4000,
        "the problems are long: {}",
        said.len()
    );
    let before = rig.console.reports().len();
    rig.service.report().await;
    let reports = rig.console.reports();
    assert_eq!(reports.len(), before + 1, "the console took the report");
    let told = reports.last().expect("a report")["status"]["discoveryError"]
        .as_str()
        .expect("the problems are said")
        .to_string();
    assert_eq!(told.chars().count(), 1000);
    assert!(told.starts_with("org/") && told.ends_with('\u{2026}'), "{told}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uninstall_hands_the_console_every_job_event_that_waits_and_not_only_the_first_batch() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    let waiting = cf_console_client::REPORT_BATCH * 2 + 30;
    for n in 0..waiting {
        assert!(rig.outbox.push(started(&format!("mac-a-j{n}"))));
    }
    let left = rig.service.retire(Duration::from_secs(6), false).await;
    assert_eq!(left, Vec::<String>::new());
    assert_eq!(rig.console.job_events().len(), waiting);
    assert!(rig.outbox.is_empty());
}

#[tokio::test]
async fn the_log_says_which_scale_set_the_runner_keeps_and_when_it_listens_and_stops() {
    let log = support::Log::start();
    let mut rig = Rig::new(1).await;
    rig.service.discover().await;
    // GitHub has the session before the Runner has its answer and writes the line.
    until("a session, and the line about it", || {
        !log.lines("session is").is_empty()
    })
    .await;
    let set = rig.github.scale_sets()[0].clone();
    assert!(set.has_session);
    assert_eq!(
        log.lines("a scale set at GitHub"),
        [format!(
            "a scale set at GitHub set={} id={} repo={REPO} labels=cf-2g,self-hosted size=\"cf-2g\"",
            set.name, set.id
        )]
    );
    let listens = format!(
        "a session is open: the Runner listens for this scale set's jobs set={}",
        set.name
    );
    assert_eq!(log.lines("session is"), std::slice::from_ref(&listens));
    rig.stop_pump().await;
    rig.service.shutdown().await;
    assert_eq!(
        log.lines("session is"),
        [listens, format!("the session is closed set={}", set.name)]
    );
}

#[tokio::test]
async fn a_report_says_the_memory_that_is_available_what_the_runner_keeps_free_and_the_battery_if_there_is_one()
 {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    let report = Rig::report;
    // 64 GB installed, of which a quarter and a byte are available: three quarters are in use.
    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = (16 << 30) + 1));
    let said = report(&rig);
    let host = &said["status"]["host"];
    let free = host["freeMemoryPercent"].as_f64().expect("a share");
    assert!((free - 25.0).abs() < 1e-6, "{free}");
    assert_eq!(host["availableMemoryBytes"], json!((16u64 << 30) + 1));
    assert_eq!(
        host["memoryFloorBytes"],
        json!(rig.parts.settings.away.floor_bytes)
    );
    assert_eq!(host["memoryBytes"], json!(64u64 << 30));
    assert_eq!(said["model"], json!("Apple M5 (Mac17,3)"));
    assert_eq!(said["status"]["version"], json!("0.1.0+446125c0a1b2"));
    // A Mac without a battery says nothing of one.
    assert_eq!(said["activity"].get("power"), None);

    // Nothing available, and more than is installed (a reading the budget refuses is no reading at all).
    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = 0));
    let said = report(&rig);
    assert_eq!(said["status"]["host"]["freeMemoryPercent"], json!(0.0));
    assert_eq!(said["status"]["host"]["availableMemoryBytes"], json!(0));

    for (battery, power) in [
        (
            Battery {
                on_battery: true,
                percent: 7,
                charging: false,
            },
            json!({"onBattery": true, "percent": 7, "charging": false}),
        ),
        (
            Battery {
                on_battery: false,
                percent: 100,
                charging: false,
            },
            json!({"onBattery": false, "percent": 100, "charging": false}),
        ),
        (
            Battery {
                on_battery: false,
                percent: 0,
                charging: true,
            },
            json!({"onBattery": false, "percent": 0, "charging": true}),
        ),
    ] {
        *rig.battery.lock().expect("battery") = Some(battery);
        assert_eq!(report(&rig)["activity"]["power"], power);
    }
    // The console takes the report as it is.
    let before = rig.console.reports().len();
    rig.service.report().await;
    let reports = rig.console.reports();
    assert_eq!(reports.len(), before + 1);
    assert_eq!(
        reports[before]["activity"]["power"],
        json!({"onBattery": false, "percent": 0, "charging": true})
    );
}

/// Two Mac hosts, 2026-10-12. Each of a Mac's scale sets offers GitHub the Mac's free slot with its long
/// poll, and GitHub assigns against that number for as long as the poll stands. A slot one repository's job took
/// must end the other repositories' polls, or their next job is assigned to this Mac, where it waits in line,
/// instead of staying at GitHub for a Mac with room.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_for_a_mac_whose_last_slot_just_went_stays_at_github_and_a_mac_with_room_gets_it() {
    const OTHER: &str = "org/other";
    let rig = Rig::new(1).await;
    // The first repository's job takes the slot while its scale set is the only one. Two scale sets take turns at
    // the slot, and a turn is lost whenever a poll the Runner gave up reaches GitHub after the one that replaced it:
    // when the first job's room comes is chance.
    rig.service.discover().await;
    until("the first repository's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    rig.queue().await;
    until("a machine for the first repository's job", || {
        rig.standing().len() == 1
    })
    .await;
    let runner = rig.standing().remove(0);
    rig.github.start_job(&runner);

    // Polls that stand longer than the checks below, as GitHub's do: only the Runner ends one early.
    rig.github.set_poll_timeout(Duration::from_secs(1));
    rig.github.add_repo(OTHER, true);
    rig.github.set_workflow(OTHER, "ci.yml", WORKFLOW);
    rig.service.discover().await;
    until("a session for each repository's scale set", || {
        let sets = rig.github.scale_sets();
        sets.len() == 2 && sets.iter().all(|s| s.has_session)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let others = rig
        .github
        .scale_sets()
        .into_iter()
        .find(|set| set.repo == OTHER)
        .expect("the other repository's scale set")
        .id;
    until("the other repository's poll to offer no slot any more", || {
        let polls = format!("GET /svc/_apis/runtime/runnerscalesets/{others}/messages");
        rig.github
            .requests()
            .iter()
            .rfind(|request| request.line.starts_with(&polls))
            .is_some_and(|poll| poll.max_capacity.as_deref() == Some("0"))
    })
    .await;
    let job = rig.github.queue_job(OTHER, &["self-hosted", "cf-2g"], "build");
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        rig.github.job_state(job),
        Some(JobState::Available),
        "the full Mac was assigned a job it cannot start"
    );
    assert_eq!(rig.machines.snapshot().waiting, 0);

    // Another Mac serves the same repository with the same labels and has room: the job is its.
    let other = enrolled(&rig.console, "mac-c", http()).await;
    let elsewhere = ScaleSetClient::new(
        app_on(
            &rig.github,
            &other,
            "mac-c",
            http(),
            rig.parts.clock.clone(),
            Arc::new(Ticks(rig.parts.clock.clone())),
        ),
        other,
        "mac-c",
        1,
        OTHER,
        &format!("https://github.com/{OTHER}"),
        Duration::from_secs(5),
    );
    let labels = ["self-hosted".to_string(), "cf-2g".to_string()];
    let set = elsewhere
        .ensure_scale_set("mac-c--cf-2g", &labels)
        .await
        .expect("a scale set");
    let session = elsewhere.open_session(set.id).await.expect("a session");
    rig.github.set_poll_timeout(Duration::from_millis(150));
    session.poll(0, 1).await.expect("a poll");
    session.poll(0, 1).await.expect("a poll");
    rig.github.github_looks();
    assert_eq!(rig.github.job_state(job), Some(JobState::Acquired(set.id)));
    assert_eq!(rig.standing().len(), 1, "and the full Mac started nothing for it");

    // Alone again, the first Mac still runs what is queued for it once its slot is free.
    let later = rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(rig.github.job_state(later), Some(JobState::Available));
    rig.parts.vms.end(job_name(&runner), End::Ok);
    rig.github.complete_job(&runner, "succeeded");
    until("a machine for the job that waited at GitHub", || {
        rig.standing().iter().any(|standing| *standing != runner)
    })
    .await;
}

#[tokio::test]
async fn a_mac_whose_other_programs_leave_no_memory_for_what_it_serves_tells_the_console_it_is_closed_for_memory()
 {
    let rig = Rig::with_session().await;
    let status = |rig: &Rig| rig.report()["status"].clone();
    let said = status(&rig);
    assert_eq!((&said["open"], &said["reason"]), (&json!(true), &Value::Null));

    let short = rig.parts.settings.away.floor_bytes + (1 << 30);
    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = short));
    let said = status(&rig);
    assert_eq!(
        (&said["open"], &said["reason"]),
        (&json!(false), &json!("memory"))
    );
    assert_eq!(said["scaleSets"][0]["capacity"], json!(0));
    rig.service.report().await;
    assert_eq!(
        rig.console.reports().last().expect("a report")["status"]["reason"],
        json!("memory"),
        "the console takes the report"
    );

    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = 64 << 30));
    let said = status(&rig);
    assert_eq!((&said["open"], &said["reason"]), (&json!(true), &Value::Null));
}

#[tokio::test]
async fn jobs_that_wait_while_nothing_runs_tell_the_console_what_keeps_the_first_of_them() {
    let rig = Rig::with_session().await;
    let idle = |rig: &Rig| {
        let said = rig.report()["status"].clone();
        (
            said["idleWithJobsWaitingSeconds"].clone(),
            said["idleWithJobsWaitingReason"].clone(),
        )
    };
    assert_eq!(
        idle(&rig),
        (Value::Null, Value::Null),
        "left out while nothing waits"
    );
    // GitHub assigned a job just before what else runs on the Mac took the memory: it waits, and nothing runs.
    let short = rig.parts.settings.away.floor_bytes + (1 << 30);
    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = short));
    pass(&rig.machines, 1);
    let Claim::Waits { why, .. } = rig.machines.claim(cf_budget::Size::G2, None) else {
        panic!("the job got a machine");
    };
    assert_eq!(why, "memory");
    assert_eq!(idle(&rig).1, json!("nothing runs and no job starts: memory"));
}

// added: the console hears each job that waits in line here: its size, since when, what it lacks in the words of
// `sizes`, and whether it holds the host, which it does for two minutes at most.
#[tokio::test]
async fn the_report_names_each_job_in_line_with_its_size_since_what_it_lacks_and_whether_it_holds_the_host() {
    let rig = Rig::with_session().await;
    let line = |rig: &Rig| rig.report()["status"]["waitingJobs"].clone();
    assert_eq!(line(&rig), Value::Null, "left out while none waits");
    // A cf-2g runs: a cf-4g has no room beside it under the 4 GB of machines, which ours hold.
    let Claim::Start(running) = rig.machines.claim(Size::G2, None) else {
        panic!("the cf-2g job waits");
    };
    let since = cf_daemon::iso(
        i64::try_from(
            rig.clock
                .now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("after 1970")
                .as_secs(),
        )
        .expect("seconds"),
    );
    let Claim::Waits { ticket, why } = rig.machines.claim(Size::G4, None) else {
        panic!("the cf-4g job got a machine");
    };
    assert_eq!(why, "full");
    let job = |holds: bool| json!([{"size": "cf-4g", "since": since, "lacks": "full", "holds": holds}]);
    assert_eq!(line(&rig), job(true));
    // Paused, the host is closed for that, and the job holds nothing.
    rig.machines.pause(true);
    let paused = line(&rig);
    assert_eq!(
        (&paused[0]["lacks"], &paused[0]["holds"]),
        (&json!("paused"), &json!(false)),
        "{paused}"
    );
    rig.machines.pause(false);
    // `report` lets a second pass each time: 1 min 59 s in all.
    pass(&rig.machines, 116);
    assert_eq!(line(&rig), job(true), "1 min 59 s");
    assert_eq!(
        line(&rig),
        job(false),
        "2 min: it keeps its place and holds the host no more"
    );
    rig.machines.withdraw(ticket);
    assert_eq!(line(&rig), Value::Null);
    rig.machines.release(running);
}

/// One thing that happens to a Mac serving two repositories whose jobs take the same size. A number picks among
/// what is there at that moment.
#[derive(Debug, Clone)]
enum Happens {
    /// A job of the one repository or the other is queued.
    Queued(bool),
    /// An Actions runner that is up takes its job.
    Started(u8),
    /// A running job ends: GitHub hears it before its machine goes, or after.
    Completed(u8, bool),
    /// A job is cancelled, assigned here or waiting at GitHub.
    Cancelled(u8, bool),
    /// Every job that waits, at GitHub or assigned here, is cancelled: runs a newer push replaces, say.
    WaitingCancelled,
    /// An Actions runner of another Mac takes a job that waits at GitHub.
    TakenElsewhere(u8),
    /// What else runs on the Mac leaves room for no machine, or for all.
    Memory(bool),
    /// GitHub looks at its queue by itself, at a moment nobody can predict.
    GithubLooks,
    /// GitHub forgets a scale set's session.
    SessionLost(u8),
    /// A job starts here, ends, or both, and GitHub forgets every session before anyone read that: the messages
    /// go with them.
    LostWith(u8, Lost),
    /// A scale set's acknowledgements fail past every retry: its listener fails, and its session is closed and
    /// opened again.
    AckFails(u8),
    /// The Runner's process dies and starts again.
    Restart,
    /// The Runner dies at one of its next writes to its records, the write kept or lost with it, and starts again
    /// at the next step: between any two of its stored steps.
    Crash(u8, bool),
    /// GitHub's REST view of Actions runners answers one read behind, or as it is.
    RestStale(bool),
    /// GitHub's REST view of Actions runners fails this many times, past the HTTP retries at most twice.
    RestFails(u8),
    /// Five to eleven minutes pass for GitHub, the Runner and its machines: an assignment no Actions runner took is
    /// taken back, an idle Actions runner is surplus, and a machine that waits for a job past its idle time is
    /// stopped.
    Minutes(u8),
    /// GitHub fails every removal of an Actions runner, and keeps the registration, from now on while jobs come and
    /// go; or it removes them again.
    RemovalsFail(bool),
    /// Machines that start from now on boot until [`Happens::Up`] says they are up, or boot at once again: a job
    /// can start, and end, on an Actions runner whose machine the Runner has not seen up yet.
    SlowBoot(bool),
    /// One machine that boots says it is up.
    Up(u8),
    /// The Runner is uninstalled, whatever it is in the middle of. The last step.
    Uninstall,
    /// Tens of milliseconds pass.
    Wait(u8),
}

#[derive(Debug, Clone, Copy)]
enum Lost {
    Start,
    End,
    Both,
}

fn happens() -> impl Strategy<Value = Happens> {
    prop_oneof![
        6 => any::<bool>().prop_map(Happens::Queued),
        4 => any::<u8>().prop_map(Happens::Started),
        5 => (any::<u8>(), any::<bool>()).prop_map(|(i, first)| Happens::Completed(i, first)),
        4 => (any::<u8>(), any::<bool>()).prop_map(|(n, assigned)| Happens::Cancelled(n, assigned)),
        1 => any::<u8>().prop_map(Happens::TakenElsewhere),
        1 => Just(Happens::WaitingCancelled),
        2 => any::<bool>().prop_map(Happens::Memory),
        4 => Just(Happens::GithubLooks),
        1 => any::<u8>().prop_map(Happens::SessionLost),
        4 => (any::<u8>(), prop_oneof![Just(Lost::Start), Just(Lost::End), Just(Lost::Both)])
            .prop_map(|(i, lost)| Happens::LostWith(i, lost)),
        1 => any::<u8>().prop_map(Happens::AckFails),
        1 => Just(Happens::Restart),
        2 => (any::<u8>(), any::<bool>()).prop_map(|(at, kept)| Happens::Crash(at, kept)),
        2 => any::<bool>().prop_map(Happens::RestStale),
        2 => any::<u8>().prop_map(Happens::RestFails),
        3 => any::<u8>().prop_map(Happens::Minutes),
        3 => any::<bool>().prop_map(Happens::RemovalsFail),
        2 => any::<bool>().prop_map(Happens::SlowBoot),
        3 => any::<u8>().prop_map(Happens::Up),
        1 => Just(Happens::Uninstall),
        3 => (1u8..30).prop_map(Happens::Wait),
    ]
}

/// What moves an Actions runner's registration toward its removal, and what can go wrong on the way: the steps
/// that matter for whether a job that ran on a machine the Runner gives up is heard, without the ones that only
/// dilute them.
fn happens_around_removals() -> impl Strategy<Value = Happens> {
    prop_oneof![
        4 => any::<bool>().prop_map(Happens::Queued),
        4 => Just(Happens::GithubLooks),
        1 => any::<u8>().prop_map(Happens::Started),
        1 => (any::<u8>(), any::<bool>()).prop_map(|(i, first)| Happens::Completed(i, first)),
        2 => any::<u8>().prop_map(|n| Happens::Cancelled(n, true)),
        2 => Just(Happens::WaitingCancelled),
        3 => any::<u8>().prop_map(Happens::Minutes),
        3 => any::<bool>().prop_map(Happens::RemovalsFail),
        3 => (any::<u8>(), prop_oneof![Just(Lost::Start), Just(Lost::End), Just(Lost::Both)])
            .prop_map(|(i, lost)| Happens::LostWith(i, lost)),
        1 => any::<bool>().prop_map(Happens::RestStale),
        1 => any::<u8>().prop_map(Happens::RestFails),
        1 => (any::<u8>(), any::<bool>()).prop_map(|(at, kept)| Happens::Crash(at, kept)),
        1 => any::<bool>().prop_map(Happens::SlowBoot),
        2 => any::<u8>().prop_map(Happens::Up),
        2 => (1u8..30).prop_map(Happens::Wait),
    ]
}

/// How many polls each scale set makes, at most, before the Mac offers room for a job it serves that waits while a
/// machine of its size fits, or before a job GitHub handed out has its machine: two polls show the room, the offer
/// goes round the two scale sets two polls at a time, a nudge ends a poll early, and the assignment comes with the
/// next poll. Counted in polls, not seconds: a loaded Mac makes each poll slower, not more of them needed (issue #91).
const OFFER_POLLS: usize = 12;

/// How loaded the Mac a script runs on is: each of the Runner's rounds pauses `rounds`, GitHub answers a long poll
/// that brings nothing after `polls`, and every poll and acknowledgement only `answers` after it came. Other work on
/// the Mac makes all of them slower.
#[derive(Debug, Clone, Copy)]
struct Load {
    rounds: Duration,
    polls: Duration,
    answers: Duration,
}

/// An idle Mac.
const IDLE: Load = Load {
    rounds: ROUND_PAUSE,
    polls: POLL_TIMEOUT,
    answers: Duration::ZERO,
};

/// Waits until `done` holds while the Mac's polls and rounds go on: every scale set's session is open again within
/// [`ROUNDS`] of the Runner's rounds; once all are, the wait lasts until the slowest scale set made [`OFFER_POLLS`]
/// polls, each within [`ROUNDS`] rounds of the one before, and [`ROUNDS`] rounds went by. What the polls show waits
/// on GitHub's answers and on the budget, whose clock moves a second a round. No wall time counts but a round that
/// never ends ([`ROUND_STALL`]). Says how far the polls and rounds went when they ran out.
async fn by_polls(rig: &Rig, done: impl Fn(&Rig) -> bool) -> Result<(), String> {
    // Each scale set's polls so far, once every one of them has its session.
    let polls = |rig: &Rig| -> Option<Vec<usize>> {
        let sets = rig.github.scale_sets();
        sets.iter().all(|set| set.has_session).then(|| {
            sets.iter()
                .map(|set| {
                    rig.github.count(&format!(
                        "GET /svc/_apis/runtime/runnerscalesets/{}/messages",
                        set.id
                    ))
                })
                .collect()
        })
    };
    // The polls when every session was last seen open, and the round then; the slowest scale set's polls since,
    // and the round they last changed; the last round, and when it ended.
    let mut open: Option<(Vec<usize>, usize)> = None;
    let mut slowest = (None, rig.rounds());
    let mut round = (rig.rounds(), std::time::Instant::now());
    while !done(rig) {
        let rounds = rig.rounds();
        if rounds != round.0 {
            round = (rounds, std::time::Instant::now());
        } else if round.1.elapsed() >= ROUND_STALL {
            return Err(format!(
                "the Runner's round {rounds} has not ended in {ROUND_STALL:?}"
            ));
        }
        let made = match polls(rig) {
            Some(now) => {
                let (since, _) = open.get_or_insert_with(|| (now.clone(), rounds));
                Some(
                    now.iter()
                        .zip(since.iter())
                        .map(|(now, since)| now.saturating_sub(*since))
                        .min()
                        .unwrap_or(0),
                )
            }
            None => {
                open = None;
                None
            }
        };
        if made != slowest.0 {
            slowest = (made, rounds);
        }
        let quiet = rounds - slowest.1;
        let since_open = open.as_ref().map_or(0, |(_, at)| rounds - at);
        match made {
            None if quiet >= ROUNDS => {
                return Err(format!(
                    "a scale set's session was not open again in {quiet} rounds of the Runner"
                ));
            }
            Some(made) if made >= OFFER_POLLS && since_open >= ROUNDS => {
                return Err(format!(
                    "in {made} polls of each scale set and {since_open} rounds of the Runner"
                ));
            }
            Some(made) if quiet >= ROUNDS => {
                return Err(format!(
                    "a scale set made no poll in {quiet} rounds of the Runner, after {made}"
                ));
            }
            _ => {}
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    Ok(())
}

/// How soon, in the Runner's rounds, a job whose start and end went with a session is at the console once its machine
/// is gone: the wait for GitHub's word ([`cf_daemon::RESULT_WAIT`], two minutes of the Mac's clock, a second of which
/// passes each round), then as many rounds as any other wait of the Runner's ([`ROUNDS`]) for the sweep and the report.
/// Counted in rounds, not wall time: a loaded Mac makes each round slower, not more of them needed (issue #91).
const HEARD_WITHIN: usize = RESULT_WAIT.as_secs() as usize + ROUNDS;

/// Failed acknowledgements that outlast the HTTP retries ([`fast`]: two) and fail the listener once.
const PAST_RETRIES: usize = 3;

const SECOND: &str = "org/second";

/// What GitHub's removal of an Actions runner is asked at.
const REMOVAL: &str = "distributedtask/pools/0/agents/";

/// The Runner died, or dies: it starts again, and opens every scale set's session anew. Says which registrations
/// GitHub removed at the dead Runner's request without that Runner having written the answer down: it died between
/// GitHub's 204 and its write.
async fn start_again(rig: &mut Rig, sets: &[i64], causes: &mut [usize]) -> Vec<String> {
    let mut lost = Vec::new();
    rig.restart_after(|rig| {
        let kept: BTreeSet<String> = rig
            .parts
            .store
            .load()
            .into_iter()
            .filter(|record| !record.unregistered)
            .map(|record| record.runner)
            .collect();
        lost = rig
            .github
            .removed_at_request()
            .into_iter()
            .filter(|runner| kept.contains(runner))
            .collect();
    })
    .await;
    for (at, set) in sets.iter().enumerate() {
        rig.github.lose_session(*set);
        causes[at] += 1;
    }
    rig.service.discover().await;
    lost
}

/// What is stored of a machine never disagrees with itself, at any write in any phase, whenever the Runner dies:
/// what GitHub said of the job and the lifecycle agree ([`cf_daemon::Record::agrees`]).
fn stored_facts_agree(rig: &Rig) -> Result<(), TestCaseError> {
    let disagreements = rig.store.disagreements();
    prop_assert!(
        disagreements.is_empty(),
        "written with facts that disagree: {disagreements:?}"
    );
    Ok(())
}

/// The Runner never stops the machine of a job that runs as if nobody needed it: a job's machine goes when the job
/// ends, or for a cause (memory, disk, its time, the Mac's sleep).
fn no_running_job_stopped(rig: &Rig, jobs: &[i64]) -> Result<(), TestCaseError> {
    let standing = rig.standing();
    let stopped = rig.parts.vms.stopped();
    for runner in running(rig, jobs) {
        let name = job_name(&runner);
        let cancelled = stopped
            .iter()
            .any(|(job, reason, _)| *job == name && *reason == StopReason::Cancelled);
        let for_cause = stopped
            .iter()
            .any(|(job, reason, _)| *job == name && *reason != StopReason::Cancelled);
        prop_assert!(
            standing.contains(&runner) || !cancelled || for_cause,
            "the machine of {runner}, whose job runs, was stopped as unneeded"
        );
    }
    Ok(())
}

/// Machines started may never outnumber the jobs GitHub handed to this Mac, each hand-out counted, and the machines
/// that never came up, each of which leaves its job to one that replaces it.
fn one_machine_per_assignment(rig: &Rig) -> Result<(), TestCaseError> {
    let (started, assigned) = (rig.parts.vms.started().len(), rig.github.assignments());
    // A machine that never came up leaves its job to a machine that replaces it.
    let failed = rig.parts.vms.died_booting();
    prop_assert!(
        started <= assigned + failed,
        "{started} machines for {assigned} jobs handed to this Mac, {failed} of them never up"
    );
    Ok(())
}

async fn live(slots: u32, script: Vec<Happens>) -> Result<(), TestCaseError> {
    live_with(slots, script, IDLE).await
}

/// [`live`] on a Mac this loaded.
async fn live_with(slots: u32, script: Vec<Happens>, load: Load) -> Result<(), TestCaseError> {
    let mut rig = Rig::lasting(slots).await;
    rig.slow_rounds(load.rounds).await;
    rig.github.set_poll_timeout(load.polls);
    if !load.answers.is_zero() {
        rig.github.delay("/messages", load.answers, usize::MAX);
    }
    rig.github.add_repo(SECOND, true);
    rig.github.set_workflow(SECOND, "ci.yml", WORKFLOW);
    rig.service.discover().await;
    rig.settles("a session for each repository's scale set", || {
        let sets = rig.github.scale_sets();
        sets.len() == 2 && sets.iter().all(|s| s.has_session)
    })
    .await;
    let roomy = 64u64 << 30;
    let short = rig.parts.settings.away.floor_bytes + (1 << 30);
    let sets: Vec<i64> = rig.github.scale_sets().iter().map(|s| s.id).collect();
    let mut jobs: Vec<i64> = vec![];
    let mut uninstall = false;
    // The Actions runners that ran a job, and for each scale set what may open its session again.
    let mut ran = BTreeSet::new();
    let mut causes = vec![1usize; sets.len()];
    // Registrations GitHub removed at the Runner's request whose answer died with a Runner.
    let mut lost = BTreeSet::new();
    // Each step with the count of GitHub's requests before it, for the story of a failure.
    let mut timeline: Vec<(usize, String)> = Vec::new();
    // Each listener failure the scale sets' states showed after a step, with that step's place in the timeline.
    let mut failures: Vec<(usize, String)> = Vec::new();
    for step in script {
        timeline.push((rig.github.requests().len(), format!("{step:?}")));
        if rig.store.crashed() {
            lost.extend(start_again(&mut rig, &sets, &mut causes).await);
        }
        let running = |jobs: &[i64]| -> Vec<String> {
            rig.standing()
                .into_iter()
                .filter(|runner| {
                    jobs.iter()
                        .any(|&job| rig.github.job_state(job) == Some(JobState::Running(runner.clone())))
                })
                .collect()
        };
        let idle = |jobs: &[i64]| -> Vec<String> {
            let busy = running(jobs);
            rig.standing().into_iter().filter(|r| !busy.contains(r)).collect()
        };
        let in_state = |wanted: fn(&JobState) -> bool| -> Vec<i64> {
            jobs.iter()
                .copied()
                .filter(|&job| rig.github.job_state(job).as_ref().is_some_and(wanted))
                .collect()
        };
        let start = |runner: &str, ran: &mut BTreeSet<String>| {
            // An Actions runner runs only in a guest that is up: the guest says so to its vm-host before it starts
            // the workload, whether the Runner looked since or not.
            if rig.booting().iter().any(|booting| booting == runner) {
                rig.parts.vms.ready(job_name(runner));
            }
            rig.github.start_job(runner);
            if running(&jobs).iter().any(|r| r == runner) {
                ran.insert(runner.to_string());
            }
        };
        match step {
            Happens::Queued(first) => {
                let repo = if first { REPO } else { SECOND };
                jobs.push(rig.github.queue_job(repo, &["self-hosted", "cf-2g"], "build"));
            }
            Happens::Started(n) => {
                if let Some(runner) = pick(&idle(&jobs), n) {
                    start(&runner, &mut ran);
                }
            }
            Happens::Completed(n, github_first) => {
                if let Some(runner) = pick(&running(&jobs), n) {
                    if github_first {
                        // GitHub's word may come before the Runner saw the machine up.
                        rig.github.complete_job(&runner, "succeeded");
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        rig.parts.vms.end(job_name(&runner), End::Ok);
                    } else {
                        rig.parts.vms.end(job_name(&runner), End::Ok);
                        tokio::time::sleep(Duration::from_millis(30)).await;
                        rig.github.complete_job(&runner, "succeeded");
                    }
                }
            }
            Happens::Cancelled(n, assigned) => {
                let waiting = if assigned {
                    in_state(|s| matches!(s, JobState::Acquired(_)))
                } else {
                    in_state(|s| *s == JobState::Available)
                };
                if let Some(job) = pick(&waiting, n) {
                    rig.github.cancel_job(job);
                }
            }
            Happens::WaitingCancelled => {
                for job in in_state(|s| matches!(s, JobState::Available | JobState::Acquired(_))) {
                    rig.github.cancel_job(job);
                }
            }
            Happens::TakenElsewhere(n) => {
                if let Some(job) = pick(&in_state(|s| *s == JobState::Available), n) {
                    rig.github.take_job(job);
                }
            }
            Happens::Memory(room) => {
                let bytes = if room { roomy } else { short };
                rig.machines
                    .with_host(|host| host.set(|reading| reading.available_bytes = bytes));
            }
            Happens::GithubLooks => rig.github.github_looks(),
            Happens::SessionLost(n) => {
                if let Some(at) = pick(&(0..sets.len()).collect::<Vec<_>>(), n) {
                    rig.github.lose_session(sets[at]);
                    causes[at] += 1;
                }
            }
            Happens::LostWith(n, lost) => {
                let runner = match lost {
                    Lost::End => pick(&running(&jobs), n),
                    Lost::Start | Lost::Both => pick(&idle(&jobs), n),
                };
                if let Some(runner) = runner {
                    if matches!(lost, Lost::Start | Lost::Both) {
                        start(&runner, &mut ran);
                    }
                    if matches!(lost, Lost::End | Lost::Both) {
                        rig.github.complete_job(&runner, "succeeded");
                        rig.parts.vms.end(job_name(&runner), End::Ok);
                    }
                    for (at, set) in sets.iter().enumerate() {
                        rig.github.lose_session(*set);
                        causes[at] += 1;
                    }
                }
            }
            Happens::AckFails(n) => {
                if let Some(at) = pick(&(0..sets.len()).collect::<Vec<_>>(), n) {
                    rig.github.fail(
                        &format!("DELETE /svc/_apis/runtime/runnerscalesets/{}/messages/", sets[at]),
                        Reply::status_json(500, &json!({"message": "try again"})),
                        PAST_RETRIES,
                    );
                    causes[at] += 1;
                }
            }
            Happens::Restart => lost.extend(start_again(&mut rig, &sets, &mut causes).await),
            Happens::Crash(at, kept) => rig.crash_at(1 + usize::from(at % 8), kept),
            Happens::SlowBoot(slow) => rig.parts.vms.slow_boot(slow),
            Happens::Up(n) => {
                if let Some(runner) = pick(&rig.booting(), n) {
                    rig.parts.vms.ready(job_name(&runner));
                }
            }
            Happens::RestStale(stale) => rig.github.set_rest_stale(stale),
            Happens::RestFails(times) => {
                for repo in [REPO, SECOND] {
                    rig.github.fail(
                        &format!("GET /repos/{repo}/actions/runners/"),
                        Reply::status_json(502, &json!({"message": "bad gateway"})),
                        1 + usize::from(times % 6),
                    );
                }
            }
            Happens::Minutes(n) => {
                let time = Duration::from_secs(60 * (5 + u64::from(n % 7)) + 1);
                rig.github.pass(time);
                rig.later(time);
                pass(&rig.machines, time.as_secs());
            }
            Happens::RemovalsFail(true) => rig
                .github
                .fail_until_recovered(REMOVAL, Reply::status_json(500, &json!({"message": "try again"}))),
            Happens::RemovalsFail(false) => rig.github.recover(REMOVAL),
            Happens::Uninstall => uninstall = true,
            Happens::Wait(tens) => {
                tokio::time::sleep(Duration::from_millis(u64::from(tens) * 10)).await;
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        one_machine_per_assignment(&rig)?;
        no_running_job_stopped(&rig, &jobs)?;
        stored_facts_agree(&rig)?;
        for set in rig.service.sets() {
            if let Some(error) = set.error {
                let failure = format!("set {}: {error}", set.id);
                if failures.last().is_none_or(|(_, last)| *last != failure) {
                    failures.push((timeline.len() - 1, failure));
                }
            }
        }
        let opens = session_opens(&rig);
        prop_assert!(
            opens.iter().zip(&causes).all(|(opened, may)| opened <= may),
            "sessions opened {opens:?} times, with cause for {causes:?}\n{}",
            sessions_story(&rig, &timeline, &failures)
        );
        if uninstall {
            break;
        }
    }
    if rig.store.crashed() {
        lost.extend(start_again(&mut rig, &sets, &mut causes).await);
    }
    // GitHub removes Actions runners again, and a crash that has not come does not come now.
    rig.github.recover(REMOVAL);
    rig.store.revive();

    if uninstall {
        // GitHub ends the jobs of Actions runners that went away, in its own time.
        let github = rig.github.clone();
        let all = jobs.clone();
        let ends = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            for job in all {
                if let Some(JobState::Running(runner)) = github.job_state(job) {
                    github.complete_job(&runner, "failed");
                }
            }
        });
        timeline.push((rig.github.requests().len(), "the uninstall".to_string()));
        let left = rig.service.retire(Duration::from_secs(8), false).await;
        ends.await.expect("GitHub ends the jobs");
        prop_assert!(left.is_empty(), "the uninstall left {left:?}");
        let registered = rig.github.runners();
        prop_assert!(
            registered.is_empty(),
            "registrations left: {registered:?}\n{}",
            registered
                .iter()
                .map(|runner| story_of(&rig, &timeline, runner))
                .collect::<Vec<_>>()
                .join("\n")
        );
        prop_assert!(
            rig.parts.store.load().is_empty(),
            "records left: {:?}",
            rig.parts.store.load()
        );
        all_heard(&rig, &ran, &lost).await?;
        rig.stop_pump().await;
        rig.service.kill();
        return Ok(());
    }

    // Room for every machine: what waits at GitHub moves at each of GitHub's looks, until the slots are full.
    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = roomy));
    // Machines boot again, and the start breaker that machines which never came up opened lets the next try out.
    rig.parts.vms.slow_boot(false);
    if rig.parts.vms.died_booting() > 0 {
        let time = Duration::from_secs(16 * 60);
        rig.github.pass(time);
        rig.later(time);
        pass(&rig.machines, time.as_secs());
    }
    let slots = usize::try_from(slots).unwrap_or(usize::MAX);
    let waiting = |rig: &Rig| {
        jobs.iter()
            .filter(|&&job| rig.github.job_state(job) == Some(JobState::Available))
            .count()
    };
    let offered = |rig: &Rig| jobs.iter().any(|&job| rig.github.offers_room_for(job));
    loop {
        let (before, standing) = (waiting(&rig), rig.standing().len());
        if before == 0 || standing >= slots {
            break;
        }
        let moved = |rig: &Rig| (waiting(rig), rig.standing().len()) != (before, standing);
        // The Mac's polls show the room for a waiting job, once a session GitHub forgot is open again; then GitHub
        // looks. A look before that hands nothing out, and GitHub looks again only at its own moments. A machine that
        // stands up meanwhile for a job assigned before may take the last slot: then the room is looked at anew.
        if let Err(why) = by_polls(&rig, |rig| offered(rig) || moved(rig)).await {
            return Err(TestCaseError::fail(format!(
                "{before} jobs wait at GitHub and {standing} of {slots} machines stand, and the Mac offered no room \
                 for them: {why}"
            )));
        }
        if moved(&rig) {
            continue;
        }
        rig.github.github_looks();
        if let Err(why) = by_polls(&rig, moved).await {
            return Err(TestCaseError::fail(format!(
                "{before} jobs wait at GitHub and {standing} of {slots} machines stand after GitHub looked: {why}"
            )));
        }
    }
    one_machine_per_assignment(&rig)?;

    // Every job that ran here is at the console, started and ended, however many of GitHub's messages were lost.
    for runner in running(&rig, &jobs) {
        rig.github.complete_job(&runner, "succeeded");
        rig.parts.vms.end(job_name(&runner), End::Ok);
    }
    all_heard(&rig, &ran, &lost).await?;
    rig.stop_pump().await;
    rig.service.kill();
    Ok(())
}

/// Every job that ran here reaches the console, its start and its end, each once. A start the Runner reported on
/// its own (GitHub's answer implied the job, or the registration went before a crash) has its end only once the
/// machine is gone and the wait for GitHub's word is over: that end is waited for too.
async fn all_heard(rig: &Rig, ran: &BTreeSet<String>, lost: &BTreeSet<String>) -> Result<(), TestCaseError> {
    let first = rig.rounds();
    let mut last = (first, std::time::Instant::now());
    loop {
        let unheard: Vec<&String> = ran
            .iter()
            .filter(|runner| heard(rig, runner) != (true, true))
            .collect();
        let events = rig.events();
        let unended: Vec<&str> = events
            .iter()
            .filter_map(|(id, _)| id.strip_suffix("/started"))
            .filter(|runner| {
                !events
                    .iter()
                    .any(|(id, end)| *id == format!("{runner}/completed") && !end.is_null())
            })
            .collect();
        if unheard.is_empty() && unended.is_empty() {
            break;
        }
        let now = rig.rounds();
        if now != last.0 {
            last = (now, std::time::Instant::now());
        }
        let passed = now.saturating_sub(first);
        prop_assert!(
            passed < HEARD_WITHIN && last.1.elapsed() < ROUND_STALL,
            "jobs that ran here and never reached the console: {unheard:?}; started and never ended: {unended:?}, \
             after {passed} rounds of the Runner, the last {:.1?} ago",
            last.1.elapsed()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let events = rig.events();
    for (id, _) in &events {
        prop_assert_eq!(
            events.iter().filter(|(other, _)| other == id).count(),
            1,
            "{} reached the console twice",
            id
        );
    }
    let started: BTreeSet<&str> = events
        .iter()
        .filter_map(|(id, _)| id.strip_suffix("/started"))
        .collect();
    let ended: BTreeSet<&str> = events
        .iter()
        .filter_map(|(id, _)| id.strip_suffix("/completed"))
        .collect();
    prop_assert_eq!(
        &started,
        &ended,
        "a start without its end, or an end without its start"
    );
    // Accepted, and only this: GitHub removed a registration at the Runner's request and the Runner died before it
    // wrote that answer down. The next Runner finds it gone with no word that no job ran there and reports a job
    // (`docs/job-state.md`): one too many, never one lost.
    for runner in &started {
        prop_assert!(
            ran.contains(*runner) || lost.contains(*runner),
            "{} never ran a job, yet the console heard of one",
            runner
        );
    }
    Ok(())
}

/// What GitHub was asked of an Actions runner's registration, step by step, and each write of its record: the story of
/// one the Runner left registered.
fn story_of(rig: &Rig, timeline: &[(usize, String)], runner: &str) -> String {
    let requests = rig.github.requests();
    let id = rig.github.runner_id(runner).map(|id| id.to_string());
    let mut story = format!("{runner} (id {id:?}):");
    for (at, request) in requests.iter().enumerate() {
        let about = request.body.contains(runner)
            || request.query.iter().any(|(_, value)| value == runner)
            || id.as_ref().is_some_and(|id| {
                let parts: Vec<&str> = request.line.split('/').collect();
                parts
                    .windows(2)
                    .any(|pair| matches!(pair[0], "agents" | "runners") && pair[1] == id)
            });
        if about {
            let step = timeline
                .iter()
                .rev()
                .find(|(before, _)| *before <= at)
                .map_or("before the first step", |(_, step)| step.as_str());
            story.push_str(&format!("\n  request {at}, in {step}: {}", request.line));
        }
    }
    for write in rig.store.history(job_name(runner)) {
        story.push_str(&format!("\n  record: {write}"));
    }
    story
}

/// Each session GitHub was asked to open, in the step it came in, what the console's audit says of its opens, and the
/// listener failures seen after each step: the story of sessions opened more often than anything gave cause for.
fn sessions_story(rig: &Rig, timeline: &[(usize, String)], failures: &[(usize, String)]) -> String {
    let step_of = |at: usize| {
        timeline
            .iter()
            .enumerate()
            .rev()
            .find(|(_, (before, _))| *before <= at)
            .map_or("before the first step".to_string(), |(n, (_, step))| {
                format!("step {n} {step}")
            })
    };
    let mut story = String::from("session opens:");
    for (at, request) in rig.github.requests().iter().enumerate() {
        if request.line.starts_with("POST ") && request.line.ends_with("/sessions") {
            story.push_str(&format!("\n  request {at}, in {}: {}", step_of(at), request.line));
        }
    }
    story.push_str("\nthe console's session calls:");
    for row in rig.console.scaleset_audit() {
        if row.kind.starts_with("session") {
            story.push_str(&format!(
                "\n  {} set {:?}: {} {}",
                row.kind, row.set_id, row.outcome, row.detail
            ));
        }
    }
    story.push_str("\nlistener failures:");
    for (step, failure) in failures {
        story.push_str(&format!("\n  after step {step} {}: {failure}", timeline[*step].1));
    }
    story
}

/// The Actions runners whose job runs at GitHub.
fn running(rig: &Rig, jobs: &[i64]) -> Vec<String> {
    jobs.iter()
        .filter_map(|&job| match rig.github.job_state(job) {
            Some(JobState::Running(runner)) => Some(runner),
            _ => None,
        })
        .collect()
}

/// A session the Runner asked the console for just before it died, which the console opens at GitHub only once the
/// next Runner started, would be the dead Runner's: GitHub refuses the next one's while it lasts. The rig's Runner that
/// starts again waits for the console to end what the dying one asked, against a GitHub that is down.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_the_dying_runner_asked_the_console_for_is_not_opened_once_the_next_one_started() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|set| set.has_session)
    })
    .await;
    let set = rig.github.scale_sets()[0].id;
    rig.console.slow_next("session/open", Duration::from_millis(300));
    rig.github.lose_session(set);
    until("the listener's open waits at the console", || {
        rig.console.slowed() == 1
    })
    .await;
    let before = session_opens(&rig)[0];
    rig.restart().await;
    // The dying Runner's open is over, whatever the console made of it.
    rig.console.quiet().await;
    rig.service.discover().await;
    until("the next Runner's session", || {
        rig.github
            .scale_sets()
            .iter()
            .any(|s| s.id == set && s.has_session)
    })
    .await;
    // A session that was there first would have the open refused, and tried again every 20 to 100 ms.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        session_opens(&rig)[0] - before,
        1,
        "the next Runner opened its session once, and nothing else did"
    );
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 32, ..ProptestConfig::default() })]

    /// Whatever happens in whatever order, over long runs: no job gets two machines; a session opens again only
    /// when GitHub forgot it, it failed, or the Runner started again, so no state makes the Runner open sessions
    /// over and over, a job GitHub holds for ever included; each of GitHub's looks moves a job this Mac serves that
    /// waits while a machine fits; and every job that ran here reaches the console with its start and its end
    /// however many of GitHub's messages a session took with it.
    #[test]
    fn whatever_happens_no_job_gets_two_sessions_open_only_for_a_cause_and_every_job_that_ran_is_heard(
        slots in 1u32..=2,
        script in proptest::collection::vec(happens(), 1..40),
    ) {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(live(slots, script))?;
    }

    /// The same, for what happens around the removal of an Actions runner's registration: a removal GitHub fails
    /// or answers late, a job that comes to an Actions runner the Runner meant to remove, its messages lost, the
    /// Runner dying between its writes.
    #[test]
    fn around_removals_every_job_that_ran_is_heard_and_no_running_job_is_stopped(
        script in proptest::collection::vec(happens_around_removals(), 1..40),
    ) {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime")
            .block_on(live(2, script))?;
    }
}

/// The script of issue #91, on a Mac whose rounds are slow: a job heard only once the wait for GitHub's word is over
/// is at the console after that wait's rounds of the Runner, however long a loaded Mac makes each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_a_loaded_mac_every_job_that_ran_is_heard_once_the_rounds_of_the_wait_went_by() {
    use Happens::{
        Cancelled, Completed, Crash, GithubLooks, LostWith, Minutes, Queued, RemovalsFail, RestFails,
        SlowBoot, Started, Up, Wait, WaitingCancelled,
    };
    let script = vec![
        Minutes(33),
        Minutes(14),
        RemovalsFail(false),
        Completed(212, false),
        Minutes(195),
        Queued(true),
        Completed(67, false),
        LostWith(222, Lost::Start),
        GithubLooks,
        Cancelled(15, true),
        Queued(false),
        RemovalsFail(false),
        LostWith(5, Lost::Both),
        Minutes(92),
        Minutes(25),
        Queued(true),
        Up(155),
        WaitingCancelled,
        RestFails(109),
        Crash(101, true),
        RestFails(120),
        Wait(11),
        LostWith(81, Lost::Start),
        RestFails(64),
        Minutes(66),
        Minutes(175),
        GithubLooks,
        Queued(false),
        Crash(124, true),
        Minutes(123),
        Started(192),
        SlowBoot(false),
        Queued(false),
        LostWith(74, Lost::End),
        GithubLooks,
        Queued(true),
        Completed(59, false),
        RemovalsFail(true),
    ];
    let load = Load {
        rounds: Duration::from_millis(100),
        ..IDLE
    };
    live_with(2, script, load)
        .await
        .expect("every job that ran is heard");
}

/// Issue #91 on Linux: GitHub's clock passed the hour of the sessions' tokens while the Runner listened, minutes at
/// a time, and a long poll found its just refreshed token expired again within the same call: the sessions opened
/// again with no cause the test counts. Hours pass here while the sessions stand, on a Mac whose rounds and GitHub's
/// polls are slow, so that a long poll spans the jumps. With tokens of an hour ([`Rig::new`]) it fails every time;
/// the scripts' tokens ([`Rig::lasting`]) outlast them, and no session opens again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_a_loaded_mac_hours_that_pass_while_the_sessions_stand_open_none_again() {
    let load = Load {
        rounds: Duration::from_millis(100),
        polls: Duration::from_secs(1),
        ..IDLE
    };
    live_with(2, vec![Happens::Minutes(6); 24], load)
        .await
        .expect("no session opens again");
}

/// Issue #91 on Apple silicon: a job waits while a machine fits, on a Mac where GitHub's answer to each poll comes
/// 1.6 s late, so two polls outlast the 3 s the test once gave. The room comes within so many polls of the Mac,
/// however long a loaded Mac makes each.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_a_loaded_mac_a_job_that_waits_while_a_machine_fits_gets_room_within_the_polls() {
    use Happens::{Completed, Queued, RemovalsFail, RestStale, SlowBoot};
    let script = vec![
        RestStale(true),
        SlowBoot(false),
        Queued(true),
        Completed(78, true),
        Completed(14, false),
        RemovalsFail(true),
        Completed(196, false),
        RestStale(true),
        RestStale(true),
    ];
    let load = Load {
        rounds: Duration::from_millis(100),
        answers: Duration::from_millis(1600),
        ..IDLE
    };
    live_with(1, script, load)
        .await
        .expect("the waiting job gets room");
}

/// How often each scale set's session was opened.
fn session_opens(rig: &Rig) -> Vec<usize> {
    rig.github
        .scale_sets()
        .iter()
        .map(|set| {
            let line = format!("POST /svc/_apis/runtime/runnerscalesets/{}/sessions", set.id);
            rig.github.requests().iter().filter(|r| r.line == line).count()
        })
        .collect()
}

/// A session closes after a failure while GitHub's queue holds the start and the end of a job that ran here, and
/// the queue goes with the session. What GitHub knows of the Actions runner says the job ran: the console hears of
/// its start and its end all the same, once the wait for GitHub's word is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_whose_start_and_end_went_with_a_closed_session_still_reaches_the_console() {
    job_lost_with_a_session_is_heard(false).await;
}

/// The same, and the Runner starts again after the machine went: the one that starts next still asks GitHub before
/// it removes the registration.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_whose_start_and_end_went_with_a_closed_session_is_heard_by_the_runner_that_starts_next() {
    job_lost_with_a_session_is_heard(true).await;
}

async fn job_lost_with_a_session_is_heard(restart: bool) {
    let mut rig = Rig::new(1).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let set = rig.github.scale_sets()[0].id;
    tokio::time::sleep(Duration::from_millis(400)).await;
    rig.github.fail(
        &format!("DELETE /svc/_apis/runtime/runnerscalesets/{set}/messages/"),
        Reply::status_json(500, &json!({"message": "try again"})),
        10,
    );
    let ran = Arc::new(Mutex::new(None));
    rig.github.before(
        &format!("DELETE /svc/_apis/runtime/runnerscalesets/{set}/sessions/"),
        {
            let ran = ran.clone();
            move |github| {
                let runner = github.runners().pop().expect("a registered Actions runner");
                github.start_job(&runner);
                github.complete_job(&runner, "succeeded");
                *ran.lock().unwrap() = Some(runner);
            }
        },
    );
    rig.queue().await;
    until("the job to run and end while the session closed", || {
        ran.lock().unwrap().is_some()
    })
    .await;
    let runner = ran.lock().unwrap().clone().expect("runner");
    rig.parts.vms.end(job_name(&runner), End::Ok);
    if restart {
        until("the machine to be gone", || rig.standing().is_empty()).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        rig.restart().await;
        rig.github.lose_session(set);
        rig.service.discover().await;
    }
    until("the job's start and end at the console", || {
        let events = rig.events();
        events.iter().any(|(id, _)| *id == format!("{runner}/started"))
            && events
                .iter()
                .any(|(id, end)| *id == format!("{runner}/completed") && !end.is_null())
    })
    .await;
}

/// A job's start goes with a session GitHub forgets, and its machine is gone before a session opens again. GitHub's
/// counts still name the job as assigned, and nothing of the Runner's says a machine had it: no machine is started
/// for a job that is already over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_that_went_with_its_start_unheard_gets_no_second_machine_from_githubs_counts() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    let set = rig.github.scale_sets()[0].id;
    // No session opens again until the machine is gone. Each refused one waits the console's Retry-After (a second
    // at least) in real time, so a count of refusals would only guess how long that takes.
    let sessions = format!("POST /svc/_apis/runtime/runnerscalesets/{set}/sessions");
    rig.github
        .fail_until_recovered(&sessions, Reply::status_json(503, &json!({"message": "busy"})));
    rig.github.start_job(&runner);
    rig.github.lose_session(set);
    rig.parts.vms.end(job_name(&runner), End::Ok);
    until("the machine to be gone", || rig.standing().is_empty()).await;
    rig.github.recover(&sessions);
    until("a session again", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(rig.parts.vms.started().len(), 1, "the job had its machine");
}

/// A job starts and ends here, its messages go with a session GitHub forgets, and the Runner's poll of that session
/// has not come back when the wait for GitHub's word is over, as after a sleep of the Mac. The sweep finds the
/// registration gone, so the job is over; the scale set's counts, from before, still name it. No machine is started
/// for it (the script of a property run that failed on CI for PR #103).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_whose_end_only_the_sweep_heard_gets_no_second_machine_from_counts_from_before() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.queue().await;
    rig.settles("a machine for the job", || rig.standing().len() == 1)
        .await;
    let runner = rig.standing()[0].clone();
    let set = rig.github.scale_sets()[0].id;
    let poll = format!("GET /svc/_apis/runtime/runnerscalesets/{set}/messages");
    let polls = rig.github.count(&poll);
    rig.github.delay(&poll, Duration::from_secs(3), 1);
    rig.settles("a poll that hangs", || rig.github.count(&poll) > polls)
        .await;
    rig.github.start_job(&runner);
    rig.github.complete_job(&runner, "succeeded");
    rig.github.lose_session(set);
    rig.parts.vms.end(job_name(&runner), End::Ok);
    rig.settles("the machine to be gone", || rig.standing().is_empty())
        .await;
    rig.later(RESULT_WAIT + Duration::from_secs(1));
    pass(&rig.machines, RESULT_WAIT.as_secs() + 1);
    rig.settles("the sweep to find the registration gone", || {
        !rig.parts
            .store
            .load()
            .iter()
            .any(|record| record.runner == runner)
    })
    .await;
    rig.settles("a session again", || {
        rig.github
            .scale_sets()
            .iter()
            .any(|s| s.id == set && s.has_session)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(heard(&rig, &runner), (true, true), "the job reached the console");
    assert_eq!(
        rig.parts.vms.started().len(),
        1,
        "a machine was started for a job that was over"
    );
}

/// As above, but the Mac's own clock alone passes the wait for GitHub's word, so the sweep's answer, the machine's
/// end and the counts that come next can all fall in one second of the wall clock; then a new job comes. Counts that
/// came after the answer no longer name the job that was over, so the new job gets its machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_that_comes_after_an_end_only_the_sweep_heard_gets_its_machine() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.queue().await;
    rig.settles("a machine for the job", || rig.standing().len() == 1)
        .await;
    let runner = rig.standing()[0].clone();
    let set = rig.github.scale_sets()[0].id;
    let poll = format!("GET /svc/_apis/runtime/runnerscalesets/{set}/messages");
    let polls = rig.github.count(&poll);
    rig.github.delay(&poll, Duration::from_secs(3), 1);
    rig.settles("a poll that hangs", || rig.github.count(&poll) > polls)
        .await;
    rig.github.start_job(&runner);
    rig.github.complete_job(&runner, "succeeded");
    rig.github.lose_session(set);
    rig.parts.vms.end(job_name(&runner), End::Ok);
    rig.settles("the machine to be gone", || rig.standing().is_empty())
        .await;
    pass(&rig.machines, RESULT_WAIT.as_secs() + 1);
    rig.settles("the sweep to find the registration gone", || {
        !rig.parts
            .store
            .load()
            .iter()
            .any(|record| record.runner == runner)
    })
    .await;
    rig.settles("a session again", || {
        rig.github
            .scale_sets()
            .iter()
            .any(|s| s.id == set && s.has_session)
    })
    .await;
    assert_eq!(heard(&rig, &runner), (true, true), "the job reached the console");
    rig.queue().await;
    rig.settles("a machine for the new job", || rig.parts.vms.started().len() == 2)
        .await;
}

/// A job ends here and GitHub hands the next one, which waited for the full Mac, to the scale set; both messages go
/// with a session GitHub forgets. The session opens again before the wait for GitHub's word is over, and its counts
/// name only the next job. Then the sweep finds the first one's registration gone: those counts came after its end,
/// so the next job still gets its machine (the script of a property run that failed on CI for PR #101).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_counted_after_an_end_only_the_sweep_heard_gets_its_machine() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    rig.queue().await;
    rig.settles("a machine for the job", || rig.standing().len() == 1)
        .await;
    let runner = rig.standing()[0].clone();
    let set = rig.github.scale_sets()[0].id;
    let next = rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    let poll = format!("GET /svc/_apis/runtime/runnerscalesets/{set}/messages");
    let polls = rig.github.count(&poll);
    rig.github.delay(&poll, Duration::from_secs(3), 1);
    rig.settles("a poll that hangs", || rig.github.count(&poll) > polls)
        .await;
    rig.github.start_job(&runner);
    rig.github.complete_job(&runner, "succeeded");
    assert_eq!(
        rig.github.job_state(next),
        Some(JobState::Acquired(set)),
        "GitHub handed the next job to the scale set when the first ended"
    );
    rig.github.lose_session(set);
    rig.parts.vms.end(job_name(&runner), End::Ok);
    rig.settles("the machine to be gone", || rig.standing().is_empty())
        .await;
    rig.settles("a session again", || {
        rig.github
            .scale_sets()
            .iter()
            .any(|s| s.id == set && s.has_session)
    })
    .await;
    // The new session's counts are in, and its polls go on.
    let polls = rig.github.count(&poll);
    rig.settles("a poll of the new session", || rig.github.count(&poll) > polls)
        .await;
    assert_eq!(rig.parts.vms.started().len(), 1, "no machine before the sweep");
    rig.later(RESULT_WAIT + Duration::from_secs(1));
    pass(&rig.machines, RESULT_WAIT.as_secs() + 1);
    rig.settles("the sweep to find the registration gone", || {
        !rig.parts
            .store
            .load()
            .iter()
            .any(|record| record.runner == runner)
    })
    .await;
    rig.settles("the job at the console", || heard(&rig, &runner) == (true, true))
        .await;
    rig.settles("a machine for the next job", || {
        rig.parts.vms.started().len() == 2
    })
    .await;
}

/// GitHub holds a job back and never looks again: nothing the Runner does makes it, so nothing is tried over and
/// over. Each scale set's session opens once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_github_holds_back_for_ever_opens_no_session_again() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let short = rig.parts.settings.away.floor_bytes + (1 << 30);
    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = short));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let held = rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    tokio::time::sleep(Duration::from_millis(300)).await;
    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = 64 << 30));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!(rig.github.job_state(held), Some(JobState::Available));
    assert_eq!(session_opens(&rig), vec![1]);
}

/// Whether the console has the job's start, and its end, of this Actions runner.
fn heard(rig: &Rig, runner: &str) -> (bool, bool) {
    let events = rig.events();
    (
        events.iter().any(|(id, _)| *id == format!("{runner}/started")),
        events
            .iter()
            .any(|(id, end)| *id == format!("{runner}/completed") && !end.is_null()),
    )
}

/// Keeps the scale set's session from opening again, as a GitHub that is away for a while does.
fn no_session_for_a_while(rig: &Rig, set: i64) {
    rig.github.fail(
        &format!("POST /svc/_apis/runtime/runnerscalesets/{set}/sessions"),
        Reply::status_json(503, &json!({"message": "busy"})),
        10_000,
    );
}

/// Ends the job of `runner` just before GitHub answers the first `poll` that comes while a session is open.
fn end_at_first_poll_with_a_session(github: &FakeGithub, poll: String, runner: String) {
    github.before(&poll.clone(), move |github| {
        if github.scale_sets().iter().any(|s| s.has_session) {
            github.complete_job(&runner, "succeeded");
        } else {
            end_at_first_poll_with_a_session(github, poll, runner);
        }
    });
}

/// GPT, scaler.rs:525: a session opens with counts that name a running job, and the job ends right after them: at
/// the Runner's first poll once the session is open (its start was heard, so the REST view is not asked). The counts
/// are from before the end: no second machine starts for a job that is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_that_ends_as_a_session_opens_gets_no_second_machine_from_the_opening_counts() {
    // The second time the session is lost as a poll fails: the Runner polls once more before it opens another.
    for polls_again in [false, true] {
        let rig = Rig::new(2).await;
        rig.service.discover().await;
        let runner = rig.job_running().await;
        until("the start at the console", || heard(&rig, &runner).0).await;
        let set = rig.github.scale_sets()[0].id;
        let poll = format!("GET /svc/_apis/runtime/runnerscalesets/{set}/messages");
        if polls_again {
            let failed = poll.clone();
            rig.github.before(&poll, move |github| {
                github.lose_session(set);
                github.fail(&failed, Reply::text(503, "unavailable"), 1);
            });
        }
        end_at_first_poll_with_a_session(&rig.github, poll, runner.clone());
        if !polls_again {
            rig.github.lose_session(set);
        }
        until("the job over at GitHub", || {
            !rig.github.runners().contains(&runner)
        })
        .await;
        until("a session again", || {
            rig.github.scale_sets().iter().any(|s| s.has_session)
        })
        .await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(rig.parts.vms.started().len(), 1, "one job, one machine");
    }
}

/// GPT, scaler.rs:582: a job is cancelled before its Actions runner took it, the surplus Actions runner is removed
/// at GitHub, and the Runner dies before the machine is gone. The Runner that starts next finds GitHub's answer to
/// that removal written down: it stops the machine without asking again, and takes nothing for a job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_surplus_removed_just_before_the_runner_died_is_not_taken_for_a_job_by_the_next() {
    let mut rig = Rig::new(1).await;
    rig.service.discover().await;
    let job = rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    rig.parts.vms.ignore_stops(true);
    rig.parts.vms.unkillable(job_name(&runner), true);
    rig.github.cancel_job(job);
    rig.later(cf_daemon::IDLE_GRACE + Duration::from_secs(1));
    until("the surplus registration removed", || {
        rig.github.runners().is_empty()
    })
    .await;
    let removals = |rig: &Rig| {
        rig.github
            .requests()
            .iter()
            .filter(|r| r.line.starts_with("DELETE") && r.line.contains("distributedtask/pools/0/agents/"))
            .count()
    };
    let stops = |rig: &Rig| {
        rig.parts
            .vms
            .stopped()
            .iter()
            .filter(|(job, ..)| *job == job_name(&runner))
            .count()
    };
    until("the Runner's own stop, which the machine ignores", || {
        stops(&rig) > 0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (removed_before, stopped_before) = (removals(&rig), stops(&rig));
    // As a Runner of rules 1 could leave it, which wrote `unregistered` only on GitHub's answer: the registration
    // written gone, and its stop not yet.
    rig.restart_after(|rig| {
        for mut record in rig.parts.store.load() {
            record.rules = 1;
            if let Some(slot) = record.slot.as_mut().filter(|_| record.unregistered) {
                let mut saved = slot.saved();
                saved.phase = cf_lifecycle::Phase::Idle;
                *slot = saved.into();
            }
            rig.parts.store.save(&record);
        }
    })
    .await;
    let set = rig.github.scale_sets()[0].id;
    rig.github.lose_session(set);
    rig.service.discover().await;
    until("a session again", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    until("the machine stopped by the next Runner", || {
        stops(&rig) > stopped_before
    })
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        removals(&rig),
        removed_before,
        "GitHub's answer was written down: nothing to remove again"
    );
    assert_eq!(heard(&rig, &runner), (false, false), "no job ran there");
    rig.parts.vms.ignore_stops(false);
    rig.parts.vms.unkillable(job_name(&runner), false);
    until("the surplus machine gone", || rig.standing().is_empty()).await;
    until("no record", || rig.parts.store.load().is_empty()).await;
    assert_eq!(heard(&rig, &runner), (false, false), "no job ran there");
}

/// GPT, service.rs:764: a job's start and end go with a session, its machine ends, and the REST view answers one
/// read behind: idle, as registered. The registration is gone when the Runner removes it. The job ran, and the
/// console hears it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stale_idle_answer_does_not_hide_a_job_whose_messages_were_lost() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    let set = rig.github.scale_sets()[0].id;
    rig.github.set_rest_stale(true);
    no_session_for_a_while(&rig, set);
    rig.github.lose_session(set);
    rig.github.start_job(&runner);
    rig.github.complete_job(&runner, "succeeded");
    rig.parts.vms.end(job_name(&runner), End::Ok);
    until("the start and end at the console", || {
        heard(&rig, &runner) == (true, true)
    })
    .await;
}

/// GPT, machines.rs:968: a job's start and end go with a session, its machine ends, and an uninstall begins before
/// the Runner asked GitHub, whose REST view fails for a moment. The start the REST view then shows brings its end
/// with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_uninstall_that_finds_a_lost_job_reports_its_end_as_well_as_its_start() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    let set = rig.github.scale_sets()[0].id;
    no_session_for_a_while(&rig, set);
    rig.github.lose_session(set);
    rig.github.start_job(&runner);
    rig.github.complete_job(&runner, "succeeded");
    rig.parts.vms.end(job_name(&runner), End::Ok);
    until("the machine to be gone", || rig.standing().is_empty()).await;
    rig.github.fail(
        "GET /repos/org/app/actions/runners/",
        Reply::status_json(502, &json!({"message": "bad gateway"})),
        PAST_RETRIES,
    );
    let left = rig.service.retire(Duration::from_secs(6), false).await;
    assert_eq!(left, Vec::<String>::new());
    assert_eq!(heard(&rig, &runner), (true, true), "{:?}", rig.events());
}

/// A job is cancelled before its Actions runner took it, and the surplus machine is removed and gone. Its guest came
/// up and GitHub never said a word of a job, but the Runner removed it itself: GitHub is not asked about it once the
/// wait is over, since its 404 is the Runner's own removal, and no job reaches the console.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_surplus_removed_and_gone_is_never_taken_for_a_job_that_went_unheard() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    let job = rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    rig.github.cancel_job(job);
    rig.later(cf_daemon::IDLE_GRACE + Duration::from_secs(1));
    until("the surplus machine gone", || rig.standing().is_empty()).await;
    rig.later(RESULT_WAIT + Duration::from_secs(1));
    until("no record", || rig.parts.store.load().is_empty()).await;
    assert_eq!(heard(&rig, &runner), (false, false), "no job ran there");
}

/// A job's start and end go with a session and its machine ends. The REST view says idle twice, wrongly, and
/// GitHub refuses to remove the Actions runner, since it still holds a job there: that refusal is a job, and the
/// console hears its start and its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_removal_github_refuses_for_a_job_is_a_job_whatever_the_rest_view_said() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    let set = rig.github.scale_sets()[0].id;
    no_session_for_a_while(&rig, set);
    rig.github.lose_session(set);
    rig.github.start_job(&runner);
    rig.github.fail(
        "GET /repos/org/app/actions/runners/",
        Reply::status_json(
            200,
            &json!({"id": 1, "name": runner, "busy": false, "status": "offline"}),
        ),
        10_000,
    );
    rig.parts.vms.end(job_name(&runner), End::Ok);
    until("the machine to be gone", || rig.standing().is_empty()).await;
    for _ in 0..3 {
        rig.later(RESULT_WAIT + Duration::from_secs(1));
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    until("the start and end at the console", || {
        heard(&rig, &runner) == (true, true)
    })
    .await;
}

/// A surplus Actions runner takes a job between the Runner's look at the REST view and its removal, and GitHub
/// refuses the removal. The job is the Runner's to hear: its start reaches the console, a Runner that starts next
/// leaves the machine to its job, and its end follows when the machine is done.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_surplus_that_takes_a_job_as_it_is_removed_keeps_its_machine_and_its_job() {
    let mut rig = Rig::new(1).await;
    rig.service.discover().await;
    let job = rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    rig.github.cancel_job(job);
    rig.github.fail(
        "distributedtask/pools/0/agents/",
        Reply::status_json(422, &json!({"message": "the runner still has a job"})),
        1,
    );
    rig.later(cf_daemon::IDLE_GRACE + Duration::from_secs(1));
    until("the start at the console", || heard(&rig, &runner).0).await;
    rig.restart().await;
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(rig.standing(), vec![runner.clone()], "the machine keeps its job");
    rig.parts.vms.end(job_name(&runner), End::Ok);
    until("the machine to be gone", || rig.standing().is_empty()).await;
    for _ in 0..3 {
        rig.later(RESULT_WAIT + Duration::from_secs(1));
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    until("the end at the console", || heard(&rig, &runner) == (true, true)).await;
}

/// As above, while the Runner goes on: the job GitHub's refusal named is dated when it was heard, and its
/// Actions runner is busy from then on, so the scaler does not take it for a surplus again and ask for its removal.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_surplus_github_refuses_for_a_job_is_busy_from_then_on_and_its_start_dated_when_heard() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    let job = rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    rig.github.cancel_job(job);
    rig.github.fail(
        REMOVAL,
        Reply::status_json(422, &json!({"message": "the runner still has a job"})),
        1,
    );
    rig.later(cf_daemon::IDLE_GRACE + Duration::from_secs(1));
    until("the start at the console", || heard(&rig, &runner).0).await;
    let started = rig
        .console
        .job_events()
        .into_iter()
        .find(|event| event["id"] == format!("{runner}/started"))
        .expect("the start");
    assert!(
        !started["at"].as_str().unwrap_or("1970").starts_with("1970"),
        "dated when GitHub said so: {started}"
    );
    assert!(
        rig.parts.roster.get(&runner).is_some_and(|r| r.busy),
        "the Actions runner has a job"
    );
    let removals = rig.github.count(REMOVAL);
    rig.later(cf_daemon::IDLE_GRACE + Duration::from_secs(1));
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        rig.github.count(REMOVAL),
        removals,
        "a job runs there: it is no surplus"
    );
    assert_eq!(rig.standing(), vec![runner], "the machine keeps its job");
}

/// A job's start goes with a session GitHub forgets, and its machine goes on with the job. When a session opens
/// again, the console hears the start while the job runs, not only once its machine is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_lost_with_a_session_is_heard_when_the_next_one_opens() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    let set = rig.github.scale_sets()[0].id;
    rig.github.fail(
        &format!("POST /svc/_apis/runtime/runnerscalesets/{set}/sessions"),
        Reply::status_json(503, &json!({"message": "busy"})),
        2,
    );
    rig.github.lose_session(set);
    rig.github.start_job(&runner);
    until("a session again", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    until("the start at the console", || heard(&rig, &runner).0).await;
    assert_eq!(rig.standing(), vec![runner], "heard while the job runs");
}

/// Sol, machines.rs:1614: the Runner dies as it writes GitHub's word that a job started. That word and what it does to
/// the machine's lifecycle are one write, and a record an older Runner left with the two apart (the job started, the
/// lifecycle idle) is read by its one fact: the job runs. The machine is not stopped as idle while its job runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_that_dies_as_it_hears_a_start_leaves_the_job_its_machine() {
    let mut rig = Rig::new(1).await;
    rig.service.discover().await;
    rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    until("the machine up and waiting", || {
        rig.parts.store.load().iter().any(|r| {
            r.slot
                .as_ref()
                .is_some_and(|s| s.saved().phase == cf_lifecycle::Phase::Idle)
        })
    })
    .await;
    rig.crash_at(1, true);
    rig.github.start_job(&runner);
    until("the Runner to die at its write", || rig.store.crashed()).await;
    let stored = rig.parts.store.load();
    assert!(
        stored.iter().any(|r| r.github.is_some()
            && r.slot
                .as_ref()
                .is_some_and(|s| s.saved().phase == cf_lifecycle::Phase::Running)),
        "the write that was kept: {stored:?}"
    );
    // What a Runner from before this rule could have left: the job's start, and a lifecycle still idle. GitHub's REST
    // view is away and the session's messages are lost, so only the record can say the job runs.
    let set = rig.github.scale_sets()[0].id;
    rig.github.lose_session(set);
    rig.github.fail_until_recovered(
        "GET /repos/org/app/actions/runners/",
        Reply::status_json(502, &json!({"message": "bad gateway"})),
    );
    rig.restart_after(|rig| {
        for mut record in stored {
            record.rules = 0;
            if let Some(slot) = record.slot.as_mut() {
                let mut saved = slot.saved();
                saved.phase = cf_lifecycle::Phase::Idle;
                *slot = saved.into();
            }
            rig.parts.store.save(&record);
        }
    })
    .await;
    until("the job's start read as a running job", || {
        rig.parts.store.load().iter().any(|r| {
            r.slot
                .as_ref()
                .is_some_and(|s| s.saved().phase == cf_lifecycle::Phase::Running)
        })
    })
    .await;
    pass(&rig.machines, 11 * 60);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        rig.standing(),
        vec![runner.clone()],
        "the machine of a running job stands"
    );
    assert!(
        !rig.parts
            .vms
            .stopped()
            .iter()
            .any(|(job, ..)| *job == job_name(&runner)),
        "stops: {:?}",
        rig.parts.vms.stopped()
    );
}

/// Found by the generated sequences: a job's start goes with a session and the machine waits past its idle limit.
/// The Runner believes it idle, but does not stop it on that belief: it removes the registration first, GitHub
/// refuses for the job that runs there, and the job is heard and runs to its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_past_its_idle_limit_whose_start_was_lost_keeps_its_job() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    let set = rig.github.scale_sets()[0].id;
    no_session_for_a_while(&rig, set);
    rig.github.lose_session(set);
    rig.github.start_job(&runner);
    pass(&rig.machines, 11 * 60);
    until("GitHub's refusal heard as the job's start", || {
        heard(&rig, &runner).0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        rig.standing(),
        vec![runner.clone()],
        "the machine of a running job stands"
    );
    assert!(
        !rig.parts
            .vms
            .stopped()
            .iter()
            .any(|(job, ..)| *job == job_name(&runner)),
        "stops: {:?}",
        rig.parts.vms.stopped()
    );
    let removals = rig.github.count(REMOVAL);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        rig.github.count(REMOVAL),
        removals,
        "a job runs there: its removal is not asked for again"
    );
    rig.github.complete_job(&runner, "succeeded");
    rig.parts.vms.end(job_name(&runner), End::Ok);
    // With no session, the end is the sweep's to hear, once `RESULT_WAIT` passed: passed here, not round by round.
    rig.later(RESULT_WAIT + Duration::from_secs(1));
    pass(&rig.machines, RESULT_WAIT.as_secs() + 1);
    until("the job's end at the console", || {
        heard(&rig, &runner) == (true, true)
    })
    .await;
}

/// As below, but the job is over and its machine still stands when GitHub takes removals again: the registration
/// is gone, the Actions runner removed it itself. That 404 is the job's, and the console hears it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_surplus_found_gone_while_its_machine_stands_ran_a_job() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    let job = rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    rig.github.cancel_job(job);
    rig.github
        .fail_until_recovered(REMOVAL, Reply::status_json(500, &json!({"message": "try again"})));
    rig.later(cf_daemon::IDLE_GRACE + Duration::from_secs(1));
    until("the removal to fail", || {
        rig.github.count(REMOVAL) >= PAST_RETRIES
    })
    .await;
    let next = rig.queue().await;
    until("the Actions runner to be needed again", || {
        rig.github.job_state(next) == Some(JobState::Acquired(rig.github.scale_sets()[0].id))
    })
    .await;
    let set = rig.github.scale_sets()[0].id;
    no_session_for_a_while(&rig, set);
    rig.github.lose_session(set);
    rig.github.start_job(&runner);
    rig.github.complete_job(&runner, "succeeded");
    assert!(
        !rig.github.runners().contains(&runner),
        "a one-job Actions runner removes its own registration"
    );
    let calls = rig.console.github_calls().len();
    rig.github.recover(REMOVAL);
    // The console looks the registration up before it removes it, and finds it gone: no removal reaches GitHub.
    until("the next removal, which finds it gone", || {
        rig.console.github_calls()[calls..]
            .iter()
            .any(|call| call.route == "scaleset/remove" && call.status == 200)
    })
    .await;
    until("the start at the console", || heard(&rig, &runner).0).await;
    rig.parts.vms.end(job_name(&runner), End::Ok);
    for _ in 0..3 {
        rig.later(RESULT_WAIT + Duration::from_secs(1));
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    until("no record", || rig.parts.store.load().is_empty()).await;
    until("the start and the end at the console", || {
        heard(&rig, &runner) == (true, true)
    })
    .await;
}

/// Sol, machines.rs:960: the removal of a surplus Actions runner fails at GitHub, which keeps the registration. A
/// job comes, the Actions runner takes it, and its start and end go with the session; the job ends and the Actions
/// runner removes its own registration. A removal the Runner meant to make is not GitHub's word that no job ran:
/// the console hears the job's start and its end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_surplus_whose_removal_failed_and_that_then_ran_a_job_is_heard() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    let job = rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    rig.github.cancel_job(job);
    rig.github
        .fail_until_recovered(REMOVAL, Reply::status_json(500, &json!({"message": "try again"})));
    rig.later(cf_daemon::IDLE_GRACE + Duration::from_secs(1));
    until("the removal to fail", || {
        rig.github.count(REMOVAL) >= PAST_RETRIES
    })
    .await;
    let next = rig.queue().await;
    until("the Actions runner to be needed again", || {
        rig.github.job_state(next) == Some(JobState::Acquired(rig.github.scale_sets()[0].id))
    })
    .await;
    let set = rig.github.scale_sets()[0].id;
    no_session_for_a_while(&rig, set);
    rig.github.lose_session(set);
    rig.github.start_job(&runner);
    assert_eq!(
        rig.github.job_state(next),
        Some(JobState::Running(runner.clone()))
    );
    rig.github.recover(REMOVAL);
    rig.github.complete_job(&runner, "succeeded");
    rig.parts.vms.end(job_name(&runner), End::Ok);
    until("the machine to be gone", || rig.standing().is_empty()).await;
    for _ in 0..3 {
        rig.later(RESULT_WAIT + Duration::from_secs(1));
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    until("no record", || rig.parts.store.load().is_empty()).await;
    until("the start and the end at the console", || {
        heard(&rig, &runner) == (true, true)
    })
    .await;
}

/// Sol 1: a Runner from before lost a job's start, reached the idle limit, wrote the machine as stopping for no job
/// with its registration still there, and died before the machine went. That stop was a belief, not GitHub's word:
/// the Runner that starts next asks GitHub first, which refuses for the job that runs there, and the machine stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_for_no_job_left_by_a_runner_before_is_asked_of_github_first() {
    let mut rig = Rig::new(1).await;
    rig.service.discover().await;
    rig.queue().await;
    until("a machine for the job", || rig.standing().len() == 1).await;
    let runner = rig.standing()[0].clone();
    let set = rig.github.scale_sets()[0].id;
    no_session_for_a_while(&rig, set);
    rig.github.lose_session(set);
    rig.github.start_job(&runner);
    rig.restart_after(|rig| {
        for mut record in rig.parts.store.load() {
            if let Some(slot) = record.slot.as_mut() {
                let mut saved = slot.saved();
                saved.phase = cf_lifecycle::Phase::Stopping;
                saved.end = Some(cf_lifecycle::End::NoJob);
                *slot = saved.into();
            }
            record.unregistered = false;
            record.rules = 0;
            rig.parts.store.save(&record);
        }
    })
    .await;
    until("GitHub's refusal heard as the job's start", || {
        heard(&rig, &runner).0
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !rig.parts
            .vms
            .stopped()
            .iter()
            .any(|(job, ..)| *job == job_name(&runner)),
        "stops: {:?}",
        rig.parts.vms.stopped()
    );
    assert_eq!(
        rig.standing(),
        vec![runner.clone()],
        "the machine of a running job stands"
    );
}

/// The version the rig's Runner runs.
const RUNNING: &str = "0.1.0+446125c0a1b2";
const NEWER: &str = "0.1.0+5c0ffee0a1b2";

/// The newest status the console has; null before the first report, so a wait on it goes on waiting.
fn last_status(console: &FakeConsole) -> Value {
    console
        .reports()
        .last()
        .map_or(Value::Null, |report| report["status"].clone())
}

/// What the console heard of one command, each time it heard of it.
fn results_of(console: &FakeConsole, id: &str) -> Vec<Value> {
    results(console)
        .into_iter()
        .filter(|r| r["id"] == json!(id))
        .collect()
}

/// A restart is said and kept before the Runner ends; the one that starts next says it and does not restart again,
/// though the console sends the command until it hears of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_restart_is_said_by_the_runner_that_starts_next_and_not_done_again() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.stop_pump().await;
    let restart = rig.console.queue_command("restart", None);
    rig.service.report().await;
    assert!(rig.service.restart_requested(), "the Runner is to end");
    // It ends before any report carries the result.
    rig.restart().await;
    assert!(!rig.service.restart_requested());
    until("the result at the console", || {
        !results_of(&rig.console, &restart).is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let heard = results_of(&rig.console, &restart);
    assert_eq!(heard.len(), 1, "once: {heard:?}");
    assert_eq!(heard[0]["ok"], json!(true));
    assert_eq!(
        heard[0]["message"],
        json!(format!("{RUNNING} ends and its service manager starts it again"))
    );
    assert!(!rig.service.restart_requested(), "the command is not done again");
}

/// The whole update: built while a job runs, no new job while the machine stands, installed once it is gone, and
/// the Runner ends. The Runner that starts next takes the update up: the console's command is not done again, and
/// the result is said once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_waits_for_the_machine_that_stands_installs_and_is_said_once_by_the_next_runner() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.updates.build_gives(Ok(NEWER));
    let update = rig.console.queue_command("update", None);
    rig.settles("no new job while the machine stands", || {
        last_status(&rig.console)["reason"]
            == json!(format!("updating to {NEWER}: waiting for 1 machine to end"))
    })
    .await;
    assert_eq!(last_status(&rig.console)["open"], json!(false));
    rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    rig.github.github_looks();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(rig.standing(), [runner.as_str()], "nothing new starts");
    assert_eq!(
        rig.updates.installed(),
        [],
        "nothing is installed while a machine stands"
    );
    assert!(!rig.service.restart_requested());

    rig.finish(&runner, "succeeded");
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    let pending = rig.updates.installed()[0].clone();
    assert_eq!(
        pending,
        cf_daemon::update::Pending {
            id: update.clone(),
            from: RUNNING.into(),
            to: NEWER.into(),
            starts: 0,
            failed: None,
        }
    );
    rig.settles("the Runner is to end", || rig.service.restart_requested())
        .await;
    assert_eq!(
        results_of(&rig.console, &update),
        Vec::<Value>::new(),
        "said by the next Runner"
    );

    rig.restart_into(&pending).await;
    // The console sends the command with every answer until its result comes: once a second report of the new Runner
    // came, it went through the answer to the first, and a build that started would be counted within a moment.
    let calls = rig.console.calls();
    until("two reports of the new Runner", || {
        rig.console.calls() >= calls + 2
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        rig.updates.built(),
        1,
        "the command that comes again is not done again"
    );
    // A Runner that dies after it said it says it again when it starts once more.
    rig.service.said(&update, true, &format!("now runs {NEWER}"));
    rig.service.said(&update, true, &format!("now runs {NEWER}"));
    until("the result at the console", || {
        !results_of(&rig.console, &update).is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let heard = results_of(&rig.console, &update);
    assert_eq!(heard.len(), 1, "once: {heard:?}");
    assert_eq!(heard[0]["ok"], json!(true));
    assert_eq!(rig.updates.built(), 1);
}

/// A build that shares this one's contract with its vm-hosts and records still waits for every machine to end, as
/// any update does: nothing yet lets one go on through the restart.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_to_a_build_that_shares_the_contract_still_waits_for_its_machines() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let first = rig.job_running().await;
    let second = rig.job_running().await;
    rig.updates
        .build_gives_contract(NEWER, cf_daemon::update::Contract::OURS);
    rig.console.queue_command("update", None);
    rig.settles("no new job while the machines stand", || {
        last_status(&rig.console)["reason"]
            == json!(format!("updating to {NEWER}: waiting for 2 machines to end"))
    })
    .await;
    // Rounds of the service go by: with both machines standing, nothing is installed.
    let calls = rig.console.calls();
    until("two more reports", || rig.console.calls() >= calls + 2).await;
    assert_eq!(rig.updates.installed(), [], "installed over running machines");
    assert!(!rig.service.restart_requested());

    rig.finish(&first, "succeeded");
    let calls = rig.console.calls();
    until("two more reports", || rig.console.calls() >= calls + 2).await;
    assert_eq!(rig.updates.installed(), [], "installed over a running machine");
    rig.finish(&second, "succeeded");
    rig.settles("installed once both ended", || rig.updates.installed().len() == 1)
        .await;
    rig.settles("the Runner is to end", || rig.service.restart_requested())
        .await;
}

/// A slot promised to GitHub before the update held new jobs back may still get its job: the update waits for it,
/// and installs once it is given back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_waits_for_a_slot_promised_before_it_and_installs_once_it_is_given_back() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let promised = rig.machines.reserve(cf_budget::Size::G2).expect("a slot");
    rig.updates.build_gives(Ok(NEWER));
    rig.console.queue_command("update", None);
    until("the update waits for the promised slot", || {
        last_status(&rig.console)["reason"]
            == json!(format!(
                "updating to {NEWER}: waiting for 1 job that may still come"
            ))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        rig.updates.installed(),
        [],
        "nothing is installed while a job may still come"
    );
    rig.machines.release(promised);
    until("installed", || rig.updates.installed().len() == 1).await;
}

/// Main has nothing newer: said, nothing installed, and the Mac never stopped taking jobs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_with_nothing_newer_installs_nothing_and_holds_no_job() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.updates.build_gives(Ok(RUNNING));
    let update = rig.console.queue_command("update", None);
    until("the result", || !results_of(&rig.console, &update).is_empty()).await;
    let heard = &results_of(&rig.console, &update)[0];
    assert_eq!(heard["ok"], json!(true));
    assert_eq!(
        heard["message"],
        json!(format!("{RUNNING} runs already: there is nothing newer"))
    );
    assert_eq!(rig.updates.installed(), []);
    assert!(!rig.service.restart_requested());
    rig.job_running().await;
    assert_eq!(rig.standing().len(), 2, "a second job starts beside {runner}");
}

/// A report carries at most `MAX_RESULTS` results. An update whose result comes while that many wait for the
/// console is said all the same, once, and is not done again though the console sends its command meanwhile.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_whose_result_comes_while_the_most_results_wait_is_said_once_and_done_once() {
    said_once_and_done_once_with_the_most_results_waiting(0, MAX_RESULTS).await;
}

/// An update the console sends after more commands than a report carries results is done once too, and every
/// command is said once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_that_comes_after_more_commands_than_a_report_carries_results_is_said_once_and_done_once() {
    said_once_and_done_once_with_the_most_results_waiting(MAX_RESULTS + 10, MAX_RESULTS + 10).await;
}

/// The console sends `others` commands this Runner answers at once, and an update among them at `at`, all with one
/// answer. The update's build ends only once the answer is done, so that its result comes after theirs; then the
/// Runner reports until the console has heard of everything.
async fn said_once_and_done_once_with_the_most_results_waiting(at: usize, others: usize) {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.stop_pump().await;
    rig.updates.hold_builds();
    rig.updates.build_gives(Err("the source does not build"));
    let mut ids: Vec<String> = (0..at)
        .map(|_| rig.console.queue_command("dance", None))
        .collect();
    let update = rig.console.queue_command("update", None);
    ids.extend((at..others).map(|_| rig.console.queue_command("dance", None)));
    ids.push(update.clone());
    let mut reports = 0;
    while ids.iter().any(|id| results_of(&rig.console, id).is_empty()) {
        assert!(
            reports < 20,
            "the console heard of every command within 20 reports"
        );
        rig.service.report().await;
        // Memory stays bounded: no command is taken while a report's worth of results wait, and only the update's
        // comes over that.
        let kept: Vec<Value> =
            serde_json::from_slice(&std::fs::read(rig.folder.path().join("results.json")).expect("kept"))
                .expect("results");
        assert!(kept.len() <= MAX_RESULTS + 1, "{} results wait", kept.len());
        rig.updates.release_builds();
        reports += 1;
        // An update under way says what came of it before the next report reads the results.
        until("no update under way", || {
            rig.service.status().status.reason.is_none()
        })
        .await;
    }
    // The console sends a command again until it has its result: two more answers show none is done again.
    rig.service.report().await;
    rig.service.report().await;
    assert_eq!(rig.updates.built(), 1, "the update is done once");
    for id in &ids {
        let heard = results_of(&rig.console, id);
        assert_eq!(heard.len(), 1, "{id} is said once: {heard:?}");
    }
    let heard = &results_of(&rig.console, &update)[0];
    assert_eq!(heard["ok"], json!(false));
    assert_eq!(heard["message"], json!("the source does not build"));
    for report in rig.console.reports() {
        let carried = report["results"].as_array().map_or(0, Vec::len);
        assert!(carried <= MAX_RESULTS, "a report carries {carried} results");
    }
}

/// A build that fails is said with its words, shows in the report's update until one works, and changes nothing
/// else: the Runner goes on taking jobs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_build_that_fails_is_said_and_counted_and_the_mac_goes_on() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    for (round, failures) in [(1, 1), (2, 2)] {
        rig.updates
            .build_gives(Err("error[E0425]: cannot find value `x`"));
        let update = rig.console.queue_command("update", None);
        until("the result", || !results_of(&rig.console, &update).is_empty()).await;
        let heard = &results_of(&rig.console, &update)[0];
        assert_eq!(heard["ok"], json!(false), "round {round}");
        assert_eq!(heard["message"], json!("error[E0425]: cannot find value `x`"));
        until("the failure in the report", || {
            last_status(&rig.console)["update"]["failures"] == json!(failures)
        })
        .await;
    }
    let said = last_status(&rig.console)["update"].clone();
    assert_eq!(said["source"], json!("/src/runner main"));
    assert_eq!(said["error"], json!("error[E0425]: cannot find value `x`"));
    assert!(
        said["checkedAt"].is_string() && said["errorAt"].is_string(),
        "{said}"
    );
    assert!(!rig.service.restart_requested());
    rig.job_running().await;

    rig.updates.build_gives(Ok(RUNNING));
    let update = rig.console.queue_command("update", None);
    until("the result", || !results_of(&rig.console, &update).is_empty()).await;
    until("no failure once one works", || {
        let said = last_status(&rig.console)["update"].clone();
        said["failures"] == json!(0) && said.get("error").is_none()
    })
    .await;
}

/// `update-to` goes the way `update` goes, to the commit it names: the build is asked for that commit, what it built
/// is installed once no machine stands, and `update` alone still asks for the head of the branch.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_to_a_commit_builds_that_commit_and_installs_what_it_built() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.updates.build_gives(Ok(RUNNING));
    let update = rig.console.queue_command("update", None);
    until("the result", || !results_of(&rig.console, &update).is_empty()).await;
    // The commit that runs, asked for: nothing to do, said as such, and the page says which commit was built.
    rig.updates.hold_builds();
    rig.updates.build_gives(Ok(RUNNING));
    let same = rig
        .console
        .queue_command("update-to", Some(json!({"commit": "446125c0a1b2"})));
    until("building the commit", || {
        last_status(&rig.console)["reason"] == json!("updating to 446125c0a1b2: building")
    })
    .await;
    rig.updates.release_builds();
    until("the result", || !results_of(&rig.console, &same).is_empty()).await;
    assert_eq!(
        (
            &results_of(&rig.console, &same)[0]["ok"],
            &results_of(&rig.console, &same)[0]["message"]
        ),
        (
            &json!(true),
            &json!(format!("{RUNNING} runs already: it is the commit asked for"))
        )
    );
    let runner = rig.job_running().await;
    rig.updates.build_gives(Ok(NEWER));
    let to = rig
        .console
        .queue_command("update-to", Some(json!({"commit": "5c0ffee0a1b2"})));
    rig.settles("no new job while the machine stands", || {
        last_status(&rig.console)["reason"]
            == json!(format!("updating to {NEWER}: waiting for 1 machine to end"))
    })
    .await;
    assert_eq!(rig.updates.installed(), []);
    rig.finish(&runner, "succeeded");
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    assert_eq!(
        rig.updates.asked(),
        [
            None,
            Some("446125c0a1b2".to_string()),
            Some("5c0ffee0a1b2".to_string())
        ]
    );
    assert_eq!(
        rig.updates.installed(),
        [cf_daemon::update::Pending {
            id: to,
            from: RUNNING.into(),
            to: NEWER.into(),
            starts: 0,
            failed: None,
        }]
    );
    rig.settles("the Runner is to end", || rig.service.restart_requested())
        .await;
}

/// A Runner installed from a release offers `update-to` alone: a plain `update` is refused and fetches nothing, and
/// an `update-to` that comes while a job runs is fetched at once and put in place only once the machine is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_from_a_release_updates_only_to_a_commit_and_waits_for_its_machines() {
    let rig = Rig::new(2).await;
    rig.updates.commits_only();
    rig.service.discover().await;
    // A report itself, not any call: the console's first call may be another one, before any report.
    until("a report", || !rig.console.reports().is_empty()).await;
    let commands = last_status(&rig.console)["commands"].clone();
    assert_eq!(
        commands,
        json!([
            "pause",
            "resume",
            "restart",
            "stop-runner",
            "update-to",
            "settings",
            "log-tail",
            "test-run"
        ])
    );
    let plain = rig.console.queue_command("update", None);
    until("the result", || !results_of(&rig.console, &plain).is_empty()).await;
    let heard = &results_of(&rig.console, &plain)[0];
    assert_eq!(
        (&heard["ok"], &heard["message"]),
        (&json!(false), &json!(cf_daemon::update::NO_HEAD))
    );
    assert_eq!(rig.updates.built(), 0, "nothing was fetched");

    let runner = rig.job_running().await;
    rig.updates.build_gives(Ok(NEWER));
    rig.updates.build_takes(Duration::from_millis(1500));
    let to = rig
        .console
        .queue_command("update-to", Some(json!({"commit": "5c0ffee0a1b2"})));
    rig.settles("the console hears it fetches, not builds", || {
        last_status(&rig.console)["reason"] == json!("updating to 5c0ffee0a1b2: fetching its release")
    })
    .await;
    rig.settles("no new job while the machine stands", || {
        last_status(&rig.console)["reason"]
            == json!(format!("updating to {NEWER}: waiting for 1 machine to end"))
    })
    .await;
    assert_eq!(
        rig.updates.asked(),
        [Some("5c0ffee0a1b2".to_string())],
        "fetched while the job runs"
    );
    assert_eq!(
        rig.updates.installed(),
        [],
        "not put in place while the machine stands"
    );
    // A second one while the first waits is refused, and fetches nothing.
    let again = rig
        .console
        .queue_command("update-to", Some(json!({"commit": "5c0ffee0a1b2"})));
    until("the result", || !results_of(&rig.console, &again).is_empty()).await;
    assert_eq!(
        results_of(&rig.console, &again)[0]["message"],
        json!("an update is under way already")
    );
    assert_eq!(rig.updates.built(), 1);
    rig.finish(&runner, "succeeded");
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    assert_eq!(rig.updates.installed()[0].id, to);
    rig.settles("the Runner is to end", || rig.service.restart_requested())
        .await;
}

/// An `update-to` whose arguments name no commit is answered with why, and nothing is built: the Mac goes on taking
/// jobs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_to_that_names_no_commit_says_why_and_builds_nothing() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let not_a_name = "the commit is no commit's name: 7 to 40 lowercase hex characters";
    for (args, why) in [
        (None, "the command names no commit"),
        (Some(json!("5c0ffee")), "the command names no commit"),
        (Some(json!({})), "the command names no commit"),
        (Some(json!({"commit": 5})), not_a_name),
        (Some(json!({"commit": "5C0FFEE"})), not_a_name),
        (Some(json!({"commit": "5c0ffe"})), not_a_name),
        (Some(json!({"commit": "a".repeat(41)})), not_a_name),
        (Some(json!({"commit": "main"})), not_a_name),
        (Some(json!({"commit": "--upload-pack=touch x"})), not_a_name),
        (
            Some(json!({"commit": "5c0ffee", "branch": "pr"})),
            "`branch` is no argument of update-to",
        ),
    ] {
        let id = rig.console.queue_command("update-to", args.clone());
        until("the result", || !results_of(&rig.console, &id).is_empty()).await;
        let heard = &results_of(&rig.console, &id)[0];
        assert_eq!(
            (&heard["ok"], &heard["message"]),
            (&json!(false), &json!(why)),
            "{args:?}"
        );
    }
    assert_eq!(rig.updates.built(), 0);
    assert!(!rig.service.restart_requested());
    rig.job_running().await;
}

/// A Runner with nowhere to update from offers neither update, and says why when one comes all the same.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_with_nowhere_to_update_from_offers_no_update() {
    let mut rig = Rig::new(2).await;
    let alone = service(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            None,
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
    );
    let report = serde_json::to_value(alone.status()).expect("a report");
    assert_eq!(
        report["status"]["commands"],
        json!([
            "pause",
            "resume",
            "restart",
            "stop-runner",
            "settings",
            "log-tail",
            "test-run"
        ])
    );
    rig.stop_pump().await;
    let asked = [
        rig.console.queue_command("update", None),
        rig.console
            .queue_command("update-to", Some(json!({"commit": "5c0ffee"}))),
        rig.console
            .queue_command("update-to", Some(json!({"commit": "main"}))),
    ];
    alone.report().await;
    alone.report().await;
    for id in &asked {
        let heard = &results_of(&rig.console, id)[0];
        assert_eq!(
            (&heard["ok"], &heard["message"]),
            (&json!(false), &json!("this Runner has nowhere to update from")),
            "{id}"
        );
    }
}

/// Machines that do not end within the update's limit: nothing is installed, and the Mac takes jobs again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_whose_machine_outlasts_its_limit_installs_nothing_and_takes_jobs_again() {
    let rig = Rig::limited(2, Duration::from_secs(4)).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.updates.build_gives(Ok(NEWER));
    let update = rig.console.queue_command("update", None);
    until("the hold", || last_status(&rig.console)["open"] == json!(false)).await;
    until("the result", || !results_of(&rig.console, &update).is_empty()).await;
    let heard = &results_of(&rig.console, &update)[0];
    assert_eq!(heard["ok"], json!(false));
    assert_eq!(
        heard["message"],
        json!(format!(
            "{NEWER} was not installed: still waiting for 1 machine to end after 4 seconds"
        ))
    );
    assert_eq!(rig.updates.installed(), []);
    assert!(!rig.service.restart_requested());
    rig.job_running().await;
    assert_eq!(rig.standing().len(), 2, "jobs start again beside {runner}");
}

// --- A host that waits to restart retires the Actions runners that wait for a job ---

/// A job is queued, its machine comes up, and GitHub never hands it over: an Actions runner that waits for its job,
/// as on a Linux host on 2026-12-06, which waited 7 minutes. The job stays GitHub's for the scale set, so the scaler sees no
/// surplus and only a restart's hold can retire it. Past [`cf_daemon::IDLE_GRACE`] on the Runner's clock. Says which.
async fn idle_runner(rig: &Rig) -> String {
    let runner = waiting_runner(rig).await;
    rig.later(cf_daemon::IDLE_GRACE + Duration::from_secs(1));
    runner
}

/// [`idle_runner`], within its grace.
async fn waiting_runner(rig: &Rig) -> String {
    let before = rig.standing();
    rig.queue().await;
    rig.settles("a machine for the job", || rig.standing().len() > before.len())
        .await;
    let runner = rig
        .standing()
        .into_iter()
        .find(|r| !before.contains(r))
        .expect("runner");
    rig.settles("its Actions runner waits for its job", || waits(rig, &runner))
        .await;
    runner
}

/// Whether the Actions runner's machine is up with no job.
fn waits(rig: &Rig, runner: &str) -> bool {
    rig.machines
        .snapshot()
        .machines
        .iter()
        .any(|machine| machine.runner == runner && machine.state == "idle")
}

/// The host's clock, which moves a second a round of the Runner.
fn host_now(rig: &Rig) -> Millis {
    rig.machines.with_host(|host| host.now().elapsed)
}

/// How many times the console heard this Actions runner's job start, and end.
fn told(rig: &Rig, runner: &str) -> (usize, usize) {
    let events = rig.events();
    let count = |id: String| events.iter().filter(|(heard, _)| *heard == id).count();
    (
        count(format!("{runner}/started")),
        count(format!("{runner}/completed")),
    )
}

/// Whether a stop or a kill was sent for this Actions runner's machine.
fn stopped(rig: &Rig, runner: &str) -> bool {
    let job = job_name(runner);
    rig.parts.vms.stopped().iter().any(|(stopped, ..)| stopped == job)
        || rig.parts.vms.killed().iter().any(|killed| killed == job)
}

/// The lifecycle's phases of the records on disk.
fn phases(rig: &Rig) -> Vec<cf_lifecycle::Phase> {
    rig.parts
        .store
        .load()
        .into_iter()
        .filter_map(|record| record.slot.map(|slot| slot.saved().phase))
        .collect()
}

/// The idle limit the machines are started with: what an idle Actions runner waited out before.
fn idle_limit() -> Millis {
    cf_daemon::MachineConfig::new(MACHINE, "", "", Duration::from_secs(6 * 3600))
        .limits
        .idle
}

/// The edge of the Actions runner's grace on the Runner's clock, which the test holds ([`TestClock::hold`]): one
/// second before it, for some rounds, nothing is asked of GitHub; at it, the removal is asked for and GitHub takes it.
async fn removed_at_the_grace(rig: &Rig, runner: &str) {
    let started = rig.parts.roster.get(runner).expect("in the roster").started;
    let left = (started + cf_daemon::IDLE_GRACE)
        .duration_since(rig.clock.now())
        .expect("within its grace");
    rig.later(left - Duration::from_secs(1));
    let from = rig.rounds();
    rig.settles("some rounds", || rig.rounds() >= from + 20).await;
    assert_eq!(rig.github.count(REMOVAL), 0, "a second before the grace");
    assert!(waits(rig, runner));
    rig.later(Duration::from_secs(1));
    rig.settles("the removal at the grace", || {
        rig.github.removed_at_request() == [runner.to_string()]
    })
    .await;
}

/// The Linux host case: an update while the one machine is an Actions runner that waits for its job. Its removal is asked
/// for at once, GitHub takes it, and the update installs well within the idle limit and without waiting
/// `RESULT_WAIT` for a job that never was. The console hears no job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_retires_the_runner_that_waits_for_a_job_at_once() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = idle_runner(&rig).await;
    let began = host_now(&rig);
    rig.updates.build_gives(Ok(NEWER));
    rig.console.queue_command("update", None);
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    let waited = host_now(&rig).since(began);
    assert!(
        waited < Millis(duration_ms(RESULT_WAIT)),
        "installed {waited:?} after the update came: the idle limit is {:?}",
        idle_limit()
    );
    assert_eq!(rig.github.removed_at_request(), vec![runner.clone()]);
    assert!(rig.standing().is_empty());
    assert!(!rig.github.runners().contains(&runner));
    assert_eq!(told(&rig, &runner), (0, 0), "no job ran there");
}

/// An update while the one machine is an Actions runner that has waited for a job for less than its grace: it is
/// left alone until the grace ends, then removed, and the update installs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_retires_a_runner_within_its_grace_when_the_grace_ends() {
    let rig = Rig::new(2).await;
    rig.clock.hold();
    rig.service.discover().await;
    let runner = waiting_runner(&rig).await;
    rig.updates.build_gives(Ok(NEWER));
    rig.console.queue_command("update", None);
    rig.settles("the update waits for the machine", || {
        last_status(&rig.console)["reason"]
            == json!(format!("updating to {NEWER}: waiting for 1 machine to end"))
    })
    .await;
    removed_at_the_grace(&rig, &runner).await;
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    assert_eq!(told(&rig, &runner), (0, 0));
}

fn duration_ms(time: Duration) -> u64 {
    u64::try_from(time.as_millis()).expect("millis")
}

/// The race, one way: the Actions runner takes its job just before its removal is asked for, and the start goes
/// with a session, so the Runner believes it idle. GitHub refuses the removal for the job: nothing is stopped, the
/// update waits for the job, which ends and is told once, and then installs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_whose_idle_runner_took_a_job_unheard_waits_for_that_job() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = idle_runner(&rig).await;
    let set = rig.github.scale_sets()[0].id;
    // Only the answer to the removal can tell of the job: its messages go with the session, and the REST view says
    // idle.
    let id = rig.github.runner_id(&runner).expect("registered");
    rig.github.fail_until_recovered(
        "GET /repos/org/app/actions/runners/",
        Reply::status_json(
            200,
            &json!({"id": id, "name": runner, "busy": false, "status": "online"}),
        ),
    );
    no_session_for_a_while(&rig, set);
    rig.github.lose_session(set);
    rig.github.start_job(&runner);
    rig.updates.build_gives(Ok(NEWER));
    rig.console.queue_command("update", None);
    rig.settles("GitHub's refusal heard as the job's start", || {
        told(&rig, &runner).0 == 1
    })
    .await;
    the_update_waits_for_the_job(&rig, &runner).await;
    rig.github.complete_job(&runner, "succeeded");
    rig.parts.vms.end(job_name(&runner), End::Ok);
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    assert_eq!(told(&rig, &runner), (1, 1), "{:?}", rig.events());
    assert_eq!(rig.github.removed_at_request(), Vec::<String>::new());
}

/// The race, the other way: the removal is on its way when GitHub hands the Actions runner its job, and refuses it.
/// The job runs, the update waits for it, and installs once it is over and told once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_whose_idle_runner_takes_a_job_as_it_is_removed_waits_for_that_job() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = idle_runner(&rig).await;
    let taker = runner.clone();
    rig.github.before(REMOVAL, move |github| {
        github.start_job(&taker);
    });
    rig.updates.build_gives(Ok(NEWER));
    rig.console.queue_command("update", None);
    rig.settles("the job's start", || told(&rig, &runner).0 == 1)
        .await;
    the_update_waits_for_the_job(&rig, &runner).await;
    rig.finish(&runner, "succeeded");
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    assert_eq!(told(&rig, &runner), (1, 1), "{:?}", rig.events());
    assert_eq!(rig.github.removed_at_request(), Vec::<String>::new());
    assert!(
        rig.github.count(REMOVAL) >= 1,
        "the removal was asked for and refused"
    );
}

/// The update waits for the job on this Actions runner: for some rounds its machine stands, unstopped, and
/// nothing is installed.
async fn the_update_waits_for_the_job(rig: &Rig, runner: &str) {
    rig.settles("the update waits for the job", || {
        last_status(&rig.console)["reason"]
            == json!(format!("updating to {NEWER}: waiting for 1 machine to end"))
    })
    .await;
    let from = rig.rounds();
    rig.settles("some rounds", || rig.rounds() >= from + 20).await;
    assert_eq!(rig.standing(), [runner], "the machine of a job stands");
    assert!(!stopped(rig, runner), "stops {:?}", rig.parts.vms.stopped());
    assert_eq!(rig.updates.installed(), []);
}

/// One machine runs a job and one waits for a job: the idle one is removed at once, the update waits for the job,
/// and installs once it is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_retires_the_idle_runner_and_waits_for_the_running_job() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let busy = rig.job_running().await;
    rig.settles("the job's start", || told(&rig, &busy).0 == 1).await;
    let idle = idle_runner(&rig).await;
    rig.updates.build_gives(Ok(NEWER));
    rig.console.queue_command("update", None);
    rig.settles("the idle one removed", || {
        rig.github.removed_at_request() == [idle.clone()]
    })
    .await;
    rig.settles("its machine gone", || rig.standing() == [busy.clone()])
        .await;
    the_update_waits_for_the_job(&rig, &busy).await;
    // The machine ends before GitHub says how the job went: its end waits for that word, hold or not.
    rig.parts.vms.end(job_name(&busy), End::Ok);
    rig.settles("the machine gone", || rig.standing().is_empty())
        .await;
    let from = rig.rounds();
    rig.settles("some rounds", || rig.rounds() >= from + 20).await;
    assert_eq!(told(&rig, &busy), (1, 0), "{:?}", rig.events());
    assert_eq!(rig.updates.installed(), []);
    rig.github.complete_job(&busy, "succeeded");
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    assert_eq!(rig.github.removed_at_request(), vec![idle.clone()]);
    assert_eq!(told(&rig, &busy), (1, 1), "{:?}", rig.events());
    let ended = rig
        .events()
        .into_iter()
        .find(|(id, _)| *id == format!("{busy}/completed"))
        .map(|(_, end)| end);
    assert_eq!(ended, Some(json!("success")));
    assert_eq!(told(&rig, &idle), (0, 0), "{:?}", rig.events());
}

/// A removal GitHub does not answer (a dropped connection, a 5xx, a 429) proves nothing: nothing is stopped, the
/// removal is asked again, and once GitHub takes it the update installs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_whose_removal_fails_asks_again_and_stops_nothing_meanwhile() {
    let replies = [
        ("a dropped connection", Reply::Drop),
        ("a 503", Reply::status_json(503, &json!({"message": "try again"}))),
        (
            "a 429",
            Reply::status_json(429, &json!({"message": "slow down"})).with_header("retry-after", "1"),
        ),
    ];
    for (what, reply) in replies {
        let rig = Rig::new(2).await;
        rig.service.discover().await;
        let runner = idle_runner(&rig).await;
        rig.github.fail_until_recovered(REMOVAL, reply);
        rig.updates.build_gives(Ok(NEWER));
        rig.console.queue_command("update", None);
        rig.settles(&format!("removals that fail with {what}, asked again"), || {
            rig.github.count(REMOVAL) > PAST_RETRIES
        })
        .await;
        assert_eq!(rig.standing(), [runner.as_str()], "{what}");
        assert!(!stopped(&rig, &runner), "{what}");
        assert_eq!(rig.updates.installed(), [], "{what}");
        rig.github.recover(REMOVAL);
        rig.settles("installed", || rig.updates.installed().len() == 1)
            .await;
        assert_eq!(rig.github.removed_at_request(), vec![runner.clone()], "{what}");
        assert_eq!(told(&rig, &runner), (0, 0), "{what}");
    }
}

/// The removal fails, and meanwhile the Actions runner takes a job: once GitHub answers again it refuses, and the
/// job runs to its end before the update installs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_whose_removal_fails_until_the_runner_took_a_job_waits_for_that_job() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = idle_runner(&rig).await;
    rig.github.fail_until_recovered(
        REMOVAL,
        Reply::status_json(502, &json!({"message": "bad gateway"})),
    );
    rig.updates.build_gives(Ok(NEWER));
    rig.console.queue_command("update", None);
    rig.settles("removals that fail", || rig.github.count(REMOVAL) > PAST_RETRIES)
        .await;
    rig.github.start_job(&runner);
    rig.github.recover(REMOVAL);
    rig.settles("the job's start", || told(&rig, &runner).0 == 1)
        .await;
    the_update_waits_for_the_job(&rig, &runner).await;
    rig.finish(&runner, "succeeded");
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    assert_eq!(told(&rig, &runner), (1, 1), "{:?}", rig.events());
    assert_eq!(rig.github.removed_at_request(), Vec::<String>::new());
}

/// A machine that comes up under the hold was started for a job GitHub handed its scale set: it is not removed
/// within its grace, GitHub hands it the job, the job runs and is told once, and the update installs after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_that_comes_up_under_the_hold_takes_its_job_and_the_update_waits_for_it() {
    let rig = Rig::new(2).await;
    rig.clock.hold();
    let runner = booted_under_the_hold(&rig).await;
    let from = rig.rounds();
    rig.settles("some rounds", || rig.rounds() >= from + 20).await;
    assert_eq!(
        rig.github.count(REMOVAL),
        0,
        "nothing is removed within the grace"
    );
    rig.github.start_job(&runner);
    rig.settles("the job's start", || told(&rig, &runner).0 == 1)
        .await;
    the_update_waits_for_the_job(&rig, &runner).await;
    rig.finish(&runner, "succeeded");
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    assert_eq!(told(&rig, &runner), (1, 1), "{:?}", rig.events());
    assert_eq!(rig.github.removed_at_request(), Vec::<String>::new());
}

/// As above, and no job comes to it: removed once its grace has passed, not before, and the update installs.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_machine_that_comes_up_under_the_hold_with_no_job_is_removed_at_its_grace() {
    let rig = Rig::new(2).await;
    rig.clock.hold();
    let runner = booted_under_the_hold(&rig).await;
    removed_at_the_grace(&rig, &runner).await;
    rig.settles("installed", || rig.updates.installed().len() == 1)
        .await;
    assert_eq!(told(&rig, &runner), (0, 0));
}

/// A machine boots for a queued job, the update comes, and the machine comes up under its hold. Says its Actions
/// runner, which waits for its job.
async fn booted_under_the_hold(rig: &Rig) -> String {
    rig.service.discover().await;
    rig.parts.vms.slow_boot(true);
    rig.queue().await;
    rig.settles("a machine that boots", || rig.booting().len() == 1)
        .await;
    let runner = rig.booting()[0].clone();
    rig.updates.build_gives(Ok(NEWER));
    rig.console.queue_command("update", None);
    rig.settles("the update waits for the machine", || {
        last_status(&rig.console)["reason"]
            == json!(format!("updating to {NEWER}: waiting for 1 machine to end"))
    })
    .await;
    assert_eq!(rig.github.count(REMOVAL), 0, "nothing is removed while it boots");
    rig.parts.vms.ready(job_name(&runner));
    rig.settles("its Actions runner waits for its job", || waits(rig, &runner))
        .await;
    runner
}

/// An update that gives up while a job outlasts its limit takes jobs again as before: no machine is left asking for
/// its removal, and an Actions runner that waits for a job from then on waits out its idle limit again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_update_that_gives_up_leaves_nothing_retiring_and_retires_no_runner_early_after() {
    let rig = Rig::limited(2, Duration::from_secs(4)).await;
    rig.service.discover().await;
    let busy = rig.job_running().await;
    rig.settles("the job's start", || told(&rig, &busy).0 == 1).await;
    let idle = idle_runner(&rig).await;
    rig.updates.build_gives(Ok(NEWER));
    let update = rig.console.queue_command("update", None);
    rig.settles("the idle one removed", || {
        rig.github.removed_at_request() == [idle.clone()]
    })
    .await;
    rig.settles("the update gives up", || {
        !results_of(&rig.console, &update).is_empty()
    })
    .await;
    assert_eq!(results_of(&rig.console, &update)[0]["ok"], json!(false));
    assert_eq!(rig.updates.installed(), []);
    assert!(
        !phases(&rig).contains(&cf_lifecycle::Phase::Asking),
        "{:?}",
        phases(&rig)
    );
    // The job GitHub still holds for the scale set gets a machine again, as before the update.
    rig.settles("a machine for the job GitHub holds", || rig.standing().len() == 2)
        .await;
    let again = rig
        .standing()
        .into_iter()
        .find(|runner| *runner != busy)
        .expect("runner");
    assert_ne!(again, idle);
    rig.settles("its Actions runner waits for its job", || waits(&rig, &again))
        .await;
    // Past its grace, which a hold would end it at.
    rig.later(cf_daemon::IDLE_GRACE + Duration::from_secs(1));
    let from = rig.rounds();
    rig.settles("some rounds", || rig.rounds() >= from + 60).await;
    assert!(waits(&rig, &again), "it still waits for its job");
    assert_eq!(rig.github.removed_at_request(), vec![idle.clone()]);
    assert_eq!(rig.standing().len(), 2);
}

/// The control: a host that is not waiting to restart, taking jobs or paused, leaves an Actions runner that waits for
/// its job alone until its idle limit, past its grace too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_not_waiting_to_restart_retires_no_idle_runner_early() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = idle_runner(&rig).await;
    let began = host_now(&rig);
    let from = rig.rounds();
    rig.settles("some rounds", || rig.rounds() >= from + 100).await;
    rig.console.pause(true);
    rig.settles("the pause", || last_status(&rig.console)["open"] == json!(false))
        .await;
    let from = rig.rounds();
    rig.settles("more rounds", || rig.rounds() >= from + 100).await;
    assert!(host_now(&rig).since(began) < idle_limit());
    assert_eq!(rig.github.count(REMOVAL), 0);
    assert!(waits(&rig, &runner));
    assert!(!stopped(&rig, &runner));
}

/// Off the hold, a surplus Actions runner GitHub removed with a 204 settles as before: its record waits
/// `RESULT_WAIT` on the host's clock for a late word of a job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_surplus_removed_off_the_hold_still_waits_for_a_late_word() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let job = rig.queue().await;
    rig.settles("a machine for the job", || rig.standing().len() == 1)
        .await;
    let runner = rig.standing()[0].clone();
    rig.settles("its Actions runner waits for its job", || waits(&rig, &runner))
        .await;
    rig.github.cancel_job(job);
    rig.later(cf_daemon::IDLE_GRACE + Duration::from_secs(1));
    rig.settles("the surplus removed", || {
        rig.github.removed_at_request() == [runner.clone()]
    })
    .await;
    rig.settles("its machine gone", || rig.standing().is_empty())
        .await;
    let gone = host_now(&rig);
    let from = rig.rounds();
    rig.settles("some rounds", || rig.rounds() >= from + 30).await;
    assert!(host_now(&rig).since(gone) < Millis(duration_ms(RESULT_WAIT)));
    assert_eq!(rig.parts.store.load().len(), 1, "the record waits");
    rig.settles("the record settled", || rig.parts.store.load().is_empty())
        .await;
    assert!(host_now(&rig).since(gone) >= Millis(duration_ms(RESULT_WAIT) - 10_000));
    assert_eq!(told(&rig, &runner), (0, 0));
}

/// New settings wait for the machines as an update does: the Actions runner that waits for a job is removed at
/// once, and the Runner ends to start again on them well within the idle limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_settings_retire_the_runner_that_waits_for_a_job_at_once() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = idle_runner(&rig).await;
    let began = host_now(&rig);
    rig.settings.says(changed("v2"));
    rig.settles("the Runner is to end", || rig.service.restart_requested())
        .await;
    let waited = host_now(&rig).since(began);
    assert!(waited < Millis(duration_ms(RESULT_WAIT)), "{waited:?}");
    assert_eq!(rig.github.removed_at_request(), vec![runner.clone()]);
    assert!(rig.standing().is_empty());
    assert_eq!(told(&rig, &runner), (0, 0));
}

/// An install that fails is said, and the Mac takes jobs again with the program it has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_install_that_fails_is_said_and_the_mac_takes_jobs_again() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.updates.build_gives(Ok(NEWER));
    rig.updates.install_gives(Err("2 machines have a record"));
    let update = rig.console.queue_command("update", None);
    until("the result", || !results_of(&rig.console, &update).is_empty()).await;
    let heard = &results_of(&rig.console, &update)[0];
    assert_eq!(heard["ok"], json!(false));
    assert_eq!(heard["message"], json!("2 machines have a record"));
    assert!(!rig.service.restart_requested());
    rig.job_running().await;
}

/// While an update builds: the console's command that comes again is not done twice, another update and a restart
/// are refused, and the console sees what it does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn while_an_update_builds_it_runs_once_and_another_update_or_a_restart_is_refused() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.updates.build_takes(Duration::from_millis(1500));
    rig.updates.build_gives(Ok(RUNNING));
    let update = rig.console.queue_command("update", None);
    until("building", || {
        last_status(&rig.console)["reason"] == json!("updating: building")
    })
    .await;
    let second = rig.console.queue_command("update", None);
    let to = rig
        .console
        .queue_command("update-to", Some(json!({"commit": "5c0ffee0a1b2"})));
    let restart = rig.console.queue_command("restart", None);
    until("all refused", || {
        [&second, &to, &restart]
            .iter()
            .all(|id| !results_of(&rig.console, id).is_empty())
    })
    .await;
    for id in [&second, &to] {
        assert_eq!(results_of(&rig.console, id)[0]["ok"], json!(false));
        assert_eq!(
            results_of(&rig.console, id)[0]["message"],
            json!("an update is under way already")
        );
    }
    assert_eq!(results_of(&rig.console, &restart)[0]["ok"], json!(false));
    assert!(!rig.service.restart_requested());
    until("the first is over", || {
        !results_of(&rig.console, &update).is_empty()
    })
    .await;
    assert_eq!(
        rig.updates.built(),
        1,
        "built once though the console sent it with every answer"
    );
}

/// A result said while a report that fails carries the ones before is kept with them: a Runner that dies then
/// still says every one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_result_said_while_a_report_is_under_way_keeps_the_ones_it_carries() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    rig.service.said("first", true, "one");
    rig.console.down(true);
    {
        let report = rig.service.report();
        tokio::pin!(report);
        // Polled once: the report is on its way with the first result.
        std::future::poll_fn(|cx| {
            let _ = report.as_mut().poll(cx);
            std::task::Poll::Ready(())
        })
        .await;
        rig.service.said("second", true, "two");
        report.await;
    }
    rig.restart().await;
    rig.console.down(false);
    rig.stop_pump().await;
    rig.service.report().await;
    let ids: BTreeSet<String> = results(&rig.console)
        .iter()
        .map(|result| result["id"].as_str().expect("an id").to_string())
        .collect();
    assert_eq!(ids, BTreeSet::from(["first".into(), "second".into()]));
}

/// The last report of a Runner stopped from outside says it stopped, not that another Runner follows: its machine
/// may be gone for good, as a spot VM Google took back is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_report_of_a_runner_stopped_from_outside_says_it_stopped() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    rig.stop_pump().await;
    rig.service.report().await;
    assert!(last_status(&rig.console).get("notServing").is_none());
    rig.service.shutdown().await;
    assert_eq!(
        last_status(&rig.console)["notServing"],
        json!("the Runner stopped: its machine shuts down or its service was stopped")
    );
}

/// The last report of a Runner that ends to start again says another follows, and not that the Mac serves nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_last_report_of_a_runner_that_ends_says_it_ends() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    rig.stop_pump().await;
    rig.console.queue_command("restart", None);
    rig.service.report().await;
    assert!(rig.service.restart_requested());
    assert!(last_status(&rig.console).get("notServing").is_none());
    rig.service.shutdown().await;
    let last = last_status(&rig.console);
    assert_eq!(
        last["notServing"],
        json!("the Runner ends; the one that starts next serves them again")
    );
}

/// Until its first look at GitHub ends, a Runner says it starts, not that it serves nothing; a look that could
/// not read GitHub ends it too, and says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_says_it_starts_until_its_first_look_at_github_ends() {
    for github_answers in [true, false] {
        let mut rig = Rig::new(2).await;
        if !github_answers {
            rig.github.fail(
                "GET /installation/repositories",
                Reply::status_json(503, &json!({"message": "unavailable"})),
                usize::MAX,
            );
        }
        rig.stop_pump().await;
        rig.service.report().await;
        assert_eq!(last_status(&rig.console)["starting"], json!(true));
        rig.service.discover().await;
        rig.service.report().await;
        let last = last_status(&rig.console);
        assert!(last.get("starting").is_none(), "{last}");
        assert_eq!(last["discoveryError"].is_string(), !github_answers, "{last}");
    }
}

/// F1: a job served from end to end, through every fault GitHub can throw at it above, never has the Runner ask for a
/// registration token or hold the Actions service's admin token: the console makes both and keeps them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_served_end_to_end_never_has_the_runner_ask_for_a_registration_or_hold_an_admin_token() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.finish(&runner, "succeeded");
    until("the end at the console", || rig.events().len() == 2).await;
    rig.nothing_left().await;
    assert_eq!(
        cf_harness::registrations(&rig.github),
        0,
        "a registration token asked for"
    );
    assert_eq!(
        cf_harness::admin_requests_from_machines(&rig.github),
        Vec::<String>::new(),
        "an admin token used by the Runner"
    );
    let routes: Vec<String> = rig
        .console
        .github_calls()
        .into_iter()
        .map(|call| call.route)
        .collect();
    for route in [
        "scaleset/create",
        "scaleset/session/open",
        "scaleset/jit",
        "scaleset/remove",
    ] {
        assert!(
            routes.iter().any(|r| r == route),
            "{route} not through the console: {routes:?}"
        );
    }
}

/// The App's key file the host held before the console held the key: the report names it while it is on disk,
/// and stops once it is gone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_names_an_app_key_file_the_host_still_holds_until_it_is_gone() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    let key = rig.folder.path().join("app").join("app.pem");
    std::fs::create_dir_all(key.parent().expect("a folder")).expect("the App's folder");
    std::fs::write(&key, "-----BEGIN RSA PRIVATE KEY-----\n").expect("a key file");
    let held = key.clone();
    let service = service_with(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            None,
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
        move |config| config.app_key_file = Some(held),
    );
    service.report().await;
    assert_eq!(
        last_status(&rig.console)["appKeyFile"],
        json!(key.display().to_string()),
        "the file on disk"
    );
    std::fs::remove_file(&key).expect("deleted");
    service.report().await;
    let last = last_status(&rig.console);
    assert!(last.get("appKeyFile").is_none(), "{last}");
    // A Runner that never held one says nothing.
    rig.service.report().await;
    let last = last_status(&rig.console);
    assert!(last.get("appKeyFile").is_none(), "{last}");
}

/// A Runner of the rig's host that still holds the Runners App's key, in a file of the rig's folder: it signs with
/// the key, and its take-out deletes the file and counts, or fails with `fails`. Its console client gives up on a
/// call after 300 ms.
struct Holding {
    service: TestService,
    file: std::path::PathBuf,
    taken: Arc<AtomicUsize>,
}

fn holding(rig: &Rig, fails: Option<&'static str>, console_http: Http) -> Holding {
    let file = rig.folder.path().join("app").join("app.pem");
    std::fs::create_dir_all(file.parent().expect("a folder")).expect("the App's folder");
    std::fs::write(&file, "a key file").expect("the key file");
    let taken = Arc::new(AtomicUsize::new(0));
    let mut parts = parts_with(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            None,
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
        |_| {},
    );
    let tokens = key_tokens(&rig.github, http(), rig.parts.clock.clone());
    parts.app = key_app(&rig.github, &tokens, http());
    parts.console = Some(Console {
        client: Client::new(
            &rig.console.url(),
            Secret::new(rig.token.expose().clone()),
            console_http,
        ),
        outbox: rig.outbox.clone(),
    });
    let (deleted, counted) = (file.clone(), taken.clone());
    parts.held_key = Some(HeldKey {
        tokens,
        file: file.clone(),
        take_out: Arc::new(move || {
            counted.fetch_add(1, Ordering::SeqCst);
            match fails {
                Some(why) => Err(why.into()),
                None => std::fs::remove_file(&deleted)
                    .map(|()| "deleted".into())
                    .map_err(|error| error.to_string()),
            }
        }),
    });
    Holding {
        service: Service::new(parts),
        file,
        taken,
    }
}

/// The scale set calls of the console that answered `machine`.
fn answered_scaleset_calls(console: &FakeConsole, machine: &str) -> usize {
    console
        .github_calls()
        .iter()
        .filter(|call| call.machine == machine && call.route.starts_with("scaleset/") && call.status == 200)
        .count()
}

/// A host that still holds the key: once a scale set call of the console it made was answered, the key file is
/// taken out and the Runner starts again, through the console; before, the report says why the key is there.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_holds_the_key_takes_it_out_once_the_consoles_scale_set_calls_answered_it() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    let held = holding(&rig, None, http());
    assert_eq!(held.service.key_kept().as_deref(), Some(KEY_NOT_ASKED));
    held.service.report().await;
    let status = last_status(&rig.console);
    assert_eq!(status["appKeyKept"], json!(KEY_NOT_ASKED));
    assert_eq!(status["appKeyFile"], json!(held.file.display().to_string()));
    assert_eq!(
        held.taken.load(Ordering::SeqCst),
        0,
        "not before the console answered"
    );

    held.service.discover().await;
    assert!(
        answered_scaleset_calls(&rig.console, MACHINE) >= 1,
        "{:?}",
        rig.console.github_calls()
    );
    assert_eq!(held.taken.load(Ordering::SeqCst), 1);
    assert!(!held.file.exists(), "the key file is gone");
    assert!(
        held.service.restart_requested(),
        "the Runner starts again through the console"
    );
    assert_eq!(held.service.key_kept(), None);
    held.service.report().await;
    let status = last_status(&rig.console);
    assert!(status.get("appKeyKept").is_none(), "{status}");
    assert!(status.get("appKeyFile").is_none(), "{status}");
}

/// A host that still holds the key, and a console whose scale set calls do not answer it (one from before them, one
/// that answers what is not the contract's, one that fails, one that never answers, one where the owner has not
/// turned GitHub through the console on): the key
/// stays and serves the host's scale sets and jobs, and the report says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_whose_console_does_not_answer_its_scale_set_calls_keeps_the_key_and_serves_with_it() {
    let failures: [(&str, Option<Reply>, &str); 5] = [
        (
            "older console",
            Some(FakeConsole::no_scaleset_calls()),
            "no such calls yet (404)",
        ),
        // A 200 is not an answer unless it is the contract's.
        (
            "console that answers nonsense",
            Some(Reply::json(&json!({ "scaleSets": "none" }))),
            "not the console's protocol",
        ),
        (
            "failing console",
            Some(Reply::status_json(500, &json!({ "error": "boom" }))),
            "cannot be reached",
        ),
        ("silent console", Some(Reply::Hang), "cannot be reached"),
        (
            "broker off",
            None,
            "GitHub through the console is off for this host",
        ),
    ];
    for (case, answer, why) in failures {
        let mut rig = Rig::new(2).await;
        rig.stop_pump().await;
        match answer {
            Some(answer) => rig.console.scaleset_answer(Some(answer)),
            None => assert!(rig.console.set_broker(MACHINE, false)),
        }
        let held = holding(&rig, None, Http::new(Duration::from_millis(300), fast()));
        rig.service = Arc::new(held.service);
        rig.pump();
        rig.service.discover().await;
        let kept = rig.service.key_kept().unwrap_or_default();
        assert!(
            kept.starts_with("the console's scale set calls did not answer: ") && kept.contains(why),
            "{case}: {kept}"
        );
        assert_eq!(held.taken.load(Ordering::SeqCst), 0, "{case}");
        assert!(held.file.exists(), "{case}: the key stays");
        assert!(!rig.service.restart_requested(), "{case}");
        assert_eq!(answered_scaleset_calls(&rig.console, MACHINE), 0, "{case}");
        // The key serves: the scale set and its session are made with it, and a job runs.
        rig.settles("the scale set's session", || {
            rig.github.scale_sets().iter().any(|s| s.has_session)
        })
        .await;
        assert!(
            !admin_requests_from_machines(&rig.github).is_empty(),
            "{case}: the host's own admin token"
        );
        let runner = rig.job_running().await;
        rig.finish(&runner, "succeeded");
        rig.settles("the job's end on the console", || {
            rig.events().iter().any(|(_, end)| !end.is_null())
        })
        .await;
        rig.settles("a report that says why", || {
            rig.console.reports().last().is_some_and(|report| {
                report["status"]["appKeyKept"] == json!(kept)
                    && report["status"]["appKeyFile"] == json!(held.file.display().to_string())
            })
        })
        .await;
        rig.stop_pump().await;
    }
}

/// The console answered, and the key could not be taken out: it stays and serves, and the report says why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_that_cannot_be_taken_out_stays_and_the_report_says_why() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    let held = holding(&rig, Some("the settings file is read-only"), http());
    held.service.discover().await;
    assert_eq!(held.taken.load(Ordering::SeqCst), 1);
    assert!(held.file.exists());
    assert!(!held.service.restart_requested());
    let kept = held.service.key_kept().unwrap_or_default();
    assert_eq!(
        kept,
        "the console's scale set calls answer, and the key could not be taken out: the settings file is read-only"
    );
    held.service.report().await;
    assert_eq!(last_status(&rig.console)["appKeyKept"], json!(kept));
    // Asked again at the next look, and taken out once it can be.
    held.service.discover().await;
    assert_eq!(held.taken.load(Ordering::SeqCst), 2);
}

/// A host that serves two repositories and holds the key, and a console whose scale set calls refuse it the first
/// repository asked about: the next one is asked, and once it answered, the key is taken out. A console from before the
/// scale set calls is asked about one repository: it would answer the same about the next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_key_is_taken_out_once_the_console_answered_about_any_repository_the_host_serves() {
    const OTHER: &str = "org/other";
    let refused = Reply::status_json(
        403,
        &json!({ "error": "The repository is not this machine's", "code": "not_yours" }),
    );
    for (case, first, asked_after, taken) in [
        ("refused", refused, vec![403, 200], 1),
        ("older console", FakeConsole::no_scaleset_calls(), vec![404], 0),
    ] {
        let mut rig = Rig::new(2).await;
        rig.stop_pump().await;
        rig.github.add_repo(OTHER, true);
        rig.github.set_workflow(OTHER, "ci.yml", WORKFLOW);
        // Count repository choices, not transport retries after a slow reply on a loaded host.
        let held = holding(&rig, None, http().without_retries());
        rig.console.answer_next(first);
        held.service.discover().await;
        let asked: Vec<(String, u16)> = rig
            .console
            .github_calls()
            .into_iter()
            .filter(|call| call.machine == MACHINE && call.route == "scaleset/list")
            .map(|call| (call.body["repo"].as_str().unwrap_or("").to_string(), call.status))
            .collect();
        assert_eq!(
            asked.iter().map(|(_, status)| *status).collect::<Vec<_>>(),
            asked_after,
            "{case}: {asked:?}"
        );
        if let [one, two] = asked.as_slice() {
            assert_ne!(one.0, two.0, "{case}: another repository");
        }
        assert_eq!(held.taken.load(Ordering::SeqCst), taken, "{case}");
        assert_eq!(held.service.restart_requested(), taken == 1, "{case}");
        assert_eq!(held.service.key_kept().is_none(), taken == 1, "{case}");
    }
}

/// A host that holds no key it signs with, and whose settings still name the key's folder: its report says why from
/// the start.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_says_why_the_settings_still_name_a_key_the_host_does_not_hold() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    const SAID: &str = "no key file is at /app/app.pem; the settings still name its folder (`app_dir`)";
    let service = service_with(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            None,
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
        |config| config.app_key_said = Some(SAID.into()),
    );
    assert_eq!(service.key_kept().as_deref(), Some(SAID));
    service.report().await;
    assert_eq!(last_status(&rig.console)["appKeyKept"], json!(SAID));
    // A key the host holds says why it is kept instead.
    rig.service.report().await;
    assert!(last_status(&rig.console).get("appKeyKept").is_none());
}

fn changed(id: &str) -> SettingsLook {
    SettingsLook::Changed { id: id.into() }
}

/// New settings: no new job while a machine stands, the page says why, and once it ended the Runner ends to start
/// again on them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_settings_wait_for_the_machine_that_stands_then_the_runner_starts_again() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.settings.says(changed("v2"));
    until("no new job while the machine stands", || {
        last_status(&rig.console)["reason"] == json!("applying new settings: waiting for 1 machine to end")
    })
    .await;
    assert_eq!(last_status(&rig.console)["open"], json!(false));
    rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    rig.github.github_looks();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(rig.standing(), [runner.as_str()], "nothing new starts");
    assert!(!rig.service.restart_requested());

    rig.finish(&runner, "succeeded");
    until("the Runner is to end", || rig.service.restart_requested()).await;
    assert!(rig.standing().is_empty());
}

/// Settings no Runner could start on change nothing: jobs go on, the Runner goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_no_runner_could_start_on_change_nothing() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.settings.says(SettingsLook::Unusable {
        why: "image 2026.10.20 is not installed".into(),
    });
    let looked = rig.settings.looks();
    until("looked at again", || rig.settings.looks() > looked + 3).await;
    rig.job_running().await;
    rig.job_running().await;
    assert_eq!(rig.standing().len(), 2, "jobs start as before");
    assert_eq!(last_status(&rig.console)["open"], json!(true));
    assert!(!rig.service.restart_requested());
    // The console's page says so until the file changes.
    until("the warning at the console", || {
        last_status(&rig.console)["settingsError"]
            == json!("the settings file changed and is not used: image 2026.10.20 is not installed")
    })
    .await;
    assert!(last_status(&rig.console)["settingsErrorAt"].is_string());
    rig.settings.says(SettingsLook::Same);
    until("the warning gone", || {
        last_status(&rig.console).get("settingsError").is_none()
    })
    .await;
}

/// A wait that runs out gives up on that version of the file and takes jobs again; it is not waited for again, and
/// a newer version is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_settings_whose_wait_runs_out_take_jobs_again_until_the_file_changes_again() {
    let rig = Rig::limited(2, Duration::from_secs(4)).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.settings.says(changed("v2"));
    until("the hold", || last_status(&rig.console)["open"] == json!(false)).await;
    // The test's limit is 4 seconds.
    until("the hold lifted", || {
        last_status(&rig.console)["open"] == json!(true)
    })
    .await;
    assert!(!rig.service.restart_requested());
    rig.job_running().await;
    assert_eq!(rig.standing().len(), 2, "jobs start again beside {runner}");
    let looked = rig.settings.looks();
    until("looked at again", || rig.settings.looks() > looked + 3).await;
    assert_eq!(
        last_status(&rig.console)["open"],
        json!(true),
        "not waited for again"
    );
    assert_eq!(
        last_status(&rig.console)["settingsError"],
        json!("new settings were not taken up: still waiting for 1 machine to end after 4 seconds")
    );

    rig.settings.says(changed("v3"));
    until("a newer version is waited for", || {
        last_status(&rig.console)["reason"] == json!("applying new settings: waiting for 2 machines to end")
    })
    .await;
}

/// A file put back as it was while the Runner waited: the hold is lifted and the Runner goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_put_back_during_the_wait_lift_the_hold() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.settings.says(changed("v2"));
    until("the hold", || last_status(&rig.console)["open"] == json!(false)).await;
    // The console's restart would start the next Runner on the new settings beside the machine: refused.
    let restart = rig.console.queue_command("restart", None);
    until("the restart's result", || {
        !results_of(&rig.console, &restart).is_empty()
    })
    .await;
    assert_eq!(results_of(&rig.console, &restart)[0]["ok"], json!(false));
    assert!(!rig.service.restart_requested());
    rig.settings.says(SettingsLook::Same);
    rig.finish(&runner, "succeeded");
    until("the hold lifted", || {
        last_status(&rig.console)["open"] == json!(true)
    })
    .await;
    assert!(!rig.service.restart_requested());
    rig.job_running().await;
}

/// While new settings wait an update is refused, and while an update is under way new settings wait for it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn new_settings_and_an_update_never_wait_at_once() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.settings.says(changed("v2"));
    until("the hold", || last_status(&rig.console)["open"] == json!(false)).await;
    let update = rig.console.queue_command("update", None);
    until("the update's result", || {
        !results_of(&rig.console, &update).is_empty()
    })
    .await;
    assert_eq!(results_of(&rig.console, &update)[0]["ok"], json!(false));
    assert_eq!(rig.updates.built(), 0);
    rig.settings.says(SettingsLook::Same);
    rig.finish(&runner, "succeeded");
    until("the hold lifted", || {
        last_status(&rig.console)["open"] == json!(true)
    })
    .await;

    rig.updates.build_takes(Duration::from_millis(1500));
    rig.updates.build_gives(Ok(RUNNING));
    let update = rig.console.queue_command("update", None);
    until("building", || {
        last_status(&rig.console)["reason"] == json!("updating: building")
    })
    .await;
    rig.settings.says(changed("v3"));
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        last_status(&rig.console)["reason"],
        json!("updating: building"),
        "the update's, not the settings'"
    );
    assert!(!rig.service.restart_requested());
    // The update finds nothing newer; then the settings are taken up.
    until("then the settings are taken up", || {
        rig.service.restart_requested()
    })
    .await;
    assert_eq!(rig.updates.built(), 1);
    assert_eq!(rig.updates.installed(), []);
    // Its result: at the console, or kept for the next Runner to say.
    let kept: Vec<Value> = serde_json::from_str(
        &std::fs::read_to_string(rig.folder.path().join("results.json")).unwrap_or_default(),
    )
    .unwrap_or_default();
    let said: Vec<Value> = results_of(&rig.console, &update)
        .into_iter()
        .chain(kept.into_iter().filter(|result| result["id"] == json!(update)))
        .collect();
    assert!(!said.is_empty());
    for result in &said {
        assert_eq!(result["ok"], json!(true));
        assert_eq!(
            result["message"],
            json!(format!("{RUNNING} runs already: there is nothing newer"))
        );
    }
}

/// An update's limit runs from the console's command, the build included: a build that takes most of it leaves the
/// wait for the machines what is left.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_updates_limit_counts_its_build() {
    let rig = Rig::limited(2, Duration::from_secs(4)).await;
    rig.service.discover().await;
    rig.job_running().await;
    rig.updates.build_takes(Duration::from_millis(3000));
    rig.updates.build_gives(Ok(NEWER));
    let began = std::time::Instant::now();
    let update = rig.console.queue_command("update", None);
    until("the result", || !results_of(&rig.console, &update).is_empty()).await;
    // The test's limit is 4 seconds: with the build's 3 left out, the wait alone would take 4 more.
    assert!(
        began.elapsed() < Duration::from_millis(6000),
        "{:?}",
        began.elapsed()
    );
    assert_eq!(results_of(&rig.console, &update)[0]["ok"], json!(false));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_workstation_reports_the_memory_for_jobs_of_its_person_away_or_at_it() {
    let mut settings = settings_for(2);
    settings.mode = Mode::Workstation;
    settings.idle_after = Millis::secs(120);
    settings.away.cap_bytes = 10 * GIB;
    settings.in_use.cap_bytes = 6 * GIB;
    let mut rig = Rig::with_settings(settings).await;
    rig.stop_pump().await;
    rig.machines.with_host(FakeHost::touch);
    assert_eq!(
        rig.report()["status"]["memoryForJobsBytes"],
        json!(6u64 << 30),
        "the person is there"
    );
    pass(&rig.machines, 120);
    let away = rig.report();
    assert_eq!(
        away["status"]["memoryForJobsBytes"],
        json!(10u64 << 30),
        "the person is away"
    );
    assert_eq!(
        away["status"]["maxJobs"],
        json!(2),
        "kept for older consoles: 10 GB of cf-4g"
    );
    rig.machines.with_host(FakeHost::touch);
    assert_eq!(
        rig.report()["status"]["memoryForJobsBytes"],
        json!(6u64 << 30),
        "back at it"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_headless_host_reports_its_one_cap_as_the_memory_for_jobs() {
    let settings = Settings::for_headless(cf_daemon::testing::TEST_MAC, 8);
    let cap = settings.away.cap_bytes;
    assert!(cap > 0 && cap < 64 * GIB, "{cap}");
    let mut rig = Rig::with_settings(settings).await;
    rig.stop_pump().await;
    assert_eq!(rig.report()["status"]["memoryForJobsBytes"], json!(cap));
    rig.machines.with_host(FakeHost::touch);
    assert_eq!(
        rig.report()["status"]["memoryForJobsBytes"],
        json!(cap),
        "nobody sits at a headless host: a touch changes nothing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_actions_runner_reports_its_machines_size_and_what_the_budget_counts_it_with() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    until("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let running = rig.job_running().await;
    rig.queue().await;
    until("a second machine", || rig.standing().len() == 2).await;
    let waits = rig
        .standing()
        .into_iter()
        .find(|r| *r != running)
        .expect("the second");
    until("both machines in a report", || {
        rig.console.reports().last().is_some_and(|report| {
            report["status"]["runners"].as_array().is_some_and(|runners| {
                runners.len() == 2
                    && runners
                        .iter()
                        .any(|r| r["name"] == json!(running) && r["job"].is_object())
            })
        })
    })
    .await;
    let report = rig.console.reports().last().cloned().expect("report");
    assert_eq!(
        report["status"]["memoryForJobsBytes"],
        json!(4u64 << 30),
        "room for two cf-2g"
    );
    let runners = report["status"]["runners"].as_array().expect("runners");
    let of = |name: &str| runners.iter().find(|r| r["name"] == json!(name)).expect("runner");
    assert_eq!(of(&running)["size"], json!("cf-2g"));
    assert_eq!(
        of(&waits)["size"],
        json!("cf-2g"),
        "also while it waits for its job"
    );
    assert!(of(&waits).get("job").is_none());
    // Each machine counts with its size, and together they are all the budget holds: the full cap.
    assert_eq!(of(&running)["countedBytes"], json!(Size::G2.vm_bytes()));
    assert_eq!(of(&waits)["countedBytes"], json!(Size::G2.vm_bytes()));
    let counted: u64 = runners
        .iter()
        .map(|r| r["countedBytes"].as_u64().expect("counted"))
        .sum();
    let budget = rig.machines.snapshot().budget;
    assert_eq!(
        budget.slots.len(),
        2,
        "the budget holds the two machines and nothing else"
    );
    assert_eq!(counted, budget.committed_bytes);
    assert_eq!(json!(counted), report["status"]["memoryForJobsBytes"]);
}

/// The console's `settings` command, as the console sends it: written into the settings file, which the Runner then
/// takes up by starting again once no machine stands.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_command_is_written_to_the_file_and_the_runner_starts_again_on_it() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    let id = rig.console.queue_command(
        "settings",
        Some(json!({"maxJobs": 2, "idleMinutes": null, "minFreeMemoryPercent": 8.0, "maxJobHours": 1.5})),
    );
    until("the command's result", || {
        !results_of(&rig.console, &id).is_empty()
    })
    .await;
    let result = &results_of(&rig.console, &id)[0];
    assert_eq!(result["ok"], json!(true), "{result}");
    assert_eq!(
        result["message"],
        json!("the new settings are kept; the Runner starts again on them once no machine stands")
    );
    assert_eq!(
        rig.settings.changes(),
        vec![SettingsChange::of([
            ("max_jobs", Some(json!(2))),
            ("idle_minutes", None),
            ("min_free_memory_percent", Some(json!(8))),
            ("deadline_minutes", Some(json!(90))),
        ])]
    );
    // The machine of the running job stands until its job is over; then the Runner starts again.
    until("the hold", || last_status(&rig.console)["open"] == json!(false)).await;
    assert!(!rig.service.restart_requested());
    rig.finish(&runner, "succeeded");
    until("the restart", || rig.service.restart_requested()).await;
}

/// A setting the Runner does not have, a value of the wrong kind, and a value the file refuses: each is said in
/// the command's result, and nothing is written or restarted.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_command_the_runner_cannot_take_says_why_and_changes_nothing() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.settings.refuse_next("max_jobs: between 1 and 32");
    for (args, why) in [
        (
            json!({"jobMemoryGb": 6}),
            "memory per job: each job gets the memory its label names, cf-2g to cf-8g",
        ),
        (json!({"maxJobs": 2.5}), "jobs at once: a whole number"),
        (
            json!({"repos": []}),
            "repositories: an empty list would serve every private repository; send null for the host's own",
        ),
        (json!({}), "the command changes no setting"),
        (json!({"maxJobs": 40}), "max_jobs: between 1 and 32"),
    ] {
        let id = rig.console.queue_command("settings", Some(args.clone()));
        until("the command's result", || {
            !results_of(&rig.console, &id).is_empty()
        })
        .await;
        let result = &results_of(&rig.console, &id)[0];
        assert_eq!(result["ok"], json!(false), "{args}");
        assert_eq!(result["message"], json!(why), "{args}");
    }
    assert_eq!(rig.settings.changes(), vec![]);
    assert!(!rig.service.restart_requested());
    assert_eq!(last_status(&rig.console)["open"], json!(true));
}

/// While an update is under way new settings are refused: it starts the Runner again itself.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_command_waits_for_no_update() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.updates.build_takes(Duration::from_millis(1500));
    rig.updates.build_gives(Ok(RUNNING));
    rig.console.queue_command("update", None);
    until("building", || {
        last_status(&rig.console)["reason"] == json!("updating: building")
    })
    .await;
    let id = rig.console.queue_command("settings", Some(json!({"maxJobs": 1})));
    until("the command's result", || {
        !results_of(&rig.console, &id).is_empty()
    })
    .await;
    assert_eq!(
        results_of(&rig.console, &id)[0]["message"],
        json!("an update is under way; send the settings once it is over")
    );
    assert_eq!(rig.settings.changes(), vec![]);
}

/// The report says which commands the Runner does and the limits the `settings` command changes, as they are.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_says_the_commands_the_runner_does_and_its_limits() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    until("a report", || !rig.console.reports().is_empty()).await;
    let report = rig.console.reports().last().expect("a report").clone();
    assert_eq!(
        report["status"]["commands"],
        json!([
            "pause",
            "resume",
            "restart",
            "stop-runner",
            "update",
            "update-to",
            "settings",
            "log-tail",
            "test-run"
        ])
    );
    assert_eq!(
        report["limits"],
        json!({
            "maxJobs": null,
            // The CPUs of CI's machines, and the vCPUs of each size, which the test Mac books one apiece.
            "ciCpus": 14,
            "vcpus": {"cf-2g": 1, "cf-4g": 1, "cf-6g": 1, "cf-8g": 1},
            // The 5 GiB floor of a 64 GiB dedicated Mac, 7.8125% of its memory, to two places.
            "minFreeMemoryPercent": 7.81,
            "maxJobHours": 6.0,
            // The rig's host labels, kept for none, serving every private repository.
            "labels": ["cf-macos"],
            "onlyLabels": [],
            "repos": [],
        }),
        "a dedicated Mac waits for no person"
    );
}

/// A headless Linux host that is not trusted reports its CPU overcommit, 100 while it has none, so the console offers
/// it there alone; a trusted host, which books its vCPUs 1:1, reports its limits as before, without it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_host_that_may_overcommit_reports_its_cpu_overcommit() {
    let headless = || Settings::for_headless(cf_daemon::testing::TEST_MAC, 8);
    let limited = |percent| {
        headless()
            .limited(&cf_budget::Limits {
                cpu_overcommit_percent: Some(percent),
                ..cf_budget::Limits::default()
            })
            .expect("a headless host takes it")
    };
    for (settings, said) in [
        (headless(), Some(json!(100))),
        (limited(150), Some(json!(150))),
        (headless().one_at_a_time(8), None),
    ] {
        let mut rig = Rig::with_settings(settings).await;
        rig.stop_pump().await;
        let limits = rig.report()["limits"].clone();
        assert_eq!(limits.get("cpuOvercommitPercent").cloned(), said, "{limits}");
        let mut keys: Vec<&str> = limits
            .as_object()
            .expect("limits")
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        let mut before = vec![
            "ciCpus",
            "labels",
            "maxJobHours",
            "maxJobs",
            "minFreeMemoryPercent",
            "onlyLabels",
            "repos",
            "vcpus",
        ];
        if said.is_some() {
            before.push("cpuOvercommitPercent");
            before.sort_unstable();
        }
        assert_eq!(keys, before, "{limits}");
    }
}

/// The console's CPU overcommit reaches the settings file as the other settings do, and the file's refusal is said
/// back with nothing written.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_settings_command_sets_and_clears_the_cpu_overcommit_and_says_the_files_refusal() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let why = "a CPU overcommit of 150% on a host that books vCPUs 1:1 (a Mac, or a trusted host)";
    rig.settings.refuse_next(why);
    for (args, ok, message) in [
        (json!({"cpuOvercommitPercent": 150}), false, why),
        (
            json!({"cpuOvercommitPercent": 150.5}),
            false,
            "CPU overcommit: a whole percent",
        ),
        (
            json!({"cpuOvercommitPercent": null}),
            true,
            "the new settings are kept; the Runner starts again on them once no machine stands",
        ),
    ] {
        assert_eq!(
            settings_command(&rig, args.clone()).await,
            (json!(ok), json!(message)),
            "{args}"
        );
    }
    assert_eq!(
        rig.settings.changes(),
        vec![SettingsChange::of([("cpu_overcommit_percent", None)])]
    );
}

// ---- label sets of queued jobs ----

/// A label the default branch's workflow does not name: only a queued job's set has it.
const PR_LABEL: &str = "pr-only";

/// A public repository the Runner serves on purpose.
const OPEN: &str = "org/open";

/// A job of a pull request that another Actions runner took at once: it is under way, so it counts as seen, and no
/// machine of this Mac ever has it.
fn under_way_elsewhere(rig: &Rig, repo: &str, labels: &[&str]) -> i64 {
    let id = rig
        .github
        .queue_job_at(repo, labels, "build", "refs/pull/7/merge");
    rig.github.take_job(id);
    id
}

/// Waits until the Runner serves a scale set with this label and GitHub has made it: its listener makes it.
async fn serving(rig: &Rig, label: &str) {
    until(&format!("a scale set with {label}"), || {
        served_with(rig, label) == (true, true)
    })
    .await;
}

/// Whether the Runner serves a scale set with this label, and GitHub has it.
fn served_with(rig: &Rig, label: &str) -> (bool, bool) {
    let label = label.to_string();
    (
        rig.service.sets().iter().any(|s| s.labels.contains(&label)),
        rig.github.scale_sets().iter().any(|s| s.labels.contains(&label)),
    )
}

// added: a pull request that adds a job of new labels gets a scale set of them, and its job a machine, though the
// default branch's workflows name no such set; main's own set stays as it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_job_of_labels_no_workflow_on_main_names_gets_a_scale_set_and_runs() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 1, "main's set");
    rig.github.queue_job_at(
        REPO,
        &["self-hosted", "CF-2g", PR_LABEL],
        "build",
        "refs/pull/7/merge",
    );
    rig.service.look_at_queue().await;
    serving(&rig, PR_LABEL).await;
    let set = rig
        .service
        .sets()
        .into_iter()
        .find(|s| s.labels.contains(&PR_LABEL.to_string()))
        .expect("the queued job's set");
    assert_eq!(
        set.labels,
        ["cf-2g", PR_LABEL, "self-hosted"],
        "as a workflow's set is: lowercased, sorted"
    );
    assert_eq!(set.size, Size::G2);
    assert_eq!(rig.service.sets().len(), 2, "main's set and the job's");
    assert_eq!(rig.service.discovery_error(), None);
    // GitHub hands the job to the new set once its polls offered room, as it looks at its queue.
    rig.settles("a machine for the queued job", || {
        rig.github.github_looks();
        rig.standing().len() == 1
    })
    .await;

    // A run under way whose next job waits: its set is served too, and a discover keeps both.
    let ids = rig.github.queue_run(
        REPO,
        &[
            (&["ubuntu-latest"], "lint"),
            (&["self-hosted", "cf-2g", "after-lint"], "test"),
        ],
        "refs/pull/8/merge",
    );
    rig.github.take_job(ids[0]);
    rig.github.take_job(ids[1]);
    rig.service.discover().await;
    serving(&rig, "after-lint").await;
    serving(&rig, PR_LABEL).await;
    assert_eq!(rig.service.sets().len(), 3);
}

// added: a set only queued jobs asked for is served 30 minutes after a job of it was last seen queued or running,
// then closed and deleted as any set nothing asks for. 29 minutes keep it, 31 do not.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_jobs_set_is_kept_30_minutes_after_its_jobs_were_last_seen() {
    let rig = Rig::new(2).await;
    let job = under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", PR_LABEL]);
    rig.service.discover().await;
    serving(&rig, PR_LABEL).await;
    // Running for 20 minutes counts as seen all along.
    rig.later(Duration::from_secs(20 * 60));
    rig.service.look_at_queue().await;
    rig.github.end_job(job, "success");
    rig.later(Duration::from_secs(29 * 60));
    rig.service.look_at_queue().await;
    rig.service.discover().await;
    serving(&rig, PR_LABEL).await;
    rig.later(Duration::from_secs(2 * 60));
    rig.service.look_at_queue().await;
    assert_eq!(
        served_with(&rig, PR_LABEL),
        (false, false),
        "31 minutes after: closed and deleted"
    );
    assert_eq!(rig.service.sets().len(), 1, "main's set stays");
    assert_eq!(rig.service.discovery_error(), None);

    // Seen again, it is served again.
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", PR_LABEL]);
    rig.service.look_at_queue().await;
    serving(&rig, PR_LABEL).await;
}

// added: a set main's workflows stop naming while its jobs still queue is not dropped from under them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_main_stops_naming_stays_while_its_jobs_wait() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    until("main's set at GitHub", || rig.github.scale_sets().len() == 1).await;
    let job = under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g"]);
    rig.github.set_workflow(
        REPO,
        "ci.yml",
        "on: push\njobs:\n  build:\n    runs-on: [self-hosted, cf-2g, renamed]\n    steps: []\n",
    );
    let before: Vec<String> = rig.github.scale_sets().iter().map(|s| s.name.clone()).collect();
    rig.service.discover().await;
    let now: Vec<String> = rig.github.scale_sets().iter().map(|s| s.name.clone()).collect();
    assert!(now.contains(&before[0]), "the old set stays: {now:?}");
    serving(&rig, "renamed").await;
    rig.later(Duration::from_secs(31 * 60));
    rig.service.discover().await;
    assert!(
        rig.github.scale_sets().iter().any(|s| s.name == before[0]),
        "its job still runs"
    );
    rig.github.end_job(job, "success");
    rig.later(Duration::from_secs(31 * 60));
    rig.service.discover().await;
    let now: Vec<String> = rig.github.scale_sets().iter().map(|s| s.name.clone()).collect();
    assert!(
        !now.contains(&before[0]),
        "gone once nothing asked for it for 30 minutes: {now:?}"
    );
}

// added: at most 8 label sets of queued jobs a repository; the newest are served, the rest are said. Main's sets do
// not count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_gets_at_most_8_sets_of_queued_jobs_the_newest_and_the_rest_are_said() {
    let rig = Rig::new(2).await;
    let labels: Vec<String> = (1..=9).map(|n| format!("pr-{n}")).collect();
    for label in &labels[..8] {
        under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", label]);
    }
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g"]);
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 9, "8 of queued jobs and main's");
    assert_eq!(rig.service.discovery_error(), None);

    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", &labels[8]]);
    rig.service.look_at_queue().await;
    assert_eq!(rig.service.sets().len(), 9);
    assert_eq!(served_with(&rig, "pr-1"), (false, false), "the oldest goes");
    for label in &labels[1..] {
        serving(&rig, label).await;
    }
    let error = rig.service.discovery_error().expect("said");
    assert!(error.contains(REPO) && error.contains("at most 8"), "{error}");
}

// added: a set the bound pushes out while GitHub is making it goes at GitHub in the same look: its listener ends
// before the sets are listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_pushed_out_while_github_makes_it_is_deleted_in_the_same_look() {
    let rig = Rig::new(2).await;
    // GitHub is slow to make scale sets: the look that pushes the oldest out comes while it is made.
    rig.github.delay(
        "POST /svc/_apis/runtime/runnerscalesets",
        Duration::from_secs(1),
        9,
    );
    let labels: Vec<String> = (1..=9).map(|n| format!("pr-{n}")).collect();
    for label in &labels[..8] {
        under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", label]);
    }
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g"]);
    rig.service.discover().await;

    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", &labels[8]]);
    rig.service.look_at_queue().await;
    assert_eq!(rig.service.sets().len(), 9);
    assert_eq!(
        served_with(&rig, "pr-1"),
        (false, false),
        "the oldest goes, at GitHub too"
    );
    for label in &labels[1..] {
        serving(&rig, label).await;
    }
}

// added: a set the bound pushes out goes though GitHub has not made it yet: its listener is still trying, and the
// set must not stay served beside the newest.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_set_pushed_out_before_github_made_it_is_not_served() {
    let rig = Rig::new(2).await;
    // No scale set is made at GitHub until it recovers: every listener is still trying.
    rig.github.fail_until_recovered(
        "POST /svc/_apis/runtime/runnerscalesets",
        Reply::text(503, "unavailable"),
    );
    let labels: Vec<String> = (1..=9).map(|n| format!("pr-{n}")).collect();
    for label in &labels[..8] {
        under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", label]);
    }
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g"]);
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 9, "8 of queued jobs and main's");

    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", &labels[8]]);
    rig.service.look_at_queue().await;
    assert_eq!(
        rig.service.sets().len(),
        9,
        "the oldest goes though GitHub never had it"
    );
    assert!(!served_with(&rig, "pr-1").0, "pr-1 is no longer served");
    rig.github.recover("POST /svc/_apis/runtime/runnerscalesets");
    for label in &labels[1..] {
        serving(&rig, label).await;
    }
    assert_eq!(
        served_with(&rig, "pr-1"),
        (false, false),
        "and GitHub does not get it later"
    );
}

// added: at most 32 label sets of queued jobs on the host, whatever repositories ask.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_host_serves_at_most_32_sets_of_queued_jobs() {
    let rig = Rig::new(2).await;
    let repos = ["org/a", "org/b", "org/c", "org/d", "org/e"];
    for repo in repos {
        rig.github.add_repo(repo, true);
    }
    for (r, repo) in repos.iter().take(4).enumerate() {
        for n in 0..8 {
            under_way_elsewhere(&rig, repo, &["self-hosted", "cf-2g", &format!("set-{r}-{n}")]);
        }
    }
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 33, "32 of queued jobs and main's");
    assert_eq!(rig.service.discovery_error(), None);
    under_way_elsewhere(&rig, "org/e", &["self-hosted", "cf-2g", "set-4-0"]);
    rig.service.look_at_queue().await;
    assert_eq!(rig.service.sets().len(), 33);
    serving(&rig, "set-4-0").await;
    assert_eq!(served_with(&rig, "set-0-0"), (false, false), "the oldest goes");
    let error = rig.service.discovery_error().expect("said");
    assert!(error.contains("at most 32"), "{error}");
}

// added: on a public repository served on purpose, a pull request from a fork is a stranger's code: its new labels
// get no set, while those of a pull request from a branch of the repository do. On a private repository, a fork's
// pull request is code of someone who may read the repository, and its set is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forks_pull_request_gets_no_set_on_a_public_repository() {
    let rig = Rig::new(2).await;
    rig.github.add_repo(OPEN, false);
    let stranger = under_way_elsewhere(&rig, OPEN, &["self-hosted", "cf-2g", "fork-only"]);
    rig.github.from_fork(stranger);
    under_way_elsewhere(&rig, OPEN, &["self-hosted", "cf-2g", "branch-only"]);
    let colleague = under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", "private-fork"]);
    rig.github.from_fork(colleague);
    rig.service.discover().await;
    serving(&rig, "branch-only").await;
    serving(&rig, "private-fork").await;
    assert_eq!(served_with(&rig, "fork-only"), (false, false));
    assert_eq!(
        rig.service.discovery_error(),
        None,
        "a stranger's set needs no word"
    );
}

// added: a repository the Runner does not serve (public, not listed) is not asked about its queue at all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_queue_of_a_repository_the_runner_does_not_serve_is_not_read() {
    let rig = Rig::new(2).await;
    rig.github.add_repo("org/public", false);
    under_way_elsewhere(&rig, "org/public", &["self-hosted", "cf-2g", PR_LABEL]);
    rig.service.discover().await;
    rig.service.look_at_queue().await;
    assert_eq!(rig.github.count("org/public/actions"), 0);
    assert_eq!(served_with(&rig, PR_LABEL), (false, false));
    assert!(
        rig.github.count("org/app/actions/runs") > 0,
        "the served one's is"
    );
}

// added: a queued job's labels are served under a workflow's rules: one of ours, no other platform, only host
// labels this host has, nothing odd. A control set that keeps them is served.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn queued_jobs_this_host_must_not_take_get_no_set() {
    let rig = Rig::new(2).await;
    // Queued first: the look at the queue reads the oldest runs.
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", "cf-macos", "fine"]);
    let long = "x".repeat(300);
    let many: Vec<String> = (0..40).map(|n| format!("l{n}")).collect();
    let mut many: Vec<&str> = many.iter().map(String::as_str).collect();
    many.extend(["self-hosted", "cf-2g"]);
    let seventeen: Vec<String> = (0..15).map(|n| format!("m{n}")).collect();
    let mut seventeen: Vec<&str> = seventeen.iter().map(String::as_str).collect();
    seventeen.extend(["self-hosted", "cf-2g"]);
    for labels in [
        &["self-hosted", "cf-2g", "windows"][..],
        &["self-hosted", "cf-2g", "macos-latest"],
        &["ubuntu-latest"],
        &["gpu-box", "big"],
        &["self-hosted", "cf-2g", "cf-linux"],
        &["self-hosted", "cf-2g", "a,b"],
        &["self-hosted", "cf-2g", "😀"],
        &["self-hosted", "cf-2g", "evil\u{202e}gpj"],
        &["self-hosted", "cf-2g", "line\nbreak"],
        &["self-hosted", "cf-2g", &long],
        &many,
        &seventeen,
        &["self-hosted", "cf-2g", "cf-docker"],
    ] {
        under_way_elsewhere(&rig, REPO, labels);
    }
    rig.service.discover().await;
    rig.service.look_at_queue().await;
    let sets: Vec<Vec<String>> = rig.service.sets().into_iter().map(|s| s.labels).collect();
    assert_eq!(sets.len(), 2, "main's and the control's only: {sets:?}");
    serving(&rig, "fine").await;
    // Main's set reaches GitHub on its own listener, not necessarily before the control's.
    until("both sets at GitHub", || rig.github.scale_sets().len() == 2).await;
    assert_eq!(rig.github.scale_sets().len(), 2);
    assert_eq!(
        rig.service.discovery_error(),
        None,
        "a job's odd labels are no problem of the host"
    );
}

// added: without the App's "Actions: read" GitHub refuses the queue: main's sets are served as before and the
// console hears what is missing. A refusal or a failed read drops no set a queued job had.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queue_that_cannot_be_read_serves_mains_sets_keeps_the_others_and_says_why() {
    let rig = Rig::new(2).await;
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", PR_LABEL]);
    rig.service.discover().await;
    serving(&rig, PR_LABEL).await;

    let denied = json!({"message": "Resource not accessible by integration"});
    rig.github
        .fail("/actions/runs", Reply::status_json(403, &denied), 1000);
    rig.later(Duration::from_secs(31 * 60));
    rig.service.discover().await;
    rig.service.look_at_queue().await;
    let error = rig.service.discovery_error().expect("said");
    assert!(error.contains("Actions: read") && error.contains(REPO), "{error}");
    serving(&rig, PR_LABEL).await;
    assert_eq!(rig.service.sets().len(), 2);
    let (_, problems) = rig.service.survey().await;
    assert!(
        problems.iter().any(|p| p.contains("Actions: read")),
        "{problems:?}"
    );

    // GitHub away: the same.
    let rig = Rig::new(2).await;
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", PR_LABEL]);
    rig.service.discover().await;
    rig.github
        .fail("/actions/runs", Reply::text(502, "bad gateway"), 1000);
    rig.later(Duration::from_secs(31 * 60));
    rig.service.look_at_queue().await;
    rig.service.discover().await;
    serving(&rig, PR_LABEL).await;
    assert!(
        rig.service
            .discovery_error()
            .is_some_and(|e| e.contains("queued jobs"))
    );
}

// added: a rate limit GitHub answers with 403 is no missing permission: the console is not told to grant one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limited_queue_is_not_said_to_need_actions_read() {
    let rig = Rig::new(2).await;
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", PR_LABEL]);
    rig.service.discover().await;
    serving(&rig, PR_LABEL).await;

    let limited = json!({"message": "API rate limit exceeded for installation ID 1."});
    rig.github
        .fail("/actions/runs", Reply::status_json(403, &limited), 1000);
    rig.later(Duration::from_secs(31 * 60));
    rig.service.look_at_queue().await;
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains("queued jobs could not be read") && !error.contains("Actions: read"),
        "{error}"
    );
    serving(&rig, PR_LABEL).await;
}

// added: a look at the queue GitHub refused for its rate limit asks again only after the reset, and the next
// discovery comes then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queue_refused_for_the_rate_limit_is_not_asked_again_before_the_reset() {
    let rig = Rig::new(2).await;
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", PR_LABEL]);
    rig.service.discover().await;
    serving(&rig, PR_LABEL).await;
    rig.github
        .fail_until_recovered("/actions/runs", rate_limited(Some(&reset_in(61))));
    let before = rig.github.count("/actions/runs");
    rig.service.look_at_queue().await;
    let asked = rig.github.count("/actions/runs") - before;
    assert!(asked >= 1, "asked");
    let retry = retry_in(&rig).expect("a look at the reset");
    assert!((60..=91).contains(&retry), "{retry}");
    rig.later(Duration::from_secs(u64::try_from(retry - 2).expect("ahead")));
    rig.service.look_at_queue().await;
    let error = rig.service.discovery_error().expect("said");
    assert!(
        error.contains(&format!("{REPO}: its queued jobs: not read until "))
            && error.contains("after GitHub's rate limit resets"),
        "{error}"
    );
    rig.service.discover().await;
    assert_eq!(
        rig.github.count("/actions/runs") - before,
        asked,
        "nothing before the reset"
    );
    serving(&rig, PR_LABEL).await;
    rig.github.recover("/actions/runs");
    // The installation was held back as a whole: the look the reset brings reads it again, its queue too.
    rig.later(Duration::from_secs(3));
    rig.service.discover().await;
    assert!(
        rig.github.count("/actions/runs") - before > asked,
        "asked after it"
    );
    assert_eq!(rig.service.next_retry(), None);
    serving(&rig, PR_LABEL).await;
}

// added: an App without "Actions: read" from the start still serves main's sets.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_actions_read_from_the_start_mains_sets_are_served() {
    let rig = Rig::new(2).await;
    let denied = json!({"message": "Resource not accessible by integration"});
    rig.github
        .fail("/actions/runs", Reply::status_json(403, &denied), 1000);
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", PR_LABEL]);
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 1);
    assert_eq!(served_with(&rig, PR_LABEL), (false, false));
    let error = rig.service.discovery_error().expect("said");
    assert!(error.contains("Actions: read"), "{error}");
    rig.queue().await;
    until("main's job runs", || rig.standing().len() == 1).await;
}

// added: a queue that did not change costs 304s and no read of a run's jobs, and still counts as seeing them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_unchanged_queue_is_answered_304_and_its_sets_stay() {
    let rig = Rig::new(2).await;
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", PR_LABEL]);
    rig.service.discover().await;
    let (before, jobs) = (rig.github.not_modified(), rig.github.count("/jobs"));
    for _ in 0..2 {
        rig.later(Duration::from_secs(29 * 60));
        rig.service.look_at_queue().await;
    }
    assert_eq!(rig.github.not_modified(), before + 4, "both listings, twice");
    assert_eq!(
        rig.github.count("/jobs"),
        jobs,
        "the run did not change: its jobs are not asked for"
    );
    serving(&rig, PR_LABEL).await;
}

// added: a look at GitHub that hangs (here the queue's) holds up neither the console's news nor a stop.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_look_at_github_holds_up_neither_the_news_nor_a_stop() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    rig.github.fail(
        "/actions/runs",
        Reply::After(
            Duration::from_secs(60),
            Box::new(Reply::status_json(200, &json!({}))),
        ),
        1000,
    );
    let (stop, stopped) = cf_scaleset::shutdown();
    let service = rig.service.clone();
    let running = tokio::spawn(async move { service.run(stopped).await });
    until("the look at the queue began", || {
        rig.github.count("/actions/runs") > 0
    })
    .await;
    let pushed = std::time::Instant::now();
    assert!(rig.outbox.push(started("mac-a-j1")));
    until("the start on the console's page while the look hangs", || {
        rig.console.job_event_ids() == ["mac-a-j1/started"]
    })
    .await;
    // The look is given up after about 15 s: a start that waited for it comes later than this.
    assert!(
        pushed.elapsed() < Duration::from_secs(12),
        "{:?}",
        pushed.elapsed()
    );
    let asked = std::time::Instant::now();
    stop.trigger();
    tokio::time::timeout(Duration::from_secs(15), running)
        .await
        .expect("the Runner ended")
        .expect("no panic");
    assert!(asked.elapsed() < Duration::from_secs(12), "{:?}", asked.elapsed());
}

// added: a queued job's set of a size the host's settings stop running goes at the next look at the queue, as main's
// would at the next discovery; main's set of a size it still runs stays.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queued_jobs_set_of_a_size_the_settings_stop_goes() {
    let rig = Rig::new(2).await;
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-4g", PR_LABEL]);
    rig.service.discover().await;
    serving(&rig, PR_LABEL).await;
    rig.machines.set_settings(settings_for(1)).expect("settings");
    rig.service.look_at_queue().await;
    assert_eq!(served_with(&rig, PR_LABEL), (false, false));
    assert_eq!(rig.service.sets().len(), 1, "main's cf-2g set stays");
}

/// A job GitHub holds back from a Mac with room: queued while the Mac had no room, then room came back and GitHub
/// did not look at its queue again. Says its ID.
async fn held_job(rig: &Rig) -> i64 {
    held_jobs(rig, &[&["self-hosted", "cf-2g"]]).await[0]
}

/// Jobs of these labels GitHub holds back from a Mac with room, as [`held_job`]. Says their IDs.
async fn held_jobs(rig: &Rig, labels: &[&[&str]]) -> Vec<i64> {
    rig.service.discover().await;
    rig.settles("the scale set's session", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    hold(rig, labels).await
}

/// Jobs of these labels queued while the Mac had no room, then room came back and GitHub did not look at its queue
/// again. Says their IDs.
async fn hold(rig: &Rig, labels: &[&[&str]]) -> Vec<i64> {
    let short = rig.parts.settings.away.floor_bytes + (1 << 30);
    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = short));
    rig.settles("no room offered", || !rig.github.offers_room(REPO))
        .await;
    let jobs: Vec<i64> = labels
        .iter()
        .map(|labels| rig.github.queue_job(REPO, labels, "build"))
        .collect();
    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = 64 << 30));
    room_again(rig, labels).await;
    for &job in &jobs {
        assert_eq!(
            rig.github.job_state(job),
            Some(JobState::Available),
            "GitHub holds it"
        );
    }
    jobs
}

/// Waits until the Mac offers GitHub room again, and the scale sets of these labels count it from now: another scale
/// set's polls can offer it first, and a clock moved on before their listener stamps the room starts their two
/// minutes after the move. A job may wait with labels no scale set is served for; when none of these labels has a
/// scale set, the wait gives up.
async fn room_again(rig: &Rig, labels: &[&[&str]]) {
    rig.settles("room offered again, on the jobs' own scale sets too", || {
        let sets = rig.service.sets();
        let mut own = sets
            .iter()
            .filter(|set| set.repo == REPO && labels.iter().any(|labels| same_labels(&set.labels, labels)))
            .peekable();
        rig.github.offers_room(REPO) && own.peek().is_some() && own.all(|set| set.room_since.is_some())
    })
    .await;
}

/// Whether a scale set's labels are these, in any order.
fn same_labels(set: &[String], labels: &[&str]) -> bool {
    set.len() == labels.len() && labels.iter().all(|label| set.iter().any(|l| l == label))
}

/// The labels of the test's scale set, as GitHub registers them.
fn set_labels() -> Vec<String> {
    vec!["cf-2g".to_string(), "self-hosted".to_string()]
}

/// The Actions runners of their own: registered at GitHub outside any scale set, by name.
fn own_runners(rig: &Rig) -> Vec<String> {
    rig.github
        .plain_runners()
        .into_iter()
        .map(|(name, repo, labels)| {
            assert_eq!((repo.as_str(), labels), (REPO, set_labels()), "{name}");
            name
        })
        .collect()
}

/// The one Actions runner of its own, once its machine is up and waits for a job.
async fn the_own_runner(rig: &Rig) -> String {
    let own = own_runners(rig);
    assert_eq!(own.len(), 1, "one Actions runner of its own: {own:?}");
    let own = own[0].clone();
    rig.settles("its machine up and waiting for a job", || {
        rig.machines
            .snapshot()
            .machines
            .iter()
            .any(|machine| machine.runner == own && machine.state == "idle")
    })
    .await;
    own
}

// added: a job GitHub holds while the Mac has room is not left to wait for GitHub's own look. After two minutes of
// waiting and of room, the Mac starts an Actions runner of its own with the job's labels, says so once, and the
// console hears of the held job; its arrival makes GitHub look, the scale set gets the job within three minutes of
// its queueing, and the Actions runner of its own, which ran nothing, is removed with GitHub's 204.
#[tokio::test]
async fn a_job_github_holds_from_a_mac_with_room_runs_within_three_minutes() {
    let log = support::Log::start();
    let rig = Rig::new(2).await;
    let job = held_job(&rig).await;
    // 100 s: GitHub may still look by itself.
    rig.later(Duration::from_secs(100));
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig), Vec::<String>::new());
    assert_eq!(rig.report()["status"].get("heldJobs"), None);

    rig.later(Duration::from_secs(30));
    rig.service.look_at_queue().await;
    let own = the_own_runner(&rig).await;
    let said = log.lines("an Actions runner of its own takes it");
    assert_eq!(said.len(), 1, "{said:?}");
    for words in [
        format!("runner={own}"),
        format!("repo={REPO}"),
        "labels=cf-2g,self-hosted".to_string(),
        format!("job={job}"),
        "jobs=1".to_string(),
    ] {
        assert!(said[0].contains(&words), "{words} in {}", said[0]);
    }
    let status = rig.report()["status"].clone();
    let held = status["heldJobs"].as_array().expect("heldJobs").clone();
    assert_eq!(held.len(), 1, "{held:?}");
    assert_eq!(held[0]["repo"], json!(REPO));
    assert_eq!(held[0]["labels"], json!(set_labels()));
    assert_eq!(held[0]["jobs"], json!(1));
    let waited = held[0]["oldestWaitSeconds"].as_u64().expect("seconds");
    assert!((130..160).contains(&waited), "{waited}");
    rig.settles("the console took a report with it", || {
        rig.console
            .reports()
            .last()
            .is_some_and(|r| r["status"]["heldJobs"][0]["jobs"] == json!(1))
    })
    .await;

    // It comes online, GitHub looks, and the scale set's Actions runner takes the job.
    rig.github.runner_online(&own);
    rig.github.start_job(&own);
    rig.settles("a machine for the job", || rig.standing().len() == 2)
        .await;
    let runner = rig
        .standing()
        .into_iter()
        .find(|r| *r != own)
        .expect("the scale set's");
    rig.github.start_job(&runner);
    assert_eq!(rig.github.job_state(job), Some(JobState::Running(runner.clone())));

    rig.later(Duration::from_secs(60));
    rig.service.look_at_queue().await;
    rig.settles("the Actions runner of its own removed with a 204", || {
        rig.github.removed_at_request().contains(&own)
    })
    .await;
    rig.settles("its machine gone", || !rig.standing().contains(&own))
        .await;
    assert_eq!(rig.standing(), std::slice::from_ref(&runner));
    assert_eq!(rig.report()["status"].get("heldJobs"), None, "nothing held now");
    rig.finish(&runner, "succeeded");
    rig.settles("the job heard", || heard(&rig, &runner) == (true, true))
        .await;
    assert_eq!(
        heard(&rig, &own),
        (false, false),
        "the Actions runner of its own ran nothing"
    );
    assert_eq!(log.lines("an Actions runner of its own takes it").len(), 1);
}

// added: the Actions runner of its own takes the held job as GitHub looks at its queue at the same moment: GitHub
// hands it out once, the scale set starts no machine for it, the removal GitHub refuses for the job is the job's
// start, and the console hears of the job once, from the machine that ran it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_job_the_actions_runner_of_its_own_takes_runs_once() {
    let rig = Rig::new(2).await;
    let job = held_job(&rig).await;
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    let own = the_own_runner(&rig).await;
    rig.github.start_job(&own);
    rig.github.runner_online(&own);
    rig.github.github_looks();
    assert_eq!(rig.github.job_state(job), Some(JobState::Running(own.clone())));

    rig.later(Duration::from_secs(60));
    rig.service.look_at_queue().await;
    rig.settles("its job heard from the refused removal", || {
        heard(&rig, &own) == (true, false)
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(rig.standing(), std::slice::from_ref(&own), "no second machine");
    assert!(!rig.github.removed_at_request().contains(&own));
    assert_eq!(rig.github.job_state(job), Some(JobState::Running(own.clone())));

    rig.finish(&own, "succeeded");
    rig.settles("its end heard", || heard(&rig, &own) == (true, true))
        .await;
    assert_eq!(rig.events().len(), 2, "{:?}", rig.events());
    rig.nothing_left().await;
}

// added: an Actions runner of its own that took the held job waits for none, so a job GitHub holds behind it while the
// Mac has room gets another once five minutes are over, not only once that job ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_held_behind_one_that_took_its_job_gets_another() {
    let rig = Rig::new(3).await;
    let job = held_job(&rig).await;
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    let first = the_own_runner(&rig).await;
    rig.github.start_job(&first);
    assert_eq!(rig.github.job_state(job), Some(JobState::Running(first.clone())));
    rig.later(Duration::from_secs(60));
    rig.service.look_at_queue().await;
    rig.settles("its job heard from the refused removal", || {
        heard(&rig, &first) == (true, false)
    })
    .await;

    // Another job, queued while the Mac had no room, then held while it has room again.
    hold(&rig, &[&["self-hosted", "cf-2g"]]).await;
    rig.later(Duration::from_secs(250));
    rig.service.look_at_queue().await;
    let own = own_runners(&rig);
    assert_eq!(own.len(), 2, "a second beside the one that runs a job: {own:?}");
    assert!(own.contains(&first));
    assert_eq!(rig.github.job_state(job), Some(JobState::Running(first)));
}

// added: an Actions runner of its own carries all the held job's labels, so GitHub could give it a job of the same
// repository that asks for only some of them and wants a machine of another size. While such a job waits, the held
// job gets none; the Mac says why once, and the console still hears of the held job.
#[tokio::test]
async fn a_held_job_gets_none_of_its_own_while_one_with_fewer_labels_waits() {
    let log = support::Log::start();
    let rig = Rig::new(3).await;
    let jobs = held_jobs(&rig, &[&["self-hosted", "cf-2g"], &["self-hosted"]]).await;
    let mut own_of_the_set = BTreeSet::new();
    for _ in 0..4 {
        rig.later(Duration::from_secs(40));
        rig.service.look_at_queue().await;
        own_of_the_set.extend(
            rig.github
                .plain_runners()
                .into_iter()
                .filter(|(_, _, labels)| *labels == set_labels())
                .map(|(name, ..)| name),
        );
    }
    assert_eq!(own_of_the_set, BTreeSet::new());
    assert_eq!(rig.github.job_state(jobs[1]), Some(JobState::Available));
    let said = log.lines("only some of its labels");
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains(&format!("job={}", jobs[0])), "{}", said[0]);
    let held = rig.report()["status"]["heldJobs"].clone();
    assert!(
        held.as_array()
            .expect("heldJobs")
            .iter()
            .any(|set| set["labels"] == json!(set_labels()) && set["jobs"] == json!(1)),
        "{held}"
    );
}

// added: heimforge's check-build (job 136692631361, 2026-11-21) asks for [cf-4g, cf-macos] through a variable that
// names the pool's label, and its wasm for [cf-4g]. Main's workflows name that set, and when GitHub holds its job
// back from a Mac with room, the job of [cf-4g] waiting beside it, which wants the same size, keeps no Actions runner
// of its own from it: none is refused "with only some of its labels", and the job runs.
#[tokio::test]
async fn a_held_job_gets_one_of_its_own_while_a_job_with_fewer_labels_of_its_size_waits() {
    let log = support::Log::start();
    // Room for a machine of each set's own.
    let rig = Rig::new(6).await;
    rig.github.set_workflow(
        REPO,
        "ci.yml",
        "on: push\njobs:\n  check-build:\n    runs-on: ${{ vars.CI_RUNNER_HEAVY != 'self-hosted' && vars.CI_RUNNER_HEAVY || fromJSON('[\"cf-4g\",\"cf-macos\"]') }}\n    steps: []\n  wasm:\n    runs-on: cf-4g\n    steps: []\n",
    );
    rig.github.set_variable(REPO, "CI_RUNNER_HEAVY", "self-hosted");
    let (served, _) = rig.service.survey().await;
    assert!(
        served.contains(&"org/app: [cf-4g, cf-macos] as cf-4g".to_string()),
        "{served:?}"
    );
    let mac = vec!["cf-4g".to_string(), "cf-macos".to_string()];
    let jobs = held_jobs(&rig, &[&["cf-4g", "cf-macos"], &["cf-4g"]]).await;
    let mut own = BTreeSet::new();
    for _ in 0..4 {
        rig.later(Duration::from_secs(40));
        rig.service.look_at_queue().await;
        own.extend(
            rig.github
                .plain_runners()
                .into_iter()
                .filter(|(_, _, labels)| *labels == mac)
                .map(|(name, ..)| name),
        );
    }
    assert_eq!(own.len(), 1, "one of its own: {own:?}");
    assert_eq!(log.lines("only some of its labels"), Vec::<String>::new());
    // It comes online, GitHub looks, and the held job is handed out: to the scale set if its last two polls still
    // offer the Mac's one free slot, else to the Actions runner of its own, which takes it as it asks for a job.
    // Which of the two sets the slot is offered to by then is the polls' to say.
    let own = own.into_iter().next().expect("one");
    rig.github.runner_online(&own);
    rig.github.start_job(&own);
    let state = rig.github.job_state(jobs[0]);
    assert!(
        matches!(state, Some(JobState::Acquired(_) | JobState::Running(_))),
        "{state:?}"
    );
}

// added: two scale sets of one size with jobs queued share the Mac's one free slot, and its offer goes round them. Each
// set's clock of room runs on while the other's poll offers the slot, so GitHub holding both jobs still gets one an
// Actions runner of its own after two minutes, however often the offer went round.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn jobs_held_while_the_offer_goes_round_their_scale_sets_get_an_actions_runner_of_their_own() {
    let rig = Rig::new(1).await;
    rig.github.set_workflow(
        REPO,
        "lanes.yml",
        "on: push\njobs:\n  a:\n    runs-on: [self-hosted, cf-2g, lane-a]\n    steps: []\n  b:\n    runs-on: [self-hosted, cf-2g, lane-b]\n    steps: []\n",
    );
    rig.service.discover().await;
    rig.settles("three sessions", || {
        rig.github.scale_sets().iter().filter(|s| s.has_session).count() == 3
    })
    .await;
    let lanes: [&[&str]; 2] = [
        &["self-hosted", "cf-2g", "lane-a"],
        &["self-hosted", "cf-2g", "lane-b"],
    ];
    let jobs = hold(&rig, &lanes).await;
    rig.service.look_at_queue().await;
    rig.later(Duration::from_secs(130));
    // The polls go on: the offer goes round the two sets many times over.
    tokio::time::sleep(Duration::from_secs(2)).await;
    rig.service.look_at_queue().await;
    let own: Vec<Vec<String>> = rig
        .github
        .plain_runners()
        .into_iter()
        .map(|(_, repo, labels)| {
            assert_eq!(repo, REPO);
            labels
        })
        .collect();
    assert_eq!(own.len(), 1, "one slot, one Actions runner of its own: {own:?}");
    assert!(own[0].iter().any(|label| label.starts_with("lane-")), "{own:?}");
    let held = rig.report()["status"]["heldJobs"].clone();
    let held = held.as_array().expect("heldJobs");
    assert_eq!(held.len(), 2, "both sets hold a job: {held:?}");
    for job in jobs {
        assert_eq!(rig.github.job_state(job), Some(JobState::Available));
    }
}

// added: a job with fewer labels that already runs elsewhere is no job GitHub could give an Actions runner of the held
// job's own: the held job gets one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_with_fewer_labels_that_runs_already_keeps_none_back() {
    let rig = Rig::new(3).await;
    let running = under_way_elsewhere(&rig, REPO, &["self-hosted"]);
    held_job(&rig).await;
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig).len(), 1);
    assert_eq!(rig.github.job_state(running), Some(JobState::TakenElsewhere));
}

// added: a paused Mac starts no Actions runner of its own for a job that waits, and says no job is held: GitHub holds
// none from a Mac that offers no room. Once the pause ends, room comes back and the held job gets one after two more
// minutes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_mac_starts_nothing_for_a_job_that_waits() {
    let rig = Rig::new(2).await;
    held_job(&rig).await;
    rig.console.pause(true);
    rig.settles("the Mac is paused and offers no room", || {
        rig.console
            .reports()
            .last()
            .is_some_and(|r| r["status"]["paused"] == json!(true))
            && !rig.github.offers_room(REPO)
    })
    .await;
    for _ in 0..3 {
        rig.later(Duration::from_secs(150));
        rig.service.look_at_queue().await;
    }
    assert_eq!(own_runners(&rig), Vec::<String>::new());
    assert_eq!(rig.report()["status"].get("heldJobs"), None);
    assert!(rig.standing().is_empty());

    rig.console.pause(false);
    room_again(&rig, &[&["self-hosted", "cf-2g"]]).await;
    rig.service.look_at_queue().await;
    assert_eq!(
        own_runners(&rig),
        Vec::<String>::new(),
        "room for less than two minutes"
    );
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig).len(), 1);
}

// added: a full Mac starts no Actions runner of its own for a job that waits for its slot, and says none is held.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_mac_starts_nothing_for_a_job_that_waits() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.settles("no room offered", || !rig.github.offers_room(REPO))
        .await;
    let job = rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    for _ in 0..3 {
        rig.later(Duration::from_secs(150));
        rig.service.look_at_queue().await;
    }
    assert_eq!(own_runners(&rig), Vec::<String>::new());
    assert_eq!(rig.report()["status"].get("heldJobs"), None);
    assert_eq!(rig.standing(), std::slice::from_ref(&runner));
    assert_eq!(rig.github.job_state(job), Some(JobState::Available));
}

// added: however many jobs GitHub holds and however often the queue is read, a scale set gets one Actions runner of its
// own at a time and one in five minutes at most.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_jobs_get_one_actions_runner_of_their_own_at_a_time() {
    let rig = Rig::new(3).await;
    held_job(&rig).await;
    for _ in 0..9 {
        rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "more");
    }
    // A job queued is a look: GitHub hands one to the Mac's room. The rest it holds.
    rig.settles("the one GitHub handed over has a machine", || {
        rig.standing().len() == 1
    })
    .await;
    let mut seen = BTreeSet::new();
    for _ in 0..20 {
        rig.later(Duration::from_secs(10));
        rig.service.look_at_queue().await;
        seen.extend(own_runners(&rig));
    }
    assert_eq!(seen.len(), 1, "200 s, many looks: {seen:?}");
    let status = rig.report()["status"].clone();
    assert_eq!(status["heldJobs"][0]["jobs"], json!(9));
    for _ in 0..10 {
        let _ = rig.report();
    }
    assert_eq!(own_runners(&rig).len(), 1, "a report starts nothing");
}

/// The console's `test-run` for a run of this id, on this console, as the console sends it.
fn test_run_args(console: &FakeConsole, run: &str, wait_s: u64) -> Value {
    json!({
        "run": run,
        "url": format!("{}/agent/runners/runs/{run}", console.url()),
        "token": format!("cfrt_{}", "t".repeat(43)),
        "size": "cf-2g",
        "docker": false,
        "timeoutS": 600,
        "waitS": wait_s,
        "repo": "codefusion-cc/codefusion-console",
        "label": "feat/x: npm test"
    })
}

/// A test run from the console's command to its end: one machine however often the console sends the command, its
/// start and end at the console as a job's, and a command it cannot take answered with why.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_run_starts_one_machine_and_reports_it_as_a_job() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let run = "tr_abcdefghijklmnopqrstuvwxyz";
    let machine = "tr-abcdefghijklmnopqrstuvwxyz";
    let bad = rig.console.queue_command(
        "test-run",
        Some(json!({"run": run, "url": "https://elsewhere.example/agent/runners/runs/x"})),
    );
    let id = rig
        .console
        .queue_command("test-run", Some(test_run_args(&rig.console, run, 0)));
    rig.settles("both results", || {
        !results_of(&rig.console, &id).is_empty() && !results_of(&rig.console, &bad).is_empty()
    })
    .await;
    assert_eq!(results_of(&rig.console, &id)[0]["ok"], json!(true));
    assert_eq!(
        results_of(&rig.console, &id)[0]["message"],
        json!(format!("started {machine}"))
    );
    assert_eq!(results_of(&rig.console, &bad)[0]["ok"], json!(false));
    rig.settles("its start at the console", || {
        rig.console
            .job_event_ids()
            .contains(&format!("{machine}/started"))
    })
    .await;
    let started: Vec<_> = rig
        .parts
        .vms
        .started()
        .into_iter()
        .filter(|request| request.job == job_name(machine))
        .collect();
    assert_eq!(started.len(), 1, "the command was done twice");
    let event = rig
        .console
        .job_events()
        .into_iter()
        .find(|event| event["id"] == json!(format!("{machine}/started")))
        .expect("the start");
    assert_eq!(event["workflow"], json!("test-remote"));
    assert_eq!(event["event"], json!("test-run"));
    assert_eq!(event["job"], json!("feat/x: npm test"));
    let runners = &rig.report()["status"]["runners"];
    assert!(
        runners
            .as_array()
            .is_some_and(|all| all.iter().any(|r| r["name"] == json!(machine))),
        "{runners}"
    );

    rig.parts.vms.end(job_name(machine), End::Ok);
    rig.settles("its end at the console", || {
        rig.console
            .job_event_ids()
            .contains(&format!("{machine}/completed"))
    })
    .await;
    let end = rig
        .console
        .job_events()
        .into_iter()
        .find(|event| event["id"] == json!(format!("{machine}/completed")))
        .expect("the end");
    assert_eq!(
        (&end["result"], &end["end"]),
        (&json!("success"), &json!("success"))
    );
    assert!(
        rig.github.runners().is_empty(),
        "something was registered at GitHub"
    );
    rig.settles("its slot back", || {
        rig.machines.snapshot().budget.slots.is_empty()
    })
    .await;
}

/// A test run that waits for room never holds up the reports, is not taken again while it waits, and says when its
/// wait ran out.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_test_run_that_waits_holds_up_no_report_and_says_when_its_wait_ran_out() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    let run = "tr_bbbbbbbbbbbbbbbbbbbbbbbbbb";
    let id = rig
        .console
        .queue_command("test-run", Some(test_run_args(&rig.console, run, 2)));
    let reports = rig.console.reports().len();
    rig.settles("its result", || !results_of(&rig.console, &id).is_empty())
        .await;
    assert!(
        rig.console.reports().len() >= reports + 2,
        "the reports waited for the run"
    );
    let results = results_of(&rig.console, &id);
    assert_eq!(results.len(), 1, "it was answered twice: {results:?}");
    assert_eq!(results[0]["ok"], json!(false));
    assert_eq!(results[0]["message"], json!("busy: no room within 2s"));
    assert_eq!(rig.machines.snapshot().waiting, 0);
    assert_eq!(rig.standing(), [runner.as_str()]);
}

/// A test run that waits for room and that the console stops sending (it ended or was cancelled there) gives its
/// place back and is answered no more; the room that comes is not its.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_waiting_test_run_the_console_no_longer_sends_gives_its_place_back() {
    let rig = Rig::new(1).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    let id = rig.console.queue_command(
        "test-run",
        Some(test_run_args(&rig.console, "tr_cccccccccccccccccccccccccc", 3600)),
    );
    rig.settles("its place in line", || rig.machines.snapshot().waiting == 1)
        .await;
    rig.console.withdraw_command(&id);
    rig.settles("its place given back", || rig.machines.snapshot().waiting == 0)
        .await;
    rig.finish(&runner, "succeeded");
    rig.settles("the CI job's end", || rig.events().len() == 2).await;
    let reports = rig.console.reports().len();
    rig.settles("a few more reports", || {
        rig.console.reports().len() >= reports + 3
    })
    .await;
    assert!(
        results_of(&rig.console, &id).is_empty(),
        "the withdrawn run was answered"
    );
    assert_eq!(
        rig.parts.vms.started().len(),
        1,
        "a machine started for the withdrawn run"
    );
}

/// A Runner that gives [`REPO`] Docker, beside the rig's own, whose pump is stopped: the test drives it.
async fn docker_runner(rig: &mut Rig) -> TestService {
    rig.stop_pump().await;
    rig.github.set_workflow(
        REPO,
        "docker.yml",
        "on: push\njobs:\n  image:\n    runs-on: [self-hosted, cf-2g, cf-docker]\n    steps: []\n",
    );
    service_with(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            None,
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
        |config| config.policy.docker_repos = vec![REPO.into()],
    )
}

/// Whether the Runner serves a `cf-docker` label set.
fn serves_docker(service: &TestService) -> bool {
    service
        .sets()
        .iter()
        .any(|set| set.labels.iter().any(|label| label == "cf-docker"))
}

/// The test run the console sends with an image, answered by `service`: its result.
async fn docker_run(rig: &Rig, service: &TestService, run: &str) -> Value {
    let mut args = test_run_args(&rig.console, run, 0);
    args["docker"] = json!(true);
    let id = rig.console.queue_command("test-run", Some(args));
    for _ in 0..50 {
        pass(&rig.machines, 1);
        service.report().await;
        if let Some(result) = results_of(&rig.console, &id).pop() {
            return result;
        }
    }
    panic!("no result for {run}");
}

/// The Runner checks Docker in one machine: unknown until the check ends, which refuses nothing; a failure drops
/// the `cf-docker` sets and answers a test run with Docker `never:`, and is checked again after six hours; a pass
/// serves both again. The console's report says what the last check found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_docker_check_decides_whether_docker_jobs_and_runs_come_here() {
    let mut rig = Rig::new(3).await;
    let runner = docker_runner(&mut rig).await;
    runner.discover().await;
    assert!(serves_docker(&runner), "unknown Docker refused the cf-docker set");
    let status = serde_json::to_value(runner.status()).expect("a report");
    assert!(status["status"].get("docker").is_none(), "{}", status["status"]);
    let unknown = docker_run(&rig, &runner, "tr_aaaaaaaaaaaaaaaaaaaaaaaaaa").await;
    assert_eq!(unknown["ok"], json!(true), "{unknown}");
    // Its machine ends: the host's one Docker job's room is free for the check.
    rig.parts
        .vms
        .end(job_name("tr-aaaaaaaaaaaaaaaaaaaaaaaaaa"), End::Ok);
    pass(&rig.machines, 1);

    // The check boots, takes its slot and fails: the sandbox ended.
    let before = rig.parts.vms.started().len();
    runner.look_at_docker();
    let started = rig.parts.vms.started();
    assert_eq!(started.len(), before + 1, "no check machine started");
    let check = started.last().expect("the check").job.clone();
    assert!(started.last().is_some_and(|request| request.docker));
    runner.look_at_docker();
    assert_eq!(
        rig.parts.vms.started().len(),
        before + 1,
        "a second check while one stands"
    );
    pass(&rig.machines, 1);
    rig.parts.vms.console(
        &check,
        "cf-supervisor: the Docker sandbox ended: exit status: 70\n",
    );
    rig.parts.vms.end(&check, End::Failed);
    pass(&rig.machines, 1);
    runner.look_at_docker();
    runner.discover().await;
    assert!(!serves_docker(&runner), "a failed check left the cf-docker set");
    let status = serde_json::to_value(runner.status()).expect("a report");
    let docker = &status["status"]["docker"];
    assert_eq!(docker["ok"], json!(false), "{docker}");
    assert!(
        docker["checkedAt"].as_str().is_some_and(|at| at.ends_with('Z')),
        "{docker}"
    );
    assert!(
        docker["why"]
            .as_str()
            .is_some_and(|why| why.contains("exit status: 70")),
        "{docker}"
    );
    let refused = docker_run(&rig, &runner, "tr_bbbbbbbbbbbbbbbbbbbbbbbbbb").await;
    assert_eq!(refused["ok"], json!(false));
    assert!(
        refused["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("never: Docker does not start in this machine's job VMs (")),
        "{refused}"
    );

    // Not checked again before six hours, then again; a pass serves Docker again.
    let started = rig.parts.vms.started().len();
    rig.later(Duration::from_secs(6 * 3600 - 60));
    runner.look_at_docker();
    assert_eq!(rig.parts.vms.started().len(), started, "checked again too soon");
    rig.later(Duration::from_secs(60));
    runner.look_at_docker();
    assert_eq!(
        rig.parts.vms.started().len(),
        started + 1,
        "not checked again after six hours"
    );
    let again = rig.parts.vms.started().last().expect("the check").job.clone();
    pass(&rig.machines, 1);
    rig.parts.vms.end(&again, End::Ok);
    pass(&rig.machines, 1);
    runner.look_at_docker();
    runner.discover().await;
    assert!(
        serves_docker(&runner),
        "a passed check did not serve the cf-docker set again"
    );
    let status = serde_json::to_value(runner.status()).expect("a report");
    assert_eq!(status["status"]["docker"]["ok"], json!(true));
    assert!(status["status"]["docker"].get("why").is_none());
    let allowed = docker_run(&rig, &runner, "tr_cccccccccccccccccccccccccc").await;
    assert_eq!(allowed["ok"], json!(true), "{allowed}");
    // A pass is not checked again.
    rig.later(Duration::from_secs(48 * 3600));
    let started = rig.parts.vms.started().len();
    runner.look_at_docker();
    assert_eq!(rig.parts.vms.started().len(), started);
}

/// A test run with Docker that started before a check failed is answered `started` when the console sends it again,
/// as it does until it has the result: its machine stands, and a `never:` would have the console start it elsewhere too.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_docker_run_that_started_before_a_failed_check_is_answered_started_again() {
    const RUN: &str = "tr_dddddddddddddddddddddddddd";
    let mut rig = Rig::new(3).await;
    rig.stop_pump().await;
    // Room for the run and the check's machine side by side.
    rig.machines = rig.parts.machines_with(|config| config.docker_max_jobs = 2);
    let runner = docker_runner(&mut rig).await;
    let started = docker_run(&rig, &runner, RUN).await;
    assert_eq!(started["ok"], json!(true), "{started}");

    runner.look_at_docker();
    let check = rig.parts.vms.started().last().expect("the check").job.clone();
    assert_ne!(check, job_name("tr-dddddddddddddddddddddddddd"));
    pass(&rig.machines, 1);
    rig.parts.vms.end(&check, End::Failed);
    pass(&rig.machines, 1);
    assert!(rig.machines.docker_check().is_some_and(|check| !check.ok));

    let again = docker_run(&rig, &runner, RUN).await;
    assert_eq!(again["ok"], json!(true), "{again}");
    assert_eq!(again["message"], json!("started tr-dddddddddddddddddddddddddd"));
}

/// No check boots while the host is paused: the budget gives it no slot. It boots once the pause is over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn no_docker_check_boots_on_a_paused_host() {
    let mut rig = Rig::new(2).await;
    let runner = docker_runner(&mut rig).await;
    rig.machines.pause(true);
    runner.look_at_docker();
    assert!(
        rig.parts.vms.started().is_empty(),
        "a check booted on a paused host"
    );
    rig.machines.pause(false);
    runner.look_at_docker();
    assert_eq!(rig.parts.vms.started().len(), 1);
}

/// A failed Docker check holds across a restart: before any new check ends, the Runner that starts again serves no
/// `cf-docker` set, answers a run with Docker `never:` and reports the failure the one before found.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failed_docker_check_holds_across_a_restart() {
    let mut rig = Rig::new(3).await;
    let runner = docker_runner(&mut rig).await;
    runner.look_at_docker();
    let check = rig.parts.vms.started().last().expect("the check").job.clone();
    pass(&rig.machines, 1);
    rig.parts.vms.console(
        &check,
        "cf-supervisor: the Docker sandbox ended: exit status: 70\n",
    );
    rig.parts.vms.end(&check, End::Failed);
    pass(&rig.machines, 1);
    let before = serde_json::to_value(runner.status()).expect("a report")["status"]["docker"].clone();
    assert_eq!(before["ok"], json!(false));
    drop(runner);

    rig.restart().await;
    let runner = docker_runner(&mut rig).await;
    let status = serde_json::to_value(runner.status()).expect("a report");
    assert_eq!(status["status"]["docker"], before, "the failure was forgotten");
    runner.discover().await;
    assert!(
        !serves_docker(&runner),
        "a cf-docker set before a new check passed"
    );
    let refused = docker_run(&rig, &runner, "tr_dddddddddddddddddddddddddd").await;
    assert!(
        refused["message"]
            .as_str()
            .is_some_and(|m| m.starts_with("never: Docker does not start")),
        "{refused}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn only_a_run_whose_commit_is_on_the_default_branch_writes_the_jobs_cache() {
    let Some(dir) = support::cache_folder() else {
        return;
    };
    let rig = Rig::caching(2, dir.path()).await;
    rig.service.discover().await;
    until("the scale set", || {
        rig.github.scale_sets().iter().any(|s| s.has_session)
    })
    .await;
    let run_read = |runner: &str| {
        rig.parts.store.load().iter().any(|record| {
            record.runner == runner && record.cache_copy.as_ref().is_some_and(|copy| copy.run.is_some())
        })
    };
    let events = || {
        rig.machines
            .snapshot()
            .cache_events
            .iter()
            .map(|event| (event.kind.name().to_string(), event.why.clone()))
            .collect::<Vec<_>>()
    };

    // A push of a tag named `main` calling main's workflow: GitHub names the tag as the run's branch.
    let tag = rig
        .job_running_then(|request| rig.github.set_run_off_branch(request))
        .await;
    rig.settles("the tag's run read", || run_read(&tag)).await;
    rig.finish(&tag, "succeeded");
    rig.settles("the tag's copy settled", || !events().is_empty())
        .await;
    assert_eq!(
        events(),
        [(
            "discarded".to_string(),
            Some("the run's commit is not on the default branch".to_string())
        )]
    );
    assert!(rig.machines.snapshot().caches.is_empty(), "nothing kept");

    // A push to main: its commit is behind main's tip, and its copy becomes the cache.
    let main = rig.job_running().await;
    rig.settles("main's run read", || run_read(&main)).await;
    rig.finish(&main, "succeeded");
    rig.settles("main's copy settled", || events().len() == 2).await;
    assert_eq!(events()[1], ("kept".to_string(), None));
    assert_eq!(rig.machines.snapshot().caches.len(), 1);
    rig.nothing_left().await;
}

// added: a public repository's jobs get no cache disk at all: anyone may open a pull request there, and the Runner
// gives a machine its disk before GitHub says which job it runs. A private repository's job on the same host does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_public_repositorys_job_gets_no_cache_and_a_private_ones_does() {
    let Some(dir) = support::cache_folder() else {
        return;
    };
    let rig = Rig::caching(2, dir.path()).await;
    rig.github.add_repo(OPEN, false);
    rig.github.set_workflow(OPEN, "ci.yml", WORKFLOW);
    rig.service.discover().await;
    until("both scale sets", || {
        rig.github.scale_sets().iter().filter(|s| s.has_session).count() == 2
    })
    .await;
    let copy_of = |runner: &str| {
        rig.parts
            .store
            .load()
            .into_iter()
            .find(|record| record.runner == runner)
            .map(|record| record.cache_copy.is_some())
    };

    let public = rig.job_running_on(OPEN, |_| {}).await;
    assert_eq!(copy_of(&public), Some(false), "no cache disk");

    let private = rig.job_running().await;
    assert_eq!(
        copy_of(&private),
        Some(true),
        "the private repository's job has one"
    );

    rig.finish(&public, "succeeded");
    rig.finish(&private, "succeeded");
    rig.nothing_left().await;
    assert!(
        rig.machines
            .snapshot()
            .cache_events
            .iter()
            .all(|event| event.repo == REPO),
        "nothing of the public repository's"
    );
}

// added: a repository made public while its scale set listens gives the next machine no cache once the Runner looked
// at GitHub again, without a new session.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_repository_made_public_gives_its_next_job_no_cache() {
    let Some(dir) = support::cache_folder() else {
        return;
    };
    let rig = Rig::caching(2, dir.path()).await;
    // Served while public too, as the policy lists it.
    rig.github.add_repo(OPEN, true);
    rig.github.set_workflow(OPEN, "ci.yml", WORKFLOW);
    rig.service.discover().await;
    until("both scale sets", || {
        rig.github.scale_sets().iter().filter(|s| s.has_session).count() == 2
    })
    .await;
    let copy_of = |runner: &str| {
        rig.parts
            .store
            .load()
            .into_iter()
            .find(|record| record.runner == runner)
            .map(|record| record.cache_copy.is_some())
    };
    let private = rig.job_running_on(OPEN, |_| {}).await;
    assert_eq!(copy_of(&private), Some(true));
    rig.finish(&private, "succeeded");

    rig.github.set_private(OPEN, false);
    rig.service.discover().await;
    let public = rig.job_running_on(OPEN, |_| {}).await;
    assert_eq!(copy_of(&public), Some(false), "no cache disk");
    rig.finish(&public, "succeeded");
    rig.nothing_left().await;
}

/// Lets the Mac's time pass, a second at a time, until `done`.
async fn passes_until(machines: &TestMachines, what: &str, done: impl Fn() -> bool) {
    for _ in 0..300 {
        if done() {
            return;
        }
        pass(machines, 1);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{what} never came");
}

/// A trusted host of [`REPO`] on the rig's machines, which carry its rules; its settings still list [`REPO`] for
/// Docker, as a shared host's file left over. The rules and the service.
fn trusted_host(rig: &mut Rig) -> (cf_trusted::Policy, TestService) {
    let rules = cf_trusted::Policy::new(
        json!({ "repository": REPO, "allow": { "deploy.yml": ["workflow_dispatch"] } }),
    );
    rig.machines = rig
        .parts
        .machines_with(|config| config.trusted = Some(rules.clone()));
    let trusted = service_with(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            None,
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
        |config| {
            config.policy.trusted = Some(rules.clone());
            // Left over from a shared host's file: a trusted one gives no Docker whatever it lists.
            config.policy.docker_repos = vec![REPO.into()];
        },
    );
    (rules, trusted)
}

/// A trusted host serves its one repository, whatever its settings file lists: the report says so, not every private
/// repository, which an empty list would mean.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_host_reports_its_one_repository() {
    let mut rig = Rig::new(2).await;
    let (_, trusted) = trusted_host(&mut rig);
    pass(&rig.machines, 1);
    let report = serde_json::to_value(trusted.status()).expect("a report");
    assert_eq!(report["limits"]["repos"], json!([REPO]));
    assert_eq!(report["limits"]["onlyLabels"], json!([]));
}

/// A trusted host asks the console for an Actions runner and is told no trusted job waits yet (a 409 that says when
/// to ask again): that is no failure, and no warning in the log. A console that answers 429 or 503, even with a time
/// to ask again, failed the ask, and the log warns of it. Nothing is registered either way.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_host_warns_of_a_console_that_failed_its_ask_and_not_of_no_trusted_job_yet() {
    for (status, code, warned) in [
        (409, "no_trusted_job", false),
        (429, "rate_limited", true),
        (503, "github_busy", true),
    ] {
        let mut rig = Rig::new(20).await;
        rig.stop_pump().await;
        let (_, trusted) = trusted_host(&mut rig);
        trusted.discover().await;
        let log = rig.folder.path().join("trusted.log");
        rig.console.answer_next(
            Reply::status_json(status, &json!({ "error": "not now", "code": code }))
                .with_header("retry-after", "1"),
        );
        {
            let _logged = tracing::subscriber::set_default(cf_daemon::Lines::new(&log, cf_daemon::ROLL_AT));
            trusted.ask_trusted().await;
        }
        let asked: Vec<u16> = rig
            .console
            .github_calls()
            .into_iter()
            .filter(|call| call.route == "jit")
            .map(|call| call.status)
            .collect();
        assert_eq!(asked.first(), Some(&status), "{code}: {asked:?}");
        let lines = std::fs::read_to_string(&log).unwrap_or_default();
        let warning = lines
            .lines()
            .any(|line| line.contains(" WARN ") && line.contains("a trusted job could not start"));
        assert_eq!(warning, warned, "{code}: {lines}");
        assert!(rig.github.plain_runners().is_empty(), "{code}");
    }
}

/// A trusted host (`cf_trusted`): it makes no scale set whatever the workflows ask for, and asks for one Actions
/// runner with the label `trusted` at a time, outside any scale set, in the largest machine it has, whose machine
/// carries the rules each job is checked against before its first step. One that waited five minutes for a job is
/// removed. It takes no test run and says its class; the shared host beside it never serves a set with `trusted`,
/// from a list or a variable, and says no class.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_trusted_host_asks_for_one_actions_runner_at_a_time_and_its_machine_carries_the_rules() {
    // Room for two of its largest machines: one at a time is the trusted host's own rule.
    let mut rig = Rig::new(20).await;
    rig.stop_pump().await;
    let (rules, trusted) = trusted_host(&mut rig);
    rig.github.set_workflow(
        REPO,
        "deploy.yml",
        "on: workflow_dispatch\njobs:\n  image:\n    runs-on: [self-hosted, cf-2g, cf-docker]\n    steps: []\n  listed:\n    runs-on: [cf-8g, trusted]\n    steps: []\n  deploy:\n    runs-on: ${{ vars.CI_RUNNER_TRUSTED || 'ubuntu-latest' }}\n    steps: []\n",
    );
    rig.github.set_variable(REPO, "CI_RUNNER_TRUSTED", "trusted");
    let (shared, _) = rig.service.survey().await;
    assert!(
        !shared.is_empty() && shared.iter().all(|line| !line.contains("trusted")),
        "{shared:?}"
    );
    let report = serde_json::to_value(rig.service.status()).expect("a report");
    assert_eq!(report.get("class"), None, "a shared host says no class");

    let (served, problems) = trusted.survey().await;
    assert_eq!(served, Vec::<String>::new());
    assert_eq!(problems, Vec::<String>::new());
    trusted.discover().await;
    trusted.look_at_queue().await;
    assert_eq!(trusted.sets().len(), 0, "no scale set");
    // No Docker, its check neither: the check's machine would hold the one slot a trusted job waits for.
    trusted.look_at_docker();
    assert_eq!(rig.parts.vms.started().len(), 0, "a Docker check machine");

    trusted.ask_trusted().await;
    let registered = rig.github.plain_runners();
    assert_eq!(registered.len(), 1, "{registered:?}");
    let (name, repo, labels) = registered[0].clone();
    assert_eq!((repo.as_str(), labels), (REPO, vec!["trusted".to_string()]));
    passes_until(&rig.machines, "its machine", || {
        !rig.parts.vms.started().is_empty()
    })
    .await;
    let started = rig.parts.vms.started();
    assert_eq!(started.len(), 1, "{started:?}");
    assert_eq!(started[0].trusted, Some(rules));
    assert!(!started[0].docker);
    assert_eq!(
        started[0].memory_bytes,
        Size::G8.vm_bytes(),
        "the largest machine this host has"
    );

    passes_until(&rig.machines, "its machine waiting for a job", || {
        rig.machines
            .snapshot()
            .machines
            .iter()
            .any(|machine| machine.runner == name && machine.state == "idle")
    })
    .await;
    trusted.ask_trusted().await;
    assert_eq!(rig.github.plain_runners().len(), 1, "one at a time");
    assert_eq!(rig.parts.vms.started().len(), 1, "one at a time");

    let status = serde_json::to_value(trusted.status()).expect("a report");
    assert_eq!(status["class"], json!("trusted"));
    let commands = status["status"]["commands"].as_array().expect("commands");
    assert!(!commands.contains(&json!("test-run")), "{commands:?}");
    let id = rig.console.queue_command(
        "test-run",
        Some(test_run_args(&rig.console, "tr_tttttttttttttttttttttttttt", 0)),
    );
    let mut answer = None;
    for _ in 0..50 {
        pass(&rig.machines, 1);
        trusted.report().await;
        answer = results_of(&rig.console, &id).pop();
        if answer.is_some() {
            break;
        }
    }
    let answer = answer.expect("the test run is answered");
    assert_eq!(answer["ok"], json!(false), "{answer}");
    assert!(
        answer["message"]
            .as_str()
            .is_some_and(|message| message.starts_with("never: a trusted host")),
        "{answer}"
    );
    assert_eq!(rig.parts.vms.started().len(), 1, "no test run started");

    // Its job went elsewhere or was cancelled: after five minutes of waiting it is removed.
    rig.later(Duration::from_secs(4 * 60));
    trusted.ask_trusted().await;
    for _ in 0..5 {
        pass(&rig.machines, 1);
        trusted.sweep().await;
    }
    assert_eq!(rig.github.removed_at_request(), Vec::<String>::new());
    rig.later(Duration::from_secs(60));
    trusted.ask_trusted().await;
    for _ in 0..100 {
        if rig.github.removed_at_request() == [name.clone()] {
            break;
        }
        pass(&rig.machines, 1);
        trusted.sweep().await;
    }
    assert_eq!(rig.github.removed_at_request(), [name]);
}

// added: the size the console's answer names the host to make room for reaches its machines, the log says so once,
// a label the Runner does not know names none, an answer without one takes the name back, and so do reports the
// console leaves unanswered.
#[tokio::test]
async fn the_size_the_console_names_to_make_room_for_reaches_the_machines() {
    let log = support::Log::start();
    let mut rig = Rig::new(2).await;
    // Reports go only when the test sends them.
    rig.stop_pump().await;
    let named = "the console names this host to make room for a size no host has room for size=\"cf-6g\"";
    let unnamed = "the console names this host to make room for no size";
    let answered = async |size: Option<&str>| {
        rig.console.make_room_for(size);
        rig.service.report().await;
    };
    answered(Some("cf-6g")).await;
    assert_eq!(log.lines("the console names"), [named]);
    answered(Some("cf-6g")).await;
    assert_eq!(
        log.lines("the console names").len(),
        1,
        "said once while it stays"
    );
    answered(Some("cf-9g")).await;
    assert_eq!(
        log.lines("the console names"),
        [named, unnamed],
        "a size it does not know names none"
    );
    answered(Some("cf-6g")).await;
    answered(None).await;
    assert_eq!(
        log.lines("the console names"),
        [named, unnamed, named, unnamed],
        "an answer without one"
    );
    // A console that stops answering can name no other host: the name holds through a few missed reports, then
    // goes.
    answered(Some("cf-6g")).await;
    rig.console.down(true);
    for _ in 1..cf_daemon::NAME_KEPT_UNANSWERED {
        rig.service.report().await;
    }
    assert_eq!(
        log.lines("the console names").len(),
        5,
        "kept while a few reports go unanswered"
    );
    rig.service.report().await;
    assert_eq!(
        log.lines("the console names"),
        [named, unnamed, named, unnamed, named, unnamed],
        "dropped once the console is gone that long"
    );
    rig.console.down(false);
    answered(Some("cf-6g")).await;
    assert_eq!(
        log.lines("the console names").len(),
        7,
        "named again once it answers"
    );
}

/// A game server on 127.0.0.1 that answers every `A2S_INFO` query at once, counting them.
async fn game_server(name: &'static str) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let port = socket.local_addr().expect("address").port();
    let asked = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = asked.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 1500];
        while let Ok((n, from)) = socket.recv_from(&mut buf).await {
            assert_eq!(
                &buf[..n],
                cf_a2s::request(None).as_slice(),
                "only A2S_INFO is ever sent"
            );
            count.fetch_add(1, Ordering::SeqCst);
            let mut reply = vec![0xFF, 0xFF, 0xFF, 0xFF, 0x49, 17];
            for s in [name, "Meadows", "valheim", "Valheim"] {
                reply.extend_from_slice(s.as_bytes());
                reply.push(0);
            }
            reply.extend_from_slice(&[0, 0, 3, 10, 0]);
            let _ = socket.send_to(&reply, from).await;
        }
    });
    (port, asked)
}

fn probe_results(console: &FakeConsole) -> Vec<Value> {
    console
        .reports()
        .iter()
        .flat_map(|report| report["probeResults"].as_array().cloned().unwrap_or_default())
        .collect()
}

/// A console that sends probes to the wrong host cannot turn a Mac or a trusted host into a game monitor.
#[tokio::test]
async fn only_shared_linux_hosts_ask_game_servers() {
    use cf_console_client::Os;
    let mut rig = Rig::new(1).await;
    let mut reached = Vec::new();
    for (os, trusted) in [
        (Some(Os::Macos), false),
        (Some(Os::Linux), true),
        (None, false),
        (Some(Os::Linux), false),
    ] {
        rig.configure(move |config| {
            config.os = os;
            config.policy.trusted = trusted.then(cf_trusted::Policy::defaults);
        })
        .await;
        rig.stop_pump().await;
        let server = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind");
        let port = server.local_addr().expect("address").port();
        rig.console.probes(Some((
            json!([{ "name": "game/eu", "host": "127.0.0.1", "port": port, "kind": "a2s" }]),
            120,
        )));
        let before = rig.console.reports().len();
        rig.service.report().await;
        assert_eq!(rig.console.reports().len(), before + 1);
        let mut buf = [0; 64];
        if let Ok(received) = tokio::time::timeout(Duration::from_millis(500), server.recv(&mut buf)).await {
            let n = received.expect("datagram");
            assert_eq!(&buf[..n], cf_a2s::request(None).as_slice());
            reached.push((os, trusted));
        }
        rig.console.probes(None);
    }
    assert_eq!(reached, [(Some(Os::Linux), false)]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_game_servers_the_console_names_are_looked_at_once_a_round_and_said_once() {
    let mut rig = Rig::new(1).await;
    rig.configure(|config| config.os = Some(cf_console_client::Os::Linux))
        .await;
    rig.stop_pump().await;
    let (port, asked) = game_server("Heimforge NA").await;
    // Off, as every console is until a world's switch is on: nothing is asked and no report says anything of it.
    rig.service.report().await;
    rig.service.report().await;
    assert_eq!(asked.load(Ordering::SeqCst), 0);
    assert!(
        rig.console
            .reports()
            .iter()
            .all(|r| r.get("probeResults").is_none())
    );

    rig.console.probes(Some((
        json!([
            { "name": "heimforge/na", "host": "127.0.0.1", "port": port, "kind": "a2s" },
            // A kind it does not know, and the same name twice: neither is asked.
            { "name": "heimforge/players", "host": "127.0.0.1", "port": port, "kind": "a2s-player" },
            { "name": "heimforge/na", "host": "127.0.0.1", "port": port, "kind": "a2s" },
        ]),
        120,
    )));
    rig.service.report().await;
    until("the server was asked", || asked.load(Ordering::SeqCst) == 1).await;
    let mut said = Vec::new();
    for _ in 0..50 {
        tokio::join!(rig.service.report(), rig.service.report());
        said = probe_results(&rig.console);
        if !said.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(said.len(), 1, "{said:?}");
    let r = &said[0];
    assert_eq!(r["target"], json!("heimforge/na"));
    assert_eq!(r["ok"], json!(true));
    assert_eq!(r["worldName"], json!("Heimforge NA"));
    assert_eq!((r["players"].clone(), r["max"].clone()), (json!(3), json!(10)));
    assert!(r["latencyMs"].as_u64().is_some_and(|ms| ms < 3000), "{r}");
    assert!(r.get("error").is_none());

    // Said once, and the next round waits its two minutes: more reports ask nothing again.
    rig.service.report().await;
    rig.service.report().await;
    assert_eq!(probe_results(&rig.console).len(), 1, "a result went twice");
    assert_eq!(asked.load(Ordering::SeqCst), 1, "a round before its time");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_that_finds_nothing_waits_for_a_console_that_answers_and_off_asks_nothing() {
    let mut rig = Rig::new(1).await;
    rig.configure(|config| config.os = Some(cf_console_client::Os::Linux))
        .await;
    rig.stop_pump().await;
    // A port nothing answers on: the look ends by its timeout or the host's refusal, never sooner by a retry.
    let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.expect("bind");
    let port = silent.local_addr().expect("address").port();
    rig.console.probes(Some((
        json!([{ "name": "heimforge/eu", "host": "127.0.0.1", "port": port, "kind": "a2s" }]),
        30,
    )));
    // The console is away while the look ends: what it found waits for the next report it answers.
    rig.service.report().await;
    rig.console.down(true);
    tokio::time::sleep(cf_a2s::TIMEOUT + Duration::from_millis(300)).await;
    rig.service.report().await;
    rig.console.down(false);
    rig.service.report().await;
    // The client may send a report again whose answer it lost: the same look, never another.
    let said = probe_results(&rig.console);
    assert!(!said.is_empty() && said.iter().all(|r| r == &said[0]), "{said:?}");
    assert_eq!(said[0]["ok"], json!(false));
    assert_eq!(said[0]["error"], json!("no answer in 3 s"));
    assert!(said[0].get("worldName").is_none() && said[0].get("latencyMs").is_none());

    // Turned off: an answer with no probes, and nothing is asked again.
    rig.console.probes(None);
    rig.service.report().await;
    rig.service.report().await;
    assert_eq!(probe_results(&rig.console).len(), said.len(), "said again");
    let mut buf = [0u8; 64];
    let asked = tokio::time::timeout(Duration::from_millis(200), silent.recv(&mut buf)).await;
    assert!(asked.is_ok(), "the one look reached the server");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), silent.recv(&mut buf))
            .await
            .is_err(),
        "asked again once turned off"
    );
}

/// A Runner with macOS settings whose store is `store`, the volumes mounted under `volumes`, on a Mac of macOS 26.1,
/// beside the rig's own, whose pump is stopped: the test drives it. A look that has not ended in 2 seconds is a store
/// that does not answer.
async fn macos_runner(rig: &mut Rig, store: &std::path::Path, volumes: &std::path::Path) -> TestService {
    rig.stop_pump().await;
    rig.github.set_workflow(
        REPO,
        "macos.yml",
        "on: push\njobs:\n  app:\n    runs-on: [self-hosted, cf-2g, cf-macos-gpu]\n    steps: []\n",
    );
    let (store, volumes) = (store.to_path_buf(), volumes.to_path_buf());
    service_with(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            None,
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
        move |config| {
            config.policy.host_labels = vec!["cf-macos".into(), "cf-macos-gpu".into()];
            config.policy.macos = Some(cf_vmhost::macos::MacOsSettings {
                store,
                image: "v1".into(),
                image_sha256: sha256_hex(macos_manifest().as_bytes()),
                max_jobs: 1,
            });
            config.macos_host = (volumes, Some("26.1".into()));
            config.look_answer = Duration::from_secs(2);
        },
    )
}

/// A Runner whose Linux jobs' disks go in `disks`, beside the rig's own, whose pump is stopped: the test drives it.
async fn job_disks_runner(rig: &mut Rig, disks: Option<cf_vmhost::JobDisks>) -> TestService {
    rig.stop_pump().await;
    service_with(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            None,
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
        move |config| {
            config.policy.job_disks = disks;
            config.look_answer = Duration::from_secs(2);
        },
    )
}

/// Looks whether the job disks' folder is ready, and waits for the look's answer; whether one was due.
fn looked_at_job_disks(service: &TestService) -> bool {
    service
        .look_at_job_disks()
        .map(|look| look.join().expect("the look"))
        .is_some()
}

/// The job disks' folder is not ready (its volume is not mounted, or others can write it): no Linux label set is
/// offered and the report says why, not the log alone. Once the folder is fixed, the next look offers them again,
/// without a restart, and the report no longer says it. Nothing is looked at more often than every 30 seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn linux_jobs_are_offered_only_while_the_job_disks_folder_is_ready_and_the_report_says_why_not() {
    use std::os::unix::fs::PermissionsExt as _;
    let mut rig = Rig::new(3).await;
    let root = tempfile::tempdir().expect("a folder");
    let volumes = root.path().join("Volumes");
    std::fs::create_dir_all(volumes.join("External")).expect("a plain folder in place of the volume");
    let on_volume = cf_vmhost::JobDisks {
        dir: volumes.join("External/codefusion-runner/jobs"),
        volumes: volumes.clone(),
    };
    let runner = job_disks_runner(&mut rig, Some(on_volume.clone())).await;
    assert!(looked_at_job_disks(&runner), "a look at start");
    runner.discover().await;
    assert!(runner.sets().is_empty(), "{:?}", runner.sets());
    let said = runner.discovery_error().expect("said");
    assert!(
        said.contains(&format!(
            "Linux jobs do not run here now: the volume {} of the job disks is not mounted",
            volumes.join("External").display()
        )),
        "{said}"
    );
    assert!(
        !on_volume.dir.exists(),
        "nothing is made on the Mac's own disk in the volume's place"
    );

    // A folder others can write, off the volumes: still not ready.
    let canonical = std::fs::canonicalize(root.path()).expect("the folder itself");
    let open = cf_vmhost::JobDisks {
        dir: canonical.join("internal/jobs"),
        volumes,
    };
    std::fs::create_dir_all(&open.dir).expect("a folder");
    std::fs::set_permissions(&open.dir, std::fs::Permissions::from_mode(0o777)).expect("open to all");
    let runner = job_disks_runner(&mut rig, Some(open.clone())).await;
    assert!(looked_at_job_disks(&runner));
    runner.discover().await;
    assert!(runner.sets().is_empty(), "a folder others can write was offered");
    let said = runner.discovery_error().expect("said");
    assert!(said.contains("Linux jobs do not run here now: "), "{said}");

    // Fixed: offered at the next look, not before it is due.
    std::fs::set_permissions(&open.dir, std::fs::Permissions::from_mode(0o700)).expect("this user's alone");
    rig.later(Duration::from_secs(10));
    assert!(!looked_at_job_disks(&runner), "looked at again within 30 seconds");
    runner.discover().await;
    assert!(runner.sets().is_empty(), "offered before the look");
    rig.later(Duration::from_secs(21));
    assert!(looked_at_job_disks(&runner));
    runner.discover().await;
    assert!(
        runner
            .sets()
            .iter()
            .any(|set| set.labels.contains(&"cf-2g".to_string())),
        "a ready folder's Linux set was not offered: {:?}",
        runner.sets()
    );
    assert_eq!(runner.discovery_error(), None);
    assert!(open.run().is_dir() && open.scratch().is_dir(), "made by the look");
    // Skipped by Time Machine, as the state folder is: every job rewrites its disk.
    #[cfg(target_os = "macos")]
    {
        let mark = std::process::Command::new("/usr/bin/xattr")
            .args(["-px", cf_host_macos::ATTRIBUTE])
            .arg(&open.dir)
            .output()
            .expect("xattr runs");
        assert!(
            mark.status.success(),
            "the job disks' folder carries no Time Machine mark"
        );
    }

    // It goes away again: withdrawn at the next look.
    std::fs::set_permissions(&open.dir, std::fs::Permissions::from_mode(0o770)).expect("open to the group");
    rig.later(Duration::from_secs(31));
    assert!(looked_at_job_disks(&runner));
    runner.discover().await;
    assert!(runner.sets().is_empty(), "a folder no longer ready kept its sets");
    assert!(runner.discovery_error().is_some());
}

/// A look that cannot read GitHub still says why no Linux job runs: the owner who fixes GitHub would see no reason
/// otherwise.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_look_that_cannot_read_github_still_says_the_job_disks_folder_is_not_ready() {
    let mut rig = Rig::new(3).await;
    let root = tempfile::tempdir().expect("a folder");
    let volumes = root.path().join("Volumes");
    let disks = cf_vmhost::JobDisks {
        dir: volumes.join("External/jobs"),
        volumes: volumes.clone(),
    };
    let runner = job_disks_runner(&mut rig, Some(disks)).await;
    assert!(looked_at_job_disks(&runner));
    rig.console.fail_next(1000, 503);
    runner.discover().await;
    let said = runner.discovery_error().expect("said");
    assert!(said.starts_with("GitHub: "), "{said}");
    assert!(
        said.contains("Linux jobs do not run here now: the volume")
            && said.contains("of the job disks is not mounted"),
        "{said}"
    );
}

/// Without a job disks' folder nothing is looked at, and the Linux label sets are offered as always.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_a_job_disks_folder_nothing_is_looked_at_and_linux_jobs_are_offered_as_before() {
    let mut rig = Rig::new(3).await;
    let runner = job_disks_runner(&mut rig, None).await;
    assert!(!looked_at_job_disks(&runner), "a look without a folder");
    runner.discover().await;
    assert!(
        runner
            .sets()
            .iter()
            .any(|set| set.labels.contains(&"cf-2g".to_string())),
        "{:?}",
        runner.sets()
    );
    assert_eq!(runner.discovery_error(), None);
}

/// Looks whether the Runner runs macOS jobs, and waits for the look's answer.
fn looked(service: &TestService) {
    if let Some(look) = service.look_at_macos() {
        look.join().expect("the look");
    }
}

/// Whether the Runner serves a `cf-macos-gpu` label set.
fn serves_macos(service: &TestService) -> bool {
    service
        .sets()
        .iter()
        .any(|set| set.labels.iter().any(|label| label == "cf-macos-gpu"))
}

fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    sha2::Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// The manifest of the macOS image `v1` [`install_macos_image`] installs.
fn macos_manifest() -> String {
    let mut files = serde_json::Map::new();
    for name in cf_vmhost::macos::IMAGE_FILES {
        let bytes = format!("the bytes of {name}").into_bytes();
        files.insert(
            name.into(),
            json!({ "sha256": sha256_hex(&bytes), "size": bytes.len() }),
        );
    }
    json!({ "version": "v1", "macos_version": "26.0", "macos_build": "25A354",
        "runner_version": "2.330.0", "files": files })
    .to_string()
}

/// An installed macOS image `v1` in a store at `store`.
fn install_macos_image(store: &std::path::Path) {
    let bundle = store.with_file_name("bundle");
    std::fs::create_dir_all(&bundle).expect("a bundle");
    for name in cf_vmhost::macos::IMAGE_FILES {
        std::fs::write(bundle.join(name), format!("the bytes of {name}")).expect("a file");
    }
    std::fs::write(bundle.join("manifest.json"), macos_manifest()).expect("a manifest");
    cf_vmhost::macos::MacStore::new(store)
        .install(
            &bundle,
            "v1",
            &sha256_hex(macos_manifest().as_bytes()),
            Some("26.1"),
        )
        .expect("installed");
}

/// The store's volume is not mounted: `cf-macos-gpu` is not offered, and the report says why, not the log alone.
/// Once it is there with its image, the label is offered and the report names the image. Nothing is looked at more
/// often than every 30 seconds.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cf_macos_gpu_is_offered_only_while_the_store_is_mounted_with_its_image_and_the_report_says_why_not()
{
    let mut rig = Rig::new(3).await;
    let disks = tempfile::tempdir().expect("a folder");
    let volumes = disks.path().join("Volumes");
    std::fs::create_dir_all(&volumes).expect("volumes");
    let store = volumes.join("External/codefusion-runner/macos");
    let runner = macos_runner(&mut rig, &store, &volumes).await;
    looked(&runner);
    runner.discover().await;
    assert!(
        !serves_macos(&runner),
        "a store whose volume is not mounted was offered"
    );
    let status = serde_json::to_value(runner.status()).expect("a report");
    let macos = &status["status"]["macosGpu"];
    assert_eq!(macos["ok"], json!(false), "{macos}");
    let why = macos["why"].as_str().unwrap_or_default();
    assert!(
        why.contains(&format!(
            "the volume {} of the macOS store is not mounted",
            volumes.join("External").display()
        )),
        "{macos}"
    );
    assert!(macos.get("image").is_none(), "{macos}");

    // A plain folder where the volume would be is still no volume, even with an image in it.
    std::fs::create_dir_all(store.parent().expect("a parent")).expect("a plain folder");
    install_macos_image(&store);
    rig.later(Duration::from_secs(31));
    looked(&runner);
    runner.discover().await;
    assert!(
        !serves_macos(&runner),
        "a plain folder in place of the volume was offered"
    );

    // A store off the volumes, installed: offered, but not before the next look is due.
    let elsewhere = disks.path().join("internal/macos");
    std::fs::create_dir_all(elsewhere.parent().expect("a parent")).expect("a folder");
    install_macos_image(&elsewhere);
    let runner = macos_runner(&mut rig, &elsewhere, &volumes).await;
    looked(&runner);
    runner.discover().await;
    assert!(
        serves_macos(&runner),
        "a store that is there with its image was not offered"
    );
    let status = serde_json::to_value(runner.status()).expect("a report");
    assert_eq!(
        status["status"]["macosGpu"],
        json!({ "ok": true, "image": "v1 (macOS 26.0)" })
    );
    std::fs::remove_file(elsewhere.join("images/v1/verified")).expect("the mark");
    rig.later(Duration::from_secs(10));
    looked(&runner);
    runner.discover().await;
    assert!(serves_macos(&runner), "looked at again within 30 seconds");
    rig.later(Duration::from_secs(21));
    looked(&runner);
    runner.discover().await;
    assert!(
        !serves_macos(&runner),
        "an image no longer installed is still offered"
    );
    let status = serde_json::to_value(runner.status()).expect("a report");
    assert!(
        status["status"]["macosGpu"]["why"]
            .as_str()
            .is_some_and(|why| why.contains("not installed")),
        "{status}"
    );
}

/// A macOS store the system holds every open of (a privacy prompt nobody answers at the Mac's screen, a disk that
/// hangs; here a FIFO in place of the image's manifest, whose open waits for a writer) holds up neither the look nor
/// the Runner: the look returns at once, and once it has gone without an answer for its time, `cf-macos-gpu` is not
/// offered, the report says the store does not answer, and the Runner's other label sets are served. No second
/// look starts while it waits. Once the store answers, the next look offers the image again.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_macos_store_that_never_answers_holds_up_neither_the_look_nor_the_report() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut rig = Rig::new(3).await;
    let disks = tempfile::tempdir().expect("a folder");
    let volumes = disks.path().join("Volumes");
    std::fs::create_dir_all(&volumes).expect("volumes");
    let store = disks.path().join("internal/macos");
    std::fs::create_dir_all(store.parent().expect("a parent")).expect("a folder");
    install_macos_image(&store);
    let manifest = store.join("images/v1/manifest.json");
    std::fs::remove_file(&manifest).expect("the manifest");
    let fifo = std::ffi::CString::new(manifest.as_os_str().as_encoded_bytes()).expect("a path");
    // SAFETY: a path that ends in a NUL, and a mode.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0, "a FIFO");
    // The FIFO lets go of the open it holds once a writer opens it, so no thread of the test waits on it for good.
    let release = || {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&manifest);
    };
    let runner = Arc::new(macos_runner(&mut rig, &store, &volumes).await);

    let returned = {
        let runner = Arc::clone(&runner);
        let (done, ended) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = runner.look_at_macos();
            let _ = done.send(());
        });
        tokio::task::spawn_blocking(move || ended.recv_timeout(Duration::from_secs(15)).is_ok())
            .await
            .expect("a wait")
    };
    if !returned {
        release();
        panic!("a look at a macOS store that does not answer held up its caller");
    }
    let why = format!("the macOS store {} does not answer", store.display());
    let said = || {
        serde_json::to_value(runner.status()).expect("a report")["status"]["macosGpu"]["why"]
            .as_str()
            .map(str::to_string)
    };
    let mut silent = false;
    for _ in 0..150 {
        assert!(
            runner.look_at_macos().is_none(),
            "a second look started while the first waits"
        );
        if said().is_some_and(|said| said.contains(&why)) {
            silent = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    if !silent {
        release();
        panic!("a store that does not answer is not said to: {:?}", said());
    }
    runner.discover().await;
    assert!(!serves_macos(&runner), "a store that does not answer was offered");
    assert!(
        runner
            .sets()
            .iter()
            .any(|set| !set.labels.iter().any(|label| label == "cf-macos-gpu")),
        "the Runner's other label sets went with the macOS store"
    );
    let status = serde_json::to_value(runner.status()).expect("a report");
    assert_eq!(status["status"]["macosGpu"]["ok"], json!(false), "{status}");

    // The store answers: the held look ends with what it found, and the next one offers the image again.
    release();
    std::fs::remove_file(&manifest).expect("the FIFO");
    std::fs::write(&manifest, macos_manifest()).expect("the manifest");
    let mut offered = false;
    for _ in 0..100 {
        rig.later(Duration::from_secs(31));
        if let Some(look) = runner.look_at_macos() {
            look.join().expect("the look");
        }
        runner.discover().await;
        if serves_macos(&runner) {
            offered = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(offered, "a store that answers again was not offered");
    let status = serde_json::to_value(runner.status()).expect("a report");
    assert_eq!(
        status["status"]["macosGpu"],
        json!({ "ok": true, "image": "v1 (macOS 26.0)" })
    );
}

/// A store that answered, then holds the sweep of a later look (here a FIFO as a left job's owner file): the host
/// does not go on offering `cf-macos-gpu` on the answer from before, and looks again once the store lets go.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_macos_store_that_holds_a_later_looks_sweep_is_no_longer_offered() {
    use std::os::unix::fs::OpenOptionsExt as _;
    let mut rig = Rig::new(3).await;
    let disks = tempfile::tempdir().expect("a folder");
    let volumes = disks.path().join("Volumes");
    std::fs::create_dir_all(&volumes).expect("volumes");
    let store = disks.path().join("internal/macos");
    std::fs::create_dir_all(store.parent().expect("a parent")).expect("a folder");
    install_macos_image(&store);
    let runner = macos_runner(&mut rig, &store, &volumes).await;
    looked(&runner);
    runner.discover().await;
    assert!(serves_macos(&runner), "a store with its image was not offered");

    let left = cf_vmhost::macos::MacStore::new(&store).job("job-1");
    std::fs::create_dir_all(&left).expect("a left job");
    let owner = left.join(cf_vmhost::macos::OWNER_FILE);
    let fifo = std::ffi::CString::new(owner.as_os_str().as_encoded_bytes()).expect("a path");
    // SAFETY: a path that ends in a NUL, and a mode.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0, "a FIFO");
    let release = || {
        let _ = std::fs::OpenOptions::new()
            .write(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&owner);
    };
    rig.later(Duration::from_secs(31));
    let held = runner.look_at_macos().expect("a look");
    let mut withdrawn = false;
    for _ in 0..150 {
        let _ = runner.look_at_macos();
        runner.discover().await;
        if !serves_macos(&runner) {
            withdrawn = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // One open is not enough: it finds no reader while the look has not reached the FIFO yet, and a reader macOS
    // has not woken before the open is closed again waits on.
    for _ in 0..600 {
        if held.is_finished() {
            break;
        }
        release();
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(withdrawn, "a store that holds the sweep is still offered");
    assert!(held.is_finished(), "the look did not end once the store let go");
    held.join().expect("the look");
    std::fs::remove_dir_all(&left).expect("the left job");
    rig.later(Duration::from_secs(31));
    looked(&runner);
    runner.discover().await;
    assert!(
        serves_macos(&runner),
        "a store that lets go again was not offered"
    );
}

/// A host without macOS settings says nothing of macOS in its report.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_without_macos_settings_reports_nothing_of_macos() {
    let rig = Rig::new(3).await;
    let status = serde_json::to_value(rig.service.status()).expect("a report");
    assert!(status["status"].get("macosGpu").is_none(), "{}", status["status"]);
}

/// A vm-host that was killed leaves its macOS job's folder, the registration in it: the next look removes it, not
/// the Runner's next start. A job whose vm-host runs keeps its folder.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_macos_jobs_folder_its_killed_vm_host_left_is_removed_at_the_next_look() {
    let mut rig = Rig::new(3).await;
    let disks = tempfile::tempdir().expect("a folder");
    let volumes = disks.path().join("Volumes");
    std::fs::create_dir_all(&volumes).expect("volumes");
    let store = disks.path().join("internal/macos");
    std::fs::create_dir_all(store.parent().expect("a parent")).expect("a folder");
    install_macos_image(&store);
    let runner = macos_runner(&mut rig, &store, &volumes).await;
    looked(&runner);
    let jobs = cf_vmhost::macos::MacStore::new(&store);
    let killed = {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("a vm-host");
        let owner = cf_vmm::Owner::of(child.id()).expect("its start");
        child.kill().expect("killed");
        child.wait().expect("gone");
        owner
    };
    for (job, owner) in [
        ("job-1", killed),
        ("job-2", cf_vmm::Owner::this().expect("this test")),
    ] {
        let folder = jobs.job(job);
        std::fs::create_dir_all(folder.join(cf_vmhost::macos::SHARE)).expect("a share");
        std::fs::write(
            folder
                .join(cf_vmhost::macos::SHARE)
                .join(cf_vmhost::macos::JITCONFIG),
            "jit",
        )
        .expect("jit");
        std::fs::write(folder.join(cf_vmhost::macos::OWNER_FILE), owner.label()).expect("its owner");
    }
    rig.later(Duration::from_secs(31));
    looked(&runner);
    assert!(!jobs.job("job-1").exists(), "the killed vm-host's folder is left");
    assert!(jobs.job("job-2").exists(), "a running job's folder went");
}

/// The sweep runs whenever the store is there and this user's alone, not only while its image passes: a job's
/// machine and registration outlive an image that went bad. A store others may write is not swept.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_killed_vm_hosts_macos_folder_is_removed_while_the_image_fails_but_not_from_a_store_others_may_write()
 {
    use std::os::unix::fs::PermissionsExt as _;
    let mut rig = Rig::new(3).await;
    let disks = tempfile::tempdir().expect("a folder");
    let volumes = disks.path().join("Volumes");
    std::fs::create_dir_all(&volumes).expect("volumes");
    let store = disks.path().join("internal/macos");
    std::fs::create_dir_all(store.parent().expect("a parent")).expect("a folder");
    install_macos_image(&store);
    std::fs::remove_file(store.join("images/v1/verified")).expect("the mark");
    let runner = macos_runner(&mut rig, &store, &volumes).await;
    let jobs = cf_vmhost::macos::MacStore::new(&store);
    let killed = {
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("30")
            .spawn()
            .expect("a vm-host");
        let owner = cf_vmm::Owner::of(child.id()).expect("its start");
        child.kill().expect("killed");
        child.wait().expect("gone");
        owner
    };
    let leave = |job: &str| {
        let folder = jobs.job(job);
        std::fs::create_dir_all(&folder).expect("a folder");
        std::fs::write(folder.join(cf_vmhost::macos::OWNER_FILE), killed.label()).expect("its owner");
    };
    leave("job-1");
    looked(&runner);
    runner.discover().await;
    assert!(!serves_macos(&runner), "an image no longer verified is offered");
    assert!(!jobs.job("job-1").exists(), "left while the image fails");

    leave("job-2");
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o770)).expect("opened");
    rig.later(Duration::from_secs(31));
    looked(&runner);
    assert!(jobs.job("job-2").exists(), "swept a store others may write");
}

// ---- the console's settings, applied at once ----

/// The budget's numbers with at most `machines` machines at once.
fn at_most(settings: &Settings, machines: u32) -> Settings {
    settings
        .clone()
        .limited(&cf_budget::Limits {
            max_machines: Some(machines),
            ..cf_budget::Limits::default()
        })
        .expect("a budget")
}

/// Sends the console's `settings` command and says its result as `(ok, message)`.
async fn settings_command(rig: &Rig, args: Value) -> (Value, Value) {
    let id = rig.console.queue_command("settings", Some(args));
    until("the command's result", || {
        !results_of(&rig.console, &id).is_empty()
    })
    .await;
    let result = results_of(&rig.console, &id)[0].clone();
    (result["ok"].clone(), result["message"].clone())
}

/// A budget's number the files take at once applies at the next admission, with no start and nothing stopped:
/// fewer machines at once admit nothing new while the running machine is over them, and more admit at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_settings_change_applies_at_once_and_stops_nothing() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let first = rig.job_running().await;
    let before = rig.machines.settings();
    let fewer = at_most(&before, 1);
    rig.settings.applies(Changed::Live(Box::new(fewer.clone())));
    assert_eq!(
        settings_command(&rig, json!({"maxJobs": 1})).await,
        (
            json!(true),
            json!("the new settings apply now; machines that run keep what they were given")
        )
    );
    assert_eq!(rig.machines.settings(), fewer);
    assert!(!rig.service.restart_requested(), "no start");
    assert_eq!(rig.standing(), vec![first.clone()], "the running machine stays");
    assert_eq!(rig.machines.snapshot().budget.slots.len(), 1);
    until("no room offered", || !rig.github.offers_room(REPO)).await;
    let waits = rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    for _ in 0..3 {
        rig.service.discover().await;
        assert_eq!(
            rig.standing(),
            vec![first.clone()],
            "nothing new while one is all it may run"
        );
        assert!(!rig.github.offers_room_for(waits));
    }

    // More again: the job that waits gets a machine at the next decision, the first one still runs.
    rig.settings.applies(Changed::Live(Box::new(before.clone())));
    assert_eq!(
        settings_command(&rig, json!({"maxJobs": null})).await.0,
        json!(true)
    );
    assert_eq!(rig.machines.settings(), before);
    rig.settles("room for the job that waits", || {
        rig.github.offers_room_for(waits)
    })
    .await;
    rig.github.github_looks();
    rig.settles("a machine for the job that waited", || rig.standing().len() == 2)
        .await;
    assert!(rig.standing().contains(&first));
    assert!(!rig.service.restart_requested());
    assert_eq!(
        last_status(&rig.console)["open"],
        json!(true),
        "no hold for a start"
    );
}

/// What the files took but the budget refuses is said, the budget keeps its numbers, and the Runner starts again on
/// the files, which now say other settings than run.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_the_budget_refuses_are_said_and_the_budget_keeps_its_own() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let before = rig.machines.settings();
    let mut wrong = before.clone();
    wrong.cpu_overcommit_percent = 150;
    rig.settings.applies(Changed::Live(Box::new(wrong)));
    let (ok, message) = settings_command(&rig, json!({"cpuOvercommitPercent": 150})).await;
    assert_eq!(ok, json!(true));
    assert_eq!(
        message,
        json!(
            "the new settings are kept; the Runner starts again on them once no machine stands, as they could not apply at once: a CPU overcommit of 150% on a host that books vCPUs 1:1 (a Mac, or a trusted host)"
        )
    );
    assert_eq!(rig.machines.settings(), before);
    rig.settles("the restart", || rig.service.restart_requested())
        .await;
}

/// The same settings again change nothing and say so.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn settings_the_runner_runs_with_already_change_nothing() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let before = rig.machines.settings();
    rig.settings.applies(Changed::Unchanged);
    assert_eq!(
        settings_command(&rig, json!({"maxJobs": 2})).await,
        (json!(true), json!("the Runner runs with these settings already"))
    );
    assert_eq!(rig.machines.settings(), before);
    assert!(!rig.service.restart_requested());
}

/// Where each setting comes from, the host's value under the console's, and why the console's file is kept aside
/// reach the report's limits as the files say them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_says_where_each_setting_comes_from() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    let limits = rig.report()["limits"].clone();
    for key in ["sources", "hostValues", "consoleSettingsNotApplied"] {
        assert!(
            limits.get(key).is_none(),
            "nothing said: {key} left out: {limits}"
        );
    }
    rig.settings.tells(cf_daemon::update::SettingsSaid {
        sources: [
            ("maxJobs".to_string(), "console".to_string()),
            ("repos".to_string(), "host".to_string()),
            ("ciCpus".to_string(), "default".to_string()),
        ]
        .into(),
        host_values: [("maxJobs".to_string(), json!(3))].into(),
        not_applied: Some("max_jobs: between 1 and 32".into()),
    });
    let limits = rig.report()["limits"].clone();
    assert_eq!(
        limits["sources"],
        json!({"maxJobs": "console", "repos": "host", "ciCpus": "default"})
    );
    assert_eq!(limits["hostValues"], json!({"maxJobs": 3}));
    assert_eq!(
        limits["consoleSettingsNotApplied"],
        json!("max_jobs: between 1 and 32")
    );
}

// ---- the queue is read only while the host could act on it ----

/// How many times the queue of [`REPO`] was read: each read lists its queued runs once.
fn queue_reads(rig: &Rig) -> usize {
    rig.github
        .requests()
        .iter()
        .filter(|r| {
            r.line == format!("GET /repos/{REPO}/actions/runs")
                && r.query.iter().any(|(k, v)| k == "status" && v == "queued")
        })
        .count()
}

/// `seconds` pass on the Runner's clock, one at a time, and at each the service's loop asks whether a read of the
/// queue is due, as it does every second. Says the seconds (from 1) at which the queue was read.
async fn look_each_second(rig: &Rig, seconds: u64) -> Vec<u64> {
    let mut reads = Vec::new();
    for second in 1..=seconds {
        rig.later(Duration::from_secs(1));
        let before = queue_reads(rig);
        rig.service.look_at_queue_if_due().await;
        if queue_reads(rig) > before {
            reads.push(second);
        }
    }
    reads
}

/// A host serving [`REPO`] whose scale set has its session and offers room, read once by its discovery. Its clock
/// stands still but for what the test moves it by ([`TestClock::hold`]): the reads are counted in the Runner's
/// seconds, and the discovery's read is second 0 however long the host took to open.
async fn open_host(machines: u32) -> Rig {
    let rig = Rig::new(machines).await;
    rig.clock.hold();
    rig.service.discover().await;
    rig.settles("the scale set offers room", || rig.github.offers_room(REPO))
        .await;
    assert_eq!(queue_reads(&rig), 1, "the discovery read the queue");
    rig
}

async fn closes(rig: &Rig, what: &str) {
    rig.settles(what, || rig.machines.room_now().is_none()).await;
}

async fn opens(rig: &Rig, what: &str) {
    rig.settles(what, || rig.machines.room_now() == Some(true)).await;
}

/// The host is open or not, and no size fits on it, and no poll offers room.
async fn no_room(rig: &Rig, what: &str) {
    rig.settles(what, || {
        rig.machines.room_now() != Some(true) && rig.service.sets().iter().all(|set| set.room_since.is_none())
    })
    .await;
}

fn short_of_memory(rig: &Rig, short: bool) {
    let available = if short {
        rig.parts.settings.away.floor_bytes + (1 << 30)
    } else {
        64 << 30
    };
    rig.machines
        .with_host(|host| host.set(|reading| reading.available_bytes = available));
}

// added: an open host with room reads the queue every minute, exactly as before: ten reads in ten minutes, a minute
// apart, after the discovery's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_open_host_with_room_reads_the_queue_every_minute_as_before() {
    let rig = open_host(2).await;
    let reads = look_each_second(&rig, 600).await;
    assert_eq!(reads, (1..=10).map(|k| k * 60).collect::<Vec<_>>());
    assert_eq!(queue_reads(&rig), 11);
}

/// [`look_each_second`] on a host whose only room is the kept machine: the seconds the service's clock moved between
/// each read and the one before, as it stamped them. The clock is the wall's plus the time the test moved it, so a
/// slow machine's looks take part of a second each, and a read may come at the 599th look; it never comes less than
/// ten minutes after the last read by that clock.
async fn kept_reads(rig: &Rig, seconds: u64) -> Vec<Duration> {
    let mut last = rig.service.queue_read_at().expect("read before");
    let mut gaps = Vec::new();
    for _ in 0..seconds {
        if look_each_second(rig, 1).await.is_empty() {
            continue;
        }
        let at = rig.service.queue_read_at().expect("a read");
        let gap = at.duration_since(last).expect("later");
        assert!(gap >= Duration::from_secs(600), "{gap:?} after the last read");
        gaps.push(gap);
        last = at;
    }
    gaps
}

/// A host serving [`REPO`] with its deploy sets that keeps one cf-deploy and runs no cf-4g, with a cf-2g job
/// running: full but for the kept machine, which the deploy set alone offers.
async fn full_but_for_the_kept_machine() -> Rig {
    let mut settings = settings_for(2);
    settings.deploy_reserve = [1, 0];
    settings.vcpus[1] = settings.away.cpus + 1;
    let mut rig = Rig::with_settings(settings).await;
    rig.configure(|config| config.policy.deploy_sets = true).await;
    rig.clock.hold();
    rig.service.discover().await;
    sessions_for(&rig, 2).await;
    rig.job_running().await;
    rig.settles("room for deploys alone", || {
        rig.github.offers_room(REPO) && !rig.github.offers_room_to(REPO, &["self-hosted", "cf-2g"])
    })
    .await;
    assert_eq!(rig.machines.room_now(), Some(false));
    rig
}

// added: a full host whose only room is the kept machine reads the queue every ten minutes, not every minute: a
// deploy of labels no workflow on main names gets its set from that read, and runs in the kept machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_kept_machine_alone_reads_the_queue_every_ten_minutes_and_a_branchs_deploy_gets_its_set() {
    let rig = full_but_for_the_kept_machine().await;
    let before = queue_reads(&rig);
    let reads = kept_reads(&rig, 1200).await;
    assert_eq!(reads.len(), 2, "{reads:?}");
    assert_eq!(queue_reads(&rig), before + 2);

    rig.github.queue_job_at(
        REPO,
        &["self-hosted", "cf-deploy", PR_LABEL],
        "deploy",
        "refs/heads/release",
    );
    assert_eq!(
        kept_reads(&rig, 600).await.len(),
        1,
        "the next read, ten minutes after the last"
    );
    serving(&rig, PR_LABEL).await;
    rig.settles("a machine for the branch's deploy", || {
        rig.github.github_looks();
        rig.standing().len() == 2
    })
    .await;
}

// added: a deploy GitHub holds back from a full host whose only room is the kept machine gets an Actions runner of its
// own from the next read, ten minutes after the last, and it starts in the kept machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deploy_github_holds_back_from_the_kept_machine_gets_one_of_its_own_at_the_ten_minute_read() {
    let rig = full_but_for_the_kept_machine().await;
    let job = hold(&rig, &[&["cf-deploy"]]).await[0];
    let deploy_runners = || {
        rig.github
            .plain_runners()
            .into_iter()
            .filter(|(_, _, labels)| labels.iter().any(|label| label == "cf-deploy"))
            .count()
    };
    assert_eq!(kept_reads(&rig, 600).await.len(), 1, "one read in ten minutes");
    rig.settles("an Actions runner of its own for the deploy", || {
        deploy_runners() == 1
    })
    .await;
    rig.settles("its machine beside the cf-2g job's", || rig.standing().len() == 2)
        .await;
    assert_eq!(
        rig.github.job_state(job),
        Some(JobState::Available),
        "still GitHub's to hand out"
    );
}

// added: a paused host reads nothing of the queue, by its looks or by a discovery, and says no job is held back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_host_reads_no_queue() {
    let rig = open_host(2).await;
    rig.console.pause(true);
    closes(&rig, "paused").await;
    assert_eq!(look_each_second(&rig, 600).await, Vec::<u64>::new());
    let workflows = rig.github.count("/contents/.github/workflows");
    rig.service.discover().await;
    assert!(
        rig.github.count("/contents/.github/workflows") > workflows,
        "the discovery reads the workflows"
    );
    assert_eq!(queue_reads(&rig), 1, "and not the queue");
    assert_eq!(rig.service.sets().len(), 1, "main's set is served still");
}

// added: a host on its battery, or closed by any other hold, reads nothing of the queue.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_on_its_battery_reads_no_queue() {
    let rig = open_host(2).await;
    rig.machines
        .with_host(|host| host.set(|reading| reading.on_battery = true));
    closes(&rig, "on its battery").await;
    assert_eq!(look_each_second(&rig, 300).await, Vec::<u64>::new());
    assert_eq!(queue_reads(&rig), 1);
}

// added: a host whose machines fill it reads nothing of the queue while they do.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_host_reads_no_queue() {
    let rig = open_host(1).await;
    let runner = rig.job_running().await;
    rig.settles("full", || rig.machines.room_now() == Some(false))
        .await;
    rig.settles("no poll offers room", || {
        rig.service.sets().iter().all(|set| set.room_since.is_none())
    })
    .await;
    let before = queue_reads(&rig);
    assert_eq!(look_each_second(&rig, 300).await, Vec::<u64>::new());
    assert_eq!(queue_reads(&rig), before);

    // Its job ends: the next look reads at once, more than a minute after the last read.
    rig.finish(&runner, "succeeded");
    opens(&rig, "a free slot").await;
    assert_eq!(look_each_second(&rig, 1).await, vec![1]);
}

// added: a host that comes back to room reads at once, and one that goes from room to none and back reads no more
// often than once a minute.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_that_comes_back_reads_at_once_and_a_flapping_one_once_a_minute_at_most() {
    let rig = open_host(2).await;
    short_of_memory(&rig, true);
    no_room(&rig, "short of memory").await;
    assert_eq!(look_each_second(&rig, 180).await, Vec::<u64>::new());
    short_of_memory(&rig, false);
    opens(&rig, "room again").await;
    assert_eq!(look_each_second(&rig, 1).await, vec![1], "at once");

    // Ten seconds without room, ten with, for five minutes.
    let mut reads = vec![0];
    let mut at = 0;
    for _ in 0..15 {
        short_of_memory(&rig, true);
        no_room(&rig, "short").await;
        assert_eq!(look_each_second(&rig, 10).await, Vec::<u64>::new());
        at += 10;
        short_of_memory(&rig, false);
        opens(&rig, "room").await;
        reads.extend(look_each_second(&rig, 10).await.into_iter().map(|s| at + s));
        at += 10;
    }
    for pair in reads.windows(2) {
        assert!(pair[1] - pair[0] >= 60, "{reads:?}");
    }
    // Room stands from the 51st to the 60th second of each minute: read at the minute, never sooner.
    assert_eq!(reads, vec![0, 60, 120, 180, 240, 300], "{reads:?}");
}

// added: the rate limit GitHub named still holds the queue back on an open host with room.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_rate_limited_installations_queue_is_not_read_on_an_open_host() {
    let rig = open_host(2).await;
    rig.github.fail_until_recovered(
        &format!("GET /repos/{REPO}/actions/runs"),
        rate_limited(Some(&reset_in(10 * 60))),
    );
    let reads = look_each_second(&rig, 60).await;
    assert_eq!(reads, vec![60], "refused once: {reads:?}");
    assert_eq!(look_each_second(&rig, 300).await, Vec::<u64>::new());
    assert!(rig.machines.room_now() == Some(true), "open with room");
}

// added: a held job is still taken after a pause: the paused host reads nothing and starts nothing, and once it is
// resumed its queue is read at once and the job gets an Actions runner of its own when its room has stood two
// minutes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_held_job_is_taken_after_the_host_is_paused_and_resumed() {
    let rig = Rig::new(2).await;
    held_job(&rig).await;
    rig.console.pause(true);
    closes(&rig, "paused").await;
    rig.settles("no poll offers room", || {
        rig.service.sets().iter().all(|set| set.room_since.is_none())
    })
    .await;
    let before = queue_reads(&rig);
    look_each_second(&rig, 300).await;
    assert_eq!(queue_reads(&rig), before, "nothing read while paused");
    assert_eq!(own_runners(&rig), Vec::<String>::new());
    let status = rig.report()["status"].clone();
    assert_eq!(status["open"], json!(false));
    assert_eq!(
        status.get("heldJobs"),
        None,
        "no stale count, and no claim of none"
    );

    rig.console.pause(false);
    opens(&rig, "resumed").await;
    rig.settles("the poll offers room again", || {
        rig.service.sets().iter().any(|set| set.room_since.is_some())
    })
    .await;
    assert_eq!(look_each_second(&rig, 1).await, vec![1], "read at once");
    look_each_second(&rig, 125).await;
    assert_eq!(own_runners(&rig).len(), 1, "an Actions runner of its own");
    assert_eq!(rig.report()["status"]["heldJobs"][0]["jobs"], json!(1));
}

// added: the jobs GitHub held back are not named once the host has no room, though no look at the queue came since.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_jobs_are_not_named_once_the_host_has_no_room() {
    let rig = Rig::new(3).await;
    held_jobs(&rig, &[&["self-hosted", "cf-2g"], &["self-hosted", "cf-2g"]]).await;
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    assert_eq!(rig.report()["status"]["heldJobs"][0]["jobs"], json!(2));
    // The Actions runner of its own runs one and goes: none waits for a job.
    let own = the_own_runner(&rig).await;
    rig.github.runner_online(&own);
    rig.github.start_job(&own);
    rig.finish(&own, "succeeded");
    rig.settles("its machine gone", || !rig.standing().contains(&own))
        .await;
    short_of_memory(&rig, true);
    no_room(&rig, "short of memory").await;
    assert_eq!(
        rig.report()["status"]["heldJobs"][0]["jobs"],
        json!(2),
        "as the last read found them"
    );
    // The service's next second: a look at once, which reads nothing and names none.
    let before = queue_reads(&rig);
    look_each_second(&rig, 1).await;
    assert_eq!(queue_reads(&rig), before);
    assert_eq!(rig.report()["status"].get("heldJobs"), None);
}

// added: the report names each installation's rate limit as GitHub's latest answer said it, none before any answer,
// and the console takes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_names_the_installations_rate_limit_as_github_last_said_it() {
    let rig = Rig::new(2).await;
    assert_eq!(
        rig.report()["status"].get("githubRateLimits"),
        None,
        "no answer yet"
    );
    let reset = rig.github.now_epoch() + 1800;
    rig.github
        .set_rate_headers(Some(["4321", "5000", &reset.to_string()]));
    rig.service.discover().await;
    let limits = rig.report()["status"]["githubRateLimits"].clone();
    let installation = limits[0]["installation"].as_i64().expect("an ID");
    let reset_at = time::OffsetDateTime::from_unix_timestamp(reset)
        .expect("a date")
        .format(&time::format_description::well_known::Rfc3339)
        .expect("formatted");
    assert_eq!(
        limits,
        json!([{
            "installation": installation,
            "remaining": 4321,
            "limit": 5000,
            "resetAt": reset_at,
        }])
    );
    rig.github
        .set_rate_headers(Some(["17", "5000", &(reset + 60).to_string()]));
    rig.service.discover().await;
    assert_eq!(
        rig.report()["status"]["githubRateLimits"][0]["remaining"],
        json!(17)
    );
    rig.settles("the console took it", || {
        rig.console
            .reports()
            .last()
            .is_some_and(|r| r["status"]["githubRateLimits"][0]["remaining"] == json!(17))
    })
    .await;
    // Once its reset passed, the calls it counted are back: it is not repeated.
    rig.later(Duration::from_secs(1861));
    assert_eq!(rig.report()["status"].get("githubRateLimits"), None);
}

/// A headless host of [`cf_daemon::testing::TEST_MAC`]'s size whose file says `cpu_overcommit_percent: 150`.
fn overcommitting() -> Settings {
    Settings::for_headless(cf_daemon::testing::TEST_MAC, 16)
        .limited(&cf_budget::Limits {
            cpu_overcommit_percent: Some(150),
            ..cf_budget::Limits::default()
        })
        .expect("a headless host may overcommit")
}

// added: the report says the CPU overcommit the host runs with: what its file says where it may overcommit, 100 where
// the file says nothing, on a Mac, and on a trusted host, which runs one machine on its CPUs. With it, the wait limit
// in force: the file's or 40 where the host overcommits, else 100, which stops nothing. Only the overcommit can be changed through
// `settings`, and only on a headless host that may overcommit.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_says_the_cpu_overcommit_in_force() {
    let waiting_60 = Settings::for_headless(cf_daemon::testing::TEST_MAC, 16)
        .limited(&cf_budget::Limits {
            cpu_overcommit_percent: Some(150),
            overcommit_wait_percent: Some(60),
            ..cf_budget::Limits::default()
        })
        .expect("a headless host may overcommit");
    // 105% of 16 CPUs rounds down to 16 vCPUs: the file says an overcommit, but the host books 1:1.
    let rounds_to_none = Settings::for_headless(cf_daemon::testing::TEST_MAC, 16)
        .limited(&cf_budget::Limits {
            cpu_overcommit_percent: Some(105),
            ..cf_budget::Limits::default()
        })
        .expect("a headless host may overcommit");
    assert!(!rounds_to_none.overcommits());
    for (what, settings, percent, wait, configurable) in [
        ("a headless host at 150", overcommitting(), 150, 40, true),
        (
            "a headless host at 105, booking 1:1",
            rounds_to_none,
            105,
            100,
            true,
        ),
        (
            "a headless host at 150 waiting up to 60%",
            waiting_60,
            150,
            60,
            true,
        ),
        (
            "a headless host whose file says nothing",
            Settings::for_headless(cf_daemon::testing::TEST_MAC, 16),
            100,
            100,
            true,
        ),
        ("a Mac", settings_for(2), 100, 100, false),
        (
            "a trusted host",
            overcommitting().one_at_a_time(16),
            100,
            100,
            false,
        ),
    ] {
        let rig = Rig::with_settings(settings).await;
        let report = rig.report();
        assert_eq!(report["status"]["cpuOvercommitPercent"], json!(percent), "{what}");
        assert_eq!(report["status"]["overcommitWaitPercent"], json!(wait), "{what}");
        let limits = report["limits"].as_object().expect("the report's limits");
        assert_eq!(
            limits.get("cpuOvercommitPercent").cloned(),
            configurable.then_some(json!(percent)),
            "{what}"
        );
        assert!(!limits.contains_key("overcommitWaitPercent"), "{what}");
        rig.settles("the console took it", || {
            rig.console
                .reports()
                .last()
                .is_some_and(|r| r["status"]["cpuOvercommitPercent"] == json!(percent))
        })
        .await;
    }
}

// added: the report says how long a job that cannot start yet holds the host, in whole seconds, as the host runs
// with it: 120 where the file says nothing, 0 and 300 where it says so. It is not a limit of the `settings` command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_says_the_hold_in_force() {
    for (what, seconds, said) in [
        ("a host whose file says nothing", None, 120),
        ("a host that holds nothing", Some(0), 0),
        ("a host at the most", Some(300), 300),
    ] {
        let settings = match seconds {
            None => settings_for(2),
            Some(seconds) => settings_for(2)
                .limited(&cf_budget::Limits {
                    hold_wait: Some(Millis::secs(seconds)),
                    ..cf_budget::Limits::default()
                })
                .expect("a hold of 0 to 300 s"),
        };
        let rig = Rig::with_settings(settings).await;
        let report = rig.report();
        let status = report["status"].as_object().expect("the report's status");
        assert_eq!(status.get("holdSeconds"), Some(&json!(said)), "{what}");
        assert_eq!(
            serde_json::to_string(&status["holdSeconds"]).expect("json"),
            said.to_string(),
            "{what}: a whole number"
        );
        let limits = report["limits"].as_object().expect("the report's limits");
        assert!(!limits.contains_key("holdSeconds"), "{what}: not a limit");
        rig.settles("the console took it", || {
            rig.console
                .reports()
                .last()
                .is_some_and(|r| r["status"]["holdSeconds"] == json!(said))
        })
        .await;
    }
}

// added: a host keeping a machine for deploys says the CPU overcommit, the hold and its reserve side by side in its
// status, none of them a limit of the `settings` command.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_says_the_overcommit_the_hold_and_the_reserve_side_by_side() {
    let mut settings = settings_for(2);
    settings.deploy_reserve = [1, 0];
    settings.vcpus[1] = settings.away.cpus + 1;
    let rig = Rig::with_settings(settings).await;
    let report = rig.report();
    let status = report["status"].as_object().expect("the report's status");
    assert_eq!(status.get("cpuOvercommitPercent"), Some(&json!(100)));
    assert_eq!(status.get("holdSeconds"), Some(&json!(120)));
    assert_eq!(
        status.get("deployReserve"),
        Some(&json!([{"size": "cf-deploy", "kept": 1, "free": 1}]))
    );
    let limits = report["limits"].as_object().expect("the report's limits");
    for key in ["cpuOvercommitPercent", "holdSeconds", "deployReserve"] {
        assert!(!limits.contains_key(key), "{key} is not a limit");
    }
    rig.settles("the console took all three", || {
        rig.console.reports().last().is_some_and(|r| {
            r["status"]["cpuOvercommitPercent"] == json!(100)
                && r["status"]["holdSeconds"] == json!(120)
                && r["status"]["deployReserve"][0]["kept"] == json!(1)
        })
    })
    .await;
}

// added: the report counts the Runner's REST calls of GitHub per credential and group since it started: totals that
// only grow from report to report while `since` stays, and the console takes them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_report_counts_the_rest_calls_per_credential_and_group_and_they_only_grow() {
    let rig = Rig::new(2).await;
    rig.service.discover().await;
    let first = rig.report()["status"]["githubCalls"].clone();
    let since = first["since"].as_str().expect("since").to_string();
    assert!(
        time::OffsetDateTime::parse(&since, &time::format_description::well_known::Rfc3339).is_ok(),
        "{since}"
    );
    let line = |calls: &Value, group: &str| {
        calls["counts"]
            .as_array()
            .expect("counts")
            .iter()
            .find(|c| c["credential"] == "installation" && c["group"] == group)
            .cloned()
            .unwrap_or_else(|| panic!("no {group} line in {calls}"))
    };
    let repositories = line(&first, "repositories");
    assert!(repositories["id"].is_i64(), "{repositories}");
    assert!(repositories["counted"].as_u64() >= Some(1), "{repositories}");
    rig.service.discover().await;
    let second = rig.report()["status"]["githubCalls"].clone();
    assert_eq!(second["since"], json!(since), "since stays while the Runner runs");
    for c in first["counts"].as_array().expect("counts") {
        let after = line(&second, c["group"].as_str().expect("a group"));
        for total in ["counted", "notModified", "refused"] {
            assert!(after[total].as_u64() >= c[total].as_u64(), "{c} then {after}");
        }
    }
    assert!(
        line(&second, "repositories")["counted"].as_u64() > repositories["counted"].as_u64(),
        "the second discovery read the repositories again"
    );
    rig.settles("the console took it", || {
        rig.console
            .reports()
            .last()
            .is_some_and(|r| r["status"]["githubCalls"]["since"] == json!(since))
    })
    .await;
}

// added: a host that reads no queue still drops the label sets of queued jobs of a repository it no longer serves: a
// discovery leaves out only the queue, not what the read of the repositories says.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_paused_host_drops_the_queued_sets_of_a_repository_it_no_longer_serves() {
    let rig = Rig::new(2).await;
    under_way_elsewhere(&rig, REPO, &["self-hosted", "cf-2g", PR_LABEL]);
    rig.service.discover().await;
    serving(&rig, PR_LABEL).await;
    rig.console.pause(true);
    closes(&rig, "paused").await;
    let reads = queue_reads(&rig);
    // The repository turns public, which this host does not serve.
    rig.github.add_repo(REPO, false);
    rig.service.discover().await;
    assert_eq!(queue_reads(&rig), reads, "no queue read");
    rig.settles("neither main's set nor the queued job's", || {
        rig.service.sets().is_empty()
    })
    .await;
}

// ---- the sessions a stop ends, and those a start finds ----

/// A host serving two repositories, each with its scale set and its session, the pump stopped.
async fn two_sessions() -> Rig {
    const OTHER: &str = "org/other";
    let mut rig = Rig::new(3).await;
    rig.github.add_repo(OTHER, true);
    rig.github.set_workflow(OTHER, "ci.yml", WORKFLOW);
    rig.service.discover().await;
    until("a session for each repository's scale set", || {
        let sets = rig.github.scale_sets();
        sets.len() == 2
            && sets
                .iter()
                .all(|s| s.has_session && recorded_session(&rig, &s.name).is_some())
    })
    .await;
    rig.stop_pump().await;
    rig
}

/// A stop leaves no session open at GitHub, and ends them all at once: GitHub taking 3 s for each delete does not
/// make two of them take 6.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_leaves_no_session_open_and_ends_them_all_at_once() {
    let rig = two_sessions().await;
    rig.github.delay(
        "DELETE /svc/_apis/runtime/runnerscalesets/",
        Duration::from_secs(3),
        2,
    );
    let began = std::time::Instant::now();
    rig.service.shutdown().await;
    let took = began.elapsed();
    assert!(
        rig.github.scale_sets().iter().all(|s| !s.has_session),
        "a session stayed open: {:?}",
        rig.github.scale_sets()
    );
    assert!(took < Duration::from_millis(5500), "the stop took {took:?}");
}

/// The record of the open session of the scale set `name`, as the Runner left it on disk: none when there is none.
fn recorded(rig: &Rig, name: &str) -> Option<Value> {
    let path = cf_daemon::sessions::sessions_dir(rig.folder.path()).join(format!("{name}.json"));
    let bytes = std::fs::read(path).ok()?;
    Some(serde_json::from_slice(&bytes).unwrap_or(Value::Null))
}

/// The id of the session GitHub has open for the scale set `set`, if any, as the Runner recorded it.
fn recorded_session(rig: &Rig, name: &str) -> Option<String> {
    recorded(rig, name).and_then(|record| record["sessionId"].as_str().map(str::to_string))
}

/// Requests to end a session of the scale set `set` that reached GitHub.
fn session_deletes(rig: &Rig, set: i64) -> Vec<String> {
    let prefix = format!("DELETE /svc/_apis/runtime/runnerscalesets/{set}/sessions/");
    rig.github
        .requests()
        .into_iter()
        .filter(|r| r.line.starts_with(&prefix))
        .map(|r| r.line)
        .collect()
}

/// Whatever GitHub answers a stop's deletes, the stop ends within its bound and in order, and a session GitHub did not
/// end stays recorded for the Runner that starts next.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_ends_within_its_bound_whatever_github_answers() {
    // Each row: what GitHub does with the delete, whether the session is gone after the stop.
    type Fault = Box<dyn Fn(&FakeGithub, i64)>;
    let rows: Vec<(&str, Fault, bool)> = vec![
        ("answers at once", Box::new(|_, _| {}), true),
        (
            "answers slowly",
            Box::new(|github, _| {
                github.delay(
                    "DELETE /svc/_apis/runtime/runnerscalesets/",
                    Duration::from_secs(3),
                    1,
                );
            }),
            true,
        ),
        (
            "had it no more (404)",
            Box::new(|github, set| github.lose_session(set)),
            true,
        ),
        (
            "fails (500)",
            Box::new(|github, _| {
                github.fail_until_recovered(
                    "DELETE /svc/_apis/runtime/runnerscalesets/",
                    Reply::text(500, "broken"),
                );
            }),
            false,
        ),
        (
            "never answers",
            Box::new(|github, _| {
                github.delay(
                    "DELETE /svc/_apis/runtime/runnerscalesets/",
                    Duration::from_secs(60),
                    1,
                );
            }),
            false,
        ),
    ];
    for (what, fault, ended) in rows {
        // As long as the program gives a call, well beyond the stop's bound. With both as long, a call that gave up
        // just before the stop did was sent again.
        let mut rig = Rig::new(2).await;
        rig.answered_within(Duration::from_secs(30)).await;
        let rig = rig.opened().await;
        let set = rig.github.scale_sets()[0].clone();
        let session = recorded_session(&rig, &set.name).expect("the open session is recorded");
        fault(&rig.github, set.id);
        let reports = rig.console.reports().len();
        let began = std::time::Instant::now();
        rig.service.shutdown().await;
        let took = began.elapsed();
        assert!(
            took < cf_daemon::SESSIONS_END_WITHIN + Duration::from_millis(1500),
            "{what}: the stop took {took:?}"
        );
        assert!(
            rig.console.reports().len() > reports,
            "{what}: the last report was sent"
        );
        let last = rig.console.reports().last().cloned().expect("a last report");
        assert_eq!(last["status"]["reason"], json!("draining"), "{what}");
        // One delete, not one from the listener and one from the stop; a 500 is tried again as every call is.
        if what != "fails (500)" {
            assert_eq!(session_deletes(&rig, set.id).len(), 1, "{what}");
        }
        if ended {
            assert!(!rig.github.scale_sets()[0].has_session, "{what}");
            assert_eq!(
                recorded(&rig, &set.name),
                None,
                "{what}: the record went with the session"
            );
        } else {
            assert_eq!(
                recorded_session(&rig, &set.name),
                Some(session),
                "{what}: the record stays for the Runner that starts next"
            );
        }
        rig.github.recover("DELETE /svc/_apis/runtime/runnerscalesets/");
    }
}

/// A session that opens while the stop is under way is ended too: the listener asked for it just before.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_session_opened_a_moment_before_the_stop_is_ended_too() {
    let mut rig = Rig::new(2).await;
    rig.console.slow_next("session/open", Duration::from_millis(500));
    rig.service.discover().await;
    until("the listener's open waits at the console", || {
        rig.console.slowed() == 1
    })
    .await;
    rig.stop_pump().await;
    rig.service.shutdown().await;
    until("the opened session is ended", || {
        rig.github.scale_sets().iter().all(|s| !s.has_session)
    })
    .await;
    let set = rig.github.scale_sets()[0].clone();
    assert_eq!(session_opens(&rig), [1], "it did open");
    assert_eq!(recorded(&rig, &set.name), None);
}

/// A stop while the listener waits in GitHub's long poll does not wait for the poll to end.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_during_the_long_poll_ends_the_session_at_once() {
    let rig = Rig::with_session().await;
    rig.github.set_poll_timeout(Duration::from_secs(60));
    let polls = rig.github.count("/messages");
    until("a long poll waits", || rig.github.count("/messages") > polls).await;
    let began = std::time::Instant::now();
    rig.service.shutdown().await;
    let took = began.elapsed();
    assert!(took < Duration::from_secs(2), "the stop took {took:?}");
    assert!(!rig.github.scale_sets()[0].has_session);
}

/// One scale set whose session GitHub will not end does not keep the other's from ending.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn two_scale_sets_whose_one_delete_fails_still_end_the_other() {
    let rig = two_sessions().await;
    let sets = rig.github.scale_sets();
    let (broken, fine) = (&sets[0], &sets[1]);
    rig.github.fail_until_recovered(
        &format!(
            "DELETE /svc/_apis/runtime/runnerscalesets/{}/sessions/",
            broken.id
        ),
        Reply::text(500, "broken"),
    );
    rig.service.shutdown().await;
    let after = rig.github.scale_sets();
    let has = |id: i64| after.iter().find(|s| s.id == id).expect("set").has_session;
    assert!(!has(fine.id), "the other is ended");
    assert!(has(broken.id), "GitHub kept this one");
    assert_eq!(recorded(&rig, &fine.name), None);
    assert!(
        recorded_session(&rig, &broken.name).is_some(),
        "recorded for the next start"
    );
}

/// A Runner that died with its session open (power lost, killed, its stop ran out of time): the next one ends that
/// session first, then opens its own at once, without waiting for GitHub to drop it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_ends_the_session_a_runner_before_left_open_and_opens_its_own() {
    let mut rig = Rig::with_session().await;
    let set = rig.github.scale_sets()[0].clone();
    let old = recorded_session(&rig, &set.name).expect("recorded");
    rig.restart().await;
    rig.service.discover().await;
    until("a session of the new Runner's own", || {
        recorded_session(&rig, &set.name).is_some_and(|now| now != old)
            && rig.github.scale_sets()[0].has_session
    })
    .await;
    assert_eq!(
        session_deletes(&rig, set.id),
        [format!(
            "DELETE /svc/_apis/runtime/runnerscalesets/{}/sessions/{old}",
            set.id
        )]
    );
    assert_eq!(session_opens(&rig), [2], "no open was refused");
    assert_eq!(rig.service.sets()[0].error, None);
}

/// A Runner that died once GitHub had ended its session but before the record went: the next one's delete finds
/// nothing (404), which is fine, and the record goes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_whose_recorded_session_github_has_no_more_forgets_it_and_opens_its_own() {
    let mut rig = Rig::with_session().await;
    let set = rig.github.scale_sets()[0].clone();
    let record = recorded(&rig, &set.name).expect("recorded");
    let old = recorded_session(&rig, &set.name).expect("recorded");
    rig.service.shutdown().await;
    assert!(!rig.github.scale_sets()[0].has_session);
    rig.restart_after(|rig| {
        let dir = cf_daemon::sessions::sessions_dir(rig.folder.path());
        std::fs::write(dir.join(format!("{}.json", set.name)), record.to_string()).expect("the record back");
    })
    .await;
    rig.service.discover().await;
    until("a session of the new Runner's own", || {
        recorded_session(&rig, &set.name).is_some_and(|now| now != old)
    })
    .await;
    assert_eq!(
        session_deletes(&rig, set.id).len(),
        2,
        "the stop's, then the start's that found nothing"
    );
    assert_eq!(rig.service.sets()[0].error, None);
}

/// A recorded session the start cannot end does not keep the start from going on: the open is tried as before, and
/// what the console's page says names both why the open waits and why the end failed. A failure that passes is
/// tried again within the start's bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_recorded_session_the_start_cannot_end_does_not_keep_it_from_going_on() {
    // Each row: GitHub's answer to the delete, how many times, whether the session ends at the start.
    let rows: Vec<(&str, u16, usize, bool)> = vec![
        ("refused (401)", 401, usize::MAX, false),
        ("refused (403)", 403, usize::MAX, false),
        ("failing (500)", 500, usize::MAX, false),
        ("failing once (500), then ended", 500, 1, true),
    ];
    for (what, status, times, ends) in rows {
        let mut rig = Rig::with_session().await;
        let set = rig.github.scale_sets()[0].clone();
        let old = recorded_session(&rig, &set.name).expect("recorded");
        let matcher = format!(
            "DELETE /svc/_apis/runtime/runnerscalesets/{}/sessions/{old}",
            set.id
        );
        rig.restart_after(|rig| rig.github.fail(&matcher, Reply::text(status, "no"), times))
            .await;
        rig.service.discover().await;
        if ends {
            until("a session of the new Runner's own", || {
                recorded_session(&rig, &set.name).is_some_and(|now| now != old)
            })
            .await;
            assert_eq!(rig.service.sets()[0].error, None, "{what}");
            continue;
        }
        until("the page says why the listener waits", || {
            rig.service.sets()[0]
                .error
                .as_deref()
                .is_some_and(|error| error.contains("still open") && error.contains("could not be ended"))
        })
        .await;
        let error = rig.service.sets()[0].error.clone().expect("error");
        assert!(error.contains("waited "), "{what}: {error}");
        // Once GitHub drops the old session, the listener's next try opens a session as before.
        rig.github.recover(&matcher);
        rig.github.lose_session(set.id);
        until("a session of the new Runner's own", || {
            recorded_session(&rig, &set.name).is_some_and(|now| now != old)
                && rig.github.scale_sets()[0].has_session
        })
        .await;
        assert_eq!(rig.service.sets()[0].error, None, "{what}");
    }
}

/// A record that is no record (cut short, empty, not JSON, of a newer shape) is passed over and left as it is, and the
/// start goes on as a Runner that found none: it waits for GitHub to drop the old session, then opens its own, whose
/// record replaces the damaged one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_record_that_is_no_record_is_passed_over_and_never_keeps_the_runner_from_starting() {
    type Damage = Box<dyn Fn(&str) -> Vec<u8>>;
    let rows: Vec<(&str, Damage)> = vec![
        ("empty", Box::new(|_| vec![])),
        (
            "cut short",
            Box::new(|whole| whole.as_bytes()[..whole.len() / 2].to_vec()),
        ),
        ("not JSON", Box::new(|_| b"\xff\xfe garbage".to_vec())),
        (
            "of a newer shape",
            Box::new(|whole| whole.replace("\"shape\":1", "\"shape\":2").into_bytes()),
        ),
    ];
    for (what, bad) in rows {
        let mut rig = Rig::with_session().await;
        let set = rig.github.scale_sets()[0].clone();
        let old = recorded_session(&rig, &set.name).expect("recorded");
        let path = cf_daemon::sessions::sessions_dir(rig.folder.path()).join(format!("{}.json", set.name));
        let damaged = bad(&std::fs::read_to_string(&path).expect("record"));
        rig.restart_after(|_| std::fs::write(&path, &damaged).expect("damaged"))
            .await;
        rig.service.discover().await;
        until("the page says a session of before is still open", || {
            rig.service.sets()[0]
                .error
                .as_deref()
                .is_some_and(|error| error.contains("still open"))
        })
        .await;
        assert!(
            session_deletes(&rig, set.id).is_empty(),
            "{what}: nothing named a session to end"
        );
        assert_eq!(
            std::fs::read(&path).expect("kept"),
            damaged,
            "{what}: left as it is for a build that can read it"
        );
        rig.github.lose_session(set.id);
        until("a session of the new Runner's own", || {
            recorded_session(&rig, &set.name).is_some_and(|now| now != old)
        })
        .await;
    }
}

/// A Runner that died after GitHub opened its session but before it recorded it leaves nothing to end: the next one
/// waits for GitHub to drop that session as every Runner did before, says so with how long it has waited, and opens
/// its own once GitHub did.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_with_no_record_waits_for_the_old_session_as_before_and_says_how_long() {
    let mut rig = Rig::with_session().await;
    let set = rig.github.scale_sets()[0].clone();
    rig.restart_after(|rig| {
        std::fs::remove_dir_all(cf_daemon::sessions::sessions_dir(rig.folder.path())).expect("no records");
    })
    .await;
    rig.service.discover().await;
    until("two refusals", || {
        session_opens(&rig)[0] >= 3
            && rig.service.sets()[0]
                .error
                .as_deref()
                .is_some_and(|error| error.contains("still open"))
    })
    .await;
    let error = rig.service.sets()[0].error.clone().expect("error");
    assert!(
        error.starts_with("a previous session of this machine is still open; it expires shortly (waited "),
        "{error}"
    );
    assert!(!error.contains("could not be ended"), "{error}");
    until("the console's page says it", || {
        rig.console.reports().last().is_some_and(|report| {
            report["status"]["scaleSets"][0]["error"]
                .as_str()
                .is_some_and(|error| error.contains("(waited "))
        })
    })
    .await;
    assert!(session_deletes(&rig, set.id).is_empty(), "nothing to end");
    rig.github.lose_session(set.id);
    until("a session of the new Runner's own", || {
        rig.github.scale_sets()[0].has_session && recorded_session(&rig, &set.name).is_some()
    })
    .await;
    until("the page clears", || rig.service.sets()[0].error.is_none()).await;
}

/// A Runner that finds no record starts as every Runner did: it asks GitHub to end nothing before it opens its
/// session, and opens it once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_start_with_no_record_asks_github_nothing_more_than_before() {
    let rig = Rig::with_session().await;
    let set = rig.github.scale_sets()[0].clone();
    assert_eq!(session_opens(&rig), [1]);
    assert!(session_deletes(&rig, set.id).is_empty());
    assert!(
        recorded_session(&rig, &set.name).is_some(),
        "the one thing new: the open session is recorded"
    );
}

/// How the Actions runners of their own ended, as the report says it: each one's name, outcome and machine's end.
fn own_ends(rig: &Rig) -> Vec<(String, String, String)> {
    let status = rig.report()["status"].clone();
    status
        .get("ownRunnerEnds")
        .and_then(Value::as_array)
        .map(|ends| {
            ends.iter()
                .map(|end| {
                    assert_eq!(end["repo"], json!(REPO), "{end}");
                    assert_eq!(end["labels"], json!(set_labels()), "{end}");
                    assert!(
                        end["started"]
                            .as_str()
                            .is_some_and(|t| t < end["ended"].as_str().unwrap()),
                        "{end}"
                    );
                    let text = |key: &str| end[key].as_str().expect(key).to_string();
                    (text("name"), text("outcome"), text("end"))
                })
                .collect()
        })
        .unwrap_or_default()
}

// added: the report names the oldest held job by the ID GitHub's REST API and webhooks know it by, and an Actions
// runner of its own retired because its scale set got the job ends as `queue-empty`, having run nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn held_jobs_name_the_oldest_and_an_own_runner_left_with_nothing_to_take_says_so() {
    let rig = Rig::new(2).await;
    let job = held_job(&rig).await;
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    let own = the_own_runner(&rig).await;
    let status = rig.report()["status"].clone();
    assert_eq!(
        status["heldJobs"][0]["oldestJob"],
        json!({"repo": REPO, "jobId": job})
    );
    assert_eq!(status.get("ownRunnerEnds"), None, "none ended yet");

    rig.github.runner_online(&own);
    rig.github.start_job(&own);
    rig.settles("a machine for the job", || rig.standing().len() == 2)
        .await;
    let runner = rig
        .standing()
        .into_iter()
        .find(|r| *r != own)
        .expect("the scale set's");
    rig.github.start_job(&runner);
    rig.later(Duration::from_secs(60));
    rig.service.look_at_queue().await;
    rig.settles("its machine gone", || !rig.standing().contains(&own))
        .await;
    assert_eq!(
        own_ends(&rig),
        [(own, "queue-empty".to_string(), "no-job".to_string())]
    );
    assert_eq!(rig.report()["status"]["ownRunnerEnds"][0].get("job"), None);
}

// added: an Actions runner of its own that took the held job ends as `job`, with the job's repository, although its
// removal was asked for first: GitHub refused it for the job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_runner_that_took_the_job_ends_as_job() {
    let rig = Rig::new(2).await;
    held_job(&rig).await;
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    let own = the_own_runner(&rig).await;
    rig.github.start_job(&own);
    rig.github.runner_online(&own);
    rig.github.github_looks();
    rig.later(Duration::from_secs(60));
    rig.service.look_at_queue().await;
    rig.settles("its job heard from the refused removal", || {
        heard(&rig, &own) == (true, false)
    })
    .await;
    assert_eq!(own_ends(&rig), [], "it runs its job");
    rig.finish(&own, "succeeded");
    rig.settles("its machine gone", || !rig.standing().contains(&own))
        .await;
    let ends = own_ends(&rig);
    assert_eq!(ends.len(), 1, "{ends:?}");
    assert_eq!((ends[0].0.as_str(), ends[0].1.as_str()), (own.as_str(), "job"));
    assert_eq!(
        rig.report()["status"]["ownRunnerEnds"][0]["job"]["repo"],
        json!(REPO)
    );
}

// added: an Actions runner of its own that no job came to while the held job still waited asks for its removal after
// five minutes and ends as `waited-out`.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_own_runner_no_job_came_to_ends_as_waited_out() {
    let rig = Rig::new(2).await;
    let job = held_job(&rig).await;
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    let own = the_own_runner(&rig).await;
    rig.later(cf_daemon::held::OWN_WAIT - Duration::from_secs(1));
    rig.service.look_at_queue().await;
    assert!(rig.standing().contains(&own), "a second short of its wait");
    rig.later(Duration::from_secs(1));
    rig.service.look_at_queue().await;
    rig.settles("its machine gone", || !rig.standing().contains(&own))
        .await;
    assert_eq!(
        rig.github.job_state(job),
        Some(JobState::Available),
        "GitHub still holds it"
    );
    assert_eq!(
        own_ends(&rig),
        [(own, "waited-out".to_string(), "no-job".to_string())]
    );
}

/// The Runner's own log as it stands before a test asks for it.
fn write_log(folder: &std::path::Path, text: &str) -> std::path::PathBuf {
    let log = cf_daemon::log_tail::log_file(folder);
    std::fs::create_dir_all(log.parent().expect("logs")).expect("logs");
    std::fs::write(&log, text).expect("log");
    log
}

/// The console asks for the newest lines of the Runner's log as it asks for any command: they come back with their
/// count, without the secrets the Runner holds, and the Runner logs nothing of what was asked or answered.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn log_tail_answers_the_newest_lines_without_the_runners_secrets_and_logs_none_of_them() {
    use base64::Engine as _;
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    let runner = rig.job_running().await;
    rig.stop_pump().await;
    // The console's token and the JIT configuration GitHub gave for the running job, each broken in two by a space
    // as the logger writes a line break: no half has the shape of a secret, so only what the Runner holds finds them.
    let token = rig.token.expose().clone();
    let jit = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(format!("jit-config-for-{runner}"));
    let (t1, t2) = token.split_at(token.len() / 2);
    let (j1, j2) = jit.split_at(jit.len() / 2);
    let written = format!(
        "2026-12-06T10:00:00Z INFO  cf_daemon::service an older line\n\
         2026-12-06T10:00:01Z INFO  cf_daemon::service the first line asked for\n\
         2026-12-06T10:00:02Z WARN  cf_daemon::service the console said {t1} {t2} by mistake\n\
         2026-12-06T10:00:03Z WARN  cf_daemon::machines a JIT configuration {j1} {j2} by mistake\n"
    );
    let log = write_log(rig.folder.path(), &written);
    // The Runner's own lines go on being written as it works: the ones written here are those asked for.
    let tail = rig.console.queue_command(
        "log-tail",
        Some(json!({"lines": 3, "contains": "2026-12-06T10:00:0"})),
    );
    let probe = rig
        .console
        .queue_command("log-tail", Some(json!({"lines": 3, "contains": "PROBE-7f3a"})));
    // What the Runner keeps for the console between reports, read after each: it goes once the console has it.
    let mut results = String::new();
    {
        // The Runner logs to that log while it does the commands, as the service does.
        let _logged = tracing::subscriber::set_default(cf_daemon::Lines::new(&log, cf_daemon::ROLL_AT));
        for _ in 0..4 {
            rig.service.report().await;
            results += &std::fs::read_to_string(rig.folder.path().join("results.json")).unwrap_or_default();
        }
    }
    let heard = &results_of(&rig.console, &tail)[0];
    assert_eq!(
        (&heard["ok"], &heard["message"]),
        (&json!(true), &json!("3 lines"))
    );
    assert_eq!(
        heard["log"],
        json!(
            "2026-12-06T10:00:01Z INFO  cf_daemon::service the first line asked for\n\
             2026-12-06T10:00:02Z WARN  cf_daemon::service the console said [removed] by mistake\n\
             2026-12-06T10:00:03Z WARN  cf_daemon::machines a JIT configuration [removed] by mistake"
        )
    );
    let probed = &results_of(&rig.console, &probe)[0];
    assert_eq!(
        (&probed["ok"], &probed["message"], &probed["log"]),
        (&json!(true), &json!("0 lines"), &json!(""))
    );
    // The log grew by what the Runner says of the commands, and by nothing of what they asked or answered.
    let after = std::fs::read_to_string(&log).expect("log");
    let grown = after.strip_prefix(&written).expect("the log was only added to");
    // What it says of them is there: a log that got none of the Runner's lines would show nothing it should not.
    for id in [&tail, &probe] {
        assert!(
            grown.contains(&format!("a command of the console id={id} kind=log-tail\n")),
            "{grown}"
        );
    }
    assert!(
        grown.contains(&format!("a result for the console id={tail} ok=true 3 lines\n")),
        "{grown}"
    );
    assert!(
        grown.contains(&format!("a result for the console id={probe} ok=true 0 lines\n")),
        "{grown}"
    );
    for never in [
        "PROBE-7f3a",
        "10:00:0",
        "by mistake",
        cf_daemon::log_tail::REMOVED,
    ] {
        assert!(!grown.contains(never), "{never:?} in {grown}");
    }
    // Neither held value, nor a half of one, reaches anything the Runner says or keeps: the reports, the results it
    // keeps for the console, the status it writes for the owner, its log, a panic's message.
    let status =
        std::fs::read_to_string(cf_daemon::holds::status_file(rig.folder.path())).expect("status.json");
    let reports = serde_json::to_string(&rig.console.reports()).expect("reports");
    assert!(
        reports.contains("[removed] by mistake"),
        "the answer went in a report"
    );
    assert!(results.contains("[removed] by mistake"), "the answer was kept");
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        std::hint::black_box(Err::<(), _>(rig.token.clone())).expect("the token");
    }))
    .expect_err("a panic");
    let panicked = panicked.downcast_ref::<String>().expect("a message").clone();
    assert_eq!(panicked, "the token: Secret(..)");
    for (said, text) in [
        ("a report", &reports),
        ("results.json", &results),
        ("status.json", &status),
        ("the log", &after),
        ("a panic", &panicked),
    ] {
        for value in [token.as_str(), jit.as_str(), t1, t2, j1, j2] {
            let seen = text.matches(value).count();
            // The halves are in the lines written before, as the test wrote them, and only there.
            let before = if said == "the log" {
                written.matches(value).count()
            } else {
                0
            };
            assert_eq!(seen, before, "{said} has {value}");
        }
    }
}

/// A `log-tail` that fails says why, and carries no lines; an empty log is no failure.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_log_tail_that_fails_says_why_and_carries_no_lines() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.stop_pump().await;
    let missing = rig.console.queue_command("log-tail", Some(json!({"lines": 5})));
    let none = rig.console.queue_command("log-tail", None);
    let zero = rig.console.queue_command("log-tail", Some(json!({"lines": 0})));
    let path = rig
        .console
        .queue_command("log-tail", Some(json!({"lines": 501, "path": "/etc/passwd"})));
    let wordy = rig
        .console
        .queue_command("log-tail", Some(json!({"lines": 5, "contains": "x".repeat(101)})));
    rig.service.report().await;
    rig.service.report().await;
    for (id, why) in [
        (&missing, "runner.log is not there"),
        (&none, "the command has no arguments"),
        (&zero, "`lines` is not a whole number from 1 to 500"),
        (&path, "`lines` is not a whole number from 1 to 500"),
        (&wordy, "`contains` is not a text of at most 100 characters"),
    ] {
        let heard = &results_of(&rig.console, id)[0];
        assert_eq!((&heard["ok"], &heard["message"]), (&json!(false), &json!(why)));
        assert!(heard.get("log").is_none(), "no lines with a failure: {heard}");
    }
    write_log(rig.folder.path(), "");
    let empty = rig.console.queue_command("log-tail", Some(json!({"lines": 5})));
    rig.service.report().await;
    rig.service.report().await;
    let heard = &results_of(&rig.console, &empty)[0];
    assert_eq!(
        (&heard["ok"], &heard["message"], &heard["log"]),
        (&json!(true), &json!("0 lines"), &json!(""))
    );
}

/// No report carries the lines of two `log-tail`s: each goes with a report of its own, in its turn.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_report_carries_the_lines_of_one_log_tail_at_most() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.stop_pump().await;
    write_log(rig.folder.path(), &"a plain line of the log\n".repeat(600));
    let asked: Vec<String> = (0..3)
        .map(|_| rig.console.queue_command("log-tail", Some(json!({"lines": 500}))))
        .collect();
    for _ in 0..6 {
        rig.service.report().await;
    }
    for report in rig.console.reports() {
        let with_lines = report["results"].as_array().map_or(0, |results| {
            results.iter().filter(|r| r.get("log").is_some()).count()
        });
        assert!(with_lines <= 1, "{with_lines} in one report");
    }
    for id in &asked {
        let heard = results_of(&rig.console, id);
        assert_eq!(heard.len(), 1, "each heard once: {heard:?}");
        assert_eq!(heard[0]["message"], json!("500 lines"));
    }
}

/// A Runner whose service has no log to read answers `log-tail` as one that does not know the kind (an old Runner)
/// answers it, and does not say it does it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_without_its_log_answers_log_tail_as_any_kind_it_does_not_do() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.stop_pump().await;
    write_log(rig.folder.path(), "a line\n");
    let mut parts = parts_with(
        &rig.github,
        &rig.console,
        &rig.parts,
        &rig.machines,
        &rig.token,
        &rig.battery,
        (
            &rig.outbox,
            Some(&rig.updates),
            &rig.settings,
            rig.folder.path(),
            rig.update_limit,
        ),
        |_| {},
    );
    parts.log = None;
    let old = Service::new(parts);
    old.discover().await;
    let unknown = rig.console.queue_command("log-tails", Some(json!({"lines": 5})));
    let id = rig.console.queue_command("log-tail", Some(json!({"lines": 5})));
    old.report().await;
    old.report().await;
    let heard = &results_of(&rig.console, &id)[0];
    assert_eq!(
        (&heard["ok"], &heard["message"]),
        (&json!(false), &json!("this Runner does not do `log-tail` yet"))
    );
    assert!(heard.get("log").is_none(), "{heard}");
    // The very answer of a kind it never knew.
    let never = &results_of(&rig.console, &unknown)[0];
    assert_eq!(
        (&never["ok"], &never["message"]),
        (&json!(false), &json!("this Runner does not do `log-tails` yet"))
    );
    let commands = serde_json::to_value(old.status()).expect("a report")["status"]["commands"].clone();
    assert!(
        !commands
            .as_array()
            .expect("commands")
            .contains(&json!("log-tail")),
        "{commands}"
    );
}

/// The lines of a `log-tail` wait for the console as any result does: through a report that fails and a Runner that
/// starts again, they arrive once, as they were read, and the command is not done again on a log that changed since.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_log_tails_lines_arrive_once_after_a_failed_report_and_a_restart() {
    let mut rig = Rig::new(2).await;
    rig.service.discover().await;
    rig.stop_pump().await;
    write_log(rig.folder.path(), "the line read\n");
    let id = rig.console.queue_command("log-tail", Some(json!({"lines": 5})));
    rig.service.report().await;
    rig.console.down(true);
    rig.service.report().await;
    assert!(results_of(&rig.console, &id).is_empty(), "the console was down");
    // What the next Runner would read, were the command done again.
    write_log(rig.folder.path(), "a line written since\n");
    rig.console.down(false);
    rig.restart().await;
    until("the result at the console", || {
        !results_of(&rig.console, &id).is_empty()
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let heard = results_of(&rig.console, &id);
    assert_eq!(heard.len(), 1, "once: {heard:?}");
    assert_eq!(
        (&heard[0]["ok"], &heard[0]["message"], &heard[0]["log"]),
        (&json!(true), &json!("1 line"), &json!("the line read"))
    );
}

/// Time passes, and the Mac reads an answer the console gave after it, as its reports every few seconds do.
async fn later_heard(rig: &Rig, time: Duration) {
    rig.later(time);
    answered_since(rig, MACHINE).await;
}

/// The console's answers to the rig's Mac say `chase` (none leaves the key out), and the Mac has read one of them.
async fn chase(rig: &Rig, chase: Option<Value>) {
    rig.console.chase(MACHINE, chase);
    answered_since(rig, MACHINE).await;
}

/// Waits until two more reports of the host named `machine` reached the console: the answer to the second was made
/// after this moment, and its rounds read each answer before the next report.
async fn answered_since(rig: &Rig, machine: &str) {
    let of = || {
        rig.console
            .reports()
            .iter()
            .filter(|report| report["status"]["machine"] == json!(machine))
            .count()
    };
    let before = of();
    rig.settles("two more reports answered", || of() >= before + 2)
        .await;
}

/// A group of held jobs as the console names it.
fn group(repo: &str, labels: &[&str]) -> Value {
    json!({ "repo": repo, "labels": labels })
}

/// The report's `heldJobs` as (repository, labels, jobs).
fn held_named(status: &Value) -> Vec<(String, Vec<String>, u64)> {
    status["heldJobs"]
        .as_array()
        .map(|held| {
            held.iter()
                .map(|set| {
                    (
                        set["repo"].as_str().unwrap_or_default().to_string(),
                        serde_json::from_value(set["labels"].clone()).unwrap_or_default(),
                        set["jobs"].as_u64().unwrap_or_default(),
                    )
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The test's one held group, as the report names it.
fn the_held_group() -> Vec<(String, Vec<String>, u64)> {
    vec![(REPO.to_string(), set_labels(), 1)]
}

/// The two lanes' label sets of [`lanes_held`].
const LANES: [&[&str]; 2] = [
    &["self-hosted", "cf-2g", "lane-a"],
    &["self-hosted", "cf-2g", "lane-b"],
];

/// A job of each of two lanes, which a workflow names, held back from the Mac while it has room for both. Says their
/// IDs.
async fn lanes_held(rig: &Rig) -> Vec<i64> {
    rig.github.set_workflow(
        REPO,
        "lanes.yml",
        "on: push\njobs:\n  a:\n    runs-on: [self-hosted, cf-2g, lane-a]\n    steps: []\n  b:\n    runs-on: [self-hosted, cf-2g, lane-b]\n    steps: []\n",
    );
    rig.service.discover().await;
    rig.settles("three sessions", || {
        rig.github.scale_sets().iter().filter(|s| s.has_session).count() == 3
    })
    .await;
    hold(rig, &LANES).await
}

/// The lane each Actions runner of its own was registered for, by name.
fn own_lanes(rig: &Rig) -> BTreeSet<(String, String)> {
    rig.github
        .plain_runners()
        .into_iter()
        .map(|(name, repo, labels)| {
            assert_eq!(repo, REPO, "{name}");
            let lane = labels
                .into_iter()
                .find(|label| label.starts_with("lane-"))
                .unwrap_or_default();
            (name, lane)
        })
        .collect()
}

fn lanes_of(own: &BTreeSet<(String, String)>) -> Vec<&str> {
    own.iter().map(|(_, lane)| lane.as_str()).collect()
}

// added: with no `chase` in the console's answers, a held job gets its Actions runner of its own exactly as before:
// one, after its two minutes, and the log says nothing of the console's word.
#[tokio::test]
async fn without_the_consoles_word_a_held_group_gets_its_actions_runner_of_its_own_as_before() {
    let log = support::Log::start();
    let rig = Rig::new(2).await;
    held_job(&rig).await;
    answered_since(&rig, MACHINE).await;
    later_heard(&rig, Duration::from_secs(130)).await;
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig).len(), 1);
    assert_eq!(held_named(&rig.report()["status"]), the_held_group());
    assert_eq!(log.lines("this host chases"), Vec::<String>::new());
}

// added: a host with no console to report to hears no word and starts its Actions runner of its own as before, even
// while the console would say `null` to it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_with_no_console_gets_its_actions_runner_of_its_own_as_before() {
    let mut rig = Rig::new(2).await;
    rig.console.chase(MACHINE, Some(Value::Null));
    rig.without_console().await;
    held_job(&rig).await;
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig).len(), 1);
    assert_eq!(held_named(&rig.report()["status"]), the_held_group());
}

// added: `null` names the host for no group: it starts none for the group it sees held, however long, and still names
// the group in its report for the console to name another host.
#[tokio::test]
async fn a_host_named_for_nothing_starts_none_and_still_reports_the_held_group() {
    let log = support::Log::start();
    let rig = Rig::new(2).await;
    held_job(&rig).await;
    chase(&rig, Some(Value::Null)).await;
    for _ in 0..3 {
        later_heard(&rig, Duration::from_secs(130)).await;
        rig.service.look_at_queue().await;
        assert_eq!(own_runners(&rig), Vec::<String>::new());
        assert_eq!(held_named(&rig.report()["status"]), the_held_group());
    }
    assert_eq!(
        log.lines("this host chases"),
        [
            "this host chases no held jobs: the console names it for none, and no Actions runner of their own starts here"
        ]
    );
}

// added: a host that sees two groups held and is named for one starts an Actions runner of its own for that one and
// none for the other, and reports both.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_named_for_one_of_two_held_groups_starts_one_for_that_group_only() {
    let rig = Rig::new(3).await;
    lanes_held(&rig).await;
    chase(&rig, Some(group(REPO, LANES[0]))).await;
    later_heard(&rig, Duration::from_secs(130)).await;
    rig.service.look_at_queue().await;
    assert_eq!(lanes_of(&own_lanes(&rig)), ["lane-a"]);
    later_heard(&rig, Duration::from_secs(400)).await;
    rig.service.look_at_queue().await;
    assert!(
        !lanes_of(&own_lanes(&rig)).contains(&"lane-b"),
        "{:?}",
        own_lanes(&rig)
    );
    let held = held_named(&rig.report()["status"]);
    assert_eq!(held.len(), 2, "{held:?}");
}

// added: the word moves from one group to another, then to `null`, then away. The group named last gets its Actions
// runner of its own and the one before keeps its own until today's rules retire it; `null` starts none once they are
// gone; with no word again both groups get one. Each change is said once.
#[tokio::test]
async fn the_word_moves_from_group_to_group_to_nothing_to_none() {
    let log = support::Log::start();
    let rig = Rig::new(3).await;
    lanes_held(&rig).await;
    chase(&rig, Some(group(REPO, LANES[0]))).await;
    later_heard(&rig, Duration::from_secs(130)).await;
    rig.service.look_at_queue().await;
    let first = own_lanes(&rig);
    assert_eq!(lanes_of(&first), ["lane-a"]);

    chase(&rig, Some(group(REPO, LANES[1]))).await;
    rig.service.look_at_queue().await;
    let both = own_lanes(&rig);
    let mut lanes = lanes_of(&both);
    lanes.sort_unstable();
    assert_eq!(lanes, ["lane-a", "lane-b"]);
    assert!(first.is_subset(&both), "lane-a's is not removed: {both:?}");
    assert!(rig.github.removed_at_request().is_empty());

    chase(&rig, Some(Value::Null)).await;
    // Today's rule retires both once they waited five minutes.
    later_heard(&rig, cf_daemon::held::OWN_WAIT + Duration::from_secs(10)).await;
    rig.service.look_at_queue().await;
    rig.settles("both retired and gone", || {
        both.iter()
            .all(|(name, _)| rig.github.removed_at_request().contains(name) && !rig.standing().contains(name))
    })
    .await;
    later_heard(&rig, Duration::from_secs(10)).await;
    rig.service.look_at_queue().await;
    assert_eq!(own_lanes(&rig), BTreeSet::new(), "none starts for `null`");
    assert_eq!(held_named(&rig.report()["status"]).len(), 2);

    chase(&rig, None).await;
    rig.service.look_at_queue().await;
    let again = own_lanes(&rig);
    let mut lanes = lanes_of(&again);
    lanes.sort_unstable();
    assert_eq!(lanes, ["lane-a", "lane-b"], "as before the console chose");
    assert!(again.is_disjoint(&both));
    let said = log.lines("this host chases");
    assert_eq!(said.len(), 4, "{said:?}");
    assert!(said[0].contains("lane-a"), "{}", said[0]);
    assert!(said[1].contains("lane-b"), "{}", said[1]);
    assert!(
        said[2].starts_with("this host chases no held jobs"),
        "{}",
        said[2]
    );
    assert!(
        said[3].starts_with("this host chases every group of held jobs it sees: the console names no host")
    );
}

// added: the named group matches the held set whatever the order, case and repeats of its labels and the case of its
// repository, as GitHub's names are; a label more or fewer is another group.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_named_group_matches_in_any_order_and_case_and_not_with_a_label_more_or_fewer() {
    let rig = Rig::new(2).await;
    held_job(&rig).await;
    later_heard(&rig, Duration::from_secs(130)).await;
    for other in [
        group(REPO, &["self-hosted", "cf-2g", "cf-macos"]),
        group(REPO, &["cf-2g"]),
        group("org/app-other", &["self-hosted", "cf-2g"]),
    ] {
        chase(&rig, Some(other.clone())).await;
        rig.service.look_at_queue().await;
        assert_eq!(own_runners(&rig), Vec::<String>::new(), "{other}");
        assert_eq!(held_named(&rig.report()["status"]), the_held_group());
    }
    chase(
        &rig,
        Some(group(&REPO.to_uppercase(), &["SELF-HOSTED", "cf-2g", "Cf-2G"])),
    )
    .await;
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig).len(), 1);
}

// added: a group this host does not serve, of another repository or labels it has no scale set for, names it for
// nothing it sees: none starts, and the group it sees is still reported.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_group_this_host_does_not_serve_starts_nothing() {
    let rig = Rig::new(2).await;
    held_job(&rig).await;
    for (k, other) in [
        group("org/elsewhere", &["self-hosted", "cf-2g"]),
        group(REPO, &["self-hosted", "cf-8g"]),
    ]
    .into_iter()
    .enumerate()
    {
        chase(&rig, Some(other.clone())).await;
        later_heard(&rig, Duration::from_secs(if k == 0 { 130 } else { 400 })).await;
        rig.service.look_at_queue().await;
        assert_eq!(own_runners(&rig), Vec::<String>::new(), "{other}");
        assert_eq!(held_named(&rig.report()["status"]), the_held_group());
    }
}

// added: `size` and `job` are for the log: wrong ones still match the group, and the log says them.
#[tokio::test]
async fn size_and_job_never_decide_the_match() {
    let log = support::Log::start();
    let rig = Rig::new(2).await;
    held_job(&rig).await;
    let mut named = group(REPO, &["self-hosted", "cf-2g"]);
    named["size"] = json!("cf-8g");
    named["job"] = json!({"repo": "org/elsewhere", "jobId": 4242});
    chase(&rig, Some(named)).await;
    later_heard(&rig, Duration::from_secs(130)).await;
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig).len(), 1);
    let said = log.lines("this host chases one group");
    assert_eq!(said.len(), 1, "{said:?}");
    for words in [format!("repo={REPO}"), "size=cf-8g".into(), "job=4242".into()] {
        assert!(said[0].contains(&words), "{words} in {}", said[0]);
    }
}

// added: a `chase` the Runner cannot read is no word at all, said once at WARN however often it comes, and the rest of
// the answer holds: the pause and a command in it are done.
#[tokio::test]
async fn a_word_that_cannot_be_read_is_as_today_and_the_rest_of_the_answer_holds() {
    let log = support::Log::start();
    let rig = Rig::new(2).await;
    held_job(&rig).await;
    chase(&rig, Some(json!("org/app"))).await;
    answered_since(&rig, MACHINE).await;
    later_heard(&rig, Duration::from_secs(130)).await;
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig).len(), 1, "as today");
    assert_eq!(log.lines("cannot be read").len(), 1, "said once");

    for (k, bad) in [
        json!(7),
        json!({"repo": REPO}),
        json!({"repo": REPO, "labels": ["self-hosted", 2]}),
    ]
    .into_iter()
    .enumerate()
    {
        rig.console.pause(k == 2);
        let id = rig.console.queue_command("log-tail", Some(json!({"lines": 5})));
        chase(&rig, Some(bad.clone())).await;
        rig.settles("the command's result", || {
            !results_of(&rig.console, &id).is_empty()
        })
        .await;
        if k == 2 {
            rig.settles("the pause", || {
                rig.console
                    .reports()
                    .last()
                    .is_some_and(|r| r["status"]["paused"] == json!(true))
            })
            .await;
        }
        assert_eq!(log.lines("cannot be read").len(), 2 + k, "{bad}");
    }
    assert_eq!(
        log.lines("this host chases one group").len() + log.lines("this host chases no held jobs").len(),
        0
    );
}

// added: the word stands while the console does not answer for five minutes less a second; at five minutes the host
// chases every group it sees again, says so once, and the held group gets its Actions runner of its own.
#[tokio::test]
async fn without_an_answer_for_five_minutes_the_host_chases_every_group_again() {
    let log = support::Log::start();
    let rig = Rig::new(2).await;
    held_job(&rig).await;
    // The answers are stamped with the test's time alone: the second short stays short however slow the Mac.
    rig.clock.hold();
    chase(&rig, Some(Value::Null)).await;
    rig.console.reports_down(true);
    let rounds = rig.rounds();
    rig.settles("reports that go unanswered", || rig.rounds() >= rounds + 2)
        .await;
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    rig.later(cf_daemon::held::CHASE_KEPT - Duration::from_secs(131));
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig), Vec::<String>::new(), "a second short");
    assert_eq!(log.lines("again").len(), 0);
    rig.later(Duration::from_secs(1));
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig).len(), 1, "five minutes without an answer");
    let rounds = rig.rounds();
    rig.settles("more reports that go unanswered", || rig.rounds() >= rounds + 3)
        .await;
    assert_eq!(
        log.lines("this host chases every group of held jobs it sees again"),
        [
            "this host chases every group of held jobs it sees again: the console has not answered for as long after_s=300"
        ]
    );
}

// added: the word is kept in memory only: a Runner that starts again chases every group it sees until the console
// answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_runner_that_starts_again_forgets_the_word() {
    let mut rig = Rig::new(2).await;
    held_job(&rig).await;
    chase(&rig, Some(Value::Null)).await;
    later_heard(&rig, Duration::from_secs(130)).await;
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig), Vec::<String>::new());
    rig.console.reports_down(true);
    rig.restart().await;
    for set in rig.github.scale_sets() {
        // GitHub lets a session that nobody polls expire.
        rig.github.lose_session(set.id);
    }
    rig.service.discover().await;
    room_again(&rig, &[&["self-hosted", "cf-2g"]]).await;
    rig.later(Duration::from_secs(130));
    rig.service.look_at_queue().await;
    assert_eq!(own_runners(&rig).len(), 1);
}

/// A second host of the pool beside the rig's Mac: enrolled at the same console, served by the same GitHub on the
/// same clock, with machines, records and a folder of its own, and its rounds run as the rig's are.
struct Beside {
    service: Arc<TestService>,
    machines: Arc<TestMachines>,
    _folder: tempfile::TempDir,
    stop: Arc<AtomicBool>,
    pump: tokio::task::JoinHandle<()>,
}

impl Drop for Beside {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.pump.abort();
        self.service.kill();
    }
}

impl Beside {
    async fn new(rig: &Rig, machine: &'static str) -> Beside {
        rig.console.add_code("second-code");
        let enrolled = enroll(
            &Http::new(Duration::from_secs(5), RetryPolicy { retries: 0, ..fast() }),
            &rig.console.url(),
            &Enroll {
                code: Secret::new("second-code".to_string()),
                machine: machine.into(),
                hostname: "Build-Mac-3.local".into(),
                model: "Mac16,12".into(),
                version: "0.1.0".into(),
                cpus: 16,
                memory_bytes: 64 << 30,
                os: cf_console_client::Os::this(),
            },
        )
        .await
        .expect("enrolled");
        assert!(rig.console.set_broker(machine, true));
        let parts = TestParts {
            cache: None,
            vms: FakeVms::default(),
            store: Arc::new(CrashingStore::default()),
            roster: Arc::new(Roster::new()),
            clock: rig.clock.clone(),
            reports: Arc::new(ReportLog::default()),
            settings: settings_for(2),
            nudges: Arc::new(AtomicUsize::new(0)),
            boot: "start-1".into(),
            bell: Arc::new(Nudge::default()),
        };
        let machines = parts.machines(None);
        let folder = tempfile::tempdir().expect("folder");
        let outbox = Arc::new(Outbox::open(folder.path().join("outbox.json"), OUTBOX_CAPACITY));
        let settings = Arc::new(FakeSettings::default());
        let mut service_parts = parts_with(
            &rig.github,
            &rig.console,
            &parts,
            &machines,
            &enrolled.token,
            &rig.battery,
            (&outbox, None, &settings, folder.path(), rig.update_limit),
            |config| config.machine = machine.to_string(),
        );
        let client = Client::new(
            &rig.console.url(),
            Secret::new(enrolled.token.expose().clone()),
            http(),
        );
        service_parts.app = app_on(
            &rig.github,
            &client,
            machine,
            http(),
            parts.clock.clone(),
            Arc::new(Ticks(parts.clock.clone())),
        );
        let service = Arc::new(Service::new(service_parts));
        let stop = Arc::new(AtomicBool::new(false));
        let (stopped, rounds, round) = (stop.clone(), machines.clone(), service.clone());
        let pump = tokio::spawn(async move {
            while !stopped.load(Ordering::Relaxed) {
                pass(&rounds, 1);
                round.sweep().await;
                round.look_at_holds();
                round.report().await;
                tokio::time::sleep(ROUND_PAUSE).await;
            }
        });
        Beside {
            service,
            machines,
            _folder: folder,
            stop,
            pump,
        }
    }
}

// added: two hosts of a pool see the same group held. The console names one: only that host registers an Actions
// runner of its own, the other registers none, and both still name the group in their reports.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn of_two_hosts_that_see_one_held_group_only_the_one_the_console_names_starts_one() {
    const OTHER: &str = "mac-c";
    let rig = Rig::new(2).await;
    let other = Beside::new(&rig, OTHER).await;
    rig.service.discover().await;
    other.service.discover().await;
    rig.settles("both hosts' sessions", || {
        rig.github.scale_sets().iter().filter(|s| s.has_session).count() == 2
    })
    .await;
    // Queued while neither host had room, then room on both, and GitHub does not look again.
    let short = rig.parts.settings.away.floor_bytes + (1 << 30);
    for machines in [&rig.machines, &other.machines] {
        machines.with_host(|host| host.set(|reading| reading.available_bytes = short));
    }
    rig.settles("no room offered", || !rig.github.offers_room(REPO))
        .await;
    let job = rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    for machines in [&rig.machines, &other.machines] {
        machines.with_host(|host| host.set(|reading| reading.available_bytes = 64 << 30));
    }
    rig.settles("room on both hosts' scale sets", || {
        let sets = |service: &TestService| {
            let sets = service.sets();
            !sets.is_empty() && sets.iter().all(|set| set.room_since.is_some())
        };
        rig.github.offers_room(REPO) && sets(&rig.service) && sets(&other.service)
    })
    .await;
    assert_eq!(rig.github.job_state(job), Some(JobState::Available));

    rig.console.chase_group(MACHINE, REPO, &["self-hosted", "cf-2g"]);
    rig.console.chase(OTHER, Some(Value::Null));
    answered_since(&rig, MACHINE).await;
    answered_since(&rig, OTHER).await;
    rig.later(Duration::from_secs(130));
    answered_since(&rig, MACHINE).await;
    answered_since(&rig, OTHER).await;
    rig.service.look_at_queue().await;
    other.service.look_at_queue().await;
    let own = own_runners(&rig);
    assert_eq!(own.len(), 1, "{own:?}");
    assert!(own[0].starts_with(&format!("{MACHINE}-")), "{own:?}");
    assert_eq!(held_named(&rig.report()["status"]), the_held_group());
    pass(&other.machines, 1);
    let status = serde_json::to_value(other.service.status()).expect("a report")["status"].clone();
    assert_eq!(held_named(&status), the_held_group());
    // However often the other host looks, it starts none.
    rig.later(Duration::from_secs(400));
    answered_since(&rig, OTHER).await;
    other.service.look_at_queue().await;
    assert!(
        own_runners(&rig)
            .iter()
            .all(|name| !name.starts_with(&format!("{OTHER}-"))),
        "{:?}",
        own_runners(&rig)
    );
}

// ---- a place in line for a deploy the console names, against GitHub's rules as the fake keeps them ----
//
// The incident of 2026-12-05: previews waited 8 to 15 minutes while the hosts were full and the monorepo's cf-4g set had
// 20 jobs and more queued. As a machine's job ends GitHub hands the next job of that machine's own scale set, against
// polls that still counted the ended job (inferred, `docs/github-protocol.md`; the fake does so), so a deploy waiting at
// GitHub never got the room. The console names the deploy's size to one host, which offers its set a place in line
// whatever sizes it runs; once GitHub hands the deploy there, it goes first for the next room any machine frees.

const CF4G: &[&str] = &["self-hosted", "cf-4g"];
const DEPLOY_4G: &[&str] = &["cf-deploy-4g"];
const CF4G_WORKFLOW: &str = "on: push\njobs:\n  build:\n    runs-on: [self-hosted, cf-4g]\n    steps: []\n";

/// A headless host of the Google hosts' size, 15.6 GB and 8 CPUs, at this CPU overcommit.
fn google_host(overcommit: Option<u32>) -> Settings {
    let settings = Settings::for_headless(
        cf_budget::HostFacts {
            total_bytes: 15_600 * cf_budget::MIB,
            cores: 8,
        },
        8,
    );
    match overcommit {
        None => settings,
        Some(percent) => settings
            .limited(&cf_budget::Limits {
                cpu_overcommit_percent: Some(percent),
                ..cf_budget::Limits::default()
            })
            .expect("a headless host may overcommit"),
    }
}

/// A headless host at 200% with 64 GB and 4 cores: full by its CPUs long before its memory.
fn few_cores() -> Settings {
    Settings::for_headless(
        cf_budget::HostFacts {
            total_bytes: 64 * GIB,
            cores: 4,
        },
        4,
    )
    .limited(&cf_budget::Limits {
        cpu_overcommit_percent: Some(200),
        ..cf_budget::Limits::default()
    })
    .expect("a headless host may overcommit")
}

/// A full host: `machines` cf-4g jobs of the one set run, two more of it and a cf-deploy-4g are queued, and GitHub
/// holds all three.
struct Full {
    rig: Rig,
    running: Vec<String>,
    next: Vec<i64>,
    deploy: i64,
}

/// [`Full`] on a host of `settings`. Its cores report idle while it fills, then `busy`.
async fn full_with_a_deploy_queued(settings: Settings, machines: usize, busy: u32) -> Full {
    let mut rig = Rig::with_settings(settings).await;
    rig.machines.with_host(|host| {
        host.set(|r| {
            r.cpu_busy_percent = Some(0);
            r.available_bytes = r.available_bytes.max(60 * GIB);
        })
    });
    rig.github.set_workflow(REPO, "ci.yml", CF4G_WORKFLOW);
    rig.configure(|config| config.policy.deploy_sets = true).await;
    rig.service.discover().await;
    sessions_for(&rig, 3).await;
    let mut running = Vec::new();
    for k in 0..machines {
        rig.settles("the cf-4g set offers room", || {
            rig.github.offers_room_to(REPO, CF4G)
        })
        .await;
        let before = rig.standing();
        rig.github.queue_job(REPO, CF4G, &format!("build {k}"));
        rig.settles("a machine for it", || rig.standing().len() > before.len())
            .await;
        let runner = rig
            .standing()
            .into_iter()
            .find(|runner| !before.contains(runner))
            .expect("runner");
        rig.github.start_job(&runner);
        running.push(runner);
    }
    rig.machines
        .with_host(|host| host.set(|r| r.cpu_busy_percent = Some(busy)));
    rig.settles("full, and no poll offers room", || {
        rig.machines.room_now() == Some(false) && !rig.github.offers_room(REPO)
    })
    .await;
    let next = vec![
        rig.github.queue_job(REPO, CF4G, "next"),
        rig.github.queue_job(REPO, CF4G, "after"),
    ];
    let deploy = rig.github.queue_job(REPO, DEPLOY_4G, "preview");
    rig.github.github_looks();
    for job in next.iter().chain([&deploy]) {
        assert_eq!(rig.github.job_state(*job), Some(JobState::Available));
    }
    Full {
        rig,
        running,
        next,
        deploy,
    }
}

impl Full {
    /// The console names `size` to this host, or none, and the host has read it.
    async fn named(&self, size: Option<&str>) {
        self.rig.console.make_room_for(size);
        answered_since(&self.rig, MACHINE).await;
    }

    /// Named, the deploy set's polls offer a place; GitHub's next look hands the deploy there, where it waits first in
    /// line.
    async fn deploy_waits_here(&self) {
        let rig = &self.rig;
        rig.settles("the deploy set offers its place", || {
            rig.github.offers_room_to(REPO, DEPLOY_4G)
        })
        .await;
        rig.github.github_looks();
        assert!(
            matches!(rig.github.job_state(self.deploy), Some(JobState::Acquired(_))),
            "{:?}",
            rig.github.job_state(self.deploy)
        );
        self.first_in_line().await;
        for job in &self.next {
            assert_eq!(
                rig.github.job_state(*job),
                Some(JobState::Available),
                "no cf-4g job handed"
            );
        }
    }

    async fn first_in_line(&self) {
        self.rig
            .settles("the deploy waits first in line", || {
                let snapshot = self.rig.machines.snapshot();
                snapshot.line.first().is_some_and(|job| job.size == Size::Deploy4)
            })
            .await;
    }

    /// The first machine's cf-4g job ends: GitHub hands its set the next one at once. Says the Actions runner of the
    /// machine that starts in the room it leaves, with its job started.
    async fn one_ends(&self, busy_after: Option<u32>) -> String {
        let rig = &self.rig;
        let before = rig.standing();
        rig.finish(&self.running[0], "succeeded");
        assert!(
            matches!(rig.github.job_state(self.next[0]), Some(JobState::Acquired(_))),
            "GitHub hands the ended machine's set its next job: {:?}",
            rig.github.job_state(self.next[0])
        );
        if let Some(busy) = busy_after {
            rig.machines
                .with_host(|host| host.set(|r| r.cpu_busy_percent = Some(busy)));
        }
        rig.settles("a machine in the room it left", || {
            rig.standing().iter().any(|runner| !before.contains(runner))
        })
        .await;
        let runner = rig
            .standing()
            .into_iter()
            .find(|runner| !before.contains(runner))
            .expect("runner");
        rig.github.start_job(&runner);
        runner
    }
}

// added: the fix, on a host that does not overcommit, and on one at 200% full by memory.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_named_deploy_takes_the_room_a_machine_leaves_before_its_sets_next_job() {
    for overcommit in [None, Some(200)] {
        let full = full_with_a_deploy_queued(google_host(overcommit), 3, 0).await;
        assert_eq!(
            full.rig.machines.snapshot().room(Size::Deploy4).why,
            Some("full"),
            "{overcommit:?}"
        );
        full.named(Some("cf-deploy-4g")).await;
        full.deploy_waits_here().await;
        assert_eq!(
            full.rig.machines.snapshot().reason,
            "assigned-first",
            "{overcommit:?}"
        );
        let runner = full.one_ends(None).await;
        assert_eq!(
            full.rig.github.job_state(full.deploy),
            Some(JobState::Running(runner)),
            "{overcommit:?}"
        );
        assert!(
            matches!(
                full.rig.github.job_state(full.next[0]),
                Some(JobState::Acquired(_))
            ),
            "its set's next job waits"
        );
        assert_eq!(full.rig.github.job_state(full.next[1]), Some(JobState::Available));
    }
}

// added: the control, the incident: with no name the deploy stays at GitHub and the room goes to the job GitHub hands
// the ended machine's set.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_name_the_deploy_stays_at_github_and_the_room_goes_to_the_ended_machines_set() {
    let full = full_with_a_deploy_queued(google_host(None), 3, 0).await;
    answered_since(&full.rig, MACHINE).await;
    assert!(!full.rig.github.offers_room_to(REPO, DEPLOY_4G));
    let runner = full.one_ends(None).await;
    assert_eq!(
        full.rig.github.job_state(full.next[0]),
        Some(JobState::Running(runner))
    );
    full.rig.github.github_looks();
    assert_eq!(full.rig.github.job_state(full.deploy), Some(JobState::Available));
}

// added: GitHub takes the deploy back after five minutes and, at the same look, hands it to the place its set still
// offers: it waits first in line again and takes the next room.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_deploy_taken_back_is_handed_to_its_place_again_and_takes_the_next_room() {
    let full = full_with_a_deploy_queued(google_host(None), 3, 0).await;
    full.named(Some("cf-deploy-4g")).await;
    full.deploy_waits_here().await;
    let handed = full.rig.github.assignments();
    // The take-back is a look at the queue: the deploy set's last polls still counted the job, so the room they
    // offered goes to it again at once (J2).
    full.rig
        .github
        .pass(cf_fake_github::TAKE_BACK_AFTER + Duration::from_secs(1));
    assert_eq!(full.rig.github.assignments(), handed + 1, "handed out again");
    assert!(matches!(
        full.rig.github.job_state(full.deploy),
        Some(JobState::Acquired(_))
    ));
    full.first_in_line().await;
    let runner = full.one_ends(None).await;
    assert_eq!(
        full.rig.github.job_state(full.deploy),
        Some(JobState::Running(runner))
    );
}

// added: the console takes the name back. While only the place stood, it goes, and GitHub keeps the deploy; once the
// deploy waits here, it stays first in line and takes the next room.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_name_taken_back_ends_the_place_but_not_the_deploy_already_here() {
    let full = full_with_a_deploy_queued(google_host(None), 3, 0).await;
    full.named(Some("cf-deploy-4g")).await;
    full.rig
        .settles("the deploy set offers its place", || {
            full.rig.github.offers_room_to(REPO, DEPLOY_4G)
        })
        .await;
    full.named(None).await;
    full.rig
        .settles("the place is gone", || {
            !full.rig.github.offers_room_to(REPO, DEPLOY_4G)
        })
        .await;
    full.rig.github.github_looks();
    assert_eq!(full.rig.github.job_state(full.deploy), Some(JobState::Available));
    let runner = full.one_ends(None).await;
    assert_eq!(
        full.rig.github.job_state(full.next[0]),
        Some(JobState::Running(runner)),
        "a place no job came to cost nothing"
    );

    let full = full_with_a_deploy_queued(google_host(None), 3, 0).await;
    full.named(Some("cf-deploy-4g")).await;
    full.deploy_waits_here().await;
    full.named(None).await;
    full.first_in_line().await;
    let runner = full.one_ends(None).await;
    assert_eq!(
        full.rig.github.job_state(full.deploy),
        Some(JobState::Running(runner))
    );
}

// added: on a host at 200% full by the vCPUs its machines book, its memory free and its cores idle, the named deploy
// gets its place, waits first in line, and takes the vCPUs the next machine to end gives back, before the job GitHub
// hands that machine's set. Unnamed, it stays at GitHub.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_a_host_full_by_booked_vcpus_alone_the_named_deploy_gets_its_place_and_the_next_cores() {
    let full = full_with_a_deploy_queued(few_cores(), 4, 0).await;
    assert_eq!(full.rig.machines.snapshot().room(Size::Deploy4).why, Some("cpus"));
    answered_since(&full.rig, MACHINE).await;
    assert!(!full.rig.github.offers_room_to(REPO, DEPLOY_4G), "unnamed");
    full.named(Some("cf-deploy-4g")).await;
    full.deploy_waits_here().await;
    assert_eq!(
        full.rig.machines.snapshot().room(Size::G4).why,
        Some("cpus"),
        "lacking only CPUs it holds nobody back: nothing else fits either"
    );
    // The vCPUs one machine gives back carry one more: the deploy's, so its set's next job keeps waiting.
    let runner = full.one_ends(None).await;
    assert_eq!(
        full.rig.github.job_state(full.deploy),
        Some(JobState::Running(runner))
    );
    assert!(
        matches!(
            full.rig.github.job_state(full.next[0]),
            Some(JobState::Acquired(_))
        ),
        "its set's next job waits"
    );
}

// added: the control: the same host short only of cores to spare, its vCPUs not all booked, offers the named deploy
// no place, as before: busy cores need not come back as our machines end. The deploy stays at GitHub.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn on_a_host_short_only_of_busy_cores_the_named_deploy_stays_at_github() {
    let full = full_with_a_deploy_queued(few_cores(), 2, 100).await;
    assert_eq!(
        full.rig.machines.snapshot().room(Size::Deploy4).why,
        Some("cpus-busy")
    );
    full.named(Some("cf-deploy-4g")).await;
    // A place would show within a few of the Runner's rounds, as it does on the host full by booked vCPUs.
    let from = full.rig.rounds();
    full.rig
        .settles("30 rounds", || full.rig.rounds() >= from + 30)
        .await;
    assert!(!full.rig.github.offers_room_to(REPO, DEPLOY_4G));
    full.rig.github.github_looks();
    assert_eq!(full.rig.github.job_state(full.deploy), Some(JobState::Available));
}

/// A host of one machine that runs a cf-2g job, with 12 more queued at GitHub and a cf-merge-2g after them. The console
/// names the merge size to the host, or none. As each job ends the next starts: says which start is the merge job's, of
/// the first ten.
async fn start_of_a_merge_job(named: Option<&str>) -> Option<usize> {
    const BUILD: &[&str] = &["cf-2g"];
    const MERGE: &[&str] = &["cf-merge-2g"];
    let rig = Rig::new(1).await;
    rig.github.set_workflow(
        REPO,
        "ci.yml",
        "on: push\njobs:\n  a:\n    runs-on: cf-2g\n  b:\n    runs-on: cf-merge-2g\n",
    );
    rig.service.discover().await;
    sessions_for(&rig, 2).await;
    rig.settles("the cf-2g set offers room", || {
        rig.github.offers_room_to(REPO, BUILD)
    })
    .await;
    rig.github.queue_job(REPO, BUILD, "build");
    rig.settles("its machine", || rig.standing().len() == 1).await;
    let mut runner = rig.standing()[0].clone();
    rig.github.start_job(&runner);
    rig.settles("full, and no poll offers room", || {
        rig.machines.room_now() == Some(false) && !rig.github.offers_room(REPO)
    })
    .await;
    for k in 0..12 {
        rig.github.queue_job(REPO, BUILD, &format!("build {k}"));
    }
    let merge = rig.github.queue_job(REPO, MERGE, "batch");
    rig.console.make_room_for(named);
    answered_since(&rig, MACHINE).await;
    if named.is_some() {
        rig.settles("the merge set offers its place", || {
            rig.github.offers_room_to(REPO, MERGE)
        })
        .await;
    }
    for start in 1..=10 {
        rig.github.github_looks();
        rig.finish(&runner, "succeeded");
        rig.settles("the next machine", || {
            rig.standing().iter().any(|standing| *standing != runner)
        })
        .await;
        let standing = rig.standing();
        runner = standing.into_iter().find(|next| *next != runner).expect("one");
        rig.github.start_job(&runner);
        if rig.github.job_state(merge) == Some(JobState::Running(runner.clone())) {
            return Some(start);
        }
    }
    assert_eq!(rig.github.job_state(merge), Some(JobState::Available));
    None
}

/// On a host the queue keeps full GitHub hands each machine's room to the ended job's own set, so a merge job gets in
/// only by the place its set offers once the console names its size.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_job_gets_into_a_host_the_queue_keeps_full_once_the_console_names_it() {
    let named = start_of_a_merge_job(Some("cf-merge-2g")).await;
    assert!(matches!(named, Some(1 | 2)), "{named:?}");
    assert_eq!(start_of_a_merge_job(None).await, None, "unnamed it waits");
}

/// Of the jobs a queue read finds for a set, the newest is what may bring its place before the others back.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_queue_read_says_which_job_of_a_set_is_the_newest() {
    let mut rig = Rig::new(2).await;
    rig.configure(|config| config.policy.deploy_sets = true).await;
    rig.github.queue_job(REPO, &["cf-deploy"], "older");
    let newest = rig.github.queue_job(REPO, &["cf-deploy"], "newer");
    rig.service.discover().await;
    sessions_for(&rig, 3).await;
    rig.service.look_at_queue().await;
    let sets = rig.service.sets();
    let deploy = sets
        .iter()
        .find(|set| set.labels == ["cf-deploy"])
        .expect("the deploy set");
    let read = rig.machines.newest_queued(&(REPO.to_string(), deploy.id));
    assert_eq!(read.map(|(_, id)| id), Some(newest));
}

/// What a repository's jobs ask for once its merges use the deploy labels: three lists from variables, which a run takes
/// when its first job says a merge waits for it, each beside an ordinary set.
const MERGE_WORKFLOW: &str = r#"
on: push
jobs:
  light:
    runs-on: ${{ needs.scope.outputs.merge == 'true' && vars.MERGE_LIGHT && fromJSON(vars.MERGE_LIGHT) || 'cf-2g' }}
    steps: []
  heavy:
    runs-on: ${{ needs.scope.outputs.merge == 'true' && vars.MERGE_HEAVY && fromJSON(vars.MERGE_HEAVY) || 'cf-4g' }}
    steps: []
  build:
    runs-on: ${{ fromJSON(needs.scope.outputs.merge == 'true' && vars.MERGE_LIST || '["cf-4g","cf-linux"]') }}
    steps: []
"#;

/// A shared host of these labels that serves [`MERGE_WORKFLOW`], room for two cf-4g machines.
async fn with_merge_lists(host_labels: &[&str]) -> Rig {
    let mut rig = Rig::new(4).await;
    let host_labels: Vec<String> = host_labels.iter().map(|label| (*label).into()).collect();
    rig.configure(move |config| {
        config.policy.deploy_sets = true;
        config.policy.host_labels.clone_from(&host_labels);
        config.policy.first_labels = vec!["cf-gate".into()];
    })
    .await;
    rig.github.set_workflow(REPO, "ci.yml", MERGE_WORKFLOW);
    for (name, list) in [
        ("MERGE_LIGHT", r#"["cf-deploy","cf-gate"]"#),
        ("MERGE_HEAVY", r#"["cf-deploy-4g","cf-gate"]"#),
        ("MERGE_LIST", r#"["cf-deploy-4g","cf-linux","cf-gate"]"#),
    ] {
        rig.github.set_variable(REPO, name, list);
    }
    rig
}

/// Each list a run may take from a variable has a scale set before a job asks for it, beside the ordinary ones and with
/// the machine its size label names. A host without `cf-linux` leaves the sets that ask for it alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_label_lists_a_merge_may_take_have_their_sets_and_a_mac_keeps_off_cf_linux() {
    let both: &[(&str, Size)] = &[
        ("cf-2g", Size::G2),
        ("cf-4g", Size::G4),
        ("cf-deploy", Size::Deploy2),
        ("cf-deploy,cf-gate", Size::Deploy2),
        ("cf-deploy-4g", Size::Deploy4),
        ("cf-deploy-4g,cf-gate", Size::Deploy4),
    ];
    let linux: &[(&str, Size)] = &[
        ("cf-4g,cf-linux", Size::G4),
        ("cf-deploy-4g,cf-gate,cf-linux", Size::Deploy4),
    ];
    for (host, more) in [("cf-linux", linux), ("cf-macos", &[])] {
        let rig = with_merge_lists(&[host, "cf-gate"]).await;
        rig.service.discover().await;
        let mut want: Vec<(String, Size)> = both
            .iter()
            .chain(more)
            .map(|(labels, size)| ((*labels).to_string(), *size))
            .collect();
        want.sort_by(|a, b| a.0.cmp(&b.0));
        let mut sets: Vec<(String, Size)> = rig
            .service
            .sets()
            .into_iter()
            .map(|set| (set.labels.join(","), set.size))
            .collect();
        sets.sort_by(|a, b| a.0.cmp(&b.0));
        assert_eq!(sets, want, "{host}");
        assert_eq!(rig.service.discovery_error(), None, "{host}");
        let settings = rig.machines.settings();
        for (deploy, twin) in [(Size::Deploy2, Size::G2), (Size::Deploy4, Size::G4)] {
            assert_eq!(deploy.vm_bytes(), twin.vm_bytes());
            assert_eq!(settings.vcpus_of(deploy), settings.vcpus_of(twin));
        }
    }
}

/// The merge labels a run may take by a variable have their sets beside the ordinary ones, each with its own size. A
/// host without `cf-linux` leaves the list that asks for it alone. A public repository's are ordinary jobs: a fork's
/// pull request could name the label and go before every one of them.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn merge_labels_have_their_sets_and_go_before_nobody_in_a_public_repository() {
    const JOBS: &str = r#"
on: push
jobs:
  light:
    runs-on: ${{ needs.scope.outputs.merge == 'true' && vars.MERGE_LIGHT || 'cf-2g' }}
    steps: []
  build:
    runs-on: ${{ fromJSON(needs.scope.outputs.merge == 'true' && vars.MERGE_LIST || '["cf-4g","cf-linux"]') }}
    steps: []
"#;
    for host in ["cf-linux", "cf-macos"] {
        let mut rig = Rig::new(4).await;
        rig.configure(move |config| config.policy.host_labels = vec![host.into()])
            .await;
        rig.github.add_repo(OPEN, false);
        for repo in [REPO, OPEN] {
            rig.github.set_workflow(repo, "ci.yml", JOBS);
            rig.github.set_variable(repo, "MERGE_LIGHT", "cf-merge-2g");
            rig.github
                .set_variable(repo, "MERGE_LIST", r#"["cf-merge-4g","cf-linux"]"#);
        }
        rig.service.discover().await;
        let sizes = |repo: &str| -> Vec<(String, Size)> {
            let sets = rig.service.sets().into_iter().filter(|set| set.repo == repo);
            let mut sizes: Vec<_> = sets.map(|set| (set.labels.join(","), set.size)).collect();
            sizes.sort_by(|a, b| a.0.cmp(&b.0));
            sizes
        };
        let of = |light: Size, list: Size| -> Vec<(String, Size)> {
            let all = [
                ("cf-2g", Size::G2),
                ("cf-4g,cf-linux", Size::G4),
                ("cf-linux,cf-merge-4g", list),
                ("cf-merge-2g", light),
            ];
            let served = all
                .iter()
                .filter(|(labels, _)| host == "cf-linux" || !labels.contains("linux"));
            served
                .map(|(labels, size)| ((*labels).to_string(), *size))
                .collect()
        };
        assert_eq!(sizes(REPO), of(Size::Merge2, Size::Merge4), "{host}");
        assert_eq!(sizes(OPEN), of(Size::G2, Size::G4), "{host}, public");
        assert_eq!(rig.service.discovery_error(), None, "{host}");
        // One made private, then public again, is served as what it is at the next look.
        for (private, want) in [
            (true, of(Size::Merge2, Size::Merge4)),
            (false, of(Size::G2, Size::G4)),
        ] {
            rig.github.set_private(OPEN, private);
            rig.service.discover().await;
            assert_eq!(sizes(OPEN), want, "{host}, private: {private}");
        }
    }
}

/// A fork's queued merge job puts no merge set first on a private repository; the repository's own does.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_forks_queued_merge_job_makes_no_demand() {
    let rig = Rig::new(2).await;
    rig.github.set_workflow(
        REPO,
        "batch.yml",
        "on: push\njobs:\n  a:\n    runs-on: cf-merge-2g\n  b:\n    runs-on: cf-merge-4g\n",
    );
    let fork = rig
        .github
        .queue_job_at(REPO, &["cf-merge-2g"], "quick", "refs/pull/7/merge");
    rig.github.from_fork(fork);
    rig.github
        .queue_job_at(REPO, &["cf-merge-4g"], "quick", "refs/pull/8/merge");
    rig.service.discover().await;
    sessions_for(&rig, 3).await;
    rig.service.look_at_queue().await;
    let key = |label: &str| {
        let set = rig
            .github
            .scale_sets()
            .into_iter()
            .find(|set| set.labels == [label])
            .expect("the merge set");
        (REPO.to_string(), set.id)
    };
    assert_eq!(
        rig.machines.queued(&key("cf-merge-2g")),
        Some(false),
        "the fork's"
    );
    assert_eq!(
        rig.machines.queued(&key("cf-merge-4g")),
        Some(true),
        "the branch's"
    );
}

/// A merge job's machine is its twin's in every report and record: a console and a Runner that know no merge size, one
/// rolled back to say, read a cf-4g. A Runner started again keeps the machine and its job.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_merge_jobs_machine_is_reported_and_kept_as_its_twins() {
    let mut rig = Rig::new(4).await;
    rig.github.set_workflow(
        REPO,
        "ci.yml",
        "on: push\njobs:\n  a:\n    runs-on: cf-merge-4g\n    steps: []\n",
    );
    rig.service.discover().await;
    sessions_for(&rig, 1).await;
    let job = rig.github.queue_job(REPO, &["cf-merge-4g"], "batch");
    rig.settles("a machine for the merge job", || {
        rig.github.github_looks();
        rig.standing().len() == 1
    })
    .await;
    let runner = rig.standing()[0].clone();
    rig.github.start_job(&runner);
    let sizes = |report: &Value| -> (Vec<Value>, Vec<Value>) {
        let of = |list: &str| {
            report["status"][list]
                .as_array()
                .expect("a list")
                .iter()
                .map(|entry| entry["size"].clone())
                .collect()
        };
        (of("runners"), of("sizes"))
    };
    let said = sizes(&rig.report());
    assert_eq!(said.0, [json!("cf-4g")], "the machine");
    assert!(
        said.1
            .iter()
            .all(|size| !size.as_str().expect("a label").contains("merge")),
        "{:?}",
        said.1
    );
    rig.restart().await;
    assert_eq!(rig.standing(), std::slice::from_ref(&runner), "kept");
    assert_eq!(sizes(&rig.report()).0, [json!("cf-4g")]);
    assert_eq!(rig.github.job_state(job), Some(JobState::Running(runner)));
}

/// A variable changes while a job of its old list is queued: a host with room keeps the very set the job waits for. A
/// full one closes it, since it reads no queue, and makes it again once it has room; the job runs then.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_job_queued_before_its_variable_changed_keeps_a_set_where_there_is_room() {
    let old = ["cf-deploy", "cf-gate"];
    for full in [false, true] {
        let rig = with_merge_lists(&["cf-linux", "cf-gate"]).await;
        let floor = rig.parts.settings.away.floor_bytes;
        let leave = |bytes: u64| {
            rig.machines
                .with_host(|host| host.set(|reading| reading.available_bytes = floor + bytes));
        };
        rig.service.discover().await;
        sessions_for(&rig, 8).await;
        let id = || {
            let sets = rig.github.scale_sets();
            sets.iter().find(|set| set.labels == old).map(|set| set.id)
        };
        let before = id().expect("the old list's set");
        leave(1 << 29);
        rig.settles("no poll offers room", || {
            let sets = rig.github.scale_sets();
            sets.iter().all(|set| set.capacity == (Some(0), Some(0)))
        })
        .await;
        let job = rig.github.queue_job(REPO, &old, "check");
        let has_room = || rig.machines.snapshot().room(Size::G2).fits();
        if !full {
            leave(64 << 30);
            rig.settles("room again", has_room).await;
        }
        rig.github
            .set_variable(REPO, "MERGE_LIGHT", r#"["cf-deploy","cf-ops"]"#);
        rig.service.discover().await;
        assert_eq!(id(), (!full).then_some(before), "full: {full}");
        leave(64 << 30);
        rig.settles("room again", has_room).await;
        rig.service.look_at_queue().await;
        rig.settles("a machine for the job", || {
            rig.github.github_looks();
            rig.standing().len() == 1
        })
        .await;
        rig.github.start_job(&rig.standing()[0]);
        assert!(matches!(rig.github.job_state(job), Some(JobState::Running(_))));
    }
}

mod central_queue;
