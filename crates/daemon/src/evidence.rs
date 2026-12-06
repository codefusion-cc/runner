//! What the report keeps of a few recent events, so that the console can follow one job across hosts: the jobs
//! GitHub assigned to this host that left again before they started here ([`LeftJob`]), and how each Actions runner
//! of a job's own ended ([`OwnRunnerEnd`]). Each list keeps [`EVIDENCE_KEPT`] and at most its cap, in memory only:
//! a Runner that starts again reports none from before. Nothing here decides anything; the scalers and the service
//! only tell it what happened.

use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use cf_console_client::{
    EVIDENCE_KEPT_SECONDS, JobRef, LeftJob, MAX_LEFT_JOBS, MAX_OWN_RUNNER_ENDS, OwnRunnerEnd,
    TAKEN_BACK_AFTER_SECONDS,
};

use crate::EndKind;

/// How long an entry is reported after it happened ([`EVIDENCE_KEPT_SECONDS`]).
pub const EVIDENCE_KEPT: Duration = Duration::from_secs(EVIDENCE_KEPT_SECONDS);

/// How long after its assignment a cancel with no Actions runner reads as GitHub's take-back
/// ([`TAKEN_BACK_AFTER_SECONDS`]).
pub const TAKEN_BACK_AFTER: Duration = Duration::from_secs(TAKEN_BACK_AFTER_SECONDS);

/// The most Actions runners of their own that are followed from their start to their end. One stands per scale set
/// at a time ([`crate::held::OwnRunners::due`]); one whose end never comes (the Runner adopted it, or it was never
/// in the roster) goes first once this many are followed.
pub const MAX_OWN_FOLLOWED: usize = 64;

/// Why the removal of an Actions runner of its own was asked for ([`crate::held::own_done`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Asked {
    /// It waited [`crate::held::OWN_WAIT`] for a job.
    WaitedOut,
    /// The latest read of its scale set's queue found no job it could take.
    QueueEmpty,
}

impl Asked {
    /// The word of [`OwnRunnerEnd::outcome`].
    pub const fn name(self) -> &'static str {
        match self {
            Asked::WaitedOut => "waited-out",
            Asked::QueueEmpty => "queue-empty",
        }
    }
}

/// Why a job left a scale set unstarted, as far as the Runner can tell ([`LeftJob::why`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Left {
    /// GitHub's `JobCompleted` with no Actions runner: a take-back or a cancel, by how long it was here.
    Completed,
    /// The scale set's counts dropped a job with no message that named it: which job went is not known, so the
    /// report names none.
    Counted,
}

/// The word of [`LeftJob::why`] for a job given here at `given` that left at `left`.
pub fn left_why(how: Left, given: Option<SystemTime>, left: SystemTime) -> &'static str {
    match how {
        Left::Counted => "unknown",
        Left::Completed => match given.map(|given| left.duration_since(given).unwrap_or_default()) {
            Some(here) if here >= TAKEN_BACK_AFTER => "taken-back",
            Some(_) => "cancelled",
            None => "unknown",
        },
    }
}

/// Entries with when each happened, at most `cap`, reported for [`EVIDENCE_KEPT`].
#[derive(Debug)]
struct Recent<T> {
    entries: VecDeque<(SystemTime, T)>,
    cap: usize,
}

impl<T: Clone> Recent<T> {
    fn new(cap: usize) -> Recent<T> {
        Recent {
            entries: VecDeque::new(),
            cap,
        }
    }

    fn push(&mut self, at: SystemTime, entry: T) {
        self.entries.push_back((at, entry));
        while self.entries.len() > self.cap {
            self.entries.pop_front();
        }
    }

    /// Those that happened less than [`EVIDENCE_KEPT`] before `now`, the oldest first; the older ones are forgotten.
    /// One stamped after `now` (a clock set back) is kept: it is no older than the wait.
    fn current(&mut self, now: SystemTime) -> Vec<T> {
        let fresh = |at: &SystemTime| now.duration_since(*at).map_or(true, |age| age < EVIDENCE_KEPT);
        self.entries.retain(|(at, _)| fresh(at));
        self.entries.iter().map(|(_, entry)| entry.clone()).collect()
    }
}

/// An Actions runner of its own, from its start to its end.
#[derive(Debug)]
struct Followed {
    repo: String,
    labels: Vec<String>,
    started: SystemTime,
    asked: Option<Asked>,
}

#[derive(Debug)]
struct Own {
    followed: BTreeMap<String, Followed>,
    ended: Recent<OwnRunnerEnd>,
}

/// The recent events the report carries.
#[derive(Debug)]
pub struct Evidence {
    left: Mutex<Recent<LeftJob>>,
    own: Mutex<Own>,
}

impl Default for Evidence {
    fn default() -> Self {
        Evidence {
            left: Mutex::new(Recent::new(MAX_LEFT_JOBS)),
            own: Mutex::new(Own {
                followed: BTreeMap::new(),
                ended: Recent::new(MAX_OWN_RUNNER_ENDS),
            }),
        }
    }
}

impl Evidence {
    /// A job assigned here left at `at` before it started here.
    pub fn left(&self, at: SystemTime, job: LeftJob) {
        self.left.lock().expect("left").push(at, job);
    }

    /// The jobs that left unstarted in the last [`EVIDENCE_KEPT`] before `now`, the newest last.
    pub fn left_jobs(&self, now: SystemTime) -> Vec<LeftJob> {
        self.left.lock().expect("left").current(now)
    }

    /// An Actions runner of its own named `name` was started at `at` for a scale set of `repo` with these labels.
    pub fn own_started(&self, name: &str, repo: &str, labels: &[String], at: SystemTime) {
        let mut own = self.own.lock().expect("own");
        own.followed.insert(
            name.to_string(),
            Followed {
                repo: repo.to_string(),
                labels: labels.to_vec(),
                started: at,
                asked: None,
            },
        );
        while own.followed.len() > MAX_OWN_FOLLOWED {
            let oldest = own
                .followed
                .iter()
                .min_by_key(|(_, followed)| followed.started)
                .map(|(name, _)| name.clone());
            if let Some(name) = oldest {
                own.followed.remove(&name);
            }
        }
    }

    /// The removal of the Actions runner of its own named `name` was asked for, for this reason. The first reason
    /// stands: a removal asked again is the same one.
    pub fn own_asked(&self, name: &str, why: Asked) {
        if let Some(followed) = self.own.lock().expect("own").followed.get_mut(name) {
            followed.asked.get_or_insert(why);
        }
    }

    /// The machine of an Actions runner named `name` was gone at `at`, ending so: `job` is the job it took, when it
    /// took one. One this Runner did not start as one of its own is no news here.
    pub fn own_ended(&self, name: &str, at: SystemTime, end: EndKind, job: Option<JobRef>) {
        let mut own = self.own.lock().expect("own");
        let Some(followed) = own.followed.remove(name) else {
            return;
        };
        let outcome = match (&job, followed.asked) {
            (Some(_), _) => "job",
            (None, Some(asked)) => asked.name(),
            (None, None) => "other",
        };
        own.ended.push(
            at,
            OwnRunnerEnd {
                repo: followed.repo,
                labels: followed.labels,
                name: name.to_string(),
                started: crate::service::iso(crate::secs(followed.started)),
                ended: crate::service::iso(crate::secs(at)),
                outcome: outcome.to_string(),
                end: end.name().to_string(),
                job,
            },
        );
    }

    /// How the Actions runners of their own ended in the last [`EVIDENCE_KEPT`] before `now`, the newest last.
    pub fn own_runner_ends(&self, now: SystemTime) -> Vec<OwnRunnerEnd> {
        self.own.lock().expect("own").ended.current(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_800_000_000;

    fn at(secs: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(NOW + secs)
    }

    fn left_job(n: i64) -> LeftJob {
        LeftJob {
            job: JobRef::of_message("org/app".into(), n, "build", 0),
            size: "cf-6g".into(),
            assigned_at: None,
            left_at: crate::service::iso(crate::secs(at(0))),
            why: "unknown".into(),
        }
    }

    fn run_ids(jobs: &[LeftJob]) -> Vec<i64> {
        jobs.iter().filter_map(|job| job.job.run_id).collect()
    }

    #[test]
    fn the_left_jobs_keep_the_newest_up_to_the_cap() {
        let evidence = Evidence::default();
        for n in 1..=i64::try_from(MAX_LEFT_JOBS).unwrap() {
            evidence.left(at(0), left_job(n));
        }
        let all = evidence.left_jobs(at(1));
        assert_eq!(all.len(), MAX_LEFT_JOBS, "the cap itself is kept whole");
        assert_eq!(all[0].job.run_id, Some(1));
        evidence.left(at(0), left_job(17));
        let all = evidence.left_jobs(at(1));
        assert_eq!(all.len(), MAX_LEFT_JOBS, "one past the cap drops one");
        assert_eq!(run_ids(&all), (2..=17).collect::<Vec<_>>(), "the oldest went");
    }

    #[test]
    fn an_entry_is_reported_until_just_before_thirty_minutes_have_passed() {
        let evidence = Evidence::default();
        evidence.left(at(0), left_job(1));
        evidence.left(at(10), left_job(2));
        let just_inside = at(0) + EVIDENCE_KEPT - Duration::from_nanos(1);
        assert_eq!(run_ids(&evidence.left_jobs(just_inside)), [1, 2]);
        assert_eq!(
            run_ids(&evidence.left_jobs(at(0) + EVIDENCE_KEPT)),
            [2],
            "at thirty minutes it is gone"
        );
        assert_eq!(
            run_ids(&evidence.left_jobs(at(0))),
            [2],
            "a clock set back brings back nothing forgotten"
        );
        assert!(evidence.left_jobs(at(10) + EVIDENCE_KEPT).is_empty());
        // One stamped ahead of the clock (a clock set back since) is still reported.
        evidence.left(at(600), left_job(3));
        assert_eq!(run_ids(&evidence.left_jobs(at(0))), [3]);
    }

    #[test]
    fn a_cancel_four_minutes_or_more_after_the_assignment_reads_as_a_take_back() {
        let given = at(0);
        let take_back = given + TAKEN_BACK_AFTER;
        assert_eq!(left_why(Left::Completed, Some(given), take_back), "taken-back");
        assert_eq!(
            left_why(Left::Completed, Some(given), take_back - Duration::from_secs(1)),
            "cancelled"
        );
        assert_eq!(
            left_why(Left::Completed, None, take_back),
            "unknown",
            "no assignment time"
        );
        assert_eq!(left_why(Left::Counted, Some(given), take_back), "unknown");
        assert_eq!(
            left_why(Left::Completed, Some(at(60)), at(0)),
            "cancelled",
            "a clock set back is no wait"
        );
    }

    fn labels() -> Vec<String> {
        vec!["cf-6g".to_string(), "self-hosted".to_string()]
    }

    #[test]
    fn each_own_runner_ends_with_what_came_of_it() {
        let evidence = Evidence::default();
        for name in ["took", "waited", "emptied", "failed"] {
            evidence.own_started(name, "org/app", &labels(), at(0));
        }
        evidence.own_asked("waited", Asked::WaitedOut);
        evidence.own_asked("waited", Asked::QueueEmpty);
        evidence.own_asked("emptied", Asked::QueueEmpty);
        // Its removal was asked for once it waited out, and GitHub refused it for the job it had taken.
        evidence.own_asked("took", Asked::WaitedOut);
        let job = JobRef::of_message("org/app".into(), 0, "", 0);
        evidence.own_ended("took", at(400), EndKind::Success, Some(job.clone()));
        evidence.own_ended("waited", at(301), EndKind::NoJob, None);
        evidence.own_ended("emptied", at(60), EndKind::NoJob, None);
        evidence.own_ended("failed", at(5), EndKind::StartFailed, None);
        evidence.own_ended("a-scale-sets", at(5), EndKind::NoJob, None);
        let ends = evidence.own_runner_ends(at(400));
        let seen: Vec<(&str, &str, &str)> = ends
            .iter()
            .map(|end| (end.name.as_str(), end.outcome.as_str(), end.end.as_str()))
            .collect();
        assert_eq!(
            seen,
            [
                ("took", "job", "success"),
                ("waited", "waited-out", "no-job"),
                ("emptied", "queue-empty", "no-job"),
                ("failed", "other", "start-failed"),
            ],
            "the first reason asked stands, a job outranks it, and one not of its own is not followed"
        );
        assert_eq!(ends[0].job, Some(job));
        assert_eq!(ends[1].job, None);
        assert_eq!(
            (ends[1].repo.as_str(), ends[1].labels.clone()),
            ("org/app", labels())
        );
        assert_eq!(ends[1].started, crate::service::iso(crate::secs(at(0))));
        assert_eq!(ends[1].ended, crate::service::iso(crate::secs(at(301))));
        // Ended once: a second end of the same name is no news.
        evidence.own_ended("waited", at(500), EndKind::NoJob, None);
        assert_eq!(evidence.own_runner_ends(at(500)).len(), 4);
    }

    #[test]
    fn own_runner_ends_keep_the_newest_up_to_the_cap() {
        let evidence = Evidence::default();
        let cap = MAX_OWN_RUNNER_ENDS;
        for n in 0..=cap {
            let name = format!("r{n:02}");
            evidence.own_started(&name, "org/app", &labels(), at(0));
            evidence.own_ended(&name, at(1), EndKind::NoJob, None);
            let ends = evidence.own_runner_ends(at(1));
            assert_eq!(ends.len(), (n + 1).min(cap), "after {n}");
        }
        let ends = evidence.own_runner_ends(at(1));
        assert_eq!(ends[0].name, "r01", "the oldest went at one past the cap");
        assert_eq!(ends[cap - 1].name, format!("r{cap:02}"));
        assert!(evidence.own_runner_ends(at(1) + EVIDENCE_KEPT).is_empty());
    }

    #[test]
    fn at_most_so_many_own_runners_are_followed_and_the_oldest_goes_first() {
        let evidence = Evidence::default();
        for n in 0..=MAX_OWN_FOLLOWED {
            evidence.own_started(&format!("r{n}"), "org/app", &labels(), at(n as u64));
        }
        evidence.own_ended("r0", at(100), EndKind::NoJob, None);
        assert!(
            evidence.own_runner_ends(at(100)).is_empty(),
            "the oldest was forgotten"
        );
        evidence.own_ended("r1", at(100), EndKind::NoJob, None);
        assert_eq!(evidence.own_runner_ends(at(100)).len(), 1);
    }
}
