//! One Mac with its machines and GitHub's list of its Actions runners, without a GitHub: for tests of the machines'
//! side alone.

use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::atomic::AtomicUsize;
use std::time::Duration;

use cf_budget::Size;
use cf_daemon::names::job_name;
use cf_daemon::testing::{FakeVms, ReportLog, TestMachines, TestParts, pass, settings_for};
use cf_daemon::{
    Answer, Claim, EndKind, EventKind, Events, HostError, Hosts, JobEvent, JobReport, MemoryStore,
    RESULT_WAIT, Roster, RunnerSpec, Seen, Slots, Store, Ticket, Vms,
};
use cf_harness::TestClock;
use cf_secret::Secret;
use time::OffsetDateTime;

pub const SIZE: Size = Size::G2;
pub const REPO: &str = "org/app";
/// GitHub's number for it.
pub const REPO_ID: u64 = 4242;
pub const SET: i64 = 7;

/// A 16 GB Mac host of 2026-10-13: 16 GB and 8 cores, given to CI. A cap of 12 GiB, a floor of 2 GiB, 6 vCPUs: a cf-2g
/// machine takes 2 of them, a cf-4g 3, a cf-6g or cf-8g 4.
pub fn mac16() -> cf_budget::Settings {
    cf_budget::Settings::for_host(
        cf_budget::HostFacts {
            total_bytes: 16 * cf_budget::GIB,
            cores: 8,
        },
        cf_budget::Mode::Dedicated,
    )
}

/// The peak of the job on the Mac host's first cf-4g machine, and what the Mac held for that machine.
pub const MAC16_PEAK: u64 = 1577 * cf_budget::MIB;
pub const MAC16_HELD: u64 = 4109 * cf_budget::MIB;

/// The 16 GB Mac with its first machine running, a cf-4g one, its job's peak and the vm-host's reading of the Mac as given.
pub async fn mac16_with_one(peak: u64, held: Option<u64>) -> (World, String) {
    let mut w = World::on(mac16());
    let runner = w.running_sized(Size::G4).await;
    w.parts.vms.usage(job_name(&runner), peak, 0);
    w.parts.vms.resident(job_name(&runner), held);
    pass(&w.m, 1);
    (w, runner)
}

/// One Mac with its machines, and GitHub's list of the Actions runners registered from it.
pub struct World {
    pub parts: TestParts,
    /// The wall clock, `parts.clock`.
    pub clock: Arc<TestClock>,
    pub m: Arc<TestMachines>,
    /// The Actions runners GitHub has registered.
    pub registered: BTreeSet<String>,
    next: u32,
}

impl World {
    /// How often the listeners' bells have rung.
    pub fn nudges(&self) -> usize {
        self.parts.nudges.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// A Mac with room for `machines` machines of the test's size.
    pub fn new(machines: u32) -> World {
        World::on(settings_for(machines))
    }

    /// A Mac with room for `machines` machines that keeps jobs' caches in `dir`, `budget` bytes of them.
    pub fn with_cache(machines: u32, dir: &std::path::Path, budget: u64) -> World {
        let mut world = World::new(machines);
        world.parts.cache = Some((dir.to_path_buf(), budget));
        world.m = world.parts.machines(None);
        world
    }

    /// A Mac with these numbers.
    pub fn on(settings: cf_budget::Settings) -> World {
        World::keeping(settings, Arc::new(MemoryStore::default()))
    }

    /// A Mac with these numbers whose records are kept there.
    pub fn keeping(settings: cf_budget::Settings, store: Arc<dyn Store>) -> World {
        let clock = Arc::new(TestClock::default());
        let parts = TestParts {
            vms: FakeVms::default(),
            store,
            roster: Arc::new(Roster::new()),
            clock: clock.clone(),
            reports: Arc::new(ReportLog::default()),
            settings,
            nudges: Arc::new(AtomicUsize::new(0)),
            boot: "start-1".into(),
            cache: None,
            bell: Arc::default(),
        };
        let m = parts.machines(None);
        World {
            parts,
            clock,
            m,
            registered: BTreeSet::new(),
            next: 0,
        }
    }

    /// The machines of a test that drives them otherwise too, a scaler's, with the same parts.
    pub fn beside(parts: TestParts, clock: Arc<TestClock>, m: Arc<TestMachines>) -> World {
        World {
            clock,
            parts,
            m,
            registered: BTreeSet::new(),
            next: 0,
        }
    }

    /// The daemon dies and starts again: the Mac's clock goes on, the records and the vm-hosts are what they were.
    pub fn restart(&mut self) {
        let host = self.m.with_host(|host| host.clone());
        self.parts.roster = Arc::new(Roster::new());
        self.m = self.parts.restored(host);
    }

    /// The Mac itself starts again: no process of before is left.
    pub fn reboot(&mut self) {
        for job in self.parts.vms.standing() {
            self.parts.vms.die(&job);
        }
        self.parts.boot.push_str("-and-one-more");
        self.restart();
    }

    pub fn name(&mut self) -> String {
        self.next += 1;
        format!("mac-b-j{:07}", self.next)
    }

    /// A job is assigned and there is room: a slot, a registration at GitHub, a machine.
    pub async fn start(&mut self) -> String {
        self.start_sized(SIZE).await
    }

    /// [`World::start`] with a machine of this size.
    pub async fn start_sized(&mut self, size: Size) -> String {
        let Claim::Start(ticket) = self.m.claim(size, None) else {
            panic!("no room for the job");
        };
        self.start_as(ticket, size).await.expect("the machine starts")
    }

    pub async fn start_on(&mut self, ticket: Ticket) -> Result<String, HostError> {
        self.start_as(ticket, SIZE).await
    }

    /// A machine of this size on a slot.
    pub async fn start_as(&mut self, ticket: Ticket, size: Size) -> Result<String, HostError> {
        let runner = self.register();
        self.start_registered(&runner, ticket, size).await.map(|_| runner)
    }

    /// A new Actions runner's intent is written, and GitHub registers it.
    pub fn register(&mut self) -> String {
        let runner = self.name();
        self.m.registering(&runner, REPO, SET);
        self.registered.insert(runner.clone());
        runner
    }

    /// The machine of an Actions runner [`World::register`] registered, on a slot.
    pub async fn start_registered(
        &mut self,
        runner: &str,
        ticket: Ticket,
        size: Size,
    ) -> Result<(), HostError> {
        self.m
            .start(RunnerSpec {
                name: runner.to_string(),
                repo: REPO.into(),
                scale_set_id: SET,
                runner_id: i64::from(self.next),
                size,
                cache: Some(cf_daemon::caches::CacheRepo {
                    id: REPO_ID,
                    default_branch: "main".into(),
                }),
                ticket,
                jit_config: Secret::new("jit".to_string()),
            })
            .await
            .map(|_| ())
    }

    /// Whether this Actions runner's guest is up.
    pub fn up(&self, runner: &str) -> bool {
        matches!(self.parts.vms.look(job_name(runner)), Seen::Alive(state) if state.boot_ms.is_some())
    }

    /// GitHub says a job started on the Actions runner, or completed with this result.
    pub fn github(&self, kind: EventKind, runner: &str, result: &str) {
        self.github_run(kind, runner, result, "push", "ci.yml");
    }

    /// [`World::github`] for a run of this event, of a workflow at this ref (`owner/name/…/ci.yml@refs/heads/main`).
    pub fn github_run(&self, kind: EventKind, runner: &str, result: &str, event: &str, workflow: &str) {
        self.m.job(&JobEvent {
            kind,
            runner: runner.into(),
            repo: REPO.into(),
            job: "build".into(),
            workflow: workflow.into(),
            run_id: 42,
            event: event.into(),
            queued_at: Some(OffsetDateTime::UNIX_EPOCH),
            started_at: Some(OffsetDateTime::UNIX_EPOCH),
            at: OffsetDateTime::UNIX_EPOCH,
            result: result.into(),
            out_of_memory: false,
        });
    }

    /// A job started on a new machine.
    pub async fn running(&mut self) -> String {
        self.running_sized(SIZE).await
    }

    /// [`World::running`] on a machine of this size.
    pub async fn running_sized(&mut self, size: Size) -> String {
        let runner = self.start_sized(size).await;
        self.github(EventKind::Started, &runner, "");
        runner
    }

    /// What the service does every few seconds: GitHub removes the registrations the machines name.
    pub fn sweep(&mut self) {
        for registration in self.m.registrations_to_remove() {
            // GitHub answers a removal of what it has; one gone already is a 404.
            let answer = if self.registered.remove(&registration.runner) {
                Answer::Removed
            } else {
                Answer::Gone
            };
            self.m.answered(&registration.runner, answer);
        }
    }

    /// The scaler finds this idle machine surplus.
    pub fn retire(&self, runner: &str) {
        self.m.retire(REPO, SET, 1, &[runner.to_string()]);
    }

    pub fn reports(&self) -> Vec<JobReport> {
        self.parts.reports.all()
    }

    /// The end kinds reported, by Actions runner.
    pub fn ends(&self) -> Vec<(String, EndKind)> {
        self.reports()
            .into_iter()
            .filter_map(|r| r.end.map(|end| (r.runner, end)))
            .collect()
    }

    pub fn slots(&self) -> usize {
        self.m.snapshot().budget.slots.len()
    }

    /// Nothing is left of any job: no machine, no file, no memory held, no registration, no record. A record is
    /// kept for as long as GitHub's word of a job may still come.
    pub fn assert_nothing_left(&mut self) {
        self.sweep();
        pass(&self.m, RESULT_WAIT.as_secs() + 2);
        self.sweep();
        assert_eq!(
            self.parts.vms.standing(),
            Vec::<String>::new(),
            "a machine stands"
        );
        assert_eq!(self.parts.vms.files(), Vec::<String>::new(), "files are left");
        assert_eq!(self.slots(), 0, "memory is held");
        assert_eq!(self.registered, BTreeSet::new(), "registered at GitHub");
        assert_eq!(self.parts.store.load(), [], "records are left");
        assert_eq!(self.m.snapshot().machines, [], "a machine is listed");
    }
}

pub fn ids(reports: &[JobReport]) -> Vec<String> {
    reports.iter().map(|r| r.id.clone()).collect()
}

/// A steady load: jobs of `size`, each running `job_s` and followed at once by the next, the first ones started
/// `phases` seconds in.
pub struct Load {
    pub size: Size,
    pub job_s: u64,
    pub phases: Vec<u64>,
}

impl Load {
    /// Three, a third of a job apart.
    pub fn thirds(size: Size, job_s: u64) -> Load {
        Load {
            size,
            job_s,
            phases: vec![0, job_s / 3, 2 * job_s / 3],
        }
    }
}

/// The longest a job passed by a load of jobs `job_s` long waits on the Mac host, as long as GitHub leaves it here: the
/// hold, [`cf_daemon::PASSED_LIMIT`], and a job of the load that started just before room was made again.
pub fn passed_bound(job_s: u64) -> u64 {
    cf_budget::HOLD_WAIT.0 / 1000 + cf_daemon::PASSED_LIMIT.0 / 1000 + job_s
}

/// A [`Load`] on a world's machines, second by second.
pub struct Steady {
    size: Size,
    job_s: u64,
    /// Whether the wall clock goes on with the Mac's, for a scaler that reads it.
    wall: bool,
    /// (Actions runner, when its job ends, whether the next job of the load follows it)
    running: Vec<(String, u64, bool)>,
    waiting: Vec<Ticket>,
    /// The seconds since the load began.
    pub now: u64,
}

impl Steady {
    /// Starts the load's first jobs at their phases, and runs it until it is steady: one job's length in.
    pub async fn start(w: &mut World, load: &Load, wall: bool) -> Steady {
        let mut steady = Steady {
            size: load.size,
            job_s: load.job_s,
            wall,
            running: Vec::new(),
            waiting: Vec::new(),
            now: 0,
        };
        for &phase in &load.phases {
            steady.pass(w, phase - steady.now);
            let runner = w.running_sized(load.size).await;
            steady.running.push((runner, phase + load.job_s, true));
        }
        steady.pass(w, load.job_s - steady.now);
        steady
    }

    /// Time passes on the Mac, and on the wall clock when it goes on with it.
    pub fn pass(&mut self, w: &World, seconds: u64) {
        if self.wall {
            w.clock.advance(Duration::from_secs(seconds));
        }
        pass(&w.m, seconds);
        self.now += seconds;
    }

    /// A machine of another size, started now: its job runs as long as one of the load, and none follows it.
    pub async fn begin(&mut self, w: &mut World, ticket: Ticket, size: Size) {
        let runner = begin(w, ticket, size).await;
        self.running.push((runner, self.now + self.job_s, false));
    }

    /// The jobs whose time is up end, the next of the load is assigned for each, and those in line that may start do.
    pub async fn settle(&mut self, w: &mut World) {
        let (over, on): (Vec<_>, Vec<_>) = std::mem::take(&mut self.running)
            .into_iter()
            .partition(|(_, end, _)| *end <= self.now);
        self.running = on;
        for (runner, _, next) in over {
            w.parts.vms.end(job_name(&runner), cf_vmhost::End::Ok);
            w.github(EventKind::Completed, &runner, "succeeded");
            self.pass(w, 2);
            if !next {
                continue;
            }
            match w.m.claim(self.size, None) {
                Claim::Start(ticket) => {
                    let runner = begin(w, ticket, self.size).await;
                    self.running.push((runner, self.now + self.job_s, true));
                }
                Claim::Waits { ticket, .. } => self.waiting.push(ticket),
                other => panic!("{other:?}"),
            }
        }
        for ticket in std::mem::take(&mut self.waiting) {
            if w.m.ready(ticket) {
                let runner = begin(w, ticket, self.size).await;
                self.running.push((runner, self.now + self.job_s, true));
            } else {
                self.waiting.push(ticket);
            }
        }
    }
}

/// Starts the machine of a slot that is ready, and its job: says its Actions runner.
pub async fn begin(w: &mut World, ticket: Ticket, size: Size) -> String {
    let runner = w.start_as(ticket, size).await.expect("starts");
    w.github(EventKind::Started, &runner, "");
    runner
}
