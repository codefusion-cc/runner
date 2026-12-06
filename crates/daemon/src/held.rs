//! Jobs GitHub holds while a scale set here has room. GitHub hands a queued job to a scale set only when it looks at
//! its queue: when a job is queued, ends or is cancelled, or by itself at moments nobody can predict, which can be
//! many minutes apart. No call to the scale set service makes it look every time (`docs/github-protocol.md`, probes
//! I, J and L). An Actions runner registered outside the scale set that comes online did, within seconds (probe N).
//! So a job that waits while its scale set's polls show room gets an Actions runner of its own: registered for its
//! repository, outside the scale set, with exactly the scale set's labels (probe M). Its arrival makes GitHub look,
//! and GitHub hands the job to the scale set, as in probe N, or to it, since it has the job's labels. Whichever of the
//! two gets the job runs it; the other waits for nothing and asks for its registration's removal, which GitHub
//! answers 204 only for one that ran no job (`docs/job-state.md`).
//!
//! Only reckoning here; the service reads the queue, starts and retires the Actions runners.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

use cf_budget::Size;
use cf_console_client::Chase;
use cf_workflows::LabelSet;

/// The scale set ID of an Actions runner of its own: GitHub numbers its scale sets from 1.
pub const OWN: i64 = 0;

/// How long a job waits, while its scale set here has had room for as long, before it counts as held. GitHub hands
/// a job to a scale set with room within a poll of its next look, and a poll takes some 50 s.
pub const HELD_AFTER: Duration = Duration::from_secs(2 * 60);

/// How often a scale set gets an Actions runner of its own at most.
pub const OWN_EVERY: Duration = Duration::from_secs(5 * 60);

/// How long an Actions runner of its own waits for a job before it asks for its registration's removal. A job
/// assigned to another host's scale set reads as queued until that host's Actions runner takes it, and GitHub takes
/// it back from a scale set that did not within five minutes: it is then this one's to take.
pub const OWN_WAIT: Duration = Duration::from_secs(5 * 60);

/// The most scale sets with held jobs that are kept: those the report can name.
pub use cf_console_client::MAX_HELD_JOBS as MAX_HELD;

/// A scale set this host serves, as one look at its repository's queue saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetView {
    /// The scale set's name.
    pub name: String,
    /// `owner/name`.
    pub repo: String,
    /// Its labels.
    pub labels: Vec<String>,
    /// Since when every poll of its listener offered GitHub room beyond the jobs GitHub counts as assigned to it, or
    /// found the room offered by another scale set's poll; none while the last found none.
    pub room_since: Option<SystemTime>,
    /// The jobs GitHub assigned to it that no Actions runner of it runs yet: GitHub's REST view still calls them
    /// queued.
    pub assigned_unstarted: usize,
    /// The jobs of its labels the REST view calls queued: when each was queued, in seconds since 1970, and its ID,
    /// the oldest first.
    pub queued: Vec<(i64, i64)>,
}

impl SetView {
    /// The queued jobs no scale set of this host was handed: GitHub holds them, or another host has them. GitHub
    /// hands out a scale set's jobs oldest first, so those assigned here are taken to be the oldest.
    pub fn unassigned(&self) -> &[(i64, i64)] {
        &self.queued[self.assigned_unstarted.min(self.queued.len())..]
    }
}

/// The jobs GitHub holds of one scale set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeldSet {
    /// The scale set's name.
    pub name: String,
    /// `owner/name`.
    pub repo: String,
    /// Its labels.
    pub labels: Vec<String>,
    /// How many jobs.
    pub jobs: usize,
    /// The oldest job's ID.
    pub oldest: i64,
    /// When the oldest was queued.
    pub queued: SystemTime,
    /// How long the scale set has had room.
    pub room: Duration,
}

/// The scale sets with jobs GitHub holds: a queued job no scale set here was handed waited [`HELD_AFTER`], and every
/// poll of the scale set offered room for as long. The longest waits first, [`MAX_HELD`] at most.
pub fn held(now: SystemTime, sets: &[SetView]) -> Vec<HeldSet> {
    let waited = |queued_at: i64| now.duration_since(crate::time_of(queued_at)).unwrap_or_default();
    let mut held: Vec<HeldSet> = sets
        .iter()
        .filter_map(|set| {
            let room = now.duration_since(set.room_since?).ok()?;
            if room < HELD_AFTER {
                return None;
            }
            // The oldest first: those that waited long enough lead.
            let unassigned = set.unassigned();
            let jobs = unassigned.partition_point(|&(queued_at, _)| waited(queued_at) >= HELD_AFTER);
            let &(queued_at, oldest) = unassigned[..jobs].first()?;
            Some(HeldSet {
                name: set.name.clone(),
                repo: set.repo.clone(),
                labels: set.labels.clone(),
                jobs,
                oldest,
                queued: crate::time_of(queued_at),
                room,
            })
        })
        .collect();
    held.sort_by(|a, b| a.queued.cmp(&b.queued).then_with(|| a.name.cmp(&b.name)));
    held.truncate(MAX_HELD);
    held
}

/// Whether a queued job asks for only some of a scale set's `labels` and is not one this host serves with a machine
/// of the set's `size`: `queued` are the repositories, label sets and sizes here (none when this host serves the set
/// not) of the jobs queued now. An Actions runner of the set's own carries all of them, so GitHub could give it such
/// a job of its `repo`. One this host serves at the same size runs on its machine as on its own set's: heimforge's
/// `[cf-4g]` beside its `[cf-4g, cf-macos]`. One it serves not, a host kept for some host labels, is left to others.
pub fn narrower_waits<'a>(
    repo: &str,
    labels: &[String],
    size: Size,
    queued: impl IntoIterator<Item = (&'a str, &'a [String], Option<Size>)>,
) -> bool {
    queued.into_iter().any(|(other_repo, other, served)| {
        other_repo == repo
            && other.len() < labels.len()
            && other.iter().all(|label| labels.contains(label))
            && served != Some(size)
    })
}

/// The Actions runners of their own that scale sets got: when each scale set last got one, and its name.
#[derive(Debug, Default)]
pub struct OwnRunners {
    last: BTreeMap<String, (SystemTime, String)>,
}

impl OwnRunners {
    /// Whether the scale set may get an Actions runner of its own now: none in the last [`OWN_EVERY`], and the last
    /// one it got no longer `stands`.
    pub fn due(&self, now: SystemTime, set: &str, stands: impl Fn(&str) -> bool) -> bool {
        self.last.get(set).is_none_or(|(at, runner)| {
            now.duration_since(*at).is_ok_and(|since| since >= OWN_EVERY) && !stands(runner)
        })
    }

    /// The scale set got one now, or tried to: `runner` is its name, empty when none was started.
    pub fn tried(&mut self, now: SystemTime, set: &str, runner: String) {
        self.last.insert(set.to_string(), (now, runner));
    }

    /// The scale set the Actions runner of this name was started for, if this Runner started it.
    pub fn set_of(&self, runner: &str) -> Option<&str> {
        self.last
            .iter()
            .find(|(_, (_, name))| name == runner)
            .map(|(set, _)| set.as_str())
    }

    /// Forgets the scale sets that are not served any more.
    pub fn retain(&mut self, served: impl Fn(&str) -> bool) {
        self.last.retain(|set, _| served(set));
    }
}

/// How long the console's word on which held jobs this host chases ([`ChaseWord`]) stands with no answer after it: a
/// console that cannot be reached leaves no held job with nobody to chase it.
pub const CHASE_KEPT: Duration = Duration::from_secs(5 * 60);

/// Which groups of held jobs this host starts Actions runners of their own for, as the console's `chase` says.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Chasing {
    /// Every group it sees held: no console chooses, or none answered for [`CHASE_KEPT`].
    #[default]
    Every,
    /// None: the console chooses and names this host for none.
    Nothing,
    /// Only the jobs of this repository and label set.
    Only {
        /// `owner/name`, its ASCII lowercased: GitHub's names are the same in any case.
        repo: String,
        /// The labels, folded as every label set is.
        labels: LabelSet,
    },
}

impl Chasing {
    /// What the console's answer says: the key left out, or a value that is no group, is [`Chasing::Every`].
    pub fn of(chase: Option<&Chase>) -> Chasing {
        match chase {
            None | Some(Chase::Unreadable(_)) => Chasing::Every,
            Some(Chase::Nothing) => Chasing::Nothing,
            Some(Chase::Group(group)) => Chasing::Only {
                repo: group.repo.to_ascii_lowercase(),
                labels: LabelSet::new(&group.labels),
            },
        }
    }

    /// Whether the held jobs of `repo` and `labels` are this host's to chase.
    pub fn allows(&self, repo: &str, labels: &[String]) -> bool {
        match self {
            Chasing::Every => true,
            Chasing::Nothing => false,
            Chasing::Only {
                repo: named,
                labels: named_labels,
            } => named.eq_ignore_ascii_case(repo) && *named_labels == LabelSet::new(labels),
        }
    }
}

/// Whether an Actions runner of its own is due now for the held jobs of `set`: they are the host's to chase, and
/// [`OwnRunners::due`] says the scale set may get one.
pub fn spare_due(
    chasing: &Chasing,
    own: &OwnRunners,
    now: SystemTime,
    set: &HeldSet,
    stands: impl Fn(&str) -> bool,
) -> bool {
    chasing.allows(&set.repo, &set.labels) && own.due(now, &set.name, stands)
}

/// The console's last word on which held jobs this host chases, kept in memory only: a Runner that starts again
/// chases every group until the console answers.
#[derive(Debug, Default)]
pub struct ChaseWord {
    chasing: Chasing,
    /// When the console last answered, by the clock the word is asked with.
    answered: Option<SystemTime>,
    /// The last `chase` that could not be read, as it came, said in the log once.
    unreadable: Option<String>,
}

/// What an answer changed in a [`ChaseWord`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heard {
    /// The groups this host chases are others now.
    pub changed: bool,
    /// The answer's `chase` could not be read, and an answer before it said something else.
    pub unreadable: bool,
}

impl ChaseWord {
    /// The console answered at `now` with this `chase`.
    pub fn answered(&mut self, now: SystemTime, chase: Option<&Chase>) -> Heard {
        self.answered = Some(now);
        let unreadable = match chase {
            Some(Chase::Unreadable(raw)) => {
                self.unreadable.replace(raw.get().to_owned()).as_deref() != Some(raw.get())
            }
            _ => {
                self.unreadable = None;
                false
            }
        };
        let chasing = Chasing::of(chase);
        let changed = chasing != self.chasing;
        self.chasing = chasing;
        Heard { changed, unreadable }
    }

    /// The word in force at `now`, and whether it lapsed just now: one the console said is [`Chasing::Every`] again
    /// once no answer came for [`CHASE_KEPT`], or the clock went back as far.
    pub fn in_force(&mut self, now: SystemTime) -> (Chasing, bool) {
        let lapsed = self.chasing != Chasing::Every
            && self.answered.is_none_or(|at| {
                let apart = now.duration_since(at).unwrap_or_else(|back| back.duration());
                apart >= CHASE_KEPT
            });
        if lapsed {
            self.chasing = Chasing::Every;
        }
        (self.chasing.clone(), lapsed)
    }
}

/// How often a host whose only room is a machine kept for deploys reads the queue ([`QueueLooks::due_for_kept`]):
/// six reads an hour, where a host with room reads sixty.
pub const KEPT_ROOM_EVERY: Duration = Duration::from_secs(600);

/// When the service reads GitHub's queue. It reads it to find held jobs and the label sets of queued jobs that no
/// workflow on a default branch names, and acts on neither unless the host takes jobs and has room: reading it then is
/// spent on nothing, and a few hundred calls an hour of an installation's limit, which every host of the installation
/// shares. So the queue is read every `every` while the host could act on it, and not at all while it could not; the
/// first read after it could not comes at once, unless one came less than `every` before (a host that goes from full
/// to free and back reads no more often than one with room all along). While it is not read, a look still comes every
/// `every`, to retire Actions runners of their own that wait for nothing, and at once when the host stops having
/// room, so the jobs held back the last read found are named no longer.
#[derive(Debug)]
pub struct QueueLooks {
    /// When the queue was last read.
    read: Option<SystemTime>,
    /// When it was last read or a read was left out.
    looked: Option<SystemTime>,
    /// Whether the last look read it.
    reading: bool,
}

impl Default for QueueLooks {
    fn default() -> Self {
        QueueLooks {
            read: None,
            looked: None,
            reading: true,
        }
    }
}

impl QueueLooks {
    /// Whether a look at the queue is due at `now`: `could_act` says whether the host takes jobs and has room. A
    /// clock set back makes it due at once, never a wait as long as the step.
    pub fn due(&self, now: SystemTime, could_act: bool, every: Duration) -> bool {
        let since = |last: Option<SystemTime>| {
            last.is_none_or(|at| now.duration_since(at).map_or(true, |since| since >= every))
        };
        if could_act {
            since(self.read)
        } else {
            self.reading || since(self.looked)
        }
    }

    /// Whether a read is due at `now` on a host whose only room is a machine kept for deploys: once in
    /// [`KEPT_ROOM_EVERY`]. A deploy GitHub hands to its set's polls needs no read, but one of labels no workflow on
    /// the default branch names gets its set, and one GitHub holds back its Actions runner, only from a read.
    pub fn due_for_kept(&self, now: SystemTime) -> bool {
        self.read.is_none_or(|at| {
            now.duration_since(at)
                .map_or(true, |since| since >= KEPT_ROOM_EVERY)
        })
    }

    /// When the queue was last read, by the clock the looks are asked with.
    pub fn last_read(&self) -> Option<SystemTime> {
        self.read
    }

    /// The queue was read at `now`. Says whether the look before it left the read out.
    pub fn read(&mut self, now: SystemTime) -> bool {
        self.read = Some(now);
        self.looked = Some(now);
        !std::mem::replace(&mut self.reading, true)
    }

    /// A look at `now` left the read out. Says whether the look before it read the queue, or none came yet.
    pub fn left_out(&mut self, now: SystemTime) -> bool {
        self.looked = Some(now);
        std::mem::replace(&mut self.reading, false)
    }
}

/// Whether an Actions runner of its own that waits for a job asks for its registration's removal: it waited
/// [`OWN_WAIT`], or the latest read of its scale set's queue found no job it could take. A job it took reads as
/// running, not queued, and GitHub refuses that removal (`docs/job-state.md`).
pub fn own_done(waited: Duration, unassigned: Option<usize>) -> bool {
    waited >= OWN_WAIT || unassigned == Some(0)
}

/// Why [`own_done`] says so, for the report: the queue's emptiness when it found none, else the wait.
pub fn own_done_why(waited: Duration, unassigned: Option<usize>) -> crate::evidence::Asked {
    use crate::evidence::Asked;
    if unassigned == Some(0) || waited < OWN_WAIT {
        Asked::QueueEmpty
    } else {
        Asked::WaitedOut
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_host_whose_only_room_is_kept_reads_ten_minutes_after_the_last_read_and_not_a_second_sooner() {
        let t = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(NOW + s);
        let mut looks = QueueLooks::default();
        assert!(looks.due_for_kept(t(0)), "never read yet");
        looks.read(t(0));
        assert!(!looks.due_for_kept(t(599)));
        assert!(!looks.due_for_kept(t(600) - Duration::from_nanos(1)));
        assert!(looks.due_for_kept(t(600)));
        looks.read(t(600));
        assert!(!looks.due_for_kept(t(1199)));
        assert!(looks.due_for_kept(t(1200)));
        assert!(looks.due_for_kept(t(0)), "a clock set back reads at once");
    }

    #[test]
    fn the_queue_is_read_every_minute_while_the_host_could_act_and_at_once_when_it_can_again() {
        const EVERY: Duration = Duration::from_secs(60);
        let t = |s: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(NOW + s);
        let mut looks = QueueLooks::default();
        assert!(looks.due(t(0), true, EVERY), "the first read");
        assert!(looks.due(t(0), false, EVERY), "the first look");
        assert!(!looks.read(t(0)), "nothing left out before");
        assert!(!looks.due(t(59), true, EVERY));
        assert!(looks.due(t(60), true, EVERY));
        // Full from 30 s on: a look at once leaves the read out, the next one 60 s later.
        assert!(looks.due(t(30), false, EVERY), "at once");
        assert!(looks.left_out(t(30)), "it read before");
        assert!(!looks.due(t(89), false, EVERY));
        assert!(looks.due(t(90), false, EVERY));
        assert!(!looks.left_out(t(90)), "said once");
        // Room again at 150 s: read at once, 150 s after the last read.
        assert!(looks.due(t(150), true, EVERY));
        assert!(looks.read(t(150)), "left out before");
        // Full at 160 s (a look at once, which reads nothing), free at 170 s: not read before 210 s.
        assert!(looks.due(t(160), false, EVERY));
        looks.left_out(t(160));
        assert!(!looks.due(t(165), false, EVERY));
        assert!(!looks.due(t(170), true, EVERY));
        assert!(!looks.due(t(209), true, EVERY));
        assert!(looks.due(t(210), true, EVERY));
        // A clock set back an hour reads at once, not an hour later.
        assert!(looks.due(t(150) - Duration::from_secs(3600), true, EVERY));
    }

    const NOW: u64 = 1_800_000_000;

    fn at(secs_before_now: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(NOW - secs_before_now)
    }

    fn now() -> SystemTime {
        at(0)
    }

    /// A scale set with `count` queued jobs, the oldest (ID 7) queued `waited` seconds ago and the others a second
    /// apart after it, whose polls offered room for `room` seconds.
    fn set(name: &str, count: i64, waited: u64, room: Option<u64>) -> SetView {
        let first = i64::try_from(NOW - waited).unwrap();
        SetView {
            name: name.into(),
            repo: "org/app".into(),
            labels: vec!["self-hosted".into(), "cf-2g".into()],
            room_since: room.map(at),
            assigned_unstarted: 0,
            queued: (0..count).map(|k| (first + k, 7 + k)).collect(),
        }
    }

    #[test]
    fn a_job_is_held_once_it_and_the_room_waited_two_minutes() {
        let held = held(now(), &[set("a", 1, 120, Some(120))]);
        assert_eq!(
            held,
            [HeldSet {
                name: "a".into(),
                repo: "org/app".into(),
                labels: vec!["self-hosted".into(), "cf-2g".into()],
                jobs: 1,
                oldest: 7,
                queued: at(120),
                room: Duration::from_secs(120),
            }]
        );
    }

    #[test]
    fn a_second_short_of_either_wait_is_not_held() {
        assert!(held(now(), &[set("a", 1, 119, Some(600))]).is_empty());
        assert!(held(now(), &[set("a", 1, 600, Some(119))]).is_empty());
    }

    #[test]
    fn no_room_is_nothing_held_however_long_the_job_waits() {
        assert!(held(now(), &[set("a", 3, 24 * 3600, None)]).is_empty());
    }

    #[test]
    fn jobs_assigned_here_and_not_started_are_not_held() {
        let mut busy = set("a", 2, 600, Some(600));
        busy.assigned_unstarted = 2;
        assert!(held(now(), &[busy.clone()]).is_empty());
        // The oldest is taken to be the one assigned here: the other is held, with its own wait.
        busy.assigned_unstarted = 1;
        let one = &held(now(), &[busy.clone()])[0];
        assert_eq!((one.jobs, one.oldest, one.queued), (1, 8, at(599)));
        // More assigned than the REST view calls queued (it lags): nothing, and no underflow.
        busy.assigned_unstarted = 5;
        assert!(held(now(), &[busy.clone()]).is_empty());
        assert!(busy.unassigned().is_empty());
    }

    #[test]
    fn only_jobs_that_waited_two_minutes_count() {
        // Jobs queued 200 s, 199 s, ... ago: those of 120 s and more.
        let many = set("a", 100, 200, Some(600));
        let found = &held(now(), &[many])[0];
        assert_eq!((found.jobs, found.oldest), (81, 7));
        // An assigned job that waits here leaves a newer one that has not waited long enough: nothing.
        let mut newer = set("a", 2, 600, Some(600));
        newer.queued[1].0 = i64::try_from(NOW - 10).unwrap();
        newer.assigned_unstarted = 1;
        assert!(held(now(), &[newer]).is_empty());
    }

    #[test]
    fn nothing_queued_is_nothing_held() {
        assert!(held(now(), &[set("a", 0, 0, Some(600))]).is_empty());
    }

    #[test]
    fn times_in_the_future_hold_nothing() {
        // A job queued by GitHub's clock after ours, or room since a moment ahead: no wait yet.
        let mut ahead = set("a", 1, 0, Some(600));
        ahead.queued[0].0 = i64::try_from(NOW + 300).unwrap();
        assert!(held(now(), &[ahead]).is_empty());
        let mut early = set("a", 1, 600, Some(0));
        early.room_since = Some(now() + Duration::from_secs(60));
        assert!(held(now(), &[early]).is_empty());
    }

    #[test]
    fn the_longest_waits_first_and_the_list_is_bounded() {
        let sets: Vec<SetView> = (0..40u64)
            .map(|k| set(&format!("s{k:02}"), 1, 200 + k, Some(3600)))
            .collect();
        let held = held(now(), &sets);
        assert_eq!(held.len(), MAX_HELD);
        assert_eq!(held[0].name, "s39");
        assert_eq!(held[MAX_HELD - 1].name, "s08");
        assert!(held.windows(2).all(|w| w[0].queued <= w[1].queued));
    }

    #[test]
    fn a_scale_set_gets_one_of_its_own_at_most_every_five_minutes() {
        let mut own = OwnRunners::default();
        let gone = |_: &str| false;
        assert!(own.due(now(), "a", gone));
        own.tried(at(OWN_EVERY.as_secs() - 1), "a", "r1".into());
        assert!(!own.due(now(), "a", gone));
        // Another scale set is not held back by it.
        assert!(own.due(now(), "b", gone));
        own.tried(at(OWN_EVERY.as_secs()), "a", "r1".into());
        assert!(own.due(now(), "a", gone));
        // A clock that went back holds it back.
        own.tried(now() + Duration::from_secs(10), "a", "r1".into());
        assert!(!own.due(now(), "a", gone));
    }

    #[test]
    fn none_while_the_last_one_stands() {
        let mut own = OwnRunners::default();
        own.tried(at(3600), "a", "r1".into());
        assert!(!own.due(now(), "a", |runner| runner == "r1"));
        assert!(own.due(now(), "a", |runner| runner == "r2"));
        // A try that started none waits its five minutes only.
        own.tried(at(3600), "b", String::new());
        assert!(own.due(now(), "b", |runner| runner == "r1"));
    }

    #[test]
    fn the_set_of_a_runner_is_known_until_it_is_no_longer_served() {
        let mut own = OwnRunners::default();
        own.tried(now(), "a", "r1".into());
        own.tried(now(), "b", "r2".into());
        assert_eq!(own.set_of("r2"), Some("b"));
        assert_eq!(own.set_of("r3"), None);
        own.retain(|set| set == "a");
        assert_eq!(own.set_of("r2"), None);
        assert_eq!(own.set_of("r1"), Some("a"));
    }

    #[test]
    fn one_of_its_own_asks_once_nothing_is_left_for_it_or_it_waited_long_enough() {
        let minute = Duration::from_secs(60);
        assert!(!own_done(minute, Some(1)));
        assert!(!own_done(minute, None));
        assert!(own_done(minute, Some(0)));
        assert!(own_done(OWN_WAIT, Some(1)));
        assert!(own_done(OWN_WAIT, None));
        assert!(!own_done(OWN_WAIT - Duration::from_secs(1), None));
    }

    #[test]
    fn a_retirement_is_put_down_to_the_empty_queue_before_the_wait() {
        use crate::evidence::Asked;
        let minute = Duration::from_secs(60);
        assert_eq!(own_done_why(minute, Some(0)), Asked::QueueEmpty);
        assert_eq!(
            own_done_why(OWN_WAIT, Some(0)),
            Asked::QueueEmpty,
            "both: the queue says more"
        );
        assert_eq!(own_done_why(OWN_WAIT, Some(1)), Asked::WaitedOut);
        assert_eq!(
            own_done_why(OWN_WAIT, None),
            Asked::WaitedOut,
            "its scale set's queue not read"
        );
    }

    fn labels(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| (*name).to_string()).collect()
    }

    #[test]
    fn a_queued_job_with_only_some_of_the_labels_not_served_at_its_size_could_go_to_one_of_its_own() {
        // Each queued job: its repository, its labels, and the size this host serves them with, if it does.
        let narrower = |set: &[&str], size: Size, queued: &[(&str, &[&str], Option<Size>)]| {
            let queued: Vec<(&str, Vec<String>, Option<Size>)> = queued
                .iter()
                .map(|(repo, other, served)| (*repo, labels(other), *served))
                .collect();
            narrower_waits(
                "org/app",
                &labels(set),
                size,
                queued
                    .iter()
                    .map(|(repo, other, served)| (*repo, other.as_slice(), *served)),
            )
        };
        let small = ["cf-2g", "self-hosted"];
        assert!(
            narrower(&small, Size::G2, &[("org/app", &["self-hosted"], Some(Size::G4))]),
            "`self-hosted` alone is a 4 GB machine"
        );
        assert!(narrower(
            &small,
            Size::G2,
            &[
                ("org/app", &["cf-2g"], Some(Size::G2)),
                ("org/app", &["self-hosted"], Some(Size::G4))
            ]
        ));
        assert!(
            narrower(&small, Size::G2, &[("org/app", &[], None)]),
            "a job without labels is served at no size"
        );
        let mac = ["cf-4g", "cf-macos"];
        assert!(
            narrower(&mac, Size::G4, &[("org/app", &["cf-macos"], None)]),
            "a host label alone names no size"
        );
        assert!(
            narrower(&mac, Size::G4, &[("org/app", &["cf-4g"], None)]),
            "the same size, but this host serves it not (it is kept for other host labels): left to others"
        );
        assert!(!narrower(&mac, Size::G4, &[]), "nothing queued");
        assert!(
            !narrower(&mac, Size::G4, &[("org/app", &mac, Some(Size::G4))]),
            "its own set's jobs are what it is for"
        );
        assert!(
            !narrower(&mac, Size::G4, &[("org/app", &["cf-4g"], Some(Size::G4))]),
            "heimforge's wasm beside its check-build (2026-11-21): the same size, which runs as well on it"
        );
        assert!(
            !narrower(
                &["cf-4g", "self-hosted"],
                Size::G4,
                &[("org/app", &["self-hosted"], Some(Size::G4))]
            ),
            "`self-hosted` alone is the same 4 GB"
        );
        assert!(
            narrower(
                &["cf-8g", "cf-docker"],
                Size::G8,
                &[("org/app", &["cf-docker"], Some(Size::G4))]
            ),
            "`cf-docker` alone is 4 GB"
        );
        assert!(
            !narrower(
                &mac,
                Size::G4,
                &[("org/app", &["cf-2g", "self-hosted"], Some(Size::G2))]
            ),
            "another size, but not some of its labels"
        );
        assert!(
            !narrower(
                &mac,
                Size::G4,
                &[("org/app", &["cf-4g", "cf-macos", "docker"], None)]
            ),
            "more labels"
        );
        assert!(
            !narrower(
                &small,
                Size::G2,
                &[("org/shop", &["self-hosted"], Some(Size::G4))]
            ),
            "another repository's: its Actions runners are not this one's"
        );
    }

    fn chase_group(repo: &str, names: &[&str]) -> Chase {
        Chase::Group(cf_console_client::ChaseGroup {
            repo: repo.into(),
            labels: labels(names),
            size: None,
            job: None,
        })
    }

    fn unreadable(json: &str) -> Chase {
        Chase::Unreadable(serde_json::value::RawValue::from_string(json.into()).expect("JSON"))
    }

    fn named(repo: &str, names: &[&str]) -> Chasing {
        Chasing::of(Some(&chase_group(repo, names)))
    }

    #[test]
    fn no_key_and_a_word_that_cannot_be_read_chase_every_group_and_null_none() {
        assert_eq!(Chasing::default(), Chasing::Every);
        assert_eq!(Chasing::of(None), Chasing::Every);
        assert_eq!(Chasing::of(Some(&unreadable("\"org/app\""))), Chasing::Every);
        assert_eq!(Chasing::of(Some(&Chase::Nothing)), Chasing::Nothing);
        let set = labels(&["self-hosted", "cf-2g"]);
        assert!(Chasing::Every.allows("org/app", &set));
        assert!(!Chasing::Nothing.allows("org/app", &set));
    }

    #[test]
    fn a_named_group_matches_in_any_order_case_and_repeats_and_not_with_a_label_more_or_fewer() {
        let held = labels(&["cf-2g", "self-hosted"]);
        for (chase, repo) in [
            (named("org/app", &["self-hosted", "cf-2g"]), "org/app"),
            (named("ORG/App", &["CF-2G", "Self-Hosted", "cf-2g"]), "org/app"),
            (named("org/app", &["cf-2g", "self-hosted"]), "Org/APP"),
        ] {
            assert!(chase.allows(repo, &held), "{chase:?} {repo}");
        }
        // The held set's own labels in another order and case.
        let chase = named("org/app", &["cf-2g", "self-hosted"]);
        assert!(chase.allows("org/app", &labels(&["Self-Hosted", "CF-2G"])));
        let chase = named("org/app", &["self-hosted", "cf-2g"]);
        assert!(
            !chase.allows("org/app", &labels(&["self-hosted", "cf-2g", "cf-macos"])),
            "one more"
        );
        assert!(!chase.allows("org/app", &labels(&["cf-2g"])), "one fewer");
        assert!(!chase.allows("org/shop", &held), "another repository");
        assert!(!chase.allows("org/app-x", &held), "a longer name");
        // Folded as GitHub's names are compared everywhere here: ASCII letters only.
        let chase = named("Org/Äpp", &["cf-2g"]);
        assert!(chase.allows("Org/Äpp", &labels(&["cf-2g"])), "the same name");
        assert!(
            chase.allows("ORG/Äpp", &labels(&["cf-2g"])),
            "another case of its ASCII"
        );
    }

    #[test]
    fn size_and_job_never_change_the_group() {
        let job = cf_console_client::JobRef {
            repo: "org/elsewhere".into(),
            job_id: Some(9),
            run_id: None,
            name: None,
            request_id: None,
        };
        let bare = named("org/app", &["cf-2g"]);
        for (size, job) in [
            (Some("cf-2g"), None),
            (Some("cf-8g"), Some(job.clone())),
            (None, Some(job)),
        ] {
            let with = Chasing::of(Some(&Chase::Group(cf_console_client::ChaseGroup {
                repo: "org/app".into(),
                labels: labels(&["cf-2g"]),
                size: size.map(String::from),
                job,
            })));
            assert_eq!(with, bare);
        }
    }

    #[test]
    fn a_change_of_word_is_heard_once_and_an_unreadable_one_once_while_it_lasts() {
        let mut word = ChaseWord::default();
        let heard = |changed, unreadable| Heard { changed, unreadable };
        assert_eq!(word.answered(now(), None), heard(false, false));
        assert_eq!(word.answered(now(), Some(&Chase::Nothing)), heard(true, false));
        assert_eq!(word.answered(now(), Some(&Chase::Nothing)), heard(false, false));
        assert_eq!(
            word.answered(now(), Some(&chase_group("org/app", &["a", "b"]))),
            heard(true, false)
        );
        assert_eq!(
            word.answered(now(), Some(&chase_group("ORG/app", &["B", "a"]))),
            heard(false, false),
            "the same group"
        );
        let bad = unreadable("7");
        assert_eq!(word.answered(now(), Some(&bad)), heard(true, true));
        assert_eq!(word.answered(now(), Some(&bad)), heard(false, false), "said once");
        let other = unreadable("\"x\"");
        assert_eq!(
            word.answered(now(), Some(&other)),
            heard(false, true),
            "another value"
        );
        assert_eq!(word.answered(now(), None), heard(false, false));
        assert_eq!(
            word.answered(now(), Some(&other)),
            heard(false, true),
            "again after a readable one"
        );
    }

    #[test]
    fn the_word_stands_five_minutes_without_an_answer_and_lapses_once() {
        let mut word = ChaseWord::default();
        word.answered(at(CHASE_KEPT.as_secs()), Some(&Chase::Nothing));
        assert_eq!(
            word.in_force(now() - Duration::from_secs(1)),
            (Chasing::Nothing, false)
        );
        assert_eq!(word.in_force(now()), (Chasing::Every, true));
        assert_eq!(word.in_force(now()), (Chasing::Every, false), "said once");
        // An answer again: it stands again.
        word.answered(now(), Some(&Chase::Nothing));
        assert_eq!(word.in_force(now()), (Chasing::Nothing, false));
        // A clock set back a little keeps it; set back five minutes, it lapses.
        assert_eq!(
            word.in_force(now() - Duration::from_secs(1)),
            (Chasing::Nothing, false)
        );
        assert_eq!(word.in_force(now() - CHASE_KEPT), (Chasing::Every, true));
        // Every group never lapses: nothing to say.
        let mut every = ChaseWord::default();
        assert_eq!(every.in_force(now()), (Chasing::Every, false));
        every.answered(at(3600), None);
        assert_eq!(every.in_force(now()), (Chasing::Every, false));
    }

    mod chase_properties {
        use super::*;
        use proptest::prelude::*;

        fn label() -> impl Strategy<Value = String> {
            prop::sample::select(vec![
                "self-hosted",
                "cf-2g",
                "cf-4g",
                "CF-4G",
                "cf-macos",
                "lane-a",
                "Lane-A",
            ])
            .prop_map(String::from)
        }

        fn repo() -> impl Strategy<Value = String> {
            prop::sample::select(vec!["org/app", "Org/App", "org/shop", "ORG/SHOP"]).prop_map(String::from)
        }

        fn held_set() -> impl Strategy<Value = HeldSet> {
            (repo(), prop::collection::vec(label(), 1..4), 0u8..3).prop_map(|(repo, labels, name)| HeldSet {
                name: format!("s{name}"),
                repo,
                labels,
                jobs: 1,
                oldest: 7,
                queued: at(600),
                room: Duration::from_secs(600),
            })
        }

        /// Runner `r{k}` stands for each `k` in `standing`, and set `s{k}` last tried `tried[k]` seconds ago.
        fn own_of(tried: &[Option<u64>]) -> OwnRunners {
            let mut own = OwnRunners::default();
            for (k, ago) in tried.iter().enumerate() {
                if let Some(ago) = ago {
                    own.tried(at(*ago), &format!("s{k}"), format!("r{k}"));
                }
            }
            own
        }

        proptest! {
            #[test]
            fn every_group_is_the_old_rule(
                set in held_set(),
                tried in prop::collection::vec(prop::option::of(0u64..900), 3),
                standing in prop::collection::vec(any::<bool>(), 3),
            ) {
                let own = own_of(&tried);
                let stands = |runner: &str| standing.iter().enumerate().any(|(k, s)| *s && runner == format!("r{k}"));
                prop_assert_eq!(
                    spare_due(&Chasing::Every, &own, now(), &set, stands),
                    own.due(now(), &set.name, stands)
                );
            }

            #[test]
            fn named_for_a_group_never_another_and_for_nothing_none(
                set in held_set(),
                named_repo in repo(),
                named_labels in prop::collection::vec(label(), 0..5),
                tried in prop::collection::vec(prop::option::of(0u64..900), 3),
            ) {
                let own = own_of(&tried);
                let gone = |_: &str| false;
                prop_assert!(!spare_due(&Chasing::Nothing, &own, now(), &set, gone));
                let chasing = named(&named_repo, &named_labels.iter().map(String::as_str).collect::<Vec<_>>());
                let same = named_repo.eq_ignore_ascii_case(&set.repo)
                    && LabelSet::new(&named_labels) == LabelSet::new(&set.labels);
                let due = spare_due(&chasing, &own, now(), &set, gone);
                if same {
                    prop_assert_eq!(due, own.due(now(), &set.name, gone));
                } else {
                    prop_assert!(!due);
                }
            }
        }
    }
}
