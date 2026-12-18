use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use cf_console_client::{JobRef, LeftJob};
use cf_ghapp::Clock;
use cf_scaleset::{Error, JobBase, Message, Statistics};
use time::OffsetDateTime;

use crate::caches::CacheTerms;
use crate::evidence::{Left, left_why};
use crate::first::goes_first;
use crate::machines::Answer;
use crate::names::runner_name;
use crate::roster::{JobInfo, Roster, Runner};
use crate::traits::{
    Capped, Claim, EventKind, Events, Hosts, JobEvent, Jobs, Reach, Registry, RunnerSpec, Slots, Ticket,
};
use crate::turns::turn_of;
use cf_budget::{DEFER_LIMIT, Size, Turn};
use cf_vmhost::OutOfMemory;

/// How long a new Actions runner may wait for its job before it counts as surplus.
pub const IDLE_GRACE: Duration = Duration::from_secs(2 * 60);

/// How long a slot stays promised to an acquired job the service has not assigned. The Go manager's reservations
/// ran out after the same two minutes.
pub const PROMISE_TTL: Duration = Duration::from_secs(2 * 60);

/// How long a job GitHub assigned here may wait in line before its scale set offers it no more room. GitHub takes a
/// job no Actions runner took back after five minutes and hands it to a scale set whose polls have room; past this,
/// those of this machine have none for it, so it goes to another machine if one has room, and runs here only if room
/// comes before.
pub const PLACE_LIMIT: Duration = Duration::from_secs(10 * 60);

/// How often an Actions runner whose name is taken is registered again under another.
const NAME_TRIES: usize = 3;

/// How many offered jobs the scaler remembers first seeing, for [`DEFER_LIMIT`].
const OFFERS_KEPT: usize = 512;

/// What the last poll of a scale set found of the machine's room for its size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Room {
    /// No machine of the size fits now, or the poll offered nothing for its own reasons.
    #[default]
    None,
    /// The poll offered GitHub room a machine fits in now.
    Offered,
    /// A machine fits, but another scale set's poll offers the room ([`Slots::offer_room`]): GitHub hands this one
    /// none of it until the offer comes round.
    Elsewhere,
}

/// What one scale set's scaler needs to know about itself.
#[derive(Debug, Clone)]
pub struct ScalerConfig {
    /// The scale set.
    pub scale_set_id: i64,
    /// Its repository, `owner/name`.
    pub repo: String,
    /// This machine's name, the start of every Actions runner's name.
    pub machine: String,
    /// The size of the scale set's machines.
    pub size: Size,
    /// The kind its jobs are of when the host runs only so many of them at once ([`Capped`]); none for any other.
    pub capped: Option<Capped>,
    /// Which hosts can run its jobs ([`Reach::of`] its labels): on a host that decides alone, only a set no headless
    /// host serves is offered a place in line without the console naming its size.
    pub reach: Reach,
    /// The labels whose jobs go first ([`crate::first`]): a job that asks for one of them is put first in line.
    pub first_labels: Vec<String>,
    /// What its jobs need to get its cache now; none when they get none ([`crate::caches::CacheRepo::of`]).
    pub cache: CacheTerms,
}

/// A slot promised to a job this scaler acquired.
#[derive(Debug, Clone, Copy)]
struct Promise {
    ticket: Ticket,
    since: SystemTime,
}

/// Asks whether an Actions runner whose machine is gone had lost a process for memory, once per Actions runner.
pub type WasOutOfMemory = Arc<dyn Fn(&str) -> bool + Send + Sync>;

/// Turns one scale set's messages into Actions runners: it takes jobs while the machine has room, starts one Actions
/// runner per assigned job, and retires Actions runners whose job went away. [`cf_scaleset::listen`] calls it one
/// message at a time.
///
/// A message may arrive again after a failure: acquiring a job twice does nothing, and Actions runners follow the
/// service's counts, not the number of messages.
///
/// The slots it promised and no Actions runner took go back by themselves: after [`PROMISE_TTL`] without an assignment,
/// and when the scaler is dropped.
pub struct Scaler<J, R, H> {
    config: ScalerConfig,
    jobs: J,
    registry: R,
    hosts: H,
    slots: Arc<dyn Slots>,
    roster: Arc<Roster>,
    clock: Arc<dyn Clock>,
    events: Option<Arc<dyn Events>>,
    was_out_of_memory: Option<WasOutOfMemory>,
    /// Slots promised to jobs this scaler acquired and whose Actions runners have not started, oldest first.
    promised: Vec<Promise>,
    /// Places in line of assigned jobs the machine has no room for yet, oldest first.
    waiting: Vec<Ticket>,
    /// Jobs GitHub assigned to the scale set that no Actions runner here has started, oldest first: what a new place
    /// in line stands for. GitHub hands a scale set's jobs to its Actions runners itself, so this is the scaler's
    /// best guess of which job a machine started next will run, assuming the order they were assigned in.
    pending: Vec<JobBase>,
    /// When each job was first assigned here, whether GitHub took it back and handed it here again since: a job that
    /// waited [`PLACE_LIMIT`] is offered no more room. The oldest go past [`OFFERS_KEPT`].
    assigned_since: Vec<Assigned>,
    /// Offered jobs by request ID, with when they were first offered: one passed over goes first after
    /// [`DEFER_LIMIT`].
    offered: Vec<(i64, SystemTime)>,
    /// Why the scale set's jobs can never run on this machine, when its settings rule the size out.
    never: Arc<Mutex<Option<String>>>,
    /// The counts as the service last reported them.
    last: Arc<Mutex<Option<Statistics>>>,
    /// The room the last poll found, a place in line none.
    room: Arc<Mutex<Room>>,
    /// How many Actions runners the scale set's assigned jobs need now: the service's count, less the jobs that ended
    /// since without a new one. None before the first report.
    wanted: Option<usize>,
    /// The [`Hosts::unheard_mark`] when the service's count last came, or the newer one a quiet wait since proved
    /// those counts as new as ([`cf_scaleset::Scaler::heard_nothing`]).
    counted_mark: Option<u64>,
    /// The [`Hosts::unheard_mark`] when the last wait for the service's messages began.
    asked_mark: u64,
}

impl<J: Jobs, R: Registry, H: Hosts> Scaler<J, R, H> {
    /// A scaler for one scale set.
    pub fn new(
        config: ScalerConfig,
        jobs: J,
        registry: R,
        hosts: H,
        slots: Arc<dyn Slots>,
        roster: Arc<Roster>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Scaler {
            config,
            jobs,
            registry,
            hosts,
            slots,
            roster,
            clock,
            events: None,
            was_out_of_memory: None,
            promised: vec![],
            waiting: vec![],
            pending: vec![],
            assigned_since: vec![],
            offered: vec![],
            never: Arc::new(Mutex::new(None)),
            last: Arc::new(Mutex::new(None)),
            room: Arc::new(Mutex::new(Room::None)),
            wanted: None,
            counted_mark: None,
            asked_mark: 0,
        }
    }

    /// Where job events go.
    pub fn with_events(mut self, events: Arc<dyn Events>) -> Self {
        self.events = Some(events);
        self
    }

    /// Who knows whether an Actions runner whose machine is already gone had lost a process for memory.
    pub fn with_out_of_memory_check(mut self, was: WasOutOfMemory) -> Self {
        self.was_out_of_memory = Some(was);
        self
    }

    /// The scale set's job counts as the service last reported them, or none before its first report. The handle
    /// stays valid while the scaler is lent to the listener.
    pub fn statistics_handle(&self) -> Arc<Mutex<Option<Statistics>>> {
        self.last.clone()
    }

    /// Why this scale set's assigned jobs can never run here, or none while they can. The handle stays valid while
    /// the scaler is lent to the listener.
    pub fn never_handle(&self) -> Arc<Mutex<Option<String>>> {
        self.never.clone()
    }

    /// The room for a machine of the scale set's size the last poll found, offered by it or by another scale set's: a
    /// place in line ([`Slots::offers_place`]) is none. The handle stays valid while the scaler is lent to the
    /// listener.
    pub fn room_handle(&self) -> Arc<Mutex<Room>> {
        self.room.clone()
    }

    fn now(&self) -> OffsetDateTime {
        OffsetDateTime::from(self.clock.now())
    }

    fn event(&self, kind: EventKind, runner: &str, base: &JobBase, result: &str) -> JobEvent {
        JobEvent {
            kind,
            runner: runner.to_string(),
            repo: base.repository(),
            job: base.job_display_name.clone(),
            workflow: base.job_workflow_ref.clone(),
            run_id: base.workflow_run_id,
            event: base.event_name.clone(),
            queued_at: base.queue_time,
            started_at: base.runner_assign_time,
            at: self.now(),
            result: result.to_string(),
            out_of_memory: false,
        }
    }

    /// Whether the Actions runner's machine lost a process to the kernel for memory. The completion usually comes while
    /// the machine still stands and has lost none so far; for that one, for one already gone and for one whose vm-host
    /// cannot say, whoever watches machines go knows. Only a vm-host that cannot say is worth a warning.
    async fn out_of_memory(&self, runner: &str) -> bool {
        if runner.is_empty() {
            return false;
        }
        let recorded = || self.was_out_of_memory.as_ref().is_some_and(|was| was(runner));
        match self.roster.get(runner) {
            Some(r) if !r.handle.is_empty() => match self.hosts.out_of_memory(&r.handle).await {
                OutOfMemory::Yes(_) => true,
                OutOfMemory::No => false,
                OutOfMemory::NotSoFar => recorded(),
                OutOfMemory::Unknown { reason } => {
                    let recorded = recorded();
                    tracing::warn!(
                        runner = %runner, %reason, recorded,
                        "the job's vm-host could not say whether the job ran out of memory; what the Runner recorded of its machine is used"
                    );
                    recorded
                }
            },
            _ => recorded(),
        }
    }

    async fn handle(&mut self, message: &Message) -> Result<(), Error> {
        self.acquire(message).await?;
        let now = self.clock.now();
        // GitHub hands a job it took back to a scale set again within minutes. One away for longer ran elsewhere, and
        // what comes under its run and name is a re-run, which waited nowhere.
        self.assigned_since.retain(|assigned| {
            assigned
                .left
                .is_none_or(|left| now.duration_since(left).unwrap_or(Duration::ZERO) < PLACE_LIMIT)
        });
        for job in &message.assigned {
            // A message that comes again after a failure names the same jobs again.
            if !self.pending.iter().any(|p| same_job(p, job)) {
                self.pending.push(job.clone());
            }
            match self
                .assigned_since
                .iter_mut()
                .find(|assigned| same_job(&assigned.job, job))
            {
                Some(assigned) => {
                    assigned.left = None;
                    assigned.given = now;
                }
                None => self.assigned_since.push(Assigned {
                    job: job.clone(),
                    since: now,
                    given: now,
                    left: None,
                }),
            }
        }
        // A job assigned here that completes with no Actions runner left unstarted: the report names it.
        for done in message
            .completed
            .iter()
            .filter(|done| done.runner_name.is_empty())
        {
            if let Some(assigned) = self.pending.iter().find(|p| same_job(p, &done.job)) {
                self.left_here(now, assigned, Some(&done.job), Left::Completed);
            }
        }
        // A job an Actions runner took, here or elsewhere, waits in no line. One taken back (a cancel with no Actions
        // runner) keeps its age, should it come here again.
        let ran = message.started.iter().map(|s| (&s.job, s.runner_name.as_str()));
        for (job, runner) in ran.chain(message.completed.iter().map(|c| (&c.job, c.runner_name.as_str()))) {
            if runner.is_empty() {
                for assigned in self.assigned_since.iter_mut().filter(|a| same_job(&a.job, job)) {
                    assigned.left = Some(now);
                }
            } else {
                self.assigned_since
                    .retain(|assigned| !same_job(&assigned.job, job));
            }
        }
        let excess = self.assigned_since.len().saturating_sub(OFFERS_KEPT);
        self.assigned_since.drain(..excess);
        let ended = message.started.iter().map(|s| &s.job);
        for job in ended.chain(message.completed.iter().map(|c| &c.job)) {
            if let Some(at) = self.pending.iter().position(|p| same_job(p, job)) {
                self.pending.remove(at);
            }
        }
        for started in &message.started {
            let event = self.event(EventKind::Started, &started.runner_name, &started.job, "");
            self.roster.mark_busy(
                &self.config.repo,
                self.config.scale_set_id,
                &started.runner_name,
                JobInfo {
                    repo: event.repo.clone(),
                    name: event.job.clone(),
                    workflow: event.workflow.clone(),
                    run_id: event.run_id,
                    started: self.clock.now(),
                },
            );
            // GitHub says so with its next message, which may be most of a minute after the start: the line names
            // the start by GitHub's own time and how long its word took.
            let (at, heard_after_s) = heard(event.started_at, event.at);
            tracing::info!(
                runner = %started.runner_name, job = %started.job.job_display_name, %at, heard_after_s,
                "job started"
            );
            if let (Some(events), false) = (&self.events, started.runner_name.is_empty()) {
                events.job(&event);
            }
        }
        let mut finished = 0;
        for done in &message.completed {
            let mut event = self.event(EventKind::Completed, &done.runner_name, &done.job, &done.result);
            event.out_of_memory = self.out_of_memory(&done.runner_name).await;
            if self.roster.mark_done(
                &self.config.repo,
                self.config.scale_set_id,
                &done.runner_name,
                self.clock.now(),
            ) {
                finished += 1;
            }
            tracing::info!(runner = %done.runner_name, job = %done.job.job_display_name, result = %done.result, "job completed");
            if event.out_of_memory {
                tracing::warn!(
                    runner = %done.runner_name, job = %done.job.job_display_name, run = done.job.workflow_run_id,
                    result = %done.result,
                    "job ran out of memory: it used up its memory and swap, and the kernel killed processes of it"
                );
                if let Some(events) = &self.events {
                    events.out_of_memory(&event);
                }
            }
            // A job cancelled before any Actions runner took it completes without one: nothing ran here.
            if let (Some(events), false) = (&self.events, done.runner_name.is_empty()) {
                events.job(&event);
            }
        }
        match message.statistics {
            Some(stats) => {
                // A start or an end GitHub's word did not tie to its assignment leaves no job behind for long.
                let gone = self.pending.len().saturating_sub(stats.unstarted());
                for job in self.pending.drain(..gone).collect::<Vec<_>>() {
                    self.left_here(now, &job, None, Left::Counted);
                }
                self.wanted = Some(stats.assigned());
                self.counted_mark = Some(self.hosts.unheard_mark());
                *self.last.lock().expect("statistics") = Some(stats);
            }
            // Without new counts the old ones still name the jobs that just ended, and an Actions runner would start
            // for each. Every job that ended on an Actions runner of this scale set is one Actions runner fewer to
            // have; only the service's own counts raise the number again.
            None => self.wanted = self.wanted.map(|wanted| wanted.saturating_sub(finished)),
        }
        Ok(())
    }

    /// Takes the offered jobs that fit. A slot is promised to each before it is acquired, so no more is acquired
    /// than the machine can run; jobs another machine took first give their slots back.
    ///
    /// When not all fit, the jobs offered for longer than [`DEFER_LIMIT`] go first, then those of the main branch and
    /// deploys ([`turn_of`]), then the rest; the others stay offered at GitHub.
    async fn acquire(&mut self, message: &Message) -> Result<(), Error> {
        let now = self.clock.now();
        let mut offers: Vec<(u8, SystemTime, i64)> = vec![];
        for offer in &message.available {
            let id = offer.runner_request_id;
            if offers.iter().any(|&(_, _, seen)| seen == id) {
                continue;
            }
            let since = match self.offered.iter().find(|(seen, _)| *seen == id) {
                Some(&(_, since)) => since,
                None => {
                    self.offered.push((id, now));
                    now
                }
            };
            let waited = now.duration_since(since).unwrap_or(Duration::ZERO);
            let kind = if waited >= Duration::from_millis(DEFER_LIMIT.0) {
                0
            } else if turn_of(offer).urgent {
                1
            } else {
                2
            };
            offers.push((kind, since, id));
        }
        // Past the bound, those not offered now are forgotten, the newest of them first: they lose the least age.
        let mut excess = self.offered.len().saturating_sub(OFFERS_KEPT);
        let mut at = self.offered.len();
        while excess > 0 && at > 0 {
            at -= 1;
            let id = self.offered[at].0;
            if !offers.iter().any(|&(_, _, offered)| offered == id) {
                self.offered.remove(at);
                excess -= 1;
            }
        }
        if offers.is_empty() {
            return Ok(());
        }
        offers.sort_by_key(|&(kind, since, _)| (kind, since));
        let mut ids: Vec<i64> = offers.into_iter().map(|(_, _, id)| id).collect();
        // The promises are the scaler's as soon as they are made: were this call dropped while it waits for the
        // service, they would still run out or go back with the scaler.
        let first = self.promised.len();
        let mut refusal = None;
        for _ in 0..ids.len() {
            match self.slots.reserve_for(self.config.size, self.config.capped) {
                Ok(ticket) => self.promised.push(Promise {
                    ticket,
                    since: self.clock.now(),
                }),
                Err(why) => {
                    refusal = Some(why);
                    break;
                }
            }
        }
        let reserved = self.promised.len() - first;
        if reserved == 0 {
            let (open, reason) = self.slots.state();
            tracing::info!(offered = ids.len(), open, reason = %reason, why = ?refusal, "jobs offered; no free slot");
            return Ok(());
        }
        ids.truncate(reserved);
        let got = match self.jobs.acquire(&ids).await {
            Ok(got) => got,
            Err(e) => {
                self.give_back(first..self.promised.len());
                return Err(e);
            }
        };
        // A job acquired, or gone to another machine, is offered no more.
        self.offered.retain(|(id, _)| !ids.contains(id));
        // Jobs another machine took first give their slots back (the oldest of these promises, as the Go manager
        // did).
        let lost = reserved.saturating_sub(got.len());
        self.give_back(first..first + lost);
        tracing::info!(
            offered = message.available.len(),
            tried = ids.len(),
            acquired = got.len(),
            "jobs offered"
        );
        Ok(())
    }

    /// Gives back the slots promised to jobs the service did not assign within [`PROMISE_TTL`]: cancelled, or taken
    /// by an Actions runner elsewhere. A job assigned later still gets a slot, a free one ([`Slots::claim`]).
    fn expire_promises(&mut self) {
        let now = self.clock.now();
        let slots = &self.slots;
        self.promised.retain(|promise| {
            let waited = now.duration_since(promise.since).unwrap_or(Duration::ZERO);
            if waited < PROMISE_TTL {
                return true;
            }
            slots.release(promise.ticket);
            tracing::info!(waited = ?waited, "an acquired job was not assigned; its slot is free again");
            false
        });
    }

    /// Starts Actions runners for the jobs assigned to the scale set that have none, keeps a place in line for
    /// those the machine has no room for yet, and retires the surplus.
    async fn converge(&mut self) -> Result<(), Error> {
        let Some(assigned) = self.wanted else {
            return Ok(());
        };
        let active = self.active();
        // Jobs that waited in line and went away give their place back, the newest first.
        while active + self.waiting.len() > assigned
            && let Some(ticket) = self.waiting.pop()
        {
            self.slots.withdraw(ticket);
        }
        // Then those whose turn came.
        let mut at = 0;
        while at < self.waiting.len() {
            let ticket = self.waiting[at];
            if !self.slots.ready(ticket) {
                at += 1;
                continue;
            }
            self.waiting.remove(at);
            if let Err(e) = self.start(ticket).await {
                self.slots.withdraw(ticket);
                return Err(e);
            }
        }
        let active = self.active();
        // A job whose end only GitHub's answer about the registration told may be in counts from before that answer:
        // its Actions runner is gone, and no job is left to take. Counts a quiet wait since proved newer name none.
        let over = self.counted_mark.map_or(0, |at| {
            self.hosts
                .ended_unheard(&self.config.repo, self.config.scale_set_id, at)
        });
        // The jobs the Actions runners that wait for one take first, then those the places in line stand for.
        let taken = self.idle() + self.waiting.len();
        for n in 0..assigned.saturating_sub(active + over + self.waiting.len()) {
            let promised = (!self.promised.is_empty()).then(|| self.promised.remove(0).ticket);
            let turn = self.turn_for(taken + n);
            let claim = self.slots.claim_in_turn(self.config.size, promised, turn);
            if let Some(kind) = self.config.capped
                && let Claim::Start(ticket) | Claim::Waits { ticket, .. } = &claim
            {
                self.slots.mark_capped(*ticket, kind);
            }
            match claim {
                Claim::Start(ticket) => {
                    if let Err(e) = self.start(ticket).await {
                        self.slots.release(ticket);
                        return Err(e);
                    }
                }
                Claim::Waits { ticket, why } => {
                    tracing::info!(%why, "an assigned job waits in line for room");
                    self.waiting.push(ticket);
                }
                Claim::Never(why) => {
                    let mut never = self.never.lock().expect("never");
                    if never.as_deref() != Some(why.as_str()) {
                        tracing::error!(
                            size = self.config.size.label(), %why,
                            "an assigned job can never run on this machine: its settings rule the size out"
                        );
                        *never = Some(why);
                    }
                    return Ok(());
                }
            }
        }
        *self.never.lock().expect("never") = None;
        self.retune();
        if active > assigned {
            self.retire_surplus(active - assigned);
        }
        Ok(())
    }

    async fn start(&mut self, ticket: Ticket) -> Result<(), Error> {
        let at = Start {
            machine: &self.config.machine,
            repo: &self.config.repo,
            scale_set_id: self.config.scale_set_id,
            size: self.config.size,
            cache: Some(&self.config.cache),
        };
        start_runner(
            &self.registry,
            &self.hosts,
            &self.roster,
            &*self.clock,
            at,
            ticket,
        )
        .await?;
        Ok(())
    }

    /// Retires up to `n` Actions runners that waited past [`IDLE_GRACE`] for a job that never came, such as one
    /// cancelled before it started. Busy, finished and adopted Actions runners are left alone, and those already
    /// asking for their removal count ([`Hosts::retire`]).
    ///
    /// The scaler only asks: the lifecycle asks for the registration's removal, the sweep sends it, and GitHub's
    /// answer decides (`docs/job-state.md`).
    fn retire_surplus(&mut self, n: usize) {
        let (repo, set) = (self.config.repo.clone(), self.config.scale_set_id);
        let now = self.clock.now();
        let idle: Vec<String> = self
            .roster
            .runners(&repo, set)
            .into_iter()
            .filter(|runner| !runner.adopted && runner.idle_past_grace(now))
            .map(|runner| runner.name)
            .collect();
        self.hosts.retire(&repo, set, n, &idle);
    }

    /// The turn of the `at`th job GitHub assigned that no Actions runner here started.
    fn turn_for(&self, at: usize) -> Turn {
        let job = self.pending.get(at);
        Turn {
            repo: self.config.repo.clone(),
            first: job.is_some_and(|job| goes_first(&self.config.first_labels, &job.request_labels)),
            macos: self.config.capped == Some(Capped::MacOs),
            pool: self.config.reach.pool(),
            ..job.map(turn_of).unwrap_or_default()
        }
    }

    /// Gives each place in line the turn of the job it stands for now: jobs started, ended or went away since it was
    /// taken, and the places that went were the newest, whatever job went. The report names that job with it.
    fn retune(&self) {
        let idle = self.idle();
        for (k, &ticket) in self.waiting.iter().enumerate() {
            self.slots.set_turn(ticket, self.turn_for(idle + k));
            let job = self.pending.get(idle + k).map(|job| self.job_ref(job, None));
            self.slots.stands_for(ticket, job);
        }
    }

    /// The job as the report names it: what `heard` (a later message of it) says, else what its assignment said.
    fn job_ref(&self, assigned: &JobBase, heard: Option<&JobBase>) -> JobRef {
        let base = heard.unwrap_or(assigned);
        let repo = [base.repository(), assigned.repository()]
            .into_iter()
            .find(|repo| !repo.is_empty())
            .unwrap_or_else(|| self.config.repo.clone());
        let run = if base.workflow_run_id > 0 {
            base.workflow_run_id
        } else {
            assigned.workflow_run_id
        };
        let name = if base.job_display_name.is_empty() {
            &assigned.job_display_name
        } else {
            &base.job_display_name
        };
        let request = base.runner_request_id.max(assigned.runner_request_id);
        JobRef::of_message(repo, run, name, request)
    }

    /// Tells of a job assigned here that left at `now` before an Actions runner here started it.
    fn left_here(&self, now: SystemTime, assigned: &JobBase, heard: Option<&JobBase>, how: Left) {
        let Some(events) = &self.events else {
            return;
        };
        // The counts name no job: the one this scaler lets go of is its oldest, which need not be the one that went.
        let named = how != Left::Counted;
        let given = named
            .then(|| {
                self.assigned_since
                    .iter()
                    .find(|since| same_job(&since.job, assigned))
            })
            .flatten()
            .map(|since| since.given);
        let job = if named {
            self.job_ref(assigned, heard)
        } else {
            JobRef::of_message(self.config.repo.clone(), 0, "", 0)
        };
        let why = left_why(how, given, now);
        tracing::info!(
            repo = %job.repo, run = job.run_id, job = job.name.as_deref().unwrap_or_default(), %why,
            "a job assigned here left before it started here"
        );
        events.left_unstarted(
            now,
            LeftJob {
                job,
                size: self.config.size.label().to_string(),
                assigned_at: given.map(|given| crate::service::iso(crate::secs(given))),
                left_at: crate::service::iso(crate::secs(now)),
                why: why.to_string(),
            },
        );
    }

    /// The Actions runners of this scale set that wait for a job here.
    fn idle(&self) -> usize {
        let (repo, id) = (self.config.repo.as_str(), self.config.scale_set_id);
        self.roster
            .runners(repo, id)
            .iter()
            .filter(|runner| runner.waits())
            .count()
    }

    /// The Actions runners GitHub counts for this scale set: those with a machine, and those whose machine is gone
    /// under a job GitHub has not let go of.
    fn active(&self) -> usize {
        let (repo, id) = (self.config.repo.as_str(), self.config.scale_set_id);
        self.roster.active(repo, id) + self.hosts.lost_with_job(repo, id)
    }

    /// How many Actions runners this scale set may have at once right now, which every wait carries to the service:
    /// those it has, the jobs that wait in line, the slots promised to it, and one more while the machine has a free
    /// slot no other scale set's poll offers ([`Slots::offer_room`]). The service may fill
    /// every number it is given before any reports back, so offering all free slots to every scale set would let it
    /// assign this machine several times the jobs it can run while other machines stay idle. One at a time, a burst
    /// still fills the machine within a few polls: each assignment ends the wait and the next one offers the next slot.
    ///
    /// A paused machine, or one that waits for its machines to end, offers only what runs and what it promised: GitHub
    /// takes a job in line back after five minutes and then hands it to a machine that runs it. A job in line past
    /// [`PLACE_LIMIT`] gets no room either, nor does any new job while it waits; while room is made again for its size,
    /// one such job still counts.
    pub fn capacity(&self) -> usize {
        let held = self.active() + self.promised.len();
        let set = (self.config.repo.clone(), self.config.scale_set_id);
        *self.room.lock().expect("room") = Room::None;
        if self.slots.held() {
            self.slots.withdraw_offer(&set);
            return held;
        }
        let overdue = self.overdue();
        let size = self.config.size;
        let (open, room) = if overdue > 0
            || self
                .config
                .capped
                .is_some_and(|kind| self.slots.capped_room(kind) == 0)
        {
            self.slots.withdraw_offer(&set);
            (0, Room::None)
        } else {
            let reach = self.config.reach;
            let open = self.slots.offer_room(&set, size, self.config.capped, reach);
            let room = if self.slots.offers_place(size, reach) {
                Room::None
            } else if open > 0 {
                Room::Offered
            } else if self.slots.open_slots(size, reach) > 0 {
                Room::Elsewhere
            } else {
                Room::None
            };
            (open, room)
        };
        *self.room.lock().expect("room") = room;
        held + self.waiting.len() - overdue + open
    }

    /// How many of the jobs the places in line stand for were first assigned here [`PLACE_LIMIT`] ago or more: one
    /// fewer while room is made again for the size, which comes only after its jobs were passed that long. That room
    /// is for one job; the others are GitHub's to run elsewhere.
    fn overdue(&self) -> usize {
        if self.waiting.is_empty() {
            return 0;
        }
        let now = self.clock.now();
        let stood_for = self.pending.iter().skip(self.idle()).take(self.waiting.len());
        let overdue = stood_for
            .filter(|job| {
                self.assigned_since.iter().any(|assigned| {
                    same_job(&assigned.job, job)
                        && now.duration_since(assigned.since).unwrap_or(Duration::ZERO) >= PLACE_LIMIT
                })
            })
            .count();
        if self.slots.makes_room_again(self.config.size) {
            overdue.saturating_sub(1)
        } else {
            overdue
        }
    }
}

impl<J: Jobs, R: Registry, H: Hosts> cf_scaleset::Scaler for Scaler<J, R, H> {
    async fn scale(&mut self, message: Option<&Message>) -> Result<usize, Error> {
        if let Some(message) = message {
            self.handle(message).await?;
        }
        // After the Actions runners started: a job assigned late still finds the slot promised to it.
        self.converge().await?;
        self.expire_promises();
        let capacity = self.capacity();
        // The next wait begins after this: a job's end the sweep found from here on is newer than it.
        self.asked_mark = self.hosts.unheard_mark();
        Ok(capacity)
    }

    fn not_sent(&mut self) {
        self.slots
            .offer_not_sent(&(self.config.repo.clone(), self.config.scale_set_id));
    }

    /// A job whose end only the sweep found had its end message lost with a session: one in this session would have
    /// ended the wait. So the counts in hand, all of this session (each session's first message brings its own),
    /// came after each such end found before the wait began, and name none of them.
    fn heard_nothing(&mut self) {
        if let Some(counted) = &mut self.counted_mark {
            *counted = (*counted).max(self.asked_mark);
        }
    }
}

/// Where an Actions runner is registered and what machine it gets.
#[derive(Debug, Clone, Copy)]
pub struct Start<'a> {
    /// This machine's name, the start of every Actions runner's name.
    pub machine: &'a str,
    /// The repository, `owner/name`.
    pub repo: &'a str,
    /// The scale set, or [`crate::held::OWN`] for an Actions runner of its own.
    pub scale_set_id: i64,
    /// The machine's size.
    pub size: Size,
    /// What its jobs need to get its cache; none when they get none ([`crate::caches::CacheRepo::of`]).
    pub cache: Option<&'a CacheTerms>,
}

/// Registers an Actions runner with `registry` and starts its machine in the slot `ticket`, which is the machine's
/// from then on. Says the Actions runner's name. After an error the slot is still the caller's, and nothing is left
/// at GitHub that the host does not know to remove.
pub async fn start_runner<R: Registry, H: Hosts>(
    registry: &R,
    hosts: &H,
    roster: &Roster,
    clock: &dyn Clock,
    at: Start<'_>,
    ticket: Ticket,
) -> Result<String, Error> {
    let mut tries = 0;
    let (name, jit) = loop {
        tries += 1;
        // Never the name of an Actions runner this machine has: its record is kept under the name.
        let name = loop {
            let name = runner_name(at.machine, rand::random::<u32>());
            if roster.get(&name).is_none() {
                break name;
            }
        };
        hosts.registering(&name, at.repo, at.scale_set_id);
        match registry.generate_jit(&name).await {
            Ok(jit) => break (name, jit),
            Err(e) => {
                // A refusal leaves nothing at GitHub; anything else may have registered the name before it
                // failed. A taken name is no refusal: only this machine makes names that begin with its own,
                // so the name is taken by a try of this call whose answer was lost on the way.
                // A 409 that says when to ask again is no taken name but the console's word that no job waits for
                // this one yet (a trusted host's `no_trusted_job`): nothing was made.
                let no_job_yet = e.is_no_job_yet();
                let refused = e
                    .status()
                    .is_some_and(|status| (400..500).contains(&status) && (status != 409 || no_job_yet));
                if refused {
                    hosts.not_registered(&name);
                } else {
                    hosts.registration_unsure(&name);
                }
                if no_job_yet {
                    return Err(e);
                }
                // The name is taken: names are random, another try uses another.
                if e.status() == Some(409) && tries < NAME_TRIES {
                    continue;
                }
                tracing::warn!(runner = %name, error = %e, "could not register an Actions runner");
                return Err(e);
            }
        }
    };
    let id = jit.runner.id;
    match start_registered(hosts, roster, clock, at, ticket, name.clone(), jit).await {
        Ok(()) => Ok(name),
        Err(error) => {
            match registry.remove_runner(id).await {
                Ok(_) => hosts.not_registered(&name),
                Err(remove) => {
                    tracing::warn!(runner = %name, error = %remove, "could not unregister an Actions runner that failed to start")
                }
            }
            Err(error)
        }
    }
}

/// Starts a registration made here or by the console. The caller owns cleanup on failure.
pub(crate) async fn start_registered<H: Hosts>(
    hosts: &H,
    roster: &Roster,
    clock: &dyn Clock,
    at: Start<'_>,
    ticket: Ticket,
    name: String,
    jit: cf_scaleset::JitConfig,
) -> Result<(), Error> {
    let runner_id = jit.runner.id;
    let spec = RunnerSpec {
        name: name.clone(),
        repo: at.repo.to_string(),
        scale_set_id: at.scale_set_id,
        runner_id,
        size: at.size,
        // Registration can span a discovery that revoked the repository's cache.
        cache: at.cache.and_then(CacheTerms::get),
        ticket,
        jit_config: jit.encoded,
    };
    let handle = hosts
        .start(spec)
        .await
        .map_err(|e| Error::Scaler(format!("start the machine of Actions runner {name}: {e}")))?;
    roster.add(Runner {
        name: name.clone(),
        handle,
        runner_id,
        repo: at.repo.to_string(),
        scale_set_id: at.scale_set_id,
        ticket: Some(ticket),
        started: clock.now(),
        busy: false,
        adopted: false,
        done: None,
        job: None,
    });
    tracing::info!(runner = %name, "Actions runner started");
    Ok(())
}

/// A job GitHub assigned here, for [`PLACE_LIMIT`].
struct Assigned {
    job: JobBase,
    /// When it was first assigned here.
    since: SystemTime,
    /// When it was last assigned here.
    given: SystemTime,
    /// When GitHub took it back, while it is away.
    left: Option<SystemTime>,
}

/// Whether two messages speak of the same job: by its request ID when both carry one, else by its run and name. The
/// real service sends an assigned job with no request ID; two jobs of one run that name nothing may be two.
fn same_job(a: &JobBase, b: &JobBase) -> bool {
    if a.runner_request_id > 0 && b.runner_request_id > 0 {
        return a.runner_request_id == b.runner_request_id;
    }
    a.workflow_run_id > 0
        && !a.job_display_name.is_empty()
        && a.workflow_run_id == b.workflow_run_id
        && a.job_display_name == b.job_display_name
}

/// When GitHub says a job started, as a text, and how many seconds later its word came. A start GitHub names no
/// time for counts as now.
fn heard(started_at: Option<OffsetDateTime>, now: OffsetDateTime) -> (String, i64) {
    let at = started_at.unwrap_or(now);
    (
        crate::service::iso(at.unix_timestamp()),
        (now - at).whole_seconds().max(0),
    )
}

/// Before a scale set's session opens: whatever the session before it left unread may be gone, since GitHub drops a
/// session's pending messages with it and those queued while there is none (`docs/github-protocol.md`). Each Actions
/// runner of the scale set that waits for a job here is held against GitHub's REST view of it, and one that is busy
/// took a job whose start was not heard.
///
/// It runs before the session opens, so the counts the session opens with are from after every answer acted on here:
/// a job that ends meanwhile is not in them (`docs/job-state.md`, rule 1). Only `busy: true` moves anything. An idle
/// answer is one moment's, and one that the Actions runner is gone is left to the sweep, which heard whether GitHub
/// removed it at the Runner's request.
pub async fn reconcile<R: Registry>(
    registry: &R,
    roster: &Roster,
    repo: &str,
    scale_set_id: i64,
    answered: impl Fn(&str, Answer),
) {
    for runner in roster.runners(repo, scale_set_id) {
        if runner.busy || runner.done.is_some() {
            continue;
        }
        match registry.runner_busy(runner.runner_id).await {
            Ok(Some(true)) => answered(&runner.name, Answer::Busy),
            Ok(Some(false) | None) => {}
            Err(error) => {
                tracing::warn!(
                    runner = %runner.name, %error,
                    "GitHub could not say whether an Actions runner has a job; a start it lost with a session is heard when the machine ends"
                );
            }
        }
    }
}

impl<J, R, H> Scaler<J, R, H> {
    fn give_back(&mut self, promises: std::ops::Range<usize>) {
        for promise in self.promised.drain(promises) {
            self.slots.release(promise.ticket);
        }
    }
}

impl<J, R, H> Drop for Scaler<J, R, H> {
    fn drop(&mut self) {
        self.slots
            .withdraw_offer(&(self.config.repo.clone(), self.config.scale_set_id));
        self.give_back(0..self.promised.len());
        for ticket in self.waiting.drain(..) {
            self.slots.withdraw(ticket);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: i64, run: i64, name: &str) -> JobBase {
        JobBase {
            runner_request_id: id,
            workflow_run_id: run,
            job_display_name: name.into(),
            ..JobBase::default()
        }
    }

    #[test]
    fn a_job_is_known_by_its_request_id_else_by_its_run_and_name() {
        assert!(same_job(&job(5, 1, "a"), &job(5, 2, "b")));
        assert!(!same_job(&job(5, 1, "a"), &job(6, 1, "a")));
        // An assignment names no request ID; its start does.
        assert!(same_job(&job(0, 1, "check"), &job(5, 1, "check")));
        assert!(!same_job(&job(0, 1, "check"), &job(5, 1, "deploy")));
        assert!(!same_job(&job(0, 1, "check"), &job(0, 2, "check")));
        // Jobs that name neither run nor name may be any jobs.
        assert!(!same_job(&job(0, 0, "check"), &job(0, 0, "check")));
        assert!(!same_job(&job(0, 1, ""), &job(0, 1, "")));
    }
}
