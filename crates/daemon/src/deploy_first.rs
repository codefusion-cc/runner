//! Which deploy sets' polls go before every other's. A deploy set with a deploy queued takes the host's room from the
//! others, so that the deploy comes here next; but GitHub may hold a queued job back from a set that offers it room,
//! for hours ([`crate::held`]), and the room then stood empty for as long.
//!
//! So a deploy set that offered room first for [`HOLD_WAIT`] and was handed no job ends the precedence of all of them
//! for [`REST`]: one limit for them together, or several held ones would take turns. Meanwhile a deploy set costs the
//! others no room, as one with nothing queued. One goes first again before that:
//!
//! - at once, when GitHub hands it a job: its deploys come;
//! - when a newer job is queued for it, in the rest or before it, that has not gone first for [`HOLD_WAIT`] itself;
//!   but [`HOLD_WAIT`] after the rest began at the earliest.
//!
//! The time counts anew once none of them went first for [`HOLD_WAIT`]: a deploy offered here for a moment and taken by
//! another host costs a later one nothing. So between two turns of [`HOLD_WAIT`] at most the others have the room for
//! [`HOLD_WAIT`] at least, half the time, however often held queues change.
//!
//! The merge sets (`cf-merge-4g` and the like) go first the same way, behind the deploy sets and with them as one lane
//! ([`GoFirst`]): what the deploy sets used of the two minutes the merge sets do not have. But no merge set ends the
//! precedence of the deploys.

use std::collections::BTreeMap;

use cf_budget::{HOLD_WAIT, Kind, Millis};

use crate::traits::SetKey;

/// How long the deploy sets go before nobody once one of them was handed nothing: a deploy that GitHub would hand over
/// by then waits no longer, and a held one costs the host two minutes in twelve at most.
pub(crate) const REST: Millis = Millis::mins(10);

/// The longest one poll stands: one whose listener stopped asking offers nothing past it.
const POLL: Millis = Millis::secs(crate::machines::OFFER_STANDS.as_secs());

/// A deploy set that offers room first.
#[derive(Clone, Copy, Debug, Default)]
struct Tried {
    /// How long it did since GitHub last handed it a job, as of the last look.
    waited: Millis,
    /// Since when the poll in flight does.
    at: Option<Millis>,
}

/// The deploy sets that offer room first, and whether they may.
#[derive(Debug, Default)]
pub(crate) struct DeployFirst {
    tried: BTreeMap<SetKey, Tried>,
    /// How long any of them offered room first without a job for one, as of the last look.
    waited: Millis,
    /// Until when one of them last did.
    last: Millis,
    looked: Millis,
    /// Since when they go before nobody.
    rests: Option<Millis>,
    /// The sets GitHub handed a job, and when.
    handed: BTreeMap<SetKey, Millis>,
    /// The sets a newer job was queued for, and how long each offered room first since.
    changed: BTreeMap<SetKey, Millis>,
}

impl DeployFirst {
    /// Before a poll of any set: counts the time since the last, and ends the precedence once the deploy sets were
    /// handed nothing for too long.
    pub(crate) fn look(&mut self, now: Millis) {
        self.handed.retain(|_, at| now.since(*at) < REST);
        if self.rests.is_some_and(|since| now.since(since) >= REST) {
            self.rests = None;
        }
        let from = std::mem::replace(&mut self.looked, now);
        let mut longest = Millis(0);
        for (id, tried) in &mut self.tried {
            let Some(at) = tried.at else { continue };
            let until = now.min(at.plus(POLL));
            let passed = until.since(from.max(at));
            tried.waited = tried.waited.plus(passed);
            longest = longest.max(passed);
            self.last = self.last.max(until);
            if let Some(first) = self.changed.get_mut(id) {
                *first = first.plus(passed);
            }
        }
        self.waited = self.waited.plus(longest);
        if now.since(self.last) >= HOLD_WAIT {
            // The others had the room for as long.
            self.waited = Millis(0);
            self.tried.clear();
        }
        if self.waited < HOLD_WAIT {
            return;
        }
        // One whose jobs come keeps its place until it waited that long itself.
        let (tried, handed) = (&self.tried, &mut self.handed);
        handed.retain(|id, _| tried.get(id).is_none_or(|tried| tried.waited < HOLD_WAIT));
        self.changed.retain(|_, first| *first < HOLD_WAIT);
        self.tried.retain(|id, _| self.handed.contains_key(id));
        self.waited = Millis(0);
        self.rests = Some(now);
    }

    /// Whether this deploy set, which has a deploy queued, goes before the others now.
    pub(crate) fn may(&self, id: &SetKey, now: Millis) -> bool {
        self.rests.is_none_or(|since| {
            self.handed.contains_key(id) || (self.changed.contains_key(id) && now.since(since) >= HOLD_WAIT)
        })
    }

    /// The poll in flight of this set ended; [`DeployFirst::look`] counted it.
    pub(crate) fn poll_ended(&mut self, id: &SetKey) {
        if let Some(tried) = self.tried.get_mut(id) {
            tried.at = None;
        }
    }

    /// A poll of this set offers room before the others.
    pub(crate) fn offers(&mut self, id: &SetKey, now: Millis) {
        self.tried.entry(id.clone()).or_default().at = Some(now);
    }

    /// GitHub handed this set a job: what counts from now is how long the others wait.
    pub(crate) fn handed(&mut self, id: &SetKey, now: Millis) {
        self.look(now);
        self.tried.remove(id);
        let others = self.tried.values().map(|tried| tried.waited);
        self.waited = others.max().unwrap_or(Millis(0));
        self.handed.insert(id.clone(), now);
    }

    /// A newer job is queued for this set. Says whether that may let it go first again.
    pub(crate) fn queued_anew(&mut self, id: &SetKey) -> bool {
        self.changed.insert(id.clone(), Millis(0)).is_none() && self.rests.is_some()
    }
}

/// Which deploy and merge sets go first: [`DeployFirst`] for the deploy sets by themselves, and for both as one lane,
/// which says it for the merge sets.
#[derive(Debug, Default)]
pub(crate) struct GoFirst {
    deploys: DeployFirst,
    lane: DeployFirst,
}

impl GoFirst {
    /// The clocks a set of this kind is counted on.
    fn of(&mut self, kind: Kind) -> impl Iterator<Item = &mut DeployFirst> {
        let deploys = (kind == Kind::Deploy).then_some(&mut self.deploys);
        deploys.into_iter().chain([&mut self.lane])
    }

    /// [`DeployFirst::look`].
    pub(crate) fn look(&mut self, now: Millis) {
        self.deploys.look(now);
        self.lane.look(now);
    }

    /// [`DeployFirst::may`]; never for an ordinary set.
    pub(crate) fn may(&self, id: &SetKey, kind: Kind, now: Millis) -> bool {
        match kind {
            Kind::Deploy => self.deploys.may(id, now),
            Kind::Merge => self.lane.may(id, now),
            Kind::Ordinary => false,
        }
    }

    /// [`DeployFirst::poll_ended`].
    pub(crate) fn poll_ended(&mut self, id: &SetKey) {
        self.deploys.poll_ended(id);
        self.lane.poll_ended(id);
    }

    /// [`DeployFirst::offers`].
    pub(crate) fn offers(&mut self, id: &SetKey, kind: Kind, now: Millis) {
        self.of(kind).for_each(|first| first.offers(id, now));
    }

    /// [`DeployFirst::handed`].
    pub(crate) fn handed(&mut self, id: &SetKey, kind: Kind, now: Millis) {
        self.of(kind).for_each(|first| first.handed(id, now));
    }

    /// [`DeployFirst::queued_anew`].
    pub(crate) fn queued_anew(&mut self, id: &SetKey, kind: Kind) -> bool {
        let mut anew = false;
        for first in self.of(kind) {
            anew |= first.queued_anew(id);
        }
        anew
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn set(i: usize) -> SetKey {
        ("org/app".into(), i64::try_from(i).expect("few"))
    }

    /// Held deploy sets, whatever they ask and whenever a job is queued for one, and however often the host has no room
    /// in between, as seconds in which one of them goes first and offers room. A poll nobody asks again stands no
    /// longer than [`POLL`].
    fn first_seconds(sets: usize, steps: &[(usize, bool, bool)]) -> Vec<bool> {
        let mut deploys = DeployFirst::default();
        let mut offered = vec![None; sets];
        let mut seconds = Vec::new();
        for (at, &(i, room, anew)) in (0u64..).step_by(5).zip(steps) {
            let (id, now) = (set(i % sets), Millis::secs(at));
            if anew {
                deploys.queued_anew(&id);
            }
            deploys.look(now);
            deploys.poll_ended(&id);
            offered[i % sets] = (room && deploys.may(&id, now)).then_some(now);
            if offered[i % sets].is_some() {
                deploys.offers(&id, now);
            }
            let offers = (0..sets).any(|i| {
                offered[i].is_some_and(|since| now.since(since) < POLL) && deploys.may(&set(i), now)
            });
            seconds.extend([offers; 5]);
        }
        seconds
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(1000))]

        /// They go first for [`HOLD_WAIT`] at most between two spells of [`HOLD_WAIT`] at least in which none does. So
        /// any stretch of four times that has them first for half of it at most: a third turn begins only after two
        /// spells. The looks here fall on the seconds the clocks count, so no turn runs over.
        #[test]
        fn held_deploy_sets_together_leave_the_others_half_the_time(
            sets in 1usize..5,
            steps in prop::collection::vec(
                (0usize..5, prop::bool::weighted(0.9), prop::bool::weighted(0.3)),
                200..600,
            ),
        ) {
            let hold = usize::try_from(HOLD_WAIT.0 / 1000).expect("seconds");
            let seconds = first_seconds(sets, &steps);
            for stretch in seconds.windows(4 * hold) {
                let first = stretch.iter().filter(|first| **first).count();
                prop_assert!(first <= 2 * hold, "{first} s with {sets} sets");
            }
        }
    }

    proptest! {
        /// Whatever merge sets do, held or handed jobs, no deploy set's place changes by it.
        #[test]
        fn no_merge_set_changes_when_a_deploy_set_goes_first(
            steps in prop::collection::vec((0usize..4, 0u8..8), 100..500),
        ) {
            let (mut with, mut without) = (GoFirst::default(), GoFirst::default());
            for (at, &(i, what)) in (0u64..).step_by(5).zip(&steps) {
                let (id, now) = (set(i), Millis::secs(at));
                let kind = if i < 2 { Kind::Deploy } else { Kind::Merge };
                for (first, sees) in [(&mut with, true), (&mut without, kind == Kind::Deploy)] {
                    first.look(now);
                    if !sees {
                        continue;
                    }
                    first.poll_ended(&id);
                    match what {
                        0 => first.handed(&id, kind, now),
                        1 => {
                            first.queued_anew(&id, kind);
                        }
                        _ if first.may(&id, kind, now) => first.offers(&id, kind, now),
                        _ => {}
                    }
                }
                for deploy in [set(0), set(1)] {
                    let may = |first: &GoFirst| first.may(&deploy, Kind::Deploy, now);
                    prop_assert_eq!(may(&with), may(&without), "{} s", at);
                }
            }
        }
    }

    #[test]
    fn a_deploy_set_goes_first_for_two_minutes_and_again_after_ten() {
        let mut deploys = DeployFirst::default();
        let (a, b) = (set(0), set(1));
        let mut seen = Vec::new();
        for at in (0..=1440).step_by(10) {
            let now = Millis::secs(at);
            deploys.look(now);
            deploys.poll_ended(&a);
            assert_eq!(deploys.may(&a, now), deploys.may(&b, now), "one limit for all");
            if deploys.may(&a, now) {
                deploys.offers(&a, now);
                seen.push(at);
            }
        }
        let expected: Vec<u64> = (0..12).chain(72..84).chain([144]).map(|tens| tens * 10).collect();
        assert_eq!(seen, expected);
    }

    #[test]
    fn a_job_handed_over_or_queued_anew_lets_a_set_go_first_again() {
        let held = || {
            let mut deploys = DeployFirst::default();
            for at in [0, 60, 120] {
                deploys.look(Millis::secs(at));
                if deploys.may(&set(0), Millis::secs(at)) {
                    deploys.offers(&set(0), Millis::secs(at));
                }
            }
            assert!(!deploys.may(&set(0), Millis::secs(120)));
            deploys
        };
        let mut deploys = held();
        deploys.handed(&set(1), Millis::secs(130));
        assert!(deploys.may(&set(1), Millis::secs(130)), "at once");
        assert!(!deploys.may(&set(0), Millis::secs(130)), "that one alone");
        let mut deploys = held();
        assert!(deploys.queued_anew(&set(1)));
        assert!(!deploys.queued_anew(&set(1)), "once");
        assert!(
            !deploys.may(&set(1), Millis::secs(239)),
            "the others have their two minutes"
        );
        assert!(deploys.may(&set(1), Millis::secs(240)));
        assert!(!deploys.may(&set(0), Millis::secs(240)));
    }

    /// A set whose deploys come every minute keeps going first beside a held one, which ends its own turn all the same.
    #[test]
    fn a_set_whose_deploys_come_goes_first_beside_a_held_one() {
        let mut deploys = DeployFirst::default();
        let (comes, held) = (set(0), set(1));
        for at in (0..7200).step_by(10) {
            let now = Millis::secs(at);
            for id in [&comes, &held] {
                deploys.look(now);
                deploys.poll_ended(id);
                if deploys.may(id, now) {
                    deploys.offers(id, now);
                }
            }
            assert!(deploys.may(&comes, now), "{at} s");
            // Two minutes first, ten behind.
            assert_eq!(deploys.may(&held, now), at % 720 < 120, "{at} s");
            if at % 60 == 0 {
                deploys.handed(&comes, now);
            }
        }
    }

    /// One whose deploys came and then stop waits like any other: two minutes more, not ten times that.
    #[test]
    fn a_set_whose_deploys_stopped_coming_goes_first_for_two_minutes_more() {
        let mut deploys = DeployFirst::default();
        deploys.handed(&set(0), Millis::secs(0));
        let first: Vec<u64> = (0..600)
            .step_by(10)
            .filter(|&at| {
                let now = Millis::secs(at);
                deploys.look(now);
                deploys.poll_ended(&set(0));
                let may = deploys.may(&set(0), now);
                if may {
                    deploys.offers(&set(0), now);
                }
                may
            })
            .collect();
        assert_eq!(first, (0..12).map(|tens| tens * 10).collect::<Vec<u64>>());
    }

    /// The deploy sets' two minutes used up by this one from `at` on, in polls a minute apart.
    fn use_up(deploys: &mut DeployFirst, id: &SetKey, at: u64) {
        for at in [at, at + 60, at + 120] {
            deploys.look(Millis::secs(at));
            deploys.poll_ended(id);
            if deploys.may(id, Millis::secs(at)) {
                deploys.offers(id, Millis::secs(at));
            }
        }
        assert!(!deploys.may(id, Millis::secs(at + 120)), "{at} s");
    }

    #[test]
    fn a_newer_job_lets_a_set_go_first_for_one_turn() {
        let mut deploys = DeployFirst::default();
        use_up(&mut deploys, &set(0), 0);
        deploys.queued_anew(&set(0));
        assert!(deploys.may(&set(0), Millis::secs(240)));
        use_up(&mut deploys, &set(0), 240);
        for at in 360..960 {
            deploys.look(Millis::secs(at));
            assert!(!deploys.may(&set(0), Millis::secs(at)), "{at} s");
        }
    }

    #[test]
    fn a_job_handed_over_ten_minutes_ago_counts_no_more() {
        for (handed, may) in [(121, true), (120, false)] {
            let mut deploys = DeployFirst::default();
            deploys.handed(&set(0), Millis::secs(handed));
            use_up(&mut deploys, &set(1), 600);
            assert_eq!(
                deploys.may(&set(0), Millis::secs(720)),
                may,
                "handed at {handed} s"
            );
        }
    }

    /// Only the time a poll stands counts: not after it ended, nor for ever when its listener stopped asking.
    #[test]
    fn a_poll_that_ended_or_was_left_counts_no_longer_than_it_stood() {
        let mut deploys = DeployFirst::default();
        for round in 0..11 {
            deploys.offers(&set(0), Millis::secs(round * 100));
            deploys.look(Millis::secs(round * 100 + 10));
            deploys.poll_ended(&set(0));
            deploys.look(Millis::secs(round * 100 + 99));
        }
        assert!(deploys.may(&set(0), Millis::secs(1099)), "110 s");
        let mut deploys = DeployFirst::default();
        deploys.offers(&set(0), Millis::secs(0));
        deploys.look(Millis::secs(3600));
        assert!(deploys.may(&set(0), Millis::secs(3600)), "70 s");
    }

    /// A deploy offered here for `offered` seconds from `at` on, in polls of 5 seconds, that another host took then.
    /// Says for how many of them it went first.
    fn taken_elsewhere(deploys: &mut DeployFirst, id: &SetKey, at: u64, offered: u64) -> u64 {
        deploys.queued_anew(id);
        let mut first = 0;
        for at in (at..at + offered).step_by(5) {
            deploys.look(Millis::secs(at));
            deploys.poll_ended(id);
            if deploys.may(id, Millis::secs(at)) {
                deploys.offers(id, Millis::secs(at));
                first += 5;
            }
        }
        deploys.look(Millis::secs(at + offered));
        deploys.poll_ended(id);
        first
    }

    /// Deploys that other hosts took use up none of the time of one that comes two minutes later.
    #[test]
    fn deploys_other_hosts_took_cost_a_later_one_nothing() {
        for (apart, first) in [(1200, 120), (155, 120), (154, 15)] {
            let mut deploys = DeployFirst::default();
            for k in 0..3 {
                assert_eq!(
                    taken_elsewhere(&mut deploys, &set(0), k * apart, 35),
                    35,
                    "{apart}"
                );
            }
            assert_eq!(
                taken_elsewhere(&mut deploys, &set(0), 3 * apart, 120),
                first,
                "{apart}"
            );
        }
    }

    /// Nor does a job handed to another set meanwhile bring that time back.
    #[test]
    fn a_job_handed_to_another_set_brings_no_old_time_back() {
        let mut deploys = DeployFirst::default();
        for at in [0, 1200, 2400] {
            taken_elsewhere(&mut deploys, &set(0), at, 35);
        }
        assert_eq!(taken_on(&mut deploys, &set(0), 3600, 3620), 20);
        deploys.handed(&set(1), Millis::secs(3620));
        assert_eq!(taken_on(&mut deploys, &set(0), 3620, 3900), 100, "120 in all");
    }

    /// Deploys in quick succession use up the two minutes together; the newest, which did not have them itself, waits
    /// behind the others for two, not ten.
    #[test]
    fn a_deploy_queued_before_the_rest_began_goes_first_again_after_two_minutes() {
        let mut deploys = DeployFirst::default();
        for k in 0..3 {
            taken_elsewhere(&mut deploys, &set(0), k * 60, 35);
        }
        assert_eq!(
            taken_elsewhere(&mut deploys, &set(0), 180, 135),
            15,
            "until 195 s"
        );
        assert!(!deploys.may(&set(0), Millis::secs(314)));
        assert!(deploys.may(&set(0), Millis::secs(315)));
        // It uses up what is left of its own two minutes and the lane's, and then is a held one: ten.
        assert_eq!(taken_on(&mut deploys, &set(0), 315, 720), 120);
    }

    /// The seconds from `at` to `until` in which this set, which asks every 5, goes first.
    fn taken_on(deploys: &mut DeployFirst, id: &SetKey, at: u64, until: u64) -> u64 {
        let mut first = 0;
        for at in (at..until).step_by(5) {
            deploys.look(Millis::secs(at));
            deploys.poll_ended(id);
            if deploys.may(id, Millis::secs(at)) {
                deploys.offers(id, Millis::secs(at));
                first += 5;
            }
        }
        first
    }
}
