use std::collections::BTreeMap;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use crate::scaler::IDLE_GRACE;
use crate::traits::Ticket;

/// What an Actions runner works on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobInfo {
    /// `owner/name`.
    pub repo: String,
    /// The job's name.
    pub name: String,
    /// The workflow file at its ref.
    pub workflow: String,
    /// The workflow run.
    pub run_id: i64,
    /// When the job started, by our clock.
    pub started: SystemTime,
}

impl From<&crate::records::GithubJob> for JobInfo {
    /// The job as GitHub named it; one only GitHub's answers implied has no name.
    fn from(github: &crate::records::GithubJob) -> JobInfo {
        JobInfo {
            repo: github.repo.clone(),
            name: github.job.clone(),
            workflow: github.workflow.clone(),
            run_id: github.run_id,
            started: crate::time_of(github.started_at.unwrap_or(0)),
        }
    }
}

/// One Actions runner of this machine: a registered Actions runner and the machine it runs in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Runner {
    /// The Actions runner's name.
    pub name: String,
    /// The host's handle for its machine.
    pub handle: String,
    /// The service's ID for the registration.
    pub runner_id: i64,
    /// The repository of its scale set, `owner/name`.
    pub repo: String,
    /// The scale set it belongs to, by GitHub's number, which counts within the repository: two repositories'
    /// scale sets may have the same one, so a scale set is named by both.
    pub scale_set_id: i64,
    /// The slot it holds until its machine is gone.
    pub ticket: Option<Ticket>,
    /// When it started.
    pub started: SystemTime,
    /// Set once the service reports the Actions runner took a job.
    pub busy: bool,
    /// Already running when the Runner started, so whether it has a job is unknown: never scaled down.
    pub adopted: bool,
    /// When its job completed, or its registration was removed: its machine goes away shortly after.
    pub done: Option<SystemTime>,
    /// The job it took.
    pub job: Option<JobInfo>,
}

impl Runner {
    /// Whether it belongs to this repository's scale set of this number.
    pub fn is_of(&self, repo: &str, scale_set_id: i64) -> bool {
        self.scale_set_id == scale_set_id && self.repo.eq_ignore_ascii_case(repo)
    }

    /// Whether it waits for a job: it took none, and its machine is not going away.
    pub fn waits(&self) -> bool {
        !self.busy && self.done.is_none()
    }

    /// Whether it still waits for a job [`IDLE_GRACE`] or more after it started, at `now`: a job GitHub handed its
    /// scale set for it has had the time to reach it, so it waits for none. Only such a one is retired.
    pub fn idle_past_grace(&self, now: SystemTime) -> bool {
        self.waits() && now.duration_since(self.started).unwrap_or(Duration::ZERO) >= IDLE_GRACE
    }
}

/// The Actions runners of this machine, for every scale set. Safe to share between the scalers and whoever watches
/// machines come and go.
#[derive(Debug, Default)]
pub struct Roster {
    runners: Mutex<BTreeMap<String, Runner>>,
}

impl Roster {
    /// An empty roster.
    pub fn new() -> Roster {
        Roster::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, BTreeMap<String, Runner>> {
        self.runners.lock().expect("roster")
    }

    /// Records a started Actions runner.
    pub fn add(&self, runner: Runner) {
        self.lock().insert(runner.name.clone(), runner);
    }

    /// Records a machine found running at start, unless the roster knows it already.
    pub fn adopt(&self, mut runner: Runner) {
        runner.adopted = true;
        self.lock().entry(runner.name.clone()).or_insert(runner);
    }

    /// Idle registrations of one kind across all repositories, including repositories no longer served.
    pub(crate) fn by_set(&self, id: i64) -> Vec<String> {
        self.lock()
            .values()
            .filter(|r| r.scale_set_id == id && r.waits())
            .map(|r| r.name.clone())
            .collect()
    }

    /// An Actions runner by name.
    pub fn get(&self, name: &str) -> Option<Runner> {
        self.lock().get(name).cloned()
    }

    /// Forgets an Actions runner and returns it.
    pub fn remove(&self, name: &str) -> Option<Runner> {
        self.lock().remove(name)
    }

    /// Records that an Actions runner of a scale set took a job. A name this machine does not know is ignored, and so
    /// is one of another scale set: whoever can register Actions runners there chooses their names.
    pub fn mark_busy(&self, repo: &str, scale_set_id: i64, name: &str, job: JobInfo) {
        if let Some(r) = self.lock().get_mut(name)
            && r.is_of(repo, scale_set_id)
        {
            r.busy = true;
            r.job = Some(job);
        }
    }

    /// Records that the job of a scale set's Actions runner completed, and says whether this was news: `false` for an
    /// Actions runner this machine does not know, for one of another scale set and for one whose job was already over.
    pub fn mark_done(&self, repo: &str, scale_set_id: i64, name: &str, at: SystemTime) -> bool {
        match self.lock().get_mut(name) {
            Some(r) if r.is_of(repo, scale_set_id) && r.done.is_none() => {
                r.done = Some(at);
                true
            }
            _ => false,
        }
    }

    /// Every Actions runner of a repository's scale set, by name.
    pub fn runners(&self, repo: &str, scale_set_id: i64) -> Vec<Runner> {
        self.lock()
            .values()
            .filter(|r| r.is_of(repo, scale_set_id))
            .cloned()
            .collect()
    }

    /// How many Actions runners of a repository's scale set have a job to do or wait for one.
    pub fn active(&self, repo: &str, scale_set_id: i64) -> usize {
        self.lock()
            .values()
            .filter(|r| r.is_of(repo, scale_set_id) && r.done.is_none())
            .count()
    }
}
