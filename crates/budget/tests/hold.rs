//! How long a job that waits holds the host (`Settings::hold_wait`): on every host, 2 minutes unless set. Until then
//! nothing starts past it; then other jobs start beside or ahead of it, while it keeps its place and starts the
//! moment it fits.

mod common;

use Size::{G2, G8};
use cf_budget::{
    Assigned, Budget, Free, GIB, HOLD_WAIT, Hold, Limits, Millis, Refusal, Settings, SettingsError, Size,
    SlotId, Turn,
};
use common::*;

/// A Mac at 100% (no CPU overcommit) whose 4 GB job of ours has yet to take its memory, with 12 GB available: a cf-2g
/// fits beside it, a cf-8g does not until ours ends. A cf-8g is assigned at second 61 and waits for that memory.
fn memory_waiter(settings: Settings) -> (Budget, SlotId, SlotId) {
    let mut budget = open(one_vcpu(settings));
    assert!(!budget.settings().overcommits());
    let ours = budget.adopt(Size::G4).slot;
    watch(&mut budget, 61, 61, |r| r.available_bytes = 12 * GIB);
    assert!(budget.fits(secs(61), G2).is_ok(), "a cf-2g fits beside ours");
    let (cf8g, why) = waits(budget.assign(secs(61), G8));
    assert!(matches!(why, Refusal::Memory { .. }), "{why:?}");
    (budget, ours, cf8g)
}

/// Readings at 12 GB available from second `from` to `to`, and the jobs that waited and started, by name.
fn read(budget: &mut Budget, from: u64, to: u64) -> Vec<SlotId> {
    watch(budget, from, to, |r| r.available_bytes = 12 * GIB)
        .into_iter()
        .map(|(_, grant)| grant.slot)
        .collect()
}

#[test]
fn the_default_is_two_minutes() {
    assert_eq!(HOLD_WAIT, Millis::mins(2));
    assert_eq!(dedicated().hold_wait, HOLD_WAIT);
}

#[test]
fn at_100_percent_a_job_that_lacks_memory_holds_the_host_for_1_59_and_not_at_2_00() {
    let (mut budget, _, cf8g) = memory_waiter(dedicated());
    // A cf-2g assigned behind it waits; then both go before a claim.
    let (cf2g, why) = waits(budget.assign(secs(61), G2));
    assert_eq!(why, Refusal::AssignedFirst { waiting: 1 });
    let held = Refusal::AssignedFirst { waiting: 2 };

    // 1 min 59 s: nothing starts, nothing is offered, and the status says it holds the host.
    assert_eq!(read(&mut budget, 62, 61 + 119), []);
    let at = secs(61 + 119);
    assert_eq!(budget.claim(at, G2), Err(held));
    assert_eq!(budget.fits(at, G2), Err(held));
    assert_eq!(budget.free(at), Free::default());
    assert!(!budget.fits_beside(at, &[], G2, &Default::default()));
    let status = budget.status(at);
    assert_eq!(status.closed_by, Some(held));
    assert_eq!(
        (
            status.waiting[0].slot,
            status.waiting[0].waited,
            status.waiting[0].holds
        ),
        (cf8g, Millis::secs(119), true)
    );

    // 2 min: the cf-2g behind it starts, and the cf-8g keeps its place, first in line, holding nobody.
    assert_eq!(read(&mut budget, 61 + 120, 61 + 120), [cf2g]);
    let at = secs(61 + 120);
    let status = budget.status(at);
    assert_eq!(status.closed_by, None);
    assert_eq!(status.waiting.len(), 1);
    assert_eq!(
        (
            status.waiting[0].slot,
            status.waiting[0].waited,
            status.waiting[0].holds
        ),
        (cf8g, HOLD_WAIT, false)
    );
    // Ours and the cf-2g now hold 6 GB of the 12 GB cap, which the cf-8g needs 8 of.
    assert_eq!(
        status.waiting[0].why,
        Some(Refusal::Full {
            cap_bytes: 12 * GIB,
            committed_bytes: 6 * GIB
        })
    );
    // A claim meets only what the host has left: another cf-2g fits beside the two.
    assert!(budget.free(at).of(G2) >= 1);
    assert!(budget.claim(at, G2).is_ok());
}

#[test]
fn past_the_hold_the_job_still_starts_first_the_moment_room_for_it_appears() {
    let (mut budget, ours, cf8g) = memory_waiter(dedicated());
    assert_eq!(read(&mut budget, 62, 61 + 150), []);
    let claimed = budget.claim(secs(61 + 150), G2).expect("past the hold");
    budget.release(claimed.slot).unwrap();
    let at = 61 + 151;
    let Assigned::Start(cf2g) = budget.assign(secs(at), G2) else {
        panic!("a cf-2g past the hold should start");
    };
    budget.release(cf2g.slot).unwrap();
    // Ours ends: the cf-8g fits, and holds everyone up again until the next reading starts it.
    budget.release(ours).unwrap();
    let held = Refusal::AssignedFirst { waiting: 1 };
    assert_eq!(budget.claim(secs(at), G2), Err(held));
    assert_eq!(budget.free(secs(at)), Free::default());
    assert!(budget.status(secs(at)).waiting[0].holds);
    let (behind, why) = waits(budget.assign(secs(at), G2));
    assert_eq!(why, held);
    let started = watch(&mut budget, at + 1, at + 1, |r| r.available_bytes = 12 * GIB);
    assert_eq!(
        started.iter().map(|(_, grant)| grant.slot).collect::<Vec<_>>()[0],
        cf8g,
        "the cf-8g first"
    );
    let _ = budget.withdraw(behind);
}

#[test]
fn with_a_hold_of_zero_a_job_that_does_not_fit_holds_nobody_up() {
    let settings = dedicated()
        .limited(&Limits {
            hold_wait: Some(Millis::ZERO),
            ..Limits::default()
        })
        .unwrap();
    let (mut budget, _, cf8g) = memory_waiter(settings);
    assert!(budget.claim(secs(61), G2).is_ok());
    let status = budget.status(secs(61));
    assert_eq!(status.closed_by, None);
    assert_eq!((status.waiting[0].slot, status.waiting[0].holds), (cf8g, false));
}

#[test]
fn a_job_nobody_withdraws_holds_the_host_no_longer_than_the_hold_however_long_it_stays() {
    // Its job was taken back or never came, and nothing told the budget: it stays in line for hours.
    let (mut budget, _, cf8g) = memory_waiter(dedicated());
    assert_eq!(read(&mut budget, 62, 61 + 4 * 3600), []);
    let at = secs(61 + 4 * 3600);
    assert!(budget.claim(at, G2).is_ok());
    let status = budget.status(at);
    assert_eq!((status.waiting[0].slot, status.waiting[0].holds), (cf8g, false));
}

#[test]
fn a_longer_hold_is_kept_to_its_own_time() {
    let settings = dedicated()
        .limited(&Limits {
            hold_wait: Some(Millis::secs(300)),
            ..Limits::default()
        })
        .unwrap();
    let (mut budget, _, _) = memory_waiter(settings);
    assert_eq!(read(&mut budget, 62, 61 + 299), []);
    assert_eq!(
        budget.claim(secs(61 + 299), G2),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    read(&mut budget, 61 + 300, 61 + 300);
    assert!(budget.claim(secs(61 + 300), G2).is_ok());
}

#[test]
fn the_hold_is_five_minutes_at_most_githubs_take_back() {
    let with = |seconds| {
        dedicated().limited(&Limits {
            hold_wait: Some(Millis::secs(seconds)),
            ..Limits::default()
        })
    };
    assert_eq!(Settings::HOLD_WAIT_MOST, Millis::mins(5));
    for seconds in [0, 1, 120, 299, 300] {
        assert_eq!(with(seconds).map(|s| s.hold_wait), Ok(Millis::secs(seconds)));
    }
    let refused = with(301).expect_err("301 s");
    assert_eq!(
        refused,
        SettingsError::HoldWait {
            seconds: 301,
            most: 300
        }
    );
    assert_eq!(
        refused.to_string(),
        "a waiting job holding the host for 301 s, past the 300 s after which GitHub takes it back"
    );
    // Settings set some other way are checked too.
    let mut settings = dedicated();
    settings.hold_wait = Millis(300_001);
    assert!(Budget::new(settings).is_err());
}

#[test]
fn a_hold_past_the_most_by_less_than_a_second_says_a_second_past_it() {
    let mut settings = dedicated();
    settings.hold_wait = Millis(300_001);
    assert_eq!(
        settings.check(),
        Err(SettingsError::HoldWait {
            seconds: 301,
            most: 300
        })
    );
}

#[test]
fn a_job_put_first_that_lacks_memory_holds_a_host_at_100_percent_until_it_fits() {
    let mut budget = open(one_vcpu(dedicated()));
    let ours = budget.adopt(Size::G4).slot;
    watch(&mut budget, 61, 61, |r| r.available_bytes = 12 * GIB);
    let first = Turn {
        repo: "acme/hosts".into(),
        first: true,
        ..Turn::default()
    };
    let (cf8g, why) = waits(budget.assign_in_turn(secs(61), G8, first));
    assert!(matches!(why, Refusal::Memory { .. }), "{why:?}");
    // Well past the hold, nothing starts past it: a deploy waits for no other job.
    assert_eq!(read(&mut budget, 62, 61 + 600), []);
    let at = secs(61 + 600);
    assert_eq!(budget.claim(at, G2), Err(Refusal::AssignedFirst { waiting: 1 }));
    assert!(budget.status(at).waiting[0].holds);
    budget.release(ours).unwrap();
    let started = read(&mut budget, 61 + 601, 61 + 601);
    assert_eq!(started, [cf8g]);
}

#[test]
fn a_paused_host_is_held_by_nobody_and_each_job_in_line_says_it_is_paused() {
    let (mut budget, _, cf8g) = memory_waiter(dedicated());
    let (cf2g, _) = waits(budget.assign(secs(61), G2));
    budget.hold(Hold::Paused, true);
    let status = budget.status(secs(62));
    let line: Vec<_> = status.waiting.iter().map(|w| (w.slot, w.why, w.holds)).collect();
    let paused = Some(Refusal::Held(Hold::Paused));
    assert_eq!(line, [(cf8g, paused, false), (cf2g, paused, false)]);
    budget.hold(Hold::Paused, false);
    assert!(budget.status(secs(62)).waiting[0].holds, "held again once open");
}
