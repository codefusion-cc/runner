use cf_budget::{Size, SlotId, Turn};
use cf_scaleset::{Error, JitConfig};
use cf_secret::Secret;
use cf_vmhost::OutOfMemory;

use crate::caches::CacheRepo;
use std::future::Future;
use time::OffsetDateTime;

/// A slot that was promised to a job or given to an Actions runner: the budget's slot.
pub type Ticket = SlotId;

/// Why no slot was given.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal(pub String);

/// What a job that is already this machine's gets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Claim {
    /// A slot: start the Actions runner now.
    Start(Ticket),
    /// A place in line. The job starts when [`Slots::ready`] says so; a job that went away gives its place back
    /// with [`Slots::withdraw`].
    Waits {
        /// The place in line.
        ticket: Ticket,
        /// What it waits for, in the budget's word.
        why: String,
    },
    /// No change of memory, of who is at the Mac or of what else runs makes this size fit: the settings do not allow
    /// it. Nothing is held.
    Never(String),
}

/// One scale set of this host: its repository and GitHub's number for it. The number alone names none: GitHub numbers
/// the scale sets of each repository from its own start, so two repositories' sets share numbers on the same host.
pub type SetKey = (String, i64);

/// The machine's slots, which every scale set together share: the budget, from the scaler's side.
///
/// A slot is promised before a job is acquired ([`Slots::reserve`]), made an Actions runner's when the service says
/// the job is assigned ([`Slots::claim`]), and given back once: by the scaler while no machine was started for it
/// ([`Slots::release`], [`Slots::withdraw`]), by whoever watches the machines afterwards, when the machine is gone
/// and never while it may still run. The scaler gives back the promises nobody claims (the job went elsewhere, the
/// acquire failed, no assignment came within [`crate::PROMISE_TTL`], the scaler went away); the budget lets them run
/// out as well and loses nothing, since a claim then asks anew.
pub trait Slots: Send + Sync {
    /// Promises a slot of this size to a job about to be acquired. A refusal says why: the machine takes no new
    /// jobs now (someone works on it, memory is short), or it is full.
    fn reserve(&self, size: Size) -> Result<Ticket, Refusal>;

    /// Gives back a promise, or a slot whose Actions runner was not started. A ticket the budget no longer knows
    /// (given back already, run out) is not an error.
    fn release(&self, ticket: Ticket);

    /// A slot for the Actions runner of a job already assigned: the promised one, or, when the promise ran out or
    /// there was none, what the budget gives a job that is already this machine's. Such a job is never turned
    /// away for who is at the Mac: it starts, or it waits in line. The promise is used up either way.
    fn claim(&self, size: Size, promised: Option<Ticket>) -> Claim {
        self.claim_in_turn(size, promised, Turn::default())
    }

    /// [`Slots::claim`] for a job whose kind and repository are known: a job that waits takes its place in line by
    /// them ([`cf_budget::Budget::line`]).
    fn claim_in_turn(&self, size: Size, promised: Option<Ticket>, turn: Turn) -> Claim;

    /// What the job that waits with this ticket stands for changed: it takes its place in line by `turn` from now on.
    /// A ticket that no longer waits is not an error.
    fn set_turn(&self, ticket: Ticket, turn: Turn);

    /// The job that waits with this ticket stands for this job of GitHub's, as the scaler pairs them, for the report
    /// only ([`cf_console_client::WaitingJob::job`]). A ticket that no longer waits is not an error.
    fn stands_for(&self, ticket: Ticket, job: Option<cf_console_client::JobRef>);

    /// Whether the job that waits with this ticket may start now. From then on the ticket is a slot like any other.
    fn ready(&self, ticket: Ticket) -> bool;

    /// Gives a place in line back: the job that waited went away. Also fine for a ticket that became ready and
    /// whose Actions runner was never started.
    fn withdraw(&self, ticket: Ticket);

    /// How many more slots of this size would open now for a scale set of this `reach`, a place in line counting as
    /// one; 0 while the machine takes no new jobs.
    fn open_slots(&self, size: Size, reach: Reach) -> usize;

    /// Whether the poll scale set `set` is about to send may offer GitHub room for one more job of `size`: 1 or 0.
    /// The machine's scale sets share its room: a slot one poll in flight offers is offered by no other until that
    /// poll ends, so GitHub never assigns the machine more jobs than it can start. Scale sets with jobs queued go
    /// before those without. A job of a capped kind (`kind`) is counted as one: a macOS machine with its vCPUs. Only
    /// a set of [`Reach::Alone`] is offered a place in line by a host that decides alone.
    fn offer_room(&self, _set: &SetKey, size: Size, _kind: Option<Capped>, reach: Reach) -> usize {
        self.open_slots(size, reach).min(1)
    }

    /// Whether what this machine offers GitHub for `size` now, to a scale set of this `reach`, is only a place in
    /// line: no machine of the size fits, and a job of it waits for the smaller ones to end.
    fn offers_place(&self, _size: Size, _reach: Reach) -> bool {
        false
    }

    /// Whether room is made again for `size`, whose jobs were passed for ten minutes: a place in line of the size is
    /// past [`crate::scaler::PLACE_LIMIT`] by then, and still counts for as long as that room is made.
    fn makes_room_again(&self, _size: Size) -> bool {
        false
    }

    /// The poll scale set `set` is about to send offers no room, for its own reasons, or none follows: the room its
    /// last poll offered is the others' again.
    fn withdraw_offer(&self, _set: &SetKey) {}

    /// The room [`Slots::offer_room`] last gave scale set `set` never reached GitHub: no poll carried it, so it counts
    /// as none of the set's polls that offered room.
    fn offer_not_sent(&self, _set: &SetKey) {}

    /// Whether the machine takes new jobs, and why not.
    fn state(&self) -> (bool, String);

    /// Whether the machine is paused, or waits for its machines to end before it stops or starts again: a job in line
    /// starts here only after that.
    fn held(&self) -> bool {
        false
    }

    /// [`Slots::reserve`] for a job of a kind the machine caps ([`Capped`]): refused while as many jobs of the kind
    /// as the machine allows hold a slot, and counted as one from then on ([`Slots::mark_capped`]). A machine without
    /// a cap takes it as any other.
    fn reserve_capped(&self, size: Size, _kind: Capped) -> Result<Ticket, Refusal> {
        self.reserve(size)
    }

    /// [`Slots::reserve_capped`] for a job of a capped kind, [`Slots::reserve`] for any other.
    fn reserve_for(&self, size: Size, kind: Option<Capped>) -> Result<Ticket, Refusal> {
        match kind {
            Some(kind) => self.reserve_capped(size, kind),
            None => self.reserve(size),
        }
    }

    /// Counts a slot as a job of the kind until it is given back: its machine is of that kind, and the cap counts
    /// it. For a job GitHub assigned without a promise, which runs even past the cap, as any assigned job does.
    fn mark_capped(&self, _ticket: Ticket, _kind: Capped) {}

    /// How many more jobs of the kind may hold a slot now.
    fn capped_room(&self, _kind: Capped) -> usize {
        usize::MAX
    }
}

/// Which hosts can run a scale set's jobs: what decides whether a host that decides alone (not headless) offers its
/// size a place in line and keeps room made for its job once GitHub took the job back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Reach {
    /// Only hosts like this one: the set asks for a host label (`cf-macos` and the like), or its machines run macOS.
    /// No other host takes its jobs, so a place in line here is what gets them run.
    #[default]
    Alone,
    /// Any host of the pool: a headless host could run its jobs too. A place in line here would win a job from a host
    /// with room now, so such a set is offered one only when the console names its size, as on a headless host.
    Pool,
}

impl Reach {
    /// The reach of a scale set of these labels: [`Reach::Alone`] when it asks for a host label. A macOS machine's
    /// label, `cf-macos-gpu` ([`cf_workflows::MACOS_GPU_LABEL`]), is one.
    pub fn of(set: &cf_workflows::LabelSet) -> Reach {
        if set.host_labels().next().is_some() {
            Reach::Alone
        } else {
            Reach::Pool
        }
    }

    /// Whether a headless host could run the set's jobs too.
    pub fn pool(self) -> bool {
        self == Reach::Pool
    }
}

impl From<bool> for Reach {
    /// [`Reach::Pool`] for a job a headless host could run too ([`cf_budget::Turn::pool`]).
    fn from(pool: bool) -> Reach {
        if pool { Reach::Pool } else { Reach::Alone }
    }
}

/// The jobs a machine runs only so many of at once, each under a cap of its own on top of the budget's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Capped {
    /// A job with a Docker daemon of its own (`cf-docker`): a daemon and its builds take more of the processors.
    Docker,
    /// A macOS job (`cf-macos-gpu`): Apple runs two macOS machines on a Mac at most.
    MacOs,
}

impl Capped {
    /// The capped kind a label set asks for: `cf-macos-gpu` before `cf-docker`, which a macOS machine never gives.
    pub fn of(set: &cf_workflows::LabelSet) -> Option<Capped> {
        if set.macos_gpu() {
            Some(Capped::MacOs)
        } else if set.docker() {
            Some(Capped::Docker)
        } else {
            None
        }
    }
}

/// What an Actions runner's machine is started with.
#[derive(Debug)]
pub struct RunnerSpec {
    /// The Actions runner's name.
    pub name: String,
    /// The repository it serves, `owner/name`.
    pub repo: String,
    /// The scale set.
    pub scale_set_id: i64,
    /// The service's ID for the registered Actions runner.
    pub runner_id: i64,
    /// The machine's size.
    pub size: Size,
    /// What its jobs need to get the repository's cache; none when they get none.
    pub cache: Option<CacheRepo>,
    /// The slot it runs in.
    pub ticket: Ticket,
    /// What the Actions runner starts with. A credential.
    pub jit_config: Secret<String>,
}

/// A host could not start, stop or ask about an Actions runner's machine.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HostError(pub String);

/// Starts and stops the virtual machines of Actions runners: the vm-hosts and the lifecycle, from the scaler's side.
pub trait Hosts: Send + Sync {
    /// An Actions runner of this name is about to be registered for a scale set. Written down before GitHub is
    /// asked, so that a Runner that dies between the registration and the machine's start finds the name again and
    /// removes the registration.
    fn registering(&self, name: &str, repo: &str, scale_set_id: i64);

    /// The registration of that name was refused or is removed again: nothing of it is left at GitHub.
    fn not_registered(&self, name: &str);

    /// GitHub gave no clear answer to the registration of that name (the connection broke, a 5xx): it may exist.
    /// Whoever removes left-over registrations looks for it by name.
    fn registration_unsure(&self, name: &str);

    /// The scale set has `n` Actions runners more than GitHub's jobs need: up to `n` of these idle ones, less those
    /// of the scale set already asking for their removal, ask for theirs. GitHub's answer decides whether the machine
    /// stops (`docs/job-state.md`).
    fn retire(&self, repo: &str, scale_set_id: i64, n: usize, idle: &[String]);

    /// Starts a machine for the Actions runner and returns its handle. After an error no machine stands and the
    /// slot is still the caller's: the host removed what it had begun before it answers. After a success the slot
    /// is the machine's, and goes back when the machine is gone.
    fn start(&self, spec: RunnerSpec) -> impl Future<Output = Result<String, HostError>> + Send;

    /// Whether the machine lost a process because it had used up its memory. `Unknown` when nobody can say (the
    /// vm-host does not answer, the machine's state is gone), never `No`: the scaler then asks whoever watched the
    /// machine go.
    fn out_of_memory(&self, handle: &str) -> impl Future<Output = OutOfMemory> + Send;

    /// How many jobs GitHub still counts as assigned to Actions runners of this repository's scale set whose
    /// machines are gone: a job was started on each, GitHub has not said how it ended, and the registration still
    /// stands (GitHub keeps it while it counts the job), or a guest came up and went with no word from GitHub, which
    /// may count a job of it until the sweep asked. The scaler starts no machine in their place: there is no job to
    /// take.
    fn lost_with_job(&self, _repo: &str, _scale_set_id: i64) -> usize {
        0
    }

    /// Where the answers [`Hosts::ended_unheard`] counts stand now: counts GitHub gives from now on are newer than
    /// each of them.
    fn unheard_mark(&self) -> u64 {
        0
    }

    /// How many jobs of this repository's scale set ended without a word of GitHub's messages, by answers newer than
    /// `after` (a [`Hosts::unheard_mark`]): the sweep found the registration gone under a machine that came up, so the
    /// one job was over. Counts GitHub gave at `after` may still name them, and no machine is started in their place
    /// until newer counts come, or a wait for messages that began after them ends with nothing. The older ones are
    /// forgotten.
    fn ended_unheard(&self, _repo: &str, _scale_set_id: i64, _after: u64) -> usize {
        0
    }
}

impl<T: Hosts> Hosts for std::sync::Arc<T> {
    fn registering(&self, name: &str, repo: &str, scale_set_id: i64) {
        (**self).registering(name, repo, scale_set_id);
    }

    fn not_registered(&self, name: &str) {
        (**self).not_registered(name);
    }

    fn registration_unsure(&self, name: &str) {
        (**self).registration_unsure(name);
    }

    fn retire(&self, repo: &str, scale_set_id: i64, n: usize, idle: &[String]) {
        (**self).retire(repo, scale_set_id, n, idle);
    }

    fn lost_with_job(&self, repo: &str, scale_set_id: i64) -> usize {
        (**self).lost_with_job(repo, scale_set_id)
    }

    fn unheard_mark(&self) -> u64 {
        (**self).unheard_mark()
    }

    fn ended_unheard(&self, repo: &str, scale_set_id: i64, after: u64) -> usize {
        (**self).ended_unheard(repo, scale_set_id, after)
    }

    fn start(&self, spec: RunnerSpec) -> impl Future<Output = Result<String, HostError>> + Send {
        (**self).start(spec)
    }

    fn out_of_memory(&self, handle: &str) -> impl Future<Output = OutOfMemory> + Send {
        (**self).out_of_memory(handle)
    }
}

/// Acquires jobs for the scale set (the message session).
pub trait Jobs: Send + Sync {
    /// Acquires jobs by request ID and returns the ones this scale set got.
    fn acquire(&self, request_ids: &[i64]) -> impl Future<Output = Result<Vec<i64>, Error>> + Send;
}

/// Registers and removes the scale set's Actions runners (the scale set client).
pub trait Registry: Send + Sync {
    /// Registers an Actions runner that takes one job.
    fn generate_jit(&self, name: &str) -> impl Future<Output = Result<JitConfig, Error>> + Send;

    /// Removes a registered Actions runner: whether it was there to remove. One with a job refuses (422).
    fn remove_runner(&self, runner_id: i64) -> impl Future<Output = Result<bool, Error>> + Send;

    /// Whether a registered Actions runner has a job, by GitHub's own record; `None` when GitHub no longer has it.
    fn runner_busy(&self, runner_id: i64) -> impl Future<Output = Result<Option<bool>, Error>> + Send;
}

/// Which kind of job event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    /// An Actions runner took a job.
    Started,
    /// A job is over.
    Completed,
}

/// A job message as the console records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobEvent {
    /// Started or completed.
    pub kind: EventKind,
    /// The Actions runner; empty for a job cancelled before any Actions runner had it.
    pub runner: String,
    /// `owner/name`.
    pub repo: String,
    /// The job's name.
    pub job: String,
    /// The workflow file at its ref.
    pub workflow: String,
    /// The workflow run.
    pub run_id: i64,
    /// `push`, `pull_request` and so on.
    pub event: String,
    /// When the job was queued.
    pub queued_at: Option<OffsetDateTime>,
    /// When an Actions runner got it.
    pub started_at: Option<OffsetDateTime>,
    /// When this happened, by our clock.
    pub at: OffsetDateTime,
    /// The result of a completed job.
    pub result: String,
    /// Whether the job lost a process for memory.
    pub out_of_memory: bool,
}

/// Hears of jobs on the scale set's Actions runners.
pub trait Events: Send + Sync {
    /// A job started or completed on an Actions runner of this machine.
    fn job(&self, event: &JobEvent);

    /// A completed job had used up its memory.
    fn out_of_memory(&self, event: &JobEvent);

    /// A job GitHub assigned to the scale set left it at `at` before an Actions runner here started it
    /// ([`crate::evidence`]). Nothing is decided on it: the report carries it.
    fn left_unstarted(&self, at: std::time::SystemTime, job: cf_console_client::LeftJob);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reach(labels: &[&str]) -> Reach {
        Reach::of(&cf_workflows::LabelSet::new(labels))
    }

    #[test]
    fn a_set_with_a_host_label_or_macos_machines_is_served_only_by_hosts_like_this_one() {
        for labels in [
            &["self-hosted", "cf-6g", "cf-macos"][..],
            &["cf-2g", "cf-studio"],
            &["cf-macos-gpu"],
            &["cf-8g", "cf-macos-gpu", "cf-docker"],
        ] {
            assert_eq!(reach(labels), Reach::Alone, "{labels:?}");
        }
        for labels in [
            &["self-hosted", "cf-6g"][..],
            &["cf-2g"],
            &["cf-docker"],
            &["cf-4g", "cf-docker"],
            &["cf-deploy"],
            &["self-hosted"],
        ] {
            assert_eq!(reach(labels), Reach::Pool, "{labels:?}");
        }
    }
}
