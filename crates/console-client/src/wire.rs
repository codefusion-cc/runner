//! The messages of protocol 1, as the console reads them: camelCase on the wire, snake_case here.
//!
//! Times are RFC 3339 strings. A field the console treats as optional is left out when it is `None`.

use std::collections::BTreeMap;

use cf_secret::Secret;
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

/// The protocol version in every request. The console refuses any other.
pub const PROTOCOL: u32 = 1;

fn is_false(value: &bool) -> bool {
    !*value
}

/// The operating system a Runner runs on, as the console names it: `macos` or `linux` on the wire. The console reads
/// a value it does not know as none, so a Runner on a system it learns of later is still enrolled and heard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Os {
    /// macOS.
    Macos,
    /// Linux.
    Linux,
}

impl Os {
    /// The system this program was built for; `None` on one the Runner does not run on.
    pub const fn this() -> Option<Os> {
        if cfg!(target_os = "macos") {
            Some(Os::Macos)
        } else if cfg!(target_os = "linux") {
            Some(Os::Linux)
        } else {
            None
        }
    }
}

/// What a host says about itself when it trades a one-time code for its own token.
#[derive(Debug, Clone)]
pub struct Enroll {
    /// The one-time code an owner made on the console's Runners page. Never printed.
    pub code: Secret<String>,
    /// The host's name on the console: lower case letters and digits in groups joined by single hyphens, at most 24
    /// characters (see [`crate::is_machine_name`]).
    pub machine: String,
    /// The name the system gives the host.
    pub hostname: String,
    /// The host's chip and model, such as `Apple M5 (Mac17,3)`.
    pub model: String,
    /// The Runner's version with the commit it was built at, such as `0.1.0+446125c0a1b2`.
    pub version: String,
    /// The host's CPU count, 1 to 4096.
    pub cpus: u32,
    /// The host's memory in bytes.
    pub memory_bytes: u64,
    /// The system the Runner runs on; left out when it is `None`.
    pub os: Option<Os>,
}

/// What the console answers to a valid code: the host's own token and the name the console knows it by.
#[derive(Debug, Clone)]
pub struct Enrolled {
    /// The token every later call carries. Never printed.
    pub token: Secret<String>,
    /// The host's name, as enrolled.
    pub name: String,
}

/// The host's load, memory and disk, as the budget reads them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HostStatus {
    /// CPUs.
    pub cpus: u32,
    /// Load average over one minute.
    pub load1: f64,
    /// Load average over five minutes.
    pub load5: f64,
    /// Load average over fifteen minutes.
    pub load15: f64,
    /// The share of the host's memory that is available, 0 to 100: free memory, the file cache and purgeable memory,
    /// on a Mac what Activity Monitor leaves when "Memory Used" is taken from the memory installed. The console
    /// shows 100 less this as memory used.
    pub free_memory_percent: f64,
    /// That available memory in bytes: what the Runner admits machines by.
    pub available_memory_bytes: u64,
    /// The available memory the Runner keeps free under the limits in force: a machine starts only when its size
    /// fits above this.
    pub memory_floor_bytes: u64,
    /// The kernel's memory pressure level, 0 to 8.
    pub memory_pressure: u32,
    /// Memory in bytes.
    pub memory_bytes: u64,
    /// Swap in use, in bytes.
    pub swap_used_bytes: u64,
    /// Swap in total, in bytes.
    pub swap_total_bytes: u64,
    /// Free disk, in bytes.
    pub disk_free_bytes: u64,
    /// Disk in total, in bytes.
    pub disk_total_bytes: u64,
    /// When the host booted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_time: Option<String>,
    /// Seconds since the last input, -1 when unknown.
    pub idle_seconds: f64,
    /// On a host that books more vCPUs than its CPUs, how long its running machines' vCPUs waited for its CPUs, as
    /// the rule that starts a machine past them saw it. Left out elsewhere, while no machine says, and by a Runner
    /// from before it said it; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_wait: Option<CpuWait>,
    /// How long the host's tasks waited for its disks over the last 10 s, all its machines together (Linux's
    /// `/proc/pressure/io`). Left out on a Mac, on a kernel without it, and by a Runner from before it said it; a
    /// console from before ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_pressure: Option<Share>,
}

/// How long a host's machines waited for its CPUs. `Status::overcommit_wait_percent` is the owner's limit: over it,
/// only deploys and jobs put first start past the CPUs, and a host it closed opens again only 5 points under it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CpuWait {
    /// The share of the time the machines' vCPUs waited, the mean of each one's 10 s readings of the last 30 s, their
    /// vCPUs weighed, in hundredths of a percent: 4550 is 45.5%.
    pub wait: u32,
    /// While the wait is over the limit, what that does, in plain words with both figures.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// A scale set of one repository and what it is doing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScaleSetStatus {
    /// `owner/name`.
    pub repo: String,
    /// The scale set's name.
    pub name: String,
    /// GitHub's number for it.
    pub id: i64,
    /// The labels it answers to, at most 30.
    pub labels: Vec<String>,
    /// How many Actions runners it may have.
    pub capacity: u32,
    /// Jobs waiting for one.
    pub waiting: u32,
    /// What went wrong last, if anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When that happened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_at: Option<String>,
}

/// The most entries of [`Status::held_jobs`].
pub const MAX_HELD_JOBS: usize = 32;
/// The longest key file path a report names in `app_key_file`.
pub const KEY_FILE_PATH_MAX: usize = 1024;

/// Jobs of one repository and label set that GitHub holds back from this host's scale set although its polls
/// offered room for them: GitHub hands a job over only when it looks at its queue, and the Runner starts an Actions
/// runner of the job's own beside the scale set for them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldJobs {
    /// `owner/name`.
    pub repo: String,
    /// The labels the jobs ask for, at most 30.
    pub labels: Vec<String>,
    /// How many jobs wait so.
    pub jobs: u32,
    /// For how many seconds the oldest of them has waited since it was queued.
    pub oldest_wait_seconds: u64,
    /// The oldest of them, as GitHub's REST read of the queue named it: `repo` and `jobId`. Left out by a Runner from
    /// before it said it; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_job: Option<JobRef>,
}

/// The most characters of a job's name a [`JobRef`] carries, as the console keeps of a job event's.
pub const MAX_JOB_NAME_CHARS: usize = 300;

/// What GitHub calls one job, as far as the Runner knows it where it names the job, so that the console can follow
/// the same job across hosts and match it to GitHub's REST API and its `workflow_job` webhooks. A field the Runner
/// does not have there is left out. The scale set service's messages name a job by its run, its name and its runner
/// request; only GitHub's REST read of the queue names its job ID, and the two cannot be tied to each other.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobRef {
    /// `owner/name`: the REST API's and the webhook's `repository.full_name`.
    pub repo: String,
    /// The job's ID: the REST API's `id` of a workflow job (`GET /repos/{repo}/actions/jobs/{job_id}`) and the
    /// webhook's `workflow_job.id`. Known only from the REST read of the queue, so only on held jobs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<i64>,
    /// The workflow run: the REST API's `run_id` of a workflow job and the webhook's `workflow_job.run_id`; the scale
    /// set message's `workflowRunId`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<i64>,
    /// The job's name as the run page shows it, matrix values included: the REST API's `name` of a workflow job and
    /// the webhook's `workflow_job.name`; the scale set message's `jobDisplayName`. At most
    /// [`MAX_JOB_NAME_CHARS`] characters. With `runId` it names one job of a run attempt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The scale set message's `runnerRequestId`, the job's request at the Actions service. No REST field or webhook
    /// carries it: it ties together what different hosts' scale sets heard of one job. GitHub's assignment messages
    /// leave it out (0), so it is here only when the job's offer or its end named it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<i64>,
}

impl JobRef {
    /// A job as a scale set message names it: its repository, run, name and request, each left out when the message
    /// left it empty or 0. The name is cut to [`MAX_JOB_NAME_CHARS`] characters.
    pub fn of_message(repo: String, run_id: i64, name: &str, request_id: i64) -> JobRef {
        JobRef {
            repo,
            job_id: None,
            run_id: (run_id > 0).then_some(run_id),
            name: (!name.is_empty()).then(|| name.chars().take(MAX_JOB_NAME_CHARS).collect()),
            request_id: (request_id > 0).then_some(request_id),
        }
    }

    /// A job as GitHub's REST read of the queue names it: its repository and its job ID.
    pub fn of_rest(repo: String, job_id: i64) -> JobRef {
        JobRef {
            repo,
            job_id: Some(job_id),
            run_id: None,
            name: None,
            request_id: None,
        }
    }
}

/// The most entries of [`Status::waiting_jobs`].
pub const MAX_WAITING_JOBS: usize = 32;

/// A job GitHub assigned to this host that waits in line for room on it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitingJob {
    /// Its size's label, such as `cf-6g`.
    pub size: String,
    /// When it began to wait (ISO 8601).
    pub since: String,
    /// What keeps it out, in the words of [`SizeStatus::why`]; left out when nothing does and it starts at once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lacks: Option<String>,
    /// Whether it holds the host: no machine of any size starts here past it. A job holds it for two minutes at most
    /// unless the host's `hold_seconds` says otherwise, then keeps its place without holding it.
    pub holds: bool,
    /// The job this place in line stands for, as its scale set's assignment message named it (`repo`, `runId`,
    /// `name`, and `requestId` when known). GitHub hands a scale set's jobs to its Actions runners itself, so this is
    /// the Runner's pairing: the places in line stand for the jobs assigned here that no Actions runner of the scale
    /// set started, oldest first, after those its waiting Actions runners take. Left out when the Runner holds no
    /// such job for the place, and by a Runner from before it said it; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<JobRef>,
}

/// The most entries of [`Status::left_jobs`].
pub const MAX_LEFT_JOBS: usize = 16;
/// The most entries of [`Status::own_runner_ends`].
pub const MAX_OWN_RUNNER_ENDS: usize = 16;
/// For how many seconds an entry of [`Status::left_jobs`] or [`Status::own_runner_ends`] is reported after it
/// happened: 30 minutes. The console keeps the newest report and not the history, so it must take each entry from
/// a report while it is there: it hears from a host every 5 s while someone watches and every 60 s otherwise, so
/// half an hour is some thirty reports, and a console or network away for a few minutes still finds the entry.
/// The caps bound the report on a host that sees more than that in half an hour: the oldest go first. Nothing of
/// it is stored on disk; a Runner that starts again reports none from before.
pub const EVIDENCE_KEPT_SECONDS: u64 = 30 * 60;

/// A job GitHub assigned to this host's scale set that left it again before any Actions runner here started it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeftJob {
    /// The job, as its scale set's messages named it ([`JobRef`]).
    pub job: JobRef,
    /// Its size's label, such as `cf-6g`: the size of the scale set it was assigned to.
    pub size: String,
    /// When this host's scale set was last given it (ISO 8601, by this host's clock): when the poll that carried the
    /// assignment arrived. Left out when the Runner no longer knew it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assigned_at: Option<String>,
    /// When it left (ISO 8601, by this host's clock): when the message or the counts that said so arrived.
    pub left_at: String,
    /// Why, as far as the Runner can tell: `taken-back`, GitHub's `JobCompleted` `canceled` with no Actions runner
    /// [`TAKEN_BACK_AFTER_SECONDS`] or more after it was given here, which is how GitHub takes back an assignment
    /// no Actions runner took within five minutes (`docs/github-protocol.md`, probe J2) and queues the job again;
    /// `cancelled`, the same message sooner, which is a cancel of the run or the job; `unknown`, the scale set's
    /// counts dropped a job with no message that named it: the Runner cannot tell which job went, so `job` holds the
    /// repository alone and `assignedAt` is left out. GitHub sends the same message for a take-back
    /// and a cancel: the job's later webhooks tell them apart for certain (a job taken back is queued again and starts
    /// elsewhere).
    pub why: String,
}

/// How long after its assignment here a `JobCompleted` `canceled` with no Actions runner reads as GitHub's take-back
/// in [`LeftJob::why`]: four minutes. GitHub takes an assignment back five minutes after it made it, and this host
/// hears of the assignment up to a poll (some 50 s) after that.
pub const TAKEN_BACK_AFTER_SECONDS: u64 = 4 * 60;

/// How an Actions runner of a job's own ended: one registered outside the scale sets, with a scale set's labels, for
/// jobs GitHub held back from it ([`HeldJobs`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OwnRunnerEnd {
    /// `owner/name`: the repository it was registered for.
    pub repo: String,
    /// Its labels, the scale set's, at most 30.
    pub labels: Vec<String>,
    /// Its name at GitHub: the webhook's `workflow_job.runner_name` of a job it ran.
    pub name: String,
    /// When it was started (ISO 8601, by this host's clock).
    pub started: String,
    /// When its machine was gone (ISO 8601, by this host's clock).
    pub ended: String,
    /// `job`: it took a job (GitHub refused its removal for one, or said it ran one); `waited-out`: no job came in
    /// the five minutes it waits, and its removal was asked for; `queue-empty`: the read of its scale set's queue
    /// found no job it could take, and its removal was asked for; `other`: its machine ended otherwise, as `end` says
    /// (it did not start, the host stopped it).
    pub outcome: String,
    /// How its machine ended, in the words of a job event's `end`: `no-job`, `success`, `start-failed` and so on.
    pub end: String,
    /// The job it took, as far as the Runner heard of it ([`JobRef`]): its repository at least. Left out when it took
    /// none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<JobRef>,
}

/// The most installations [`Status::github_rate_limits`] names.
pub const MAX_RATE_LIMITS: usize = 16;

/// What GitHub's latest answer to a REST call of one installation of the App said of the installation's rate limit,
/// which every host of the installation and the console spend together: `x-ratelimit-remaining`, `x-ratelimit-limit`
/// and `x-ratelimit-reset`. An answer refused for the rate limit leaves no call until the wait it names is over.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubRateLimit {
    /// The installation's ID.
    pub installation: i64,
    /// The calls left until the reset.
    pub remaining: u64,
    /// The calls the limit allows until the reset; left out when GitHub did not say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit: Option<u64>,
    /// When the limit resets, or a refusal's wait is over (ISO 8601, by GitHub's clock).
    pub reset_at: String,
}

/// The most lines [`GithubCallTotals::counts`] has.
pub const MAX_GITHUB_CALLS: usize = 64;

/// How many REST calls this Runner made of GitHub since it started, per credential and group of endpoints
/// (`cf_ghapp::GithubCalls`): totals that only grow while it runs, so the console takes the differences between
/// reports, and begins again at 0 when `since` changes. Calls to the Actions service of the scale sets are not
/// counted: they do not spend the REST limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubCallTotals {
    /// When the Runner began counting, as it started (ISO 8601, by this host's clock).
    pub since: String,
    /// The totals, ordered by credential (installations by ID, then `app`, then `none`) and group, at most
    /// [`MAX_GITHUB_CALLS`]; one whose totals are all 0 is left out.
    pub counts: Vec<GithubCallCount>,
}

/// The REST calls of one credential in one group of endpoints, in [`GithubCallTotals`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GithubCallCount {
    /// `installation` (a token of the installation `id`), `app` (signed as the App itself) or `none` (no token).
    pub credential: String,
    /// The installation's ID; left out for `app` and `none`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<i64>,
    /// `repositories`, `workflows`, `variables`, `queue`, `runners`, `tokens`, `releases`, `visibility` or `other`.
    pub group: String,
    /// Answers GitHub counts against the limit: any but a 304 and a refusal for the rate limit, errors included.
    pub counted: u64,
    /// 304 answers, which it does not count.
    pub not_modified: u64,
    /// Answers refused for the rate limit.
    pub refused: u64,
}

impl GithubCallTotals {
    /// The totals of `counts` since `since`, the first [`MAX_GITHUB_CALLS`] in their order with those all 0 left out;
    /// none when no line is left.
    pub fn of(since: String, counts: &[cf_ghapp::CallCount]) -> Option<GithubCallTotals> {
        let counts: Vec<GithubCallCount> = counts
            .iter()
            .filter(|line| line.counts != cf_ghapp::Counts::default())
            .take(MAX_GITHUB_CALLS)
            .map(|line| GithubCallCount {
                credential: line.credential.as_str().to_string(),
                id: line.credential.id(),
                group: line.group.as_str().to_string(),
                counted: line.counts.counted,
                not_modified: line.counts.not_modified,
                refused: line.counts.refused,
            })
            .collect();
        (!counts.is_empty()).then_some(GithubCallTotals { since, counts })
    }
}

/// The most entries of [`Status::holds`].
pub const MAX_HOLDS: usize = 8;

/// A hold set on the machine itself, in [`Status::holds`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineHold {
    /// Its name: 1 to 32 of `a`-`z`, `0`-`9` and `-`.
    pub name: String,
    /// Why it was set, at most 200 characters; left out when its holder said nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When it was first set, RFC 3339; left out when its file could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
}

/// The job an Actions runner has.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerJob {
    /// `owner/name`.
    pub repo: String,
    /// The job's name.
    pub name: String,
    /// The workflow.
    pub workflow: String,
    /// The workflow run.
    pub run_id: u64,
    /// When the job started.
    pub started: String,
}

/// What an Actions runner's machine uses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerUsage {
    /// CPU in percent of one CPU (250 is two and a half), -1 when unknown.
    pub cpu_percent: f64,
    /// Memory in bytes.
    pub memory_bytes: u64,
    /// The part of `memory_bytes` that is page cache, which the guest's kernel takes back before the job stalls.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_bytes: Option<u64>,
    /// What the job stalled on, inside its machine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalls: Option<Stalls>,
    /// How long the machine's CPUs waited for the host's, which the job cannot see.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_cpu: Option<Share>,
    /// What the job's machines read from the host's disks so far, in bytes: every boot's machine added up. Left out
    /// where the host keeps no such account (a Mac, a container) and by a Runner from before it said it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_read_bytes: Option<u64>,
    /// What they wrote to them so far, in bytes, the same way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_written_bytes: Option<u64>,
}

/// A share of the last 10 s a resource stalled work, from the kernel's pressure stall information, in hundredths of a
/// percent: 1234 is 12.34%.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    /// At least one task waited.
    pub some: u32,
    /// Every task that wanted to run waited at once: the job made no progress.
    pub full: u32,
}

/// What a job stalled on: memory (reclaim and pages read back in), its CPUs and the disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stalls {
    /// Memory.
    pub memory: Share,
    /// CPUs.
    pub cpu: Share,
    /// The disk.
    pub io: Share,
}

/// An Actions runner of this host and its machine.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunnerStatus {
    /// The Actions runner's name at GitHub, at most 400 characters (the console keeps 100).
    pub name: String,
    /// The scale set it belongs to.
    pub scale_set: i64,
    /// `idle`, `busy` and so on, at most 20 characters kept.
    pub state: String,
    /// When it came up.
    pub started: String,
    /// Its job, while it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<RunnerJob>,
    /// What its machine uses, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<RunnerUsage>,
    /// Its machine's size, by its label (`cf-2g`, `cf-4g`, `cf-6g` or `cf-8g`), also while it waits for its job.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<String>,
    /// What the budget counts its machine with against `memory_for_jobs_bytes` now: the size it committed for it.
    /// The vm-host's overhead is taken out of that cap already, so on a full host these add up to it. Left out while
    /// the machine holds no slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub counted_bytes: Option<u64>,
}

/// When and how the Runner looks for a new version of itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Update {
    /// Where updates come from.
    pub source: String,
    /// The source before a move, if there was one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<String>,
    /// When it last looked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked_at: Option<String>,
    /// What went wrong last.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// When that happened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_at: Option<String>,
    /// Failures in a row.
    pub failures: u32,
}

/// What the host does now. The console keeps the newest and not the history.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    /// The host's name, as enrolled. A different one renames the host on the console, unless another has the name.
    pub machine: String,
    /// The Runner's version with the commit it was built at, such as `0.1.0+446125c0a1b2`.
    pub version: String,
    /// When this status was made.
    pub updated_at: String,
    /// Whether the host takes jobs.
    pub open: bool,
    /// Why it does not, when it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// How many jobs of the commonest size (`cf-4g`) fit side by side under the limits in force. Kept for consoles
    /// that do not read `memory_for_jobs_bytes`.
    pub max_jobs: u32,
    /// The memory the host gives machines now: the cap of the limits in force (on a workstation, those for its
    /// person away or at it). The budget counts each machine's size against it, with the vm-hosts' overhead taken
    /// out of the cap already.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_for_jobs_bytes: Option<u64>,
    /// What the vCPUs of all machines may add up to, in percent of the CPUs CI may use, as the host runs with it:
    /// 100 (no overcommit) to 200. 100 on a host that may not overcommit, a trusted one or a Mac, whatever
    /// its file says. On a headless host that may overcommit, this includes the console's live changes.
    /// Left out by a Runner from before it said it; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_overcommit_percent: Option<u32>,
    /// How long a job GitHub assigned that cannot start yet holds the host, in whole seconds, as the host runs with
    /// it: the file's `hold_seconds`, 0 to 300, or 120 where it leaves it out. A job put first on a host that does not
    /// overcommit its CPUs holds it until it fits all the same. Read from the host's settings file at start; the
    /// console's `settings` command does not change it. Left out by a Runner from before it said it; a console from
    /// before ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hold_seconds: Option<u64>,
    /// The most the running machines' vCPUs may wait for the host's CPUs, in percent of the time, under which a
    /// machine still starts past the CPUs: 10 to 100, as the host runs with it. 100 stops nothing, and is what a
    /// host whose vCPUs add up to no more than its CPUs says, `cpu_overcommit_percent` rounded down included. Read
    /// from the host's settings file at start. Left out by a Runner from before it
    /// said it; a console from before ignores it. Deploys and jobs put first are not held to it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub overcommit_wait_percent: Option<u32>,
    /// Whether the console's pause is in effect on the host.
    pub paused: bool,
    /// The host's readings.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host: Option<HostStatus>,
    /// Why there are none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_error: Option<String>,
    /// What went wrong finding repositories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovery_error: Option<String>,
    /// The Runner's updates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub update: Option<Update>,
    /// Why the host serves no repository, when it does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_serving: Option<String>,
    /// The console supplies jobs directly, so a host can serve without scale sets.
    #[serde(default, skip_serializing_if = "is_false")]
    pub queue: bool,
    /// A GitHub App key file this host still holds (an absolute path, at most [`KEY_FILE_PATH_MAX`] bytes): the console
    /// holds the key, and the owner deletes the file. Left out when there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_key_file: Option<String>,
    /// Why this host still holds the GitHub App's key and signs with it: the console's scale set calls have not
    /// answered it yet (an older console, GitHub through the console off for the host, a failure), or the key could
    /// not be taken out. On a host that goes through the console, why its settings still name the key's folder: its
    /// key file is missing and the Runner did not delete it, or the settings file could not be written once it did.
    /// Left out on a host that goes through the console alone; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_key_kept: Option<String>,
    /// Whether the Runner's first look at GitHub since it started has not ended yet: its scale sets are not listed
    /// yet, so serving none says nothing. Left out once it ended, and by a Runner from before it said it; a console
    /// from before ignores it.
    #[serde(default, skip_serializing_if = "is_false")]
    pub starting: bool,
    /// Why the Runner does not run on its settings file as it is now: the file changed and no Runner could start on
    /// it, or the wait for its machines to end ran out. Said until the file changes again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_error: Option<String>,
    /// When that was found (ISO 8601).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings_error_at: Option<String>,
    /// For how many seconds jobs the host serves have waited while a machine of their size fits on it, or while it
    /// runs nothing at all; 0 (and left out) while none wait so. A few seconds are normal: GitHub hands a job over
    /// within a poll. Over a minute the host is idle while work waits for it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub idle_with_jobs_waiting_seconds: u64,
    /// What the Runner believes keeps those jobs from starting, while they wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_with_jobs_waiting_reason: Option<String>,
    /// What one more machine of each size meets now. Left out by a Runner that does not say it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sizes: Vec<SizeStatus>,
    /// The machines the host keeps for deploy jobs (`deploy_reserve`), one entry a deploy label that keeps any:
    /// while they are kept, the other sizes' `why` is `kept-for-deploys` where only they keep one more out. Left out
    /// while none is kept, and by a Runner from before them; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deploy_reserve: Vec<DeployReserve>,
    /// The kinds of [`Command`] this Runner does, so that the console offers no other. Left out by a Runner from
    /// before it said them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub commands: Vec<String>,
    /// The jobs GitHub holds back from a scale set of this host whose polls offered room, per repository and label
    /// set, the longest wait first, at most [`MAX_HELD_JOBS`]. Left out while none waits so, and by a Runner from
    /// before it said them; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub held_jobs: Vec<HeldJobs>,
    /// The jobs GitHub assigned to this host that wait in line for room on it, first in line first, at most
    /// [`MAX_WAITING_JOBS`]. Not [`Status::held_jobs`], which GitHub holds back. Left out while none waits, and by a
    /// Runner from before it said them; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub waiting_jobs: Vec<WaitingJob>,
    /// The jobs GitHub assigned to this host's scale sets that left again before an Actions runner here started them,
    /// in the last [`EVIDENCE_KEPT_SECONDS`], the newest last, at most [`MAX_LEFT_JOBS`]. Left out while there are
    /// none, and by a Runner from before it said them; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub left_jobs: Vec<LeftJob>,
    /// How the Actions runners of a job's own this host started for held jobs ended, in the last
    /// [`EVIDENCE_KEPT_SECONDS`], the newest last, at most [`MAX_OWN_RUNNER_ENDS`]. Left out while there are none,
    /// and by a Runner from before it said them; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub own_runner_ends: Vec<OwnRunnerEnd>,
    /// Each installation's REST rate limit as GitHub's latest answer to a call of this Runner said it, at most
    /// [`MAX_RATE_LIMITS`]. One whose reset passed is left out. Left out before any answer said it, and by a Runner
    /// from before it said it; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub github_rate_limits: Vec<GithubRateLimit>,
    /// The REST calls this Runner made of GitHub since it started, per credential and group. Left out before any was
    /// answered, and by a Runner from before it counted them; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub github_calls: Option<GithubCallTotals>,
    /// Whether a Docker daemon starts in this host's job machines, as the Runner's own check found: while it does
    /// not, the host serves no `cf-docker` label set and answers a test run with Docker `never:`. Left out until the
    /// first check ended, and by a Runner from before it checked; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub docker: Option<DockerStatus>,
    /// Whether this host runs macOS jobs (`cf-macos-gpu`) now: while it does not, it offers no `cf-macos-gpu` label
    /// set, and `why` says what is missing (the store's volume not mounted, no verified image, an image newer than the
    /// Mac). Left out on a host without macOS settings, and by a Runner from before them; a console from before
    /// ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub macos_gpu: Option<MacOsStatus>,
    /// The holds set on the machine itself (`codefusion-runner pause --hold`), by name, at most [`MAX_HOLDS`]: the
    /// host takes no new job while any is set, whatever the console says, and the console's resume lifts none.
    /// Left out while none is set, and by a Runner from before them; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holds: Vec<MachineHold>,
    /// Its scale sets, at most 500.
    pub scale_sets: Vec<ScaleSetStatus>,
    /// Its Actions runners, at most 64.
    pub runners: Vec<RunnerStatus>,
    /// Jobs' caches on this host, one per repository, at most 64 (`MAX_JOB_CACHES`). Left out while it
    /// keeps none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub job_caches: Vec<JobCache>,
    /// What last happened to them, oldest first, at most 32 (`MAX_JOB_CACHE_EVENTS`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub job_cache_events: Vec<JobCacheEvent>,
}

/// A repository's job cache on a host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobCache {
    /// `owner/name`.
    pub repo: String,
    /// What it holds of the host's disk.
    pub bytes: u64,
    /// When a job last wrote it (ISO 8601).
    pub written_at: String,
    /// When a job last started from it.
    pub used_at: String,
}

/// Something that happened to a job cache.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobCacheEvent {
    /// When (ISO 8601).
    pub at: String,
    /// `owner/name`.
    pub repo: String,
    /// `kept`, `discarded`, `replaced`, `dropped` or `evicted`.
    pub kind: String,
    /// Why, for `discarded` and `dropped`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// What one more machine of a size meets on the host now.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SizeStatus {
    /// Its label, such as `cf-4g`.
    pub size: String,
    /// How many more fit now; -1 for a size the host never runs.
    pub free: i64,
    /// Why none fits, while none does: `never`, `memory`, `full`, `cpus`, `assigned-first`, `making-room` (room is
    /// made for a larger size), `kept-for-deploys` (only the machines kept for deploys keep it out), or why the host
    /// is closed (`paused`, `calming` and the like).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// For `memory`, and `full` for memory its own machines hold (not the cap): the memory the host must have available
    /// for one more.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub need_bytes: Option<u64>,
    /// And how much of it it lacks now.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_bytes: Option<u64>,
}

/// The machines of one deploy label a host keeps for deploy jobs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeployReserve {
    /// The deploy label, such as `cf-deploy-4g`.
    pub size: String,
    /// How many machines of it are kept.
    pub kept: u32,
    /// How many of them no deploy job holds now.
    pub free: u32,
}

/// A power source reading.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Power {
    /// Whether the host runs on its battery.
    pub on_battery: bool,
    /// The battery's charge, 0 to 100.
    pub percent: u32,
    /// Whether it is charging.
    pub charging: bool,
}

/// What the host as a whole is doing, for the console's chart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Activity {
    /// CPU in percent, -1 when unknown.
    pub cpu_percent: f64,
    /// The power source, when there is a battery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub power: Option<Power>,
}

/// The sizes of a host's virtual machines.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VmSettings {
    /// CPUs.
    pub cpus: u32,
    /// Memory in GB.
    pub memory_gb: u32,
    /// Disk in GB.
    pub disk_gb: u32,
}

/// The limits a host's jobs run under that the console's `settings` command changes, as they are now. A key that is
/// left out is one this host does not take.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobLimits {
    /// The most jobs at once; `null` for as many as memory and CPUs let run.
    #[serde(default)]
    pub max_jobs: Option<u32>,
    /// Minutes without a key or the mouse before a workstation takes jobs; left out on a host nobody works at.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_minutes: Option<u32>,
    /// The memory the host keeps for itself, in percent of the installed memory.
    pub min_free_memory_percent: f64,
    /// The longest a job may run, in hours.
    pub max_job_hours: f64,
    /// The host labels it has (`cf-linux`, `cf-ops`).
    #[serde(default)]
    pub labels: Vec<String>,
    /// The host labels it is kept for: it serves only the jobs that ask for one of them. Empty for none.
    #[serde(default)]
    pub only_labels: Vec<String>,
    /// The `owner/name` repositories it serves; empty for every private one the Runners App sees.
    #[serde(default)]
    pub repos: Vec<String>,
    /// How far all machines' vCPUs may add up past the CPUs, in percent, 100 for not at all. Experimental, and left
    /// out on a host that never overcommits: a Mac, or a trusted host.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_overcommit_percent: Option<u32>,
    /// The memory CI's machines may hold at once, in GB of 2^30 bytes with each machine's overhead; left out when the
    /// budget's defaults bound it, and by a Runner before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_memory_gb: Option<f64>,
    /// The CPUs CI's machines may take together. Left out by a Runner before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ci_cpus: Option<u32>,
    /// The vCPUs of a machine of each size, by its label. Empty from a Runner before it.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub vcpus: BTreeMap<String, u32>,
    /// Where each setting the console can set comes from, by its name: `console`, `host` (the host's settings file)
    /// or `default`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub sources: BTreeMap<String, String>,
    /// What the host's settings file says of each setting the console sets, `null` for the default.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub host_values: BTreeMap<String, serde_json::Value>,
    /// Why the console's settings are not applied: the Runner runs on the host's file alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub console_settings_not_applied: Option<String>,
}

/// The settings of the cf-runners manager, which the console can change with a `settings` command. The Runner
/// reports [`JobLimits`] instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Settings {
    /// How many jobs at most.
    pub max_jobs: u32,
    /// Minutes an idle slot is kept.
    pub idle_minutes: u32,
    /// The load per CPU above which no job starts.
    pub max_load_per_cpu: f64,
    /// The free memory below which no job starts, in percent.
    pub min_free_memory_percent: f64,
    /// Memory a job gets, in GB.
    pub job_memory_gb: f64,
    /// CPUs a job gets, 0 for the default.
    pub job_cpus: f64,
    /// The longest a job may run, in hours.
    pub max_job_hours: f64,
    /// The machine sizes.
    pub vm: VmSettings,
    /// Whether the Runner updates itself.
    pub auto_update: bool,
    /// Where updates come from.
    pub source: String,
    /// The branch they come from.
    pub source_branch: String,
    /// Repositories served, at most 200.
    pub repos: Vec<String>,
    /// Public repositories served, at most 200.
    pub public_repos: Vec<String>,
}

/// The guest image in use.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Image {
    /// The commit it was built from.
    pub commit: String,
    /// When it was built.
    pub built: String,
}

/// The kinds of job event the console reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum JobKind {
    /// An Actions runner got the job.
    Started,
    /// The job is over.
    Completed,
}

/// How a job's machine was sized and what it used. The console drops the fields it does not know; a malformed
/// `machine` is read as not sent, never refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineInfo {
    /// The size's label, such as `cf-4g`.
    pub size: String,
    /// The machine's memory in bytes.
    pub memory_bytes: u64,
    /// The job's own share of it, in bytes.
    pub limit_bytes: u64,
    /// The machine's CPUs.
    pub cpus: u32,
    /// How the budget came to grant the slot: `claimed`, `assigned`, `assigned-in-use` or `adopted`.
    pub origin: String,
    /// Milliseconds from the start to the guest's `ready`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boot_ms: Option<u64>,
    /// The most memory the job held, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_peak_bytes: Option<u64>,
    /// The most memory the job held without the page cache the kernel can drop (`memory.current` less
    /// `active_file` and `inactive_file`), in bytes: what a smaller machine would have to hold. Sampled at each of
    /// the guest's heartbeats, so a spike between two is missed, unlike `memory_peak_bytes`. Left out when unknown:
    /// macOS machines, a guest that could not read its cgroup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_peak_no_cache_bytes: Option<u64>,
    /// The most disk the job held, in bytes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_peak_bytes: Option<u64>,
    /// CPU time the job used, in microseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_usec: Option<u64>,
    /// Milliseconds from the workload's start to its end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wall_ms: Option<u64>,
    /// The worst of each stall the job had inside its machine, each over 10 s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalls_peak: Option<Stalls>,
    /// The worst wait of the machine's CPUs for the host's, over 10 s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_cpu_peak: Option<Share>,
    /// The worst wait of the host's tasks for its disks while the job's machine ran, each share's worst on its own:
    /// the kernel's `avg10`, the share of the 10 s before a reading, read while the machine was up, the last reading
    /// the one before it ended. A figure of the host that the jobs beside this one share
    /// ([`HostStatus::io_pressure`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub host_io_peak: Option<Share>,
    /// What the job's machines read from the host's disks, in bytes, over the whole job: the reads that reached
    /// storage. A read the host's page cache served, as of the shared read-only root image another machine read
    /// first, is not counted; the machine that missed the cache is charged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_read_bytes: Option<u64>,
    /// What they wrote to them, in bytes, over the whole job: what their processes wrote, writes cancelled before
    /// they reached the disk not taken off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disk_written_bytes: Option<u64>,
}

/// One thing that happened to a job, kept until the console has it.
///
/// The `id` names the event: the same event sent twice has the same id. `end` is the Runner's own and the console
/// drops it today; of `machine` it reads what [`MachineInfo`] says.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobEvent {
    /// The event's name, at most 128 characters. Unique per event, the same on every resend.
    #[serde(default)]
    pub id: String,
    /// Started or completed.
    pub kind: JobKind,
    /// The Actions runner's name at GitHub, 1 to 100 characters.
    pub runner: String,
    /// `owner/name`, at most 200 characters kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    /// The job's name, at most 300 characters kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// The workflow, at most 400 characters kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
    /// The workflow run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<u64>,
    /// `push`, `pull_request` and so on, at most 50 characters kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event: Option<String>,
    /// When the job was queued.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queued_at: Option<String>,
    /// When an Actions runner got it; on a completion, when its start event never came.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_at: Option<String>,
    /// When it happened.
    pub at: String,
    /// GitHub's result on a completion, at most 30 characters kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<String>,
    /// Whether the job used up its memory so that the kernel killed processes of it. Left out when not.
    #[serde(default, skip_serializing_if = "is_false")]
    pub out_of_memory: bool,
    /// The Runner's own end kind of the machine: `timeout`, `guest-lost`, `evicted-memory` and so on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    /// The machine the job ran in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<MachineInfo>,
}

/// What came of a command the console sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    /// The command's id, 1 to 64 characters.
    pub id: String,
    /// Whether it worked.
    pub ok: bool,
    /// What to tell the owner, at most 1000 characters kept.
    pub message: String,
    /// When it was done.
    pub at: String,
    /// A `log-tail`'s lines, filtered on the host: UTF-8, joined by `\n`, at most [`crate::LOG_MAX`] bytes, the
    /// newest kept. Left out on a failure and for every other kind; a console from before ignores it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
}

/// What the host tells the console every few seconds. `jobs` is filled by [`crate::Client::deliver`] from the outbox.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    /// What the host does now.
    pub status: Status,
    /// What the host as a whole is doing.
    pub activity: Activity,
    /// The name the system gives the host.
    pub hostname: String,
    /// The host's chip and model, such as `Apple M5 (Mac17,3)`.
    pub model: String,
    /// The system the Runner runs on; left out when it is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os: Option<Os>,
    /// The host's class, `trusted` on a host that runs only main's deploy, release and signing jobs. Left out on a
    /// shared host and by a Runner from before classes; the console refuses a report whose class is not its record's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// The settings in effect.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Settings>,
    /// The limits the console's `settings` command changes; left out by a Runner that has no settings file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<JobLimits>,
    /// The guest image in use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<Image>,
    /// Job events, at most 500 in one report.
    pub jobs: Vec<JobEvent>,
    /// What came of commands, at most 50.
    pub results: Vec<CommandResult>,
    /// What came of the outside looks at game servers the console asked for ([`Answer::probes`]), at most
    /// [`MAX_PROBE_RESULTS`], each kept until a report that carried it was answered. Left out while there are none;
    /// a console from before ignores it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub probe_results: Vec<ProbeResult>,
}

/// The most targets the Runner looks at: those past it in an answer are left out.
pub const MAX_PROBE_TARGETS: usize = 8;
/// The most probe results in one report.
pub const MAX_PROBE_RESULTS: usize = 16;
/// The most characters of a target's name.
pub const PROBE_NAME_MAX: usize = 64;
/// How often the Runner looks at its targets when the console does not say: `probeEverySeconds`.
pub const PROBE_EVERY_DEFAULT_S: u64 = 120;
/// The least and most of `probeEverySeconds`: anything else is held to these.
pub const PROBE_EVERY_BOUNDS_S: (u64, u64) = (30, 3600);

/// A game server the console asks this host to look at from outside, as a player would: `{name, host, port, kind}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeTarget {
    /// The console's name for it, which the result names, 1 to [`PROBE_NAME_MAX`] characters.
    pub name: String,
    /// Its host name or address.
    pub host: String,
    /// Its query port.
    pub port: u16,
    /// How to ask it: `a2s` (one `A2S_INFO` query, `cf-a2s`) is the one kind there is. Another is not asked.
    pub kind: String,
}

/// What one look at a [`ProbeTarget`] found. Of the server's answer only its name and player counts: never a player.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    /// The target's name.
    pub target: String,
    /// Whether it answered.
    pub ok: bool,
    /// When the look began, RFC 3339.
    pub at: String,
    /// Milliseconds from the query to its answer, challenge included; left out when it did not answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub latency_ms: Option<u64>,
    /// The name the server answered with, at most `cf_a2s::NAME_CHARS` characters, no control characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub world_name: Option<String>,
    /// Players on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub players: Option<u32>,
    /// The most players it takes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<u32>,
    /// Why it did not answer, at most 200 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// A command the console wants the host to run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    /// Its id, which the result names.
    pub id: String,
    /// `restart`, `update`, `update-to` (with `{"commit": "<7 to 40 hex>"}`, a commit of main), `rebuild-image`,
    /// `stop-runner`, `settings`, `test-run` (a developer's test suite in one job machine: `{run, url, token, size,
    /// docker, timeoutS, waitS, repo, label}`, answered `started <machine>`, `busy: <why>` or `never: <why>`) or
    /// `log-tail` (`{lines: 1..=500, contains?}`, the newest lines of the Runner's own log with every secret removed on
    /// the host, in the result's `log`); a kind not known here is answered with a failed [`CommandResult`].
    pub kind: String,
    /// What the kind needs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<serde_json::Value>,
}

/// The last Docker check of a host ([`Status::docker`]): `{ "ok": true, "checkedAt": "<RFC 3339>" }`, or with
/// `"ok": false` and `"why"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DockerStatus {
    /// Whether the daemon answered in the check's machine.
    pub ok: bool,
    /// When the check's machine ended, RFC 3339.
    pub checked_at: String,
    /// Why it failed, at most 300 characters (the console cuts what is longer); left out when it passed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// Whether a host runs macOS jobs ([`Status::macos_gpu`]): `{ "ok": true, "image": "<version>" }`, or with
/// `"ok": false` and `"why"`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MacOsStatus {
    /// Whether the label is offered.
    pub ok: bool,
    /// The macOS image a job runs, and its macOS (`v1 (macOS 26.1)`), while the label is offered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// Why the label is not offered, at most 300 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// The console's answer to a report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Answer {
    /// Only an explicit true switches a shared host to the console queue.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub queue: bool,
    /// Whether the console has paused the host.
    pub paused: bool,
    /// Seconds until the next report: 5 while someone watches the console or a command waits, 60 otherwise.
    pub report_every: u64,
    /// Commands to run. They come again with every answer until a report carries their result.
    pub commands: Vec<Command>,
    /// The size (`cf-6g`) whose jobs no host has had room for, which the console names this host, one of many that
    /// serve them, to make room for; left out for none. A label the Runner does not know names none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub make_room_for: Option<String>,
    /// The one group of held jobs ([`HeldJobs`]) this host, one of a pool, starts Actions runners of their own for.
    /// Left out (`None`): every host starts them for any group it sees held, as before the console chose. `null`
    /// ([`Chase::Nothing`]): the console chooses and names this host for none.
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    pub chase: Option<Chase>,
    /// Game servers to look at from outside, each every [`Answer::probe_every_seconds`]; left out (and so none) when
    /// the console asks for none. A Runner from before ignores it. Read loosely: an entry this does not read (a
    /// field missing or of another type) is left out, and a value that is no list is none, so a probe never makes
    /// the rest of the answer unread.
    #[serde(
        default,
        skip_serializing_if = "Vec::is_empty",
        deserialize_with = "loose_probes"
    )]
    pub probes: Vec<ProbeTarget>,
    /// Seconds between looks at the probes; [`PROBE_EVERY_DEFAULT_S`] when left out or not a whole number of them.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "loose_seconds"
    )]
    pub probe_every_seconds: Option<u64>,
}

/// [`Answer::probes`]: the entries read as [`ProbeTarget`]s, the others left out; none for a value that is no list.
fn loose_probes<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<ProbeTarget>, D::Error> {
    Ok(match serde_json::Value::deserialize(d)? {
        serde_json::Value::Array(items) => items
            .into_iter()
            .filter_map(|item| serde_json::from_value(item).ok())
            .collect(),
        _ => Vec::new(),
    })
}

/// [`Answer::probe_every_seconds`]: a whole number of seconds, or none.
fn loose_seconds<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    Ok(serde_json::Value::deserialize(d)?.as_u64())
}

/// What the console's answer says in `chase` ([`Answer::chase`]), once the key is there.
#[derive(Debug, Clone)]
pub enum Chase {
    /// `null`: no group of held jobs is this host's.
    Nothing,
    /// The group of held jobs that is this host's.
    Group(ChaseGroup),
    /// A value that is not `null` and not a group (a string, a number, an array, an object without `repo` or
    /// `labels`, labels that are not all strings, a string serde cannot hold, nesting deeper than serde reads), kept
    /// as it came: the Runner reads it as no word at all. Written back as it came, so `null` or a group written here
    /// reads back as those.
    Unreadable(Box<RawValue>),
}

impl PartialEq for Chase {
    fn eq(&self, other: &Chase) -> bool {
        match (self, other) {
            (Chase::Nothing, Chase::Nothing) => true,
            (Chase::Group(one), Chase::Group(other)) => one == other,
            (Chase::Unreadable(one), Chase::Unreadable(other)) => one.get() == other.get(),
            _ => false,
        }
    }
}

impl Eq for Chase {}

/// A group of held jobs as the console names it: `repo` and `labels` exactly as the report's [`HeldJobs`] said them.
/// `size` and `job` are said in the log only; one that cannot be read is left out, not the group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChaseGroup {
    /// `owner/name`.
    pub repo: String,
    /// The labels the jobs ask for.
    pub labels: Vec<String>,
    /// The size the console counts the group's jobs as (`cf-4g`).
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub size: Option<String>,
    /// The job the console has in mind.
    #[serde(
        default,
        deserialize_with = "lenient",
        skip_serializing_if = "Option::is_none"
    )]
    pub job: Option<JobRef>,
}

impl Serialize for Chase {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Chase::Nothing => serializer.serialize_none(),
            Chase::Group(group) => group.serialize(serializer),
            Chase::Unreadable(value) => value.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for Chase {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Chase, D::Error> {
        // Taken as text, so a value serde could not hold as a `Value` costs only itself, not the whole answer.
        let raw = Box::<RawValue>::deserialize(deserializer)?;
        if raw.get() == "null" {
            return Ok(Chase::Nothing);
        }
        // Only an object: serde reads a struct from an array of its fields too.
        let group = raw
            .get()
            .starts_with('{')
            .then(|| serde_json::from_str(raw.get()).ok());
        Ok(group.flatten().map_or(Chase::Unreadable(raw), Chase::Group))
    }
}

/// A key that is there is `Some`, `null` included: serde reads a `null` `Option` as `None`, which is the key left out.
fn present<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Chase>, D::Error> {
    Chase::deserialize(deserializer).map(Some)
}

/// A value that cannot be read as `T` is none.
fn lenient<'de, D: serde::Deserializer<'de>, T: serde::de::DeserializeOwned>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    let raw = Box::<RawValue>::deserialize(deserializer)?;
    Ok(serde_json::from_str(raw.get()).ok())
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
fn is_zero(n: &u64) -> bool {
    *n == 0
}
