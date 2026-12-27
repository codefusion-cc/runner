//! Room made for a larger size, on the Mac host of 2026-10-13: a cf-6g job waited for hours while cf-4g and cf-2g jobs
//! took every slot that freed, and GitHub took it back every five minutes. Every number here is the Mac host's: with
//! one cf-4g machine holding 4109 MiB, its other programs left 5 GiB available, 9229 MiB without the machine. That
//! carries a cf-2g machine beside the cf-4g one, a cf-6g one only on its own (and never beside it: 7 vCPUs of 6), and
//! never a cf-8g one.
//!
//! Room is made for as long as a job that waits holds the host ([`cf_budget::Settings::hold_wait`]): 2 minutes unless
//! set, 5 at most.

mod support;

use cf_budget::{GIB, HOLD_WAIT, Millis, Size, Turn};
use cf_daemon::Reach;
use cf_daemon::names::job_name;
use cf_daemon::testing::pass;
use cf_daemon::{Claim, EventKind, PASSED_LIMIT, Slots, Ticket};
use cf_vmhost::End;
use proptest::prelude::*;
use support::Log;
use support::world::{
    Load, MAC16_HELD, MAC16_PEAK, Steady, World, mac16, mac16_with_one, passed_bound as bound,
};

const HELD: u64 = MAC16_HELD;
const AVAILABLE: u64 = 5 * GIB;

/// The Mac host's settings with a job that waits holding it for `seconds`.
fn holding(seconds: u64) -> cf_budget::Settings {
    cf_budget::Settings {
        hold_wait: Millis::secs(seconds),
        ..mac16()
    }
}

/// The Mac host with a cf-4g machine running.
async fn mac16_with_a_cf4g() -> (World, String) {
    let (w, runner) = mac16_with_one(MAC16_PEAK, Some(HELD)).await;
    w.m.with_host(|host| host.set(|r| r.available_bytes = AVAILABLE));
    pass(&w.m, 1);
    (w, runner)
}

/// The cf-4g machine's job ends, and the Mac gets its memory back.
fn ends(w: &World, runner: &str) {
    w.parts.vms.end(job_name(runner), End::Ok);
    w.github(EventKind::Completed, runner, "succeeded");
    w.m.with_host(|host| host.set(|r| r.available_bytes = AVAILABLE + HELD));
    pass(&w.m, 2);
}

fn waits(claim: Claim) -> (Ticket, String) {
    match claim {
        Claim::Waits { ticket, why } => (ticket, why),
        other => panic!("expected a job that waits, got {other:?}"),
    }
}

/// A scale set of this size polls once a second for this many seconds: what it offered GitHub at each.
fn polls(w: &World, size: Size, seconds: u64) -> Vec<usize> {
    (0..seconds)
        .map(|_| {
            pass(&w.m, 1);
            w.m.open_slots(size, Reach::Alone)
        })
        .collect()
}

#[tokio::test]
async fn a_cf6g_that_waits_holds_back_the_cf2g_jobs_that_keep_coming_for_two_minutes() {
    let log = Log::start();
    let (w, cf4g) = mac16_with_a_cf4g().await;
    assert_eq!(
        w.m.open_slots(Size::G2, Reach::Alone),
        1,
        "a cf-2g machine fits beside the cf-4g one"
    );

    let (cf6g, why) = waits(w.m.claim(Size::G6, None));
    assert_eq!(why, "cpus");
    pass(&w.m, 1);
    assert_eq!(
        log.lines("smaller ones keep taking"),
        [
            "a job of this size waits for room the smaller ones keep taking: none of them starts until it does size=\"cf-6g\" limit_s=120"
        ]
    );
    // For the next two minutes cf-2g jobs keep coming: none gets the second slot, and no poll offers it.
    assert_eq!(w.m.reserve(Size::G2).map_err(|e| e.0), Err("making-room".into()));
    let (cf2g, why) = waits(w.m.claim(Size::G2, None));
    assert_eq!(why, "making-room");
    assert!(polls(&w, Size::G2, 118).iter().all(|offered| *offered == 0));
    assert!(!w.m.ready(cf2g), "1 min 59 s");
    assert!(!w.m.ready(cf6g));

    // Two minutes: the cf-2g job that waited takes the second slot, and the cf-6g one keeps its place, first in line.
    pass(&w.m, 1);
    assert!(w.m.ready(cf2g), "2 min");
    assert!(!w.m.ready(cf6g));
    let line = w.m.snapshot().line;
    assert_eq!(
        line.iter().map(|job| (job.size, job.holds)).collect::<Vec<_>>(),
        [(Size::G6, false)]
    );

    // The cf-4g job ends: the cf-6g one does not fit beside the cf-2g one, and waits on. It starts here only once the
    // Mac is empty enough, unless GitHub takes it back first and hands it to a host with room.
    ends(&w, &cf4g);
    assert!(!w.m.ready(cf6g));
    assert!(log.lines("the room is made").is_empty());
}

#[tokio::test]
async fn without_a_larger_job_waiting_the_cf2g_jobs_take_the_second_slot() {
    let (w, _) = mac16_with_a_cf4g().await;
    assert!(matches!(w.m.claim(Size::G2, None), Claim::Start(_)));
}

#[tokio::test]
async fn a_size_whose_polls_found_no_room_for_ten_minutes_is_offered_a_place_in_line_and_a_size_the_mac_never_runs_is_not()
 {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    // The first poll that found no room was at second 1: the one ten minutes later offers a place.
    let offered = polls(&w, Size::G6, 601);
    assert!(offered[..600].iter().all(|offered| *offered == 0), "{offered:?}");
    assert_eq!(offered[600], 1, "ten minutes without room");
    assert!(
        w.m.offers_place(Size::G6, Reach::Alone),
        "what it offers is a place in line, no room"
    );
    assert_eq!(
        log.lines("a place in line"),
        [
            "no machine of this size fits now, but a job of it gets a place in line: the smaller ones wait for it size=\"cf-6g\""
        ]
    );
    // It is offered on, and the log said it once; the cf-2g jobs still start while no cf-6g one is assigned.
    assert!(polls(&w, Size::G6, 120).iter().all(|offered| *offered == 1));
    assert_eq!(log.lines("a place in line").len(), 1);
    assert_eq!(w.m.open_slots(Size::G2, Reach::Alone), 1);
    assert!(
        !w.m.offers_place(Size::G2, Reach::Alone),
        "a cf-2g machine fits: that is room"
    );

    // A cf-8g machine needs 10432 MiB without the Mac's own machines; it has 9229.
    assert!(polls(&w, Size::G8, 900).iter().all(|offered| *offered == 0));

    // A paused Mac offers no place.
    w.m.pause(true);
    assert_eq!(polls(&w, Size::G6, 5), [0; 5]);
    w.m.pause(false);
}

#[tokio::test]
async fn a_place_in_line_rings_the_bells_once_and_not_at_every_look() {
    let (w, _) = mac16_with_a_cf4g().await;
    polls(&w, Size::G6, 599);
    let before = w.nudges();
    pass(&w.m, 10);
    assert_eq!(w.nudges(), before + 1, "the polls that offer none are told once");
    assert_eq!(w.m.open_slots(Size::G6, Reach::Alone), 1);
    polls(&w, Size::G6, 120);
    assert_eq!(w.nudges(), before + 1);
}

#[tokio::test]
async fn a_job_github_takes_back_keeps_its_place_and_the_room_is_given_up_when_it_does_not_come_again() {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    // Five minutes of hold, the most: room made lasts long enough for the job to leave and come back.
    w.m.set_settings(holding(300)).expect("settings");
    let (first, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    assert_eq!(
        w.m.open_slots(Size::G6, Reach::Alone),
        0,
        "its job waits in line: no second is asked for"
    );

    // A minute on, the job goes (cancelled, or taken back): the scale set offers its place, and the cf-2g jobs wait on.
    pass(&w.m, 60);
    w.m.withdraw(first);
    pass(&w.m, 1);
    assert_eq!(w.m.open_slots(Size::G6, Reach::Alone), 1);
    let (cf2g, why) = waits(w.m.claim(Size::G2, None));
    assert_eq!(why, "making-room");
    // GitHub hands it here again within the minute.
    pass(&w.m, 50);
    let (again, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    assert_eq!(w.m.open_slots(Size::G6, Reach::Alone), 0);

    // Gone once more, and this time it does not come again: after two minutes the others start.
    pass(&w.m, 10);
    w.m.withdraw(again);
    assert!(polls(&w, Size::G6, 119).iter().all(|offered| *offered == 1));
    assert_eq!(log.lines("did not hand it here again"), Vec::<String>::new());
    pass(&w.m, 1);
    assert_eq!(
        log.lines("did not hand it here again"),
        [
            "no more room is made for this size: the others start again size=\"cf-6g\" why=\"GitHub took the job back and did not hand it here again\""
        ]
    );
    assert!(w.m.ready(cf2g), "the cf-2g job that waited starts");
}

#[tokio::test]
async fn on_a_mac_room_is_made_for_two_minutes_then_again_once_the_size_was_passed_for_ten() {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    let (cf6g, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    pass(&w.m, 118);
    assert_eq!(
        w.m.snapshot().room(Size::G2).why,
        Some("making-room"),
        "1 min 59 s"
    );
    pass(&w.m, 1);
    assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"), "2 min");
    assert_eq!(
        log.lines("no more room is made"),
        [
            "no more room is made for this size: the others start again size=\"cf-6g\" why=\"room was made for as long as a waiting job holds the host: others may have room\""
        ]
    );
    // It keeps its place, and a cf-2g job starts beside the cf-4g one.
    assert!(matches!(w.m.claim(Size::G2, None), Claim::Start(_)));
    assert_eq!(w.m.snapshot().line.len(), 1);
    // Room is made again once its size has been passed for ten minutes, and lasts past the hold.
    pass(&w.m, 599);
    assert_ne!(
        w.m.snapshot().room(Size::G2).why,
        Some("making-room"),
        "passed 9 min 59 s"
    );
    pass(&w.m, 1);
    assert_eq!(
        w.m.snapshot().room(Size::G2).why,
        Some("making-room"),
        "passed 10 min"
    );
    pass(&w.m, 300);
    assert_eq!(
        w.m.snapshot().room(Size::G2).why,
        Some("making-room"),
        "5 min later"
    );
    w.m.withdraw(cf6g);
}

#[tokio::test]
async fn room_kept_for_a_job_github_took_back_ends_with_the_hold_too() {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    let (cf6g, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    // A minute on its job is taken back: nothing waits, and room is still made while GitHub may hand it here again.
    pass(&w.m, 60);
    w.m.withdraw(cf6g);
    pass(&w.m, 58);
    assert_eq!(
        w.m.snapshot().room(Size::G2).why,
        Some("making-room"),
        "1 min 59 s"
    );
    pass(&w.m, 1);
    assert_eq!(
        log.lines("no more room is made"),
        [
            "no more room is made for this size: the others start again size=\"cf-6g\" why=\"room was made for as long as a waiting job holds the host: others may have room\""
        ]
    );
    assert!(matches!(w.m.claim(Size::G2, None), Claim::Start(_)));
}

#[tokio::test]
async fn with_no_hold_no_room_is_made_and_nothing_waits_behind_a_job_that_does_not_fit() {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    w.m.set_settings(holding(0)).expect("settings");
    let (cf6g, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    assert!(log.lines("smaller ones keep taking").is_empty());
    assert!(matches!(w.m.claim(Size::G2, None), Claim::Start(_)));
    w.m.withdraw(cf6g);
}

#[tokio::test]
async fn an_empty_mac_whose_other_programs_hold_the_room_stops_making_it() {
    let log = Log::start();
    let (w, cf4g) = mac16_with_a_cf4g().await;
    // Five minutes of hold, so that the empty Mac's own two minutes end the room first.
    w.m.set_settings(holding(300)).expect("settings");
    let (cf6g, _) = waits(w.m.claim(Size::G6, None));
    // The cf-4g job ends, but what else runs on the Mac takes the memory it gave back.
    w.parts.vms.end(job_name(&cf4g), End::Ok);
    w.github(EventKind::Completed, &cf4g, "succeeded");
    pass(&w.m, 2);
    assert!(!w.m.ready(cf6g));
    pass(&w.m, 118);
    assert_eq!(log.lines("holds the memory"), Vec::<String>::new());
    pass(&w.m, 2);
    assert_eq!(log.lines("holds the memory").len(), 1);
    // Once GitHub takes the job back, its scale set offers no place, and the cf-2g jobs start.
    w.m.withdraw(cf6g);
    pass(&w.m, 1);
    assert_eq!(w.m.open_slots(Size::G6, Reach::Alone), 0);
    assert!(matches!(w.m.claim(Size::G2, None), Claim::Start(_)));
}

#[tokio::test]
async fn no_room_is_made_for_a_size_the_mac_already_runs_or_while_it_takes_no_jobs() {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    // A second cf-4g job waits for the memory the first holds: the room comes back when the first ends.
    let (second, why) = waits(w.m.claim(Size::G4, None));
    assert_eq!(why, "memory");
    pass(&w.m, 1);
    assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    w.m.withdraw(second);

    // A paused Mac makes no room: what keeps the job out is the pause.
    w.m.pause(true);
    let (cf6g, why) = waits(w.m.claim(Size::G6, None));
    assert_eq!(why, "paused");
    pass(&w.m, 5);
    w.m.withdraw(cf6g);
    w.m.pause(false);
    pass(&w.m, 1);
    assert_eq!(log.lines("smaller ones keep taking"), Vec::<String>::new());
    assert!(matches!(w.m.claim(Size::G2, None), Claim::Start(_)));
}

#[tokio::test]
async fn a_job_handed_here_again_once_the_room_is_there_ends_the_making_at_once() {
    for promised in [false, true] {
        let (w, cf4g) = mac16_with_a_cf4g().await;
        let (cf6g, _) = waits(w.m.claim(Size::G6, None));
        pass(&w.m, 300);
        w.m.withdraw(cf6g);
        ends(&w, &cf4g);
        // GitHub hands the job here again, or the scale set promises it the slot first: either way it starts, and
        // the next cf-2g job is not held back.
        if promised {
            assert!(w.m.reserve(Size::G6).is_ok());
        } else {
            assert!(matches!(w.m.claim(Size::G6, None), Claim::Start(_)));
        }
        assert_ne!(
            w.m.snapshot().room(Size::G2).why,
            Some("making-room"),
            "promised: {promised}"
        );
    }
}

#[tokio::test]
async fn a_job_behind_one_a_hold_keeps_out_has_no_room_made_for_it() {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    w.m.pause(true);
    let (_, why) = waits(w.m.claim(Size::G2, None));
    assert_eq!(why, "paused");
    // The cf-6g job waits behind the cf-2g one, which waits for the pause, not for room.
    let (_, why) = waits(w.m.claim(Size::G6, None));
    assert_eq!(why, "assigned-first");
    pass(&w.m, 2);
    assert_eq!(log.lines("smaller ones keep taking"), Vec::<String>::new());
}

#[tokio::test]
async fn room_made_for_a_size_the_settings_then_rule_out_is_given_up_at_once() {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    let _ = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    let mut settings = mac16();
    settings.away.cap_bytes = 5 * GIB;
    settings.in_use.cap_bytes = settings.in_use.cap_bytes.min(5 * GIB);
    w.m.set_settings(settings).expect("settings");
    pass(&w.m, 1);
    assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    assert_eq!(
        w.m.open_slots(Size::G6, Reach::Alone),
        0,
        "no place for a size the Mac never runs"
    );
    assert_eq!(
        log.lines("no more room is made"),
        [
            "no more room is made for this size: the others start again size=\"cf-6g\" why=\"the settings no longer run this size\""
        ]
    );
}

#[tokio::test]
async fn the_size_room_is_made_for_is_promised_the_room_before_the_jobs_held_back_for_it() {
    let (w, cf4g) = mac16_with_a_cf4g().await;
    let (cf6g, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    let (cf2g, why) = waits(w.m.claim(Size::G2, None));
    assert_eq!(why, "making-room");
    pass(&w.m, 60);
    w.m.withdraw(cf6g);
    ends(&w, &cf4g);
    // GitHub offers the cf-6g job again: its scale set takes it, ahead of the cf-2g job that waits for it.
    assert_eq!(w.m.open_slots(Size::G6, Reach::Alone), 1);
    assert!(w.m.reserve(Size::G6).is_ok());
    assert!(!w.m.ready(cf2g));
    assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
}

/// A Google Compute Engine host of the CI pool: 15.6 GB and 8 CPUs, given to CI, one of many.
fn gcp() -> World {
    World::on(gcp_settings())
}

/// How long each cf-4g job of the steady load runs.
const JOB_S: u64 = 10 * 60;

/// Where one of the larger jobs is.
#[derive(Clone, Copy, Debug)]
enum Place {
    /// GitHub has it back.
    Away,
    /// In line here.
    Waits(Ticket),
    /// Its slot is ready: it starts at once.
    Ready(Ticket),
    /// Its machine started.
    Started,
}

impl Place {
    /// The job GitHub hands here again.
    fn handed(claim: Claim) -> Place {
        match claim {
            Claim::Waits { ticket, .. } => Place::Waits(ticket),
            Claim::Start(ticket) => Place::Ready(ticket),
            other => panic!("{other:?}"),
        }
    }
}

/// The host under `load`. Once it is steady, at second `load.job_s`, a job of each of `larger` is assigned in its
/// turn, in that order, and each runs as long as a job of the load once started. Every second one of them waits,
/// `each` may act on the world and on their places. Says after how many seconds each got its machine, or none
/// within `within` seconds.
async fn under_load(
    w: &mut World,
    load: &Load,
    larger: &[(Size, Turn)],
    within: u64,
    mut each: impl FnMut(&mut World, u64, &mut [Place]),
) -> Vec<Option<u64>> {
    let mut steady = Steady::start(w, load, false).await;
    let mut places: Vec<Place> = larger
        .iter()
        .map(
            |(size, turn)| match w.m.claim_in_turn(*size, None, turn.clone()) {
                Claim::Waits { ticket, .. } => Place::Waits(ticket),
                other => panic!("a full host started the {} job: {other:?}", size.label()),
            },
        )
        .collect();
    let mut started = vec![None; larger.len()];
    for second in 0..within {
        steady.pass(w, 1);
        for ((place, started), (size, _)) in places.iter_mut().zip(&mut started).zip(larger) {
            if let Place::Waits(ticket) = *place
                && w.m.ready(ticket)
            {
                *place = Place::Ready(ticket);
            }
            if let Place::Ready(ticket) = *place {
                steady.begin(w, ticket, *size).await;
                (*place, *started) = (Place::Started, Some(second));
            }
        }
        if started.iter().all(Option::is_some) {
            break;
        }
        each(w, second, &mut places);
        steady.settle(w).await;
    }
    started
}

// added: one host of a pool that the console does not name never offers a place in line: it would win the job from
// a host with room, hold back its other sizes for it, and lose it when GitHub takes it back.
#[tokio::test]
async fn a_pool_host_the_console_does_not_name_offers_no_place_and_holds_nothing_back() {
    let log = Log::start();
    let mut w = gcp();
    for _ in 0..3 {
        w.running_sized(Size::G4).await;
    }
    assert!(
        polls(&w, Size::G6, 15 * 60).iter().all(|offered| *offered == 0),
        "a full pool host offered a cf-6g place"
    );
    assert!(!w.m.offers_place(Size::G6, Reach::Alone));
    assert!(log.lines("a place in line").is_empty());
    assert_ne!(
        w.m.snapshot().room(Size::G2).why,
        Some("making-room"),
        "the other sizes were held back"
    );
    assert!(log.lines("smaller ones keep taking").is_empty(), "room was made");
}

// added: the host the console names makes room under a steady cf-4g load, its place in line offered at once, since
// the console waited for it. Room lasts as long as a job holds the host, 2 minutes, in which no cf-4g pair ends; once
// the cf-6g size has been passed for `PASSED_LIMIT` room is made again until it starts: within that and one job's
// length of its assignment.
#[tokio::test]
async fn the_pool_host_the_console_names_starts_the_cf6g_job_within_ten_minutes_and_one_jobs_length() {
    let mut w = gcp();
    for _ in 0..3 {
        w.running_sized(Size::G4).await;
    }
    assert_eq!(w.m.open_slots(Size::G6, Reach::Alone), 0);
    w.m.make_room_for(Some(Size::G6));
    assert_eq!(
        w.m.open_slots(Size::G6, Reach::Alone),
        1,
        "named, it offers a place at once"
    );
    assert!(w.m.offers_place(Size::G6, Reach::Alone));
    w.m.make_room_for(None);
    assert_eq!(
        w.m.open_slots(Size::G6, Reach::Alone),
        0,
        "no longer named, no place"
    );

    let mut w = gcp();
    w.m.make_room_for(Some(Size::G6));
    // A new cf-4g job is assigned whenever one ends, the first three a third of a job apart; then a cf-6g.
    let load = Load::thirds(Size::G4, JOB_S);
    let cf6g = under_load(
        &mut w,
        &load,
        &[(Size::G6, Turn::default())],
        3 * JOB_S,
        |_, _, _| {},
    )
    .await[0];
    let after = cf6g.expect("the cf-6g job never started");
    assert!(after <= bound(JOB_S), "the cf-6g job waited {after} s");
}

/// The Mac host under three cf-2g jobs of [`JOB_S`] that end a third of a job apart, each followed at once by the next:
/// a cf-6g job needs 4 of its 6 vCPUs, so two must end with none started in their place.
#[tokio::test]
async fn on_a_mac_a_cf6g_job_passed_by_cf2g_jobs_that_keep_coming_starts_within_ten_minutes_and_one_jobs_length()
 {
    let log = Log::start();
    let mut w = World::on(mac16());
    let load = Load::thirds(Size::G2, JOB_S);
    let cf6g = under_load(
        &mut w,
        &load,
        &[(Size::G6, Turn::default())],
        3 * JOB_S,
        |_, _, _| {},
    )
    .await[0];
    let after = cf6g.expect("the cf-6g job never started");
    assert!(after <= bound(JOB_S), "the cf-6g job waited {after} s");
    assert!(
        after > PASSED_LIMIT.0 / 1000,
        "passed for ten minutes first, waited {after} s"
    );
    assert_eq!(log.lines("smaller ones keep taking").len(), 2, "room made twice");
}

// added: GitHub takes the job back and hands it here again before the counts drop, so a newer place is withdrawn
// and the job runs in the older one, long past its hold. Its size's ten minutes run on across both places.
#[tokio::test]
async fn a_job_handed_here_again_into_a_place_past_its_hold_still_starts_within_ten_minutes_and_one_jobs_length()
 {
    let mut w = World::on(mac16());
    let mut newer = None;
    let load = Load::thirds(Size::G2, JOB_S);
    let larger = [(Size::G6, Turn::default())];
    let cf6g = under_load(&mut w, &load, &larger, 3 * JOB_S, |w, second, _| match second {
        150 => newer = Some(waits(w.m.claim(Size::G6, None)).0),
        160 => w.m.withdraw(newer.take().expect("a newer place")),
        _ => {}
    })
    .await[0];
    let after = cf6g.expect("the cf-6g job never started");
    assert!(after <= bound(JOB_S), "the cf-6g job waited {after} s");
}

// added: the worst case: two jobs of the load start just before room is made again, so it waits for the hold, ten
// minutes, and their whole length.
#[tokio::test]
async fn a_cf6g_job_passed_by_cf2g_jobs_that_started_just_before_room_is_made_again_waits_the_whole_bound() {
    let mut w = World::on(mac16());
    let job_s = 15 * 60;
    let load = Load {
        size: Size::G2,
        job_s,
        phases: vec![400, 715, 715],
    };
    let cf6g = under_load(
        &mut w,
        &load,
        &[(Size::G6, Turn::default())],
        3 * job_s,
        |_, _, _| {},
    )
    .await[0];
    let after = cf6g.expect("the cf-6g job never started");
    assert!(
        after <= bound(job_s),
        "the cf-6g job waited {after} s, over {}",
        bound(job_s)
    );
    assert!(
        after + 30 >= bound(job_s),
        "the cf-6g job waited {after} s, well within {}",
        bound(job_s)
    );
}

// added: GitHub takes the job back after five minutes in line each time, and hands it here again after `gap`. The
// size's ten minutes run on across each take-back, and room made again waits for the job to come back.
#[tokio::test]
async fn a_cf6g_job_github_takes_back_every_five_minutes_still_starts_within_the_bound_and_the_gap() {
    for gap in [120, 240, 540] {
        let mut w = World::on(mac16());
        let load = Load::thirds(Size::G2, JOB_S);
        let (mut came, mut back) = (0, None);
        let cf6g = under_load(
            &mut w,
            &load,
            &[(Size::G6, Turn::default())],
            6 * JOB_S,
            |w, second, places| match (places[0], back) {
                (Place::Waits(ticket), _) if second - came >= 300 => {
                    w.m.withdraw(ticket);
                    places[0] = Place::Away;
                    back = Some(second + gap);
                }
                (Place::Away, Some(at)) if second >= at => {
                    places[0] = Place::handed(w.m.claim(Size::G6, None));
                    (came, back) = (second, None);
                }
                _ => {}
            },
        )
        .await[0];
        let after = cf6g.unwrap_or_else(|| panic!("with a gap of {gap} s the cf-6g job never started"));
        assert!(
            after <= bound(JOB_S) + gap,
            "with a gap of {gap} s the cf-6g job waited {after} s"
        );
    }
}

// added: a deploy or main-branch job (`Turn::urgent`) is passed as any job is: on a host that does not overcommit,
// one larger than what runs starts within the same bound, where main held the host for it until it fit.
#[tokio::test]
async fn an_urgent_cf6g_job_passed_by_cf2g_jobs_starts_within_the_bound() {
    let mut w = World::on(mac16());
    let load = Load::thirds(Size::G2, JOB_S);
    let urgent = Turn {
        urgent: true,
        repo: "acme/web".into(),
        ..Turn::default()
    };
    let cf6g = under_load(&mut w, &load, &[(Size::G6, urgent)], 3 * JOB_S, |_, _, _| {}).await[0];
    let after = cf6g.expect("the cf-6g job never started");
    assert!(
        after > HOLD_WAIT.0 / 1000 + PASSED_LIMIT.0 / 1000,
        "passed first, waited {after} s"
    );
    assert!(after <= bound(JOB_S), "the cf-6g job waited {after} s");
}

// added: two sizes passed at once have room made for them one after the other, the first in line first.
#[tokio::test]
async fn two_sizes_passed_at_once_have_room_made_one_after_the_other() {
    let mut w = World::on(mac16());
    // No cf-2g job ends within the first two minutes, so both are passed.
    let load = Load {
        size: Size::G2,
        job_s: JOB_S,
        phases: vec![130, 330, 530],
    };
    let larger = [(Size::G4, Turn::default()), (Size::G6, Turn::default())];
    let started = under_load(&mut w, &load, &larger, 4 * JOB_S, |_, _, _| {}).await;
    let (cf4g, cf6g) = (
        started[0].expect("the cf-4g job"),
        started[1].expect("the cf-6g job"),
    );
    assert!(
        cf4g > HOLD_WAIT.0 / 1000 + PASSED_LIMIT.0 / 1000,
        "the cf-4g job was passed first: {cf4g} s"
    );
    assert!(cf4g <= bound(JOB_S), "the cf-4g job waited {cf4g} s");
    assert!(cf6g > cf4g, "the cf-6g job after it: {cf6g} s");
    assert!(cf6g <= cf4g + JOB_S, "the cf-6g job waited {cf6g} s");
}

// added: room made again that does not come in half an hour is given up, and none is made for half an hour more.
#[tokio::test]
async fn room_made_again_for_half_an_hour_rests_half_an_hour_then_is_made_again() {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    let (cf6g, _) = waits(w.m.claim(Size::G6, None));
    let making = |w: &World| w.m.snapshot().room(Size::G2).why == Some("making-room");
    // Made at second 1 for the hold, and again at 12:00, once passed for ten minutes.
    pass(&w.m, 719);
    assert!(!making(&w), "11:59");
    pass(&w.m, 1);
    assert!(making(&w), "12:00");
    pass(&w.m, 1799);
    assert!(making(&w), "41:59");
    pass(&w.m, 1);
    assert!(!making(&w), "42:00");
    assert_eq!(
        log.lines("half an hour"),
        [
            "no more room is made for this size: the others start again size=\"cf-6g\" why=\"room was made for half an hour and is still not there\""
        ]
    );
    pass(&w.m, 1799);
    assert!(!making(&w), "rested 29:59");
    pass(&w.m, 1);
    assert!(making(&w), "rested 30:00");
    w.m.withdraw(cf6g);
}

// added: a restart loses the sizes passed and the room made; the job, handed here again, waits at most one more
// hold, ten minutes and a job of the load from the restart, whenever the restart comes.
#[tokio::test]
async fn a_restart_while_a_size_is_passed_costs_one_more_hold_and_ten_minutes_at_most() {
    for restart in (130..=790).step_by(60) {
        let mut w = World::on(mac16());
        let load = Load::thirds(Size::G2, JOB_S);
        let cf6g = under_load(
            &mut w,
            &load,
            &[(Size::G6, Turn::default())],
            4 * JOB_S,
            |w, second, places| {
                if second == restart {
                    w.restart();
                    places[0] = Place::handed(w.m.claim(Size::G6, None));
                }
            },
        )
        .await[0];
        let after =
            cf6g.unwrap_or_else(|| panic!("after a restart at {restart} s the cf-6g job never started"));
        assert!(
            after <= restart + bound(JOB_S),
            "after a restart at {restart} s the cf-6g job waited {after} s"
        );
    }
}

// added: once a cf-6g job that was passed has gone for good, nothing is held back, and its size counts as passed no
// more.
#[tokio::test]
async fn no_room_is_made_once_a_passed_size_has_no_job_in_line() {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    let (cf6g, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 200);
    w.m.withdraw(cf6g);
    for _ in 0..30 {
        pass(&w.m, 60);
        assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    }
    assert_eq!(
        log.lines("smaller ones keep taking").len(),
        1,
        "only while it held the host"
    );
    // A cf-6g job that comes later is new: room is made for it for the hold, as for the first.
    let (later, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    pass(&w.m, 120);
    assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"), "2 min");
    w.m.withdraw(later);
}

// added (review): a Mac decides alone with its own ten-minute rule for a set only hosts like it serve; a makeRoomFor
// the console sends it changes nothing for such a set.
#[tokio::test]
async fn a_mac_the_console_names_still_waits_ten_minutes_before_offering_a_place() {
    let (w, _cf4g) = mac16_with_a_cf4g().await;
    w.m.make_room_for(Some(Size::G6));
    assert_eq!(
        w.m.open_slots(Size::G6, Reach::Alone),
        0,
        "a Mac offered a cf-6g place at once because the console named it"
    );
}

/// [`gcp`] at 200% overcommit, its idle cores saying so, with three cf-4g machines running.
async fn gcp_overcommitting_with_three_cf4g() -> World {
    let settings = cf_budget::Settings::for_headless(
        cf_budget::HostFacts {
            total_bytes: 15_600 * cf_budget::MIB,
            cores: 8,
        },
        8,
    )
    .limited(&cf_budget::Limits {
        cpu_overcommit_percent: Some(200),
        ..cf_budget::Limits::default()
    })
    .unwrap();
    let mut w = World::on(settings);
    w.m.with_host(|host| host.set(|r| r.cpu_busy_percent = Some(0)));
    for _ in 0..3 {
        w.running_sized(Size::G4).await;
    }
    w
}

// added: a pool host that overcommits its CPUs makes room for two minutes at most, as long as its budget lets any
// job that waits hold it; then the other sizes start again and GitHub may hand the job to a host with room.
#[tokio::test]
async fn a_pool_host_that_overcommits_makes_room_for_two_minutes_at_most() {
    let log = Log::start();
    let w = gcp_overcommitting_with_three_cf4g().await;
    w.m.make_room_for(Some(Size::G6));
    let (cf6g, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    pass(&w.m, 118);
    assert_eq!(
        w.m.snapshot().room(Size::G2).why,
        Some("making-room"),
        "1 min 59 s"
    );
    pass(&w.m, 2);
    assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"), "2 min");
    assert_eq!(log.lines("as long as a waiting job holds the host").len(), 1);
    w.m.withdraw(cf6g);
}

// added: on a pool host that overcommits, no room is made for a job that already waited two minutes when the console
// names its size: it holds the host no longer, and room made for it would.
#[tokio::test]
async fn a_pool_host_that_overcommits_makes_no_room_for_a_job_past_two_minutes() {
    let w = gcp_overcommitting_with_three_cf4g().await;
    let (cf6g, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 121);
    w.m.make_room_for(Some(Size::G6));
    pass(&w.m, 1);
    assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    w.m.withdraw(cf6g);
}

// added: on a pool host that overcommits, room cut at two minutes does not rest: a second job of the size the console
// names has room made for it at once, while the first is never made room for again.
#[tokio::test]
async fn a_pool_host_that_overcommits_makes_room_for_the_next_job_at_once_after_two_minutes() {
    let w = gcp_overcommitting_with_three_cf4g().await;
    w.m.make_room_for(Some(Size::G6));
    let (first, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 121);
    assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"), "2 min");
    let (second, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    assert_eq!(
        w.m.snapshot().room(Size::G2).why,
        Some("making-room"),
        "room is made for the second at once"
    );
    pass(&w.m, 120);
    assert_ne!(
        w.m.snapshot().room(Size::G2).why,
        Some("making-room"),
        "and for two minutes too"
    );
    w.m.withdraw(second);
    w.m.withdraw(first);
}

#[tokio::test]
async fn room_made_for_a_later_job_of_the_size_is_not_ended_by_an_earlier_one_whose_hold_ran_out() {
    let log = Log::start();
    let (w, _) = mac16_with_a_cf4g().await;
    let (first, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    pass(&w.m, 125);
    assert_ne!(
        w.m.snapshot().room(Size::G2).why,
        Some("making-room"),
        "its room ended"
    );
    // A second cf-6g job comes while the first still waits: room is made for it, once, and kept.
    let (second, _) = waits(w.m.claim(Size::G6, None));
    for _ in 0..10 {
        pass(&w.m, 1);
        assert_eq!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    }
    assert_eq!(
        log.lines("smaller ones keep taking").len(),
        2,
        "once for each job"
    );
    assert_eq!(log.lines("no more room is made").len(), 1, "only the first's");
    w.m.withdraw(first);
    w.m.withdraw(second);
}

#[tokio::test]
async fn a_job_in_line_of_a_size_the_settings_no_longer_run_lacks_what_the_sizes_say() {
    let (w, _) = mac16_with_a_cf4g().await;
    let (cf6g, _) = waits(w.m.claim(Size::G6, None));
    pass(&w.m, 1);
    let small = mac16()
        .limited(&cf_budget::Limits {
            ci_bytes: Some(5 * GIB),
            ..cf_budget::Limits::default()
        })
        .expect("settings");
    assert!(small.can_run(Size::G6).is_err());
    w.m.set_settings(small).expect("settings");
    pass(&w.m, 1);
    let snapshot = w.m.snapshot();
    assert_eq!(snapshot.room(Size::G6).why, Some("never"));
    assert_eq!(
        snapshot
            .line
            .iter()
            .map(|job| (job.size, job.lacks, job.holds))
            .collect::<Vec<_>>(),
        [(Size::G6, Some("never"), false)]
    );
    w.m.withdraw(cf6g);
}

/// A cf-deploy-4g or cf-merge-4g job on a Mac that cf-2g jobs keep full holds the Mac by itself, first in line, with no room made for
/// it: the cf-2g jobs that keep coming wait, and it starts once the machine beside it ends.
#[tokio::test]
async fn a_deploy_or_a_merge_job_that_waits_holds_the_mac_first_in_line() {
    for size in [Size::Deploy4, Size::Merge4] {
        let log = Log::start();
        let settings = mac16();
        let mut w = World::on(settings.clone());
        let runner = w.running_sized(Size::G2).await;
        let held = settings.host_bytes(Size::G2);
        // Room for one more cf-2g machine beside the one still to take its memory, and not for a cf-4g one.
        let available = settings.away.floor_bytes + 2 * held + GIB / 2;
        w.m.with_host(|host| host.set(|r| r.available_bytes = available));
        pass(&w.m, 1);
        assert_eq!(w.m.open_slots(Size::G2, Reach::Alone), 1);

        let (ahead, why) = waits(w.m.claim(size, None));
        assert_eq!(why, "memory");
        pass(&w.m, 1);
        assert_eq!(
            w.m.reserve(Size::G2).map_err(|e| e.0),
            Err("assigned-first".into())
        );
        assert!(polls(&w, Size::G2, 60).iter().all(|offered| *offered == 0));
        assert!(log.lines("smaller ones keep taking").is_empty(), "room was made");

        w.parts.vms.end(job_name(&runner), End::Ok);
        w.github(EventKind::Completed, &runner, "succeeded");
        w.m.with_host(|host| host.set(|r| r.available_bytes = available + held));
        pass(&w.m, 2);
        assert!(w.m.ready(ahead), "{size:?} got the room");
    }
}

// A Mac decides alone only for the scale sets no headless host serves: a host label (`cf-macos` and the like) or
// macOS machines, `Reach::Alone`. A set any host of the pool serves, `Reach::Pool`, is offered a place in line on a
// Mac only for the size the console names, as on a headless host: in production the Mac mini kept offering a place
// for the cf-6g jobs of ordinary repositories, won them from Linux hosts with room, could not start them, and held
// every other size back for them, 45% of the time.

/// A scale set of the pool's: a headless host serves its jobs too.
fn pool_set() -> cf_daemon::SetKey {
    (support::world::REPO.to_string(), 70)
}

/// A scale set only hosts like this Mac serve.
fn alone_set() -> cf_daemon::SetKey {
    (support::world::REPO.to_string(), 71)
}

/// The turn of a job of a set of this reach.
fn turn_of(reach: Reach) -> Turn {
    Turn {
        pool: reach.pool(),
        ..Turn::default()
    }
}

/// What a poll of `set`, of `size` and `reach`, offers GitHub.
fn offer(w: &World, set: &cf_daemon::SetKey, size: Size, reach: Reach) -> usize {
    w.m.offer_room(set, size, None, reach)
}

/// Whether the host says it holds every size back for a job in line, or for room made: what the console shows as
/// "waits for room for a job GitHub already gave it" and "making room for one".
fn holds_back(w: &World) -> bool {
    let snapshot = w.m.snapshot();
    snapshot.reason == "assigned-first"
        || snapshot.room(Size::G2).why == Some("making-room")
        || snapshot.room(Size::G4).why == Some("making-room")
}

#[tokio::test]
async fn on_a_mac_a_pool_sets_cf6g_polls_offer_nothing_however_long_they_find_no_room() {
    let log = Log::start();
    let (w, _cf4g) = mac16_with_a_cf4g().await;
    let (cf2g_set, cf4g_set) = (
        (support::world::REPO.to_string(), 72),
        (support::world::REPO.to_string(), 73),
    );
    let cf4g_offer = offer(&w, &cf4g_set, Size::G4, Reach::Pool);
    let mut cf6g = Vec::new();
    for second in 0..30 * 60 {
        pass(&w.m, 1);
        cf6g.push(offer(&w, &pool_set(), Size::G6, Reach::Pool));
        assert_eq!(
            offer(&w, &cf2g_set, Size::G2, Reach::Pool),
            1,
            "second {second}: a cf-2g fits"
        );
        assert_eq!(
            offer(&w, &cf4g_set, Size::G4, Reach::Pool),
            cf4g_offer,
            "second {second}"
        );
        assert!(!w.m.offers_place(Size::G6, Reach::Pool), "second {second}");
        assert!(!holds_back(&w), "second {second}: {:?}", w.m.snapshot().reason);
    }
    assert_eq!(cf6g[599], 0, "ten minutes less a second");
    assert_eq!(cf6g[600], 0, "ten minutes");
    assert_eq!(cf6g[1799], 0, "thirty minutes");
    assert!(cf6g.iter().all(|offered| *offered == 0), "{cf6g:?}");
    assert!(log.lines("a place in line").is_empty());
    assert!(log.lines("smaller ones keep taking").is_empty());
    assert!(w.m.snapshot().line.is_empty());
}

#[tokio::test]
async fn on_a_mac_a_set_only_hosts_like_it_serve_gets_its_place_at_ten_minutes_as_before() {
    for kind in [None, Some(cf_daemon::Capped::MacOs)] {
        let (w, _cf4g) = mac16_with_a_cf4g().await;
        let offered: Vec<usize> = (0..601)
            .map(|_| {
                pass(&w.m, 1);
                w.m.offer_room(&alone_set(), Size::G6, kind, Reach::Alone)
            })
            .collect();
        assert!(
            offered[..600].iter().all(|offered| *offered == 0),
            "{kind:?}: {offered:?}"
        );
        assert_eq!(offered[600], 1, "{kind:?}: ten minutes without room");
        assert!(w.m.offers_place(Size::G6, Reach::Alone), "{kind:?}");
    }
}

#[tokio::test]
async fn on_a_mac_a_pool_set_gets_a_place_at_once_while_the_console_names_its_size() {
    let (w, _cf4g) = mac16_with_a_cf4g().await;
    assert_eq!(offer(&w, &pool_set(), Size::G6, Reach::Pool), 0);
    w.m.make_room_for(Some(Size::G6));
    assert_eq!(
        offer(&w, &pool_set(), Size::G6, Reach::Pool),
        1,
        "named: a place at once"
    );
    assert!(w.m.offers_place(Size::G6, Reach::Pool));
    assert_eq!(
        offer(&w, &pool_set(), Size::G4, Reach::Pool),
        0,
        "only the size named"
    );
    // A set only hosts like it serve keeps its own ten minutes, as on main.
    assert_eq!(offer(&w, &alone_set(), Size::G6, Reach::Alone), 0);

    // GitHub hands the job here: room is made for it, and kept while GitHub has it back, since the console names
    // the size.
    w.m.set_settings(holding(300)).expect("settings");
    let (job, _) = waits(w.m.claim_in_turn(Size::G6, None, turn_of(Reach::Pool)));
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    pass(&w.m, 30);
    w.m.withdraw(job);
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    assert_eq!(offer(&w, &pool_set(), Size::G6, Reach::Pool), 1);

    w.m.make_room_for(None);
    assert_eq!(
        offer(&w, &pool_set(), Size::G6, Reach::Pool),
        0,
        "no longer named: none"
    );
    assert!(!w.m.offers_place(Size::G6, Reach::Pool));
    assert_ne!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
}

#[tokio::test]
async fn a_mac_with_a_pool_set_and_a_set_only_it_serves_of_one_size_gives_the_place_to_the_second_only() {
    let log = Log::start();
    let (w, _cf4g) = mac16_with_a_cf4g().await;
    let mut alone = Vec::new();
    for second in 0..601 {
        pass(&w.m, 1);
        assert_eq!(
            offer(&w, &pool_set(), Size::G6, Reach::Pool),
            0,
            "second {second}"
        );
        alone.push(offer(&w, &alone_set(), Size::G6, Reach::Alone));
        assert_eq!(
            offer(&w, &pool_set(), Size::G6, Reach::Pool),
            0,
            "second {second}"
        );
    }
    assert!(alone[..600].iter().all(|offered| *offered == 0), "{alone:?}");
    assert_eq!(alone[600], 1);
    assert!(w.m.offers_place(Size::G6, Reach::Alone));
    assert!(!w.m.offers_place(Size::G6, Reach::Pool));

    // The job of the set only it serves is handed here: room is made for it, and kept while GitHub has it back.
    w.m.set_settings(holding(300)).expect("settings");
    let (job, _) = waits(w.m.claim_in_turn(Size::G6, None, turn_of(Reach::Alone)));
    pass(&w.m, 1);
    assert_eq!(log.lines("smaller ones keep taking").len(), 1);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    assert_eq!(offer(&w, &pool_set(), Size::G6, Reach::Pool), 0);
    pass(&w.m, 60);
    w.m.withdraw(job);
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    assert_eq!(
        offer(&w, &pool_set(), Size::G6, Reach::Pool),
        0,
        "the pool set's poll"
    );
    assert_eq!(offer(&w, &alone_set(), Size::G6, Reach::Alone), 1, "the place");
    assert_eq!(
        offer(&w, &pool_set(), Size::G6, Reach::Pool),
        0,
        "the pool set's poll"
    );
}

/// Two cf-6g jobs wait on the Mac host beside its cf-4g, of sets of reach `first` and `second` in that order, and GitHub
/// takes them back in that order, a second apart or (`together`) at one look. Says whether, once both are gone, the
/// host still makes room for the size, a set only it serves is offered a place, and a pool set is.
async fn two_jobs_of_one_size_taken_back(first: Reach, second: Reach, together: bool) -> (bool, bool, bool) {
    let (w, _cf4g) = mac16_with_a_cf4g().await;
    w.m.set_settings(holding(300)).expect("settings");
    let (one, _) = waits(w.m.claim_in_turn(Size::G6, None, turn_of(first)));
    let (two, _) = waits(w.m.claim_in_turn(Size::G6, None, turn_of(second)));
    pass(&w.m, 30);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("making-room"));
    w.m.withdraw(one);
    if !together {
        pass(&w.m, 1);
        assert_eq!(
            w.m.snapshot().room(Size::G2).why,
            Some("making-room"),
            "the other job of the size is still here"
        );
    }
    w.m.withdraw(two);
    pass(&w.m, 1);
    let making = w.m.snapshot().room(Size::G2).why == Some("making-room");
    (
        making,
        offer(&w, &alone_set(), Size::G6, Reach::Alone) == 1,
        offer(&w, &pool_set(), Size::G6, Reach::Pool) == 1,
    )
}

#[tokio::test]
async fn room_made_for_a_size_is_kept_while_a_job_only_hosts_like_this_serve_was_taken_back_and_never_for_pool_jobs_alone()
 {
    for together in [false, true] {
        for (first, second) in [
            (Reach::Pool, Reach::Alone),
            (Reach::Alone, Reach::Pool),
            (Reach::Alone, Reach::Alone),
        ] {
            assert_eq!(
                two_jobs_of_one_size_taken_back(first, second, together).await,
                (true, true, false),
                "{first:?} then {second:?}, together {together}: a job of a set only hosts like this serve went, as on \
                 main; the pool set's poll gets no place"
            );
        }
        assert_eq!(
            two_jobs_of_one_size_taken_back(Reach::Pool, Reach::Pool, together).await,
            (false, false, false),
            "two pool jobs, together {together}: a host of the pool may run them"
        );
    }
}

/// The Mac host with a cf-4g machine of 2 vCPUs running, its job holding 4109 MiB: a cf-6g one of 4 fits beside it by
/// the CPUs, and by the memory while the Mac's other programs leave 14 GiB.
async fn mac16_with_a_small_cf4g() -> World {
    let mut settings = holding(120);
    settings.vcpus[Size::G4.index()] = 2;
    let mut w = World::on(settings);
    let runner = w.running_sized(Size::G4).await;
    w.parts.vms.usage(job_name(&runner), MAC16_PEAK, 0);
    w.parts.vms.resident(job_name(&runner), Some(HELD));
    w.m.with_host(|host| host.set(|r| r.available_bytes = 14 * GIB));
    pass(&w.m, 1);
    w
}

/// A cf-6g job of a set of `reach` is offered room that is there, GitHub assigns it, and the person's apps take the
/// memory before it starts. A minute later GitHub takes it back. Says whether room was made for it while it was
/// here, and whether after it left the host still held the others back and the set's poll got a place.
async fn taken_back_after_the_memory_went(reach: Reach) -> (bool, bool, bool) {
    let w = mac16_with_a_small_cf4g().await;
    let set = if reach.pool() { pool_set() } else { alone_set() };
    assert_eq!(
        offer(&w, &set, Size::G6, reach),
        1,
        "a cf-6g fits now: {:?}",
        w.m.snapshot().room(Size::G6)
    );
    assert!(!w.m.offers_place(Size::G6, reach), "room, not a place");
    w.m.with_host(|host| host.set(|r| r.available_bytes = AVAILABLE));
    pass(&w.m, 1);
    let (job, why) = waits(w.m.claim_in_turn(Size::G6, None, turn_of(reach)));
    assert_eq!(why, "memory");
    pass(&w.m, 1);
    let mut made = true;
    for _ in 0..60 {
        made &= w.m.snapshot().room(Size::G2).why == Some("making-room");
        made &= w.m.snapshot().line.first().is_some_and(|job| job.holds);
        pass(&w.m, 1);
    }
    w.m.withdraw(job);
    pass(&w.m, 1);
    let held = holds_back(&w);
    let place = offer(&w, &set, Size::G6, reach) == 1;
    (made, held, place)
}

#[tokio::test]
async fn a_pool_job_assigned_on_room_that_went_holds_while_here_and_nothing_once_github_took_it_back() {
    let log = Log::start();
    assert_eq!(
        taken_back_after_the_memory_went(Reach::Pool).await,
        (true, false, false),
        "(room made while here, others held back after, a place after)"
    );
    assert_eq!(
        log.lines("a host of the pool may run it"),
        [
            "no more room is made for this size: the others start again size=\"cf-6g\" why=\"GitHub took the job back and a host of the pool may run it: none is held back to win it again\""
        ]
    );
    // A set only hosts like it serve keeps its room, and its place, for the job GitHub hands out again.
    assert_eq!(
        taken_back_after_the_memory_went(Reach::Alone).await,
        (true, true, true)
    );
}

#[tokio::test]
async fn a_pool_job_taken_back_leaves_no_room_made_and_no_place_for_the_next_ten_minutes() {
    let w = mac16_with_a_small_cf4g().await;
    assert_eq!(offer(&w, &pool_set(), Size::G6, Reach::Pool), 1);
    w.m.with_host(|host| host.set(|r| r.available_bytes = AVAILABLE));
    pass(&w.m, 1);
    let (job, _) = waits(w.m.claim_in_turn(Size::G6, None, turn_of(Reach::Pool)));
    pass(&w.m, 30);
    w.m.withdraw(job);
    for second in 0..15 * 60 {
        pass(&w.m, 1);
        assert_eq!(
            offer(&w, &pool_set(), Size::G6, Reach::Pool),
            0,
            "second {second}"
        );
        assert!(!holds_back(&w), "second {second}");
    }
}

#[tokio::test]
async fn an_empty_mac_offers_a_pool_sets_cf6g_poll_what_fits() {
    let w = World::on(mac16());
    pass(&w.m, 1);
    let alone = w.m.open_slots(Size::G6, Reach::Alone);
    assert!(alone > 0);
    assert_eq!(w.m.open_slots(Size::G6, Reach::Pool), alone);
    assert_eq!(offer(&w, &pool_set(), Size::G6, Reach::Pool), 1);
    assert!(!w.m.offers_place(Size::G6, Reach::Pool));
}

/// The Mac mini as it is now: 4 CPUs for jobs, a cf-2g or cf-4g machine of 2 vCPUs, a cf-6g one of 4.
fn mac16_of_four() -> cf_budget::Settings {
    let mut settings = mac16();
    settings.away.cpus = 4;
    settings.in_use.cpus = 4;
    settings.vcpus = [2, 2, 4, 4];
    settings
}

/// Forty minutes of the Mac mini under cf-2g jobs that leave it empty never: two of [`JOB_S`] half a job apart,
/// each followed by the next. A cf-6g job of a set of `reach` is queued at GitHub throughout: GitHub hands it here
/// whenever the set's poll offers room, and takes it back after five minutes. Says for how many seconds the host
/// held the others back for it, and whether it was ever handed here.
async fn mac16_under_cf2g_jobs_with_a_cf6g_queued(reach: Reach) -> (u64, bool) {
    let mut w = World::on(mac16_of_four());
    let load = Load {
        size: Size::G2,
        job_s: JOB_S,
        phases: vec![0, JOB_S / 2],
    };
    let mut steady = Steady::start(&mut w, &load, false).await;
    let set = if reach.pool() { pool_set() } else { alone_set() };
    let mut here: Option<(Ticket, u64)> = None;
    let (mut held, mut handed, mut started) = (0, false, false);
    for second in 0..40 * 60 {
        steady.pass(&w, 1);
        match here {
            Some((job, since)) if second - since >= 300 => {
                w.m.withdraw(job);
                here = None;
            }
            Some((job, _)) if w.m.ready(job) => {
                // The others were held back until it had room.
                steady.begin(&mut w, job, Size::G6).await;
                here = None;
                started = true;
            }
            Some(_) => {}
            None if started => {}
            None => {
                if offer(&w, &set, Size::G6, reach) == 1 {
                    handed = true;
                    let (job, _) = waits(w.m.claim_in_turn(Size::G6, None, turn_of(reach)));
                    here = Some((job, second));
                }
            }
        }
        if holds_back(&w) {
            held += 1;
        }
        steady.settle(&mut w).await;
        // The small jobs alone never leave it empty.
        assert!(
            !reach.pool() || !w.m.snapshot().machines.is_empty(),
            "second {second}: the host was empty"
        );
    }
    (held, handed)
}

#[tokio::test]
async fn the_mac_mini_under_small_jobs_never_holds_them_back_for_a_pool_cf6g_job() {
    assert_eq!(
        mac16_under_cf2g_jobs_with_a_cf6g_queued(Reach::Pool).await,
        (0, false),
        "(seconds held back, handed here)"
    );
    // The rule of before, which a set only hosts like it serve still has: the same run holds them back.
    let (held, handed) = mac16_under_cf2g_jobs_with_a_cf6g_queued(Reach::Alone).await;
    assert!(handed && held >= 60, "held back {held} s");
}

/// What happens on a host, one step of a property.
#[derive(Clone, Debug)]
enum Step {
    /// Time passes, a look each second.
    Pass(u64),
    /// GitHub assigns a job of this size.
    Assign(Size),
    /// GitHub takes back the job that waits at this place in line, counted round.
    TakeBack(usize),
    /// The job of the machine at this place, counted round, ends.
    End(usize),
    /// The console names this size, or none.
    Name(Option<Size>),
    /// The Mac's other programs take memory, or give it back.
    Memory(bool),
}

fn step() -> impl Strategy<Value = Step> {
    let size = prop::sample::select(vec![Size::G2, Size::G4, Size::G6, Size::G8]);
    prop_oneof![
        4 => (1u64..240).prop_map(Step::Pass),
        3 => size.clone().prop_map(Step::Assign),
        1 => (0usize..8).prop_map(Step::TakeBack),
        2 => (0usize..8).prop_map(Step::End),
        1 => prop::option::of(size).prop_map(Step::Name),
        1 => any::<bool>().prop_map(Step::Memory),
    ]
}

/// One host and the jobs on it, driven by [`Step`]s, its jobs and polls all of one `reach`.
struct Driven {
    w: World,
    reach: Reach,
    waiting: Vec<(Ticket, Size)>,
    running: Vec<String>,
}

/// What a host showed after a step, all that a poll, a job or the console sees.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    offers: Vec<(usize, bool)>,
    assigned: Option<String>,
    started: usize,
    reason: String,
    rooms: Vec<Option<&'static str>>,
}

impl Driven {
    fn new(settings: cf_budget::Settings, reach: Reach) -> Driven {
        let w = World::on(settings);
        pass(&w.m, 1);
        Driven {
            w,
            reach,
            waiting: Vec::new(),
            running: Vec::new(),
        }
    }

    async fn apply(&mut self, step: &Step) -> Seen {
        let mut assigned = None;
        match *step {
            Step::Pass(seconds) => pass(&self.w.m, seconds),
            Step::Assign(size) => match self.w.m.claim_in_turn(size, None, turn_of(self.reach)) {
                Claim::Start(ticket) => {
                    let runner = support::world::begin(&mut self.w, ticket, size).await;
                    self.running.push(runner);
                    assigned = Some("start".to_string());
                }
                Claim::Waits { ticket, why } => {
                    self.waiting.push((ticket, size));
                    assigned = Some(why);
                }
                Claim::Never(why) => assigned = Some(why),
            },
            Step::TakeBack(at) if !self.waiting.is_empty() => {
                let (ticket, _) = self.waiting.remove(at % self.waiting.len());
                self.w.m.withdraw(ticket);
            }
            Step::End(at) if !self.running.is_empty() => {
                let runner = self.running.remove(at % self.running.len());
                self.w.parts.vms.end(job_name(&runner), End::Ok);
                self.w.github(EventKind::Completed, &runner, "succeeded");
                pass(&self.w.m, 2);
            }
            Step::Name(size) => self.w.m.make_room_for(size),
            Step::Memory(taken) => {
                let available = if taken { AVAILABLE } else { 14 * GIB };
                self.w
                    .m
                    .with_host(|host| host.set(|r| r.available_bytes = available));
                pass(&self.w.m, 1);
            }
            Step::TakeBack(_) | Step::End(_) => {}
        }
        let mut started = 0;
        for (ticket, size) in std::mem::take(&mut self.waiting) {
            if self.w.m.ready(ticket) {
                let runner = support::world::begin(&mut self.w, ticket, size).await;
                self.running.push(runner);
                started += 1;
            } else {
                self.waiting.push((ticket, size));
            }
        }
        let offers = Size::ALL
            .into_iter()
            .map(|size| {
                let set = (support::world::REPO.to_string(), 100 + size.index() as i64);
                let offered = self.w.m.offer_room(&set, size, None, self.reach);
                self.w.m.withdraw_offer(&set);
                (offered, self.w.m.offers_place(size, self.reach))
            })
            .collect();
        let snapshot = self.w.m.snapshot();
        Seen {
            offers,
            assigned,
            started,
            reason: snapshot.reason.clone(),
            rooms: Size::ALL
                .into_iter()
                .map(|size| snapshot.room(size).why)
                .collect(),
        }
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// A headless host is one of the pool for every scale set: whether a set and its jobs are of the pool's or only
    /// such hosts serve them changes nothing it offers, starts or says, named or not. Its set of `Reach::Alone`
    /// takes main's path: there `may_make` and the place are what they were.
    #[test]
    fn a_headless_host_does_the_same_for_a_pool_set_as_for_any(steps in prop::collection::vec(step(), 1..40)) {
        runtime().block_on(async {
            let mut pool = Driven::new(gcp_settings(), Reach::Pool);
            let mut alone = Driven::new(gcp_settings(), Reach::Alone);
            // Two cf-4g machines running, so that larger jobs wait and room is made for them.
            for driven in [&mut pool, &mut alone] {
                for _ in 0..2 {
                    driven.w.running_sized(Size::G4).await;
                }
            }
            for (at, step) in steps.iter().enumerate() {
                let (seen_pool, seen_alone) = (pool.apply(step).await, alone.apply(step).await);
                prop_assert_eq!(seen_pool, seen_alone, "step {}: {:?}", at, step);
            }
            Ok(())
        })?;
    }

    /// On a Mac, whatever happens, a pool set's poll is offered a place in line only for the size the console names.
    #[test]
    fn on_a_mac_a_pool_set_gets_a_place_only_for_the_size_the_console_names(
        steps in prop::collection::vec(step(), 1..40),
    ) {
        runtime().block_on(async {
            let mut mac = Driven::new(holding(120), Reach::Pool);
            mac.w.running_sized(Size::G4).await;
            let mut named = None;
            for (at, step) in steps.iter().enumerate() {
                if let Step::Name(size) = step {
                    named = *size;
                }
                let seen = mac.apply(step).await;
                // Once GitHub took every job back, a Mac holds no size back to win one again.
                if mac.waiting.is_empty() && named.is_none() {
                    prop_assert!(
                        !seen.rooms.contains(&Some("making-room")),
                        "step {}: {:?}: {:?}", at, step, seen.rooms
                    );
                }
                for (size, (offered, place)) in Size::ALL.into_iter().zip(seen.offers) {
                    if place {
                        prop_assert_eq!(named, Some(size), "step {}: {:?}", at, step);
                        prop_assert_eq!(offered, 1);
                    }
                }
            }
            Ok(())
        })?;
    }
}

/// A Google Compute Engine host of the CI pool's settings ([`gcp`]).
fn gcp_settings() -> cf_budget::Settings {
    cf_budget::Settings::for_headless(
        cf_budget::HostFacts {
            total_bytes: 15_600 * cf_budget::MIB,
            cores: 8,
        },
        8,
    )
}

// ---- a place in line for a deploy the console names ----
//
// GitHub hands the room a machine leaves to the next job of that machine's own scale set as the job ends, against polls
// that still counted it (inferred, `docs/github-protocol.md`). On a host the queue keeps full a deploy that waits at
// GitHub never gets in, so the console names its size to one host: that host offers the deploy's scale set a place in
// line whatever sizes it runs, and the deploy, once here, goes first for the next room any machine frees.

/// A scale set of the deploys of `size`, of the pool's.
fn deploy_set(size: Size) -> cf_daemon::SetKey {
    (support::world::REPO.to_string(), 200 + size.index() as i64)
}

/// A host of these settings with a machine of each of `sizes` running.
async fn running(settings: cf_budget::Settings, sizes: &[Size]) -> World {
    let mut w = World::on(settings);
    for size in sizes {
        w.running_sized(*size).await;
    }
    pass(&w.m, 1);
    w
}

/// What the poll of the scale set of deploys of `size` offers, and whether that is a place in line.
fn deploy_offer(w: &World, size: Size) -> (usize, bool) {
    let set = deploy_set(size);
    let offered = w.m.offer_room(&set, size, None, Reach::Pool);
    w.m.withdraw_offer(&set);
    (offered, w.m.offers_place(size, Reach::Pool))
}

/// The machine of this Actions runner ends its job.
fn machine_ends(w: &World, runner: &str) {
    w.parts.vms.end(job_name(runner), End::Ok);
    w.github(EventKind::Completed, runner, "succeeded");
    pass(&w.m, 2);
}

/// GitHub assigns a job of this size, of a pool scale set: it waits.
fn assigned(w: &World, size: Size) -> Ticket {
    waits(w.m.claim_in_turn(size, None, turn_of(Reach::Pool))).0
}

#[tokio::test]
async fn a_named_deploy_size_gets_its_place_on_a_full_headless_host_whatever_sizes_it_runs() {
    let one_machine = cf_budget::Settings {
        max_machines: Some(1),
        ..gcp_settings()
    };
    for (what, settings, sizes, deploy, why) in [
        (
            "three cf-4g, as large",
            gcp_settings(),
            vec![Size::G4; 3],
            Size::Deploy4,
            "full",
        ),
        (
            "a cf-6g and a cf-4g, larger",
            gcp_settings(),
            vec![Size::G6, Size::G4],
            Size::Deploy4,
            "full",
        ),
        (
            "a cf-8g and a cf-2g, larger and smaller",
            gcp_settings(),
            vec![Size::G8, Size::G2],
            Size::Deploy4,
            "full",
        ),
        (
            "a cf-2g and two cf-4g",
            gcp_settings(),
            vec![Size::G2, Size::G4, Size::G4],
            Size::Deploy4,
            "full",
        ),
        (
            "three cf-4g, a cf-deploy",
            gcp_settings(),
            vec![Size::G4; 3],
            Size::Deploy2,
            "full",
        ),
        (
            "a cf-deploy and two cf-4g",
            gcp_settings(),
            vec![Size::Deploy2, Size::G4, Size::G4],
            Size::Deploy4,
            "full",
        ),
        (
            "one cf-2g of one machine at most, a cf-deploy",
            one_machine,
            vec![Size::G2],
            Size::Deploy2,
            "max-jobs",
        ),
    ] {
        let w = running(settings, &sizes).await;
        assert_eq!(w.m.snapshot().room(deploy).why, Some(why), "{what}");
        assert_eq!(deploy_offer(&w, deploy), (0, false), "{what}: not named");
        w.m.make_room_for(Some(deploy));
        assert_eq!(deploy_offer(&w, deploy), (1, true), "{what}: named");
        let other = if deploy == Size::Deploy4 {
            Size::Deploy2
        } else {
            Size::Deploy4
        };
        assert!(
            !deploy_offer(&w, other).1,
            "{what}: the other deploy size is not named"
        );
        // The place holds nothing back: what was open is still open, and nothing waits.
        assert!(w.m.snapshot().line.is_empty(), "{what}");
        assert_ne!(w.m.snapshot().reason, "assigned-first", "{what}");
        assert!(
            w.m.snapshot()
                .every_room()
                .all(|room| room.why != Some("making-room")),
            "{what}"
        );
    }
}

// added: the rule for other sizes is as before: a size the host already runs, or a larger one, gets no place, named
// or not; a larger one named does.
#[tokio::test]
async fn a_named_size_that_is_no_deploy_still_gets_no_place_beside_machines_as_large() {
    for (what, sizes, named, place) in [
        ("cf-4g beside cf-4g", vec![Size::G4; 3], Size::G4, false),
        ("cf-6g beside a cf-6g", vec![Size::G6, Size::G4], Size::G6, false),
        ("cf-6g beside cf-4g", vec![Size::G4; 3], Size::G6, true),
    ] {
        let w = running(gcp_settings(), &sizes).await;
        w.m.make_room_for(Some(named));
        assert_eq!(w.m.open_slots(named, Reach::Pool), usize::from(place), "{what}");
        assert_eq!(w.m.offers_place(named, Reach::Pool), place, "{what}");
    }
}

// added: a host that runs nothing of its own offers no place: a deploy that fits is offered the room itself, and one
// that the host's other programs keep out has no machine of ours to wait for.
#[tokio::test]
async fn an_empty_host_offers_a_named_deploy_its_room_and_never_a_place() {
    let w = running(gcp_settings(), &[]).await;
    w.m.make_room_for(Some(Size::Deploy4));
    let (offered, place) = deploy_offer(&w, Size::Deploy4);
    assert!(offered >= 1 && !place, "{offered} {place}");

    let w = running(gcp_settings(), &[]).await;
    w.m.with_host(|host| host.set(|r| r.available_bytes = 2 * GIB));
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().room(Size::Deploy4).why, Some("memory"));
    w.m.make_room_for(Some(Size::Deploy4));
    assert_eq!(deploy_offer(&w, Size::Deploy4), (0, false));
}

/// The common case: a headless host of the pool full of cf-4g jobs of one scale set, whose next job GitHub hands it as
/// one ends, and a cf-deploy-4g the console names this host for. Says the host and its machines' Actions runners.
async fn full_of_cf4g(settings: cf_budget::Settings) -> (World, Vec<String>) {
    let mut w = World::on(settings);
    let mut runners = Vec::new();
    for _ in 0..3 {
        runners.push(w.running_sized(Size::G4).await);
    }
    pass(&w.m, 1);
    assert!(w.m.snapshot().room(Size::Deploy4).why.is_some(), "full");
    w.m.make_room_for(Some(Size::Deploy4));
    (w, runners)
}

// added: the deploy GitHub hands the place goes first for the next room: the job GitHub hands the ended machine's set
// as it ends waits behind it. Meanwhile the deploy holds every other size back, for as long as it waits, with no room
// made for it, and its set offers no second place.
#[tokio::test]
async fn the_deploy_in_its_place_takes_the_room_the_next_machine_leaves_before_its_own_sets_next_job() {
    let log = Log::start();
    let (w, runners) = full_of_cf4g(gcp_settings()).await;
    assert_eq!(deploy_offer(&w, Size::Deploy4), (1, true));
    let deploy = assigned(&w, Size::Deploy4);
    for second in 0..15 * 60 {
        pass(&w.m, 1);
        assert_eq!(
            deploy_offer(&w, Size::Deploy4),
            (0, false),
            "second {second}: one place"
        );
    }
    assert_eq!(w.m.snapshot().reason, "assigned-first");
    assert_eq!(
        w.m.reserve(Size::G2).map(|_| ()).map_err(|e| e.0),
        Err("assigned-first".into()),
        "past its hold it still holds the host"
    );
    // A cf-4g job ends; GitHub hands its set's next one at once.
    let refill = waits(w.m.claim_in_turn(Size::G4, None, turn_of(Reach::Pool)));
    assert_eq!(refill.1, "assigned-first");
    machine_ends(&w, &runners[0]);
    assert!(w.m.ready(deploy), "the deploy got the room");
    assert!(!w.m.ready(refill.0), "its set's next job waits");
    assert!(
        log.lines("smaller ones keep taking").is_empty(),
        "no room was made"
    );
    assert!(log.lines("no more room is made").is_empty());
    w.m.withdraw(refill.0);
}

// added: the control, the incident: with no name a full host offers the deploy nothing, so GitHub keeps it, and the
// room the machine leaves goes to the job GitHub hands the machine's own set.
#[tokio::test]
async fn without_the_name_the_room_goes_to_the_ended_machines_set() {
    let mut w = World::on(gcp_settings());
    let mut runners = Vec::new();
    for _ in 0..3 {
        runners.push(w.running_sized(Size::G4).await);
    }
    pass(&w.m, 1);
    for _ in 0..15 * 60 {
        pass(&w.m, 1);
        assert_eq!(deploy_offer(&w, Size::Deploy4), (0, false));
    }
    let refill = assigned(&w, Size::G4);
    machine_ends(&w, &runners[0]);
    assert!(w.m.ready(refill));
}

// added: GitHub takes the deploy back after five minutes: nothing is held for it, its place is offered again at once,
// and GitHub's second assignment waits first in line as the first did. A place no job comes to costs nothing: a
// machine that ends leaves its room to whatever comes.
#[tokio::test]
async fn a_deploy_taken_back_leaves_its_place_offered_and_nothing_held() {
    let log = Log::start();
    let (w, runners) = full_of_cf4g(gcp_settings()).await;
    let deploy = assigned(&w, Size::Deploy4);
    pass(&w.m, 5 * 60);
    w.m.withdraw(deploy);
    pass(&w.m, 1);
    assert_eq!(
        deploy_offer(&w, Size::Deploy4),
        (1, true),
        "offered again at once"
    );
    assert!(w.m.snapshot().line.is_empty());
    assert_ne!(w.m.snapshot().reason, "assigned-first", "nothing is held");
    let again = assigned(&w, Size::Deploy4);
    pass(&w.m, 1);
    assert_eq!(deploy_offer(&w, Size::Deploy4), (0, false));
    assert_eq!(w.m.snapshot().reason, "assigned-first");
    w.m.withdraw(again);
    pass(&w.m, 1);
    // No job comes to the place: a machine that ends leaves its room to the next job of any size.
    assert_eq!(deploy_offer(&w, Size::Deploy4), (1, true));
    machine_ends(&w, &runners[0]);
    let cf4g = w.m.claim_in_turn(Size::G4, None, turn_of(Reach::Pool));
    assert!(matches!(cf4g, Claim::Start(_)), "{cf4g:?}");
    assert!(log.lines("no more room is made").is_empty());
}

// added: the console takes the name back. While only the place stands, it goes at once; once the deploy waits here,
// it stays first in line and takes the next room, since GitHub gave it this host and no other can run it now.
#[tokio::test]
async fn the_name_taken_back_ends_the_place_but_not_the_deploy_already_in_line() {
    let (w, _) = full_of_cf4g(gcp_settings()).await;
    assert_eq!(deploy_offer(&w, Size::Deploy4), (1, true));
    w.m.make_room_for(None);
    assert_eq!(deploy_offer(&w, Size::Deploy4), (0, false));

    let (w, runners) = full_of_cf4g(gcp_settings()).await;
    let deploy = assigned(&w, Size::Deploy4);
    pass(&w.m, 30);
    w.m.make_room_for(None);
    pass(&w.m, 30);
    assert_eq!(deploy_offer(&w, Size::Deploy4), (0, false));
    assert_eq!(w.m.snapshot().reason, "assigned-first");
    machine_ends(&w, &runners[1]);
    assert!(w.m.ready(deploy));
}

/// A headless host at 200% CPU overcommit with plenty of memory and few cores, as the Google hosts can be: four
/// cores, so many cf-4g machines, and its cores as busy as `busy`. Four book all the vCPUs the host allows.
async fn overcommitted_by_cpus(machines: usize, busy: u32) -> (World, Vec<String>) {
    let settings = cf_budget::Settings::for_headless(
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
    .expect("settings");
    assert!(settings.overcommits());
    let mut w = World::on(settings);
    w.m.with_host(|host| {
        host.set(|r| {
            r.available_bytes = 60 * GIB;
            r.cpu_busy_percent = Some(0);
        })
    });
    let mut runners = Vec::new();
    for _ in 0..machines {
        // Past the CPUs, a start waits for the last one to show in how busy the cores are.
        pass(&w.m, 120);
        runners.push(w.running_sized(Size::G4).await);
    }
    w.m.with_host(|host| host.set(|r| r.cpu_busy_percent = Some(busy)));
    pass(&w.m, 1);
    (w, runners)
}

// added: on a host that overcommits its CPUs and is full by memory, the place and the line work as on any host: the
// deploy waits past its hold, and takes the room the next machine leaves before its set's next job.
#[tokio::test]
async fn on_a_host_that_overcommits_and_is_full_by_memory_the_named_deploy_takes_the_next_room() {
    let settings = cf_budget::Settings::for_headless(
        cf_budget::HostFacts {
            total_bytes: 15_600 * cf_budget::MIB,
            cores: 8,
        },
        8,
    )
    .limited(&cf_budget::Limits {
        cpu_overcommit_percent: Some(200),
        ..cf_budget::Limits::default()
    })
    .unwrap();
    assert!(settings.overcommits());
    let (w, runners) = full_of_cf4g(settings).await;
    w.m.with_host(|host| host.set(|r| r.cpu_busy_percent = Some(0)));
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().room(Size::Deploy4).why, Some("full"));
    assert_eq!(deploy_offer(&w, Size::Deploy4), (1, true));
    let deploy = assigned(&w, Size::Deploy4);
    pass(&w.m, 10 * 60);
    let refill = assigned(&w, Size::G4);
    machine_ends(&w, &runners[2]);
    assert!(w.m.ready(deploy), "the deploy got the room");
    assert!(!w.m.ready(refill));
    w.m.withdraw(refill);
}

// added: on a host that overcommits its CPUs and is full by the vCPUs our machines book, its memory free and its
// cores idle, a named deploy gets its place too: before, a deploy that lacked only CPUs got none there. Once here it
// waits first in line, past its hold, and starts when a machine ends and gives its vCPUs back, before its set's next
// job.
#[tokio::test]
async fn on_a_host_that_overcommits_and_is_full_by_booked_vcpus_a_named_deploy_or_merge_size_gets_its_place()
{
    for size in [Size::Deploy4, Size::Merge4] {
        let (w, runners) = overcommitted_by_cpus(4, 0).await;
        assert_eq!(w.m.snapshot().room(size).why, Some("cpus"));
        assert_eq!(deploy_offer(&w, size), (0, false), "not named");
        w.m.make_room_for(Some(size));
        assert_eq!(deploy_offer(&w, size), (1, true), "named");
        let ahead = assigned(&w, size);
        pass(&w.m, 10 * 60);
        assert_eq!(deploy_offer(&w, size), (0, false), "one place");
        let refill = assigned(&w, Size::G4);
        pass(&w.m, 60);
        assert!(!w.m.ready(refill), "nothing passes it while the vCPUs are booked");
        machine_ends(&w, &runners[0]);
        let mut first = None;
        for second in 0..120 {
            pass(&w.m, 1);
            match (w.m.ready(ahead), w.m.ready(refill)) {
                (true, _) => {
                    first = Some(("it", second));
                    break;
                }
                (false, true) => {
                    first = Some(("its set's next job", second));
                    break;
                }
                _ => {}
            }
        }
        assert_eq!(first.map(|(who, _)| who), Some("it"), "{size:?} {first:?}");
        w.m.withdraw(refill);
    }
}

// added: the same host short only of cores to spare, its vCPUs not all booked, offers a named deploy no place: cores
// busy with what else runs need not come back as our machines end. As before this change.
#[tokio::test]
async fn on_a_host_that_overcommits_and_is_short_only_of_busy_cores_a_named_deploy_gets_no_place() {
    let (w, _) = overcommitted_by_cpus(2, 100).await;
    assert_eq!(w.m.snapshot().room(Size::Deploy4).why, Some("cpus-busy"));
    w.m.make_room_for(Some(Size::Deploy4));
    assert_eq!(deploy_offer(&w, Size::Deploy4), (0, false));
    for _ in 0..15 * 60 {
        pass(&w.m, 1);
    }
    assert_eq!(
        deploy_offer(&w, Size::Deploy4),
        (0, false),
        "past STARVED_AFTER too"
    );
    assert!(w.m.snapshot().line.is_empty());
}

// added: a Mac the console names a deploy size for, which it never does, does what a headless host does for a scale
// set of the pool: a place at once, the deploy first in line, no room made, and nothing held once GitHub took it back.
#[tokio::test]
async fn a_mac_named_a_deploy_size_does_as_a_headless_host_and_holds_nothing_once_it_is_gone() {
    let log = Log::start();
    let (w, _cf4g) = mac16_with_a_cf4g().await;
    assert_eq!(w.m.snapshot().room(Size::Deploy4).why, Some("full"));
    assert_eq!(deploy_offer(&w, Size::Deploy4), (0, false));
    w.m.make_room_for(Some(Size::Deploy4));
    assert_eq!(deploy_offer(&w, Size::Deploy4), (1, true));
    let deploy = assigned(&w, Size::Deploy4);
    pass(&w.m, 1);
    assert_eq!(
        w.m.reserve(Size::G2).map(|_| ()).map_err(|e| e.0),
        Err("assigned-first".into())
    );
    pass(&w.m, 5 * 60);
    w.m.withdraw(deploy);
    pass(&w.m, 1);
    assert!(w.m.reserve(Size::G2).is_ok(), "nothing held once it is gone");
    assert!(log.lines("smaller ones keep taking").is_empty());
}

/// A host of one kind, full for a deploy of `size`: with no deploy named, so many cf-4g machines that no more fits,
/// then machines of the deploy's size until it fits no more. Kind 0 is a headless host of the Google hosts' size, 1
/// the same at 200% CPU overcommit with its cores idle, both full by memory; 2 the 16 GB Mac, full by its vCPUs; 3 a
/// headless host at 200% with few cores, idle, and its memory free, full by booked vCPUs. Says the host and its
/// machines.
async fn full_for_a_deploy(kind: usize, size: Size) -> (World, Vec<(String, Size)>) {
    let settings = match kind {
        0 => gcp_settings(),
        1 => gcp_settings()
            .limited(&cf_budget::Limits {
                cpu_overcommit_percent: Some(200),
                ..cf_budget::Limits::default()
            })
            .expect("settings"),
        2 => holding(120),
        _ => cf_budget::Settings::for_headless(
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
        .expect("settings"),
    };
    let few_cores = kind == 3;
    let mut w = World::on(settings);
    w.m.with_host(|host| {
        host.set(|r| {
            r.cpu_busy_percent = Some(0);
            if few_cores {
                r.available_bytes = 60 * GIB;
            }
        })
    });
    let mut running = Vec::new();
    for machine in [Size::G4, size] {
        for _ in 0..8 {
            pass(&w.m, 120);
            if w.m.snapshot().room(machine).why.is_some() {
                break;
            }
            running.push((w.running_sized(machine).await, machine));
        }
    }
    pass(&w.m, 1);
    assert!(w.m.snapshot().room(size).why.is_some(), "full: {running:?}");
    (w, running)
}

#[derive(Clone, Debug)]
enum DeployStep {
    /// Time passes, a look each second.
    Pass(u64),
    /// GitHub hands the deploy set a job, if its poll offers room or a place.
    Deploy,
    /// GitHub takes the deploy that waits back.
    TakeBack,
    /// The machine at this place, counted round, ends; GitHub hands the cf-4g set its next job.
    End(usize),
    /// The console names a cf-deploy-4g, a cf-deploy, or nothing.
    Name(Option<Size>),
}

fn deploy_step() -> impl Strategy<Value = DeployStep> {
    prop_oneof![
        4 => (1u64..400).prop_map(DeployStep::Pass),
        2 => Just(DeployStep::Deploy),
        1 => Just(DeployStep::TakeBack),
        2 => (0usize..4).prop_map(DeployStep::End),
        2 => prop::option::of(prop::sample::select(vec![Size::Deploy4, Size::Deploy2])).prop_map(DeployStep::Name),
    ]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// Whatever the host, headless or a Mac, overcommitting or not, full by memory or by vCPUs, the deploy size, and the looks, ends, names and
    /// take-backs, a host that has no deploy assigned and no deploy size named offers no place for one and holds
    /// nothing back for one; it has one deploy in line at most; and a deploy in line takes the first room that frees.
    #[test]
    fn a_host_is_never_held_for_a_deploy_once_none_is_here_and_none_named(
        host in 0usize..4,
        size in prop::sample::select(Size::DEPLOY.to_vec()),
        steps in prop::collection::vec(deploy_step(), 1..40),
    ) {
        runtime().block_on(async {
            let (mut w, mut running) = full_for_a_deploy(host, size).await;
                        let mut named = None;
            let mut deploy: Option<Ticket> = None;
            for (at, step) in steps.iter().enumerate() {
                match *step {
                    DeployStep::Pass(seconds) => pass(&w.m, seconds),
                    DeployStep::Deploy => {
                        if deploy.is_none() && deploy_offer(&w, size).0 > 0 {
                            match w.m.claim_in_turn(size, None, turn_of(Reach::Pool)) {
                                Claim::Start(ticket) => {
                                    running.push((support::world::begin(&mut w, ticket, size).await, size));
                                }
                                Claim::Waits { ticket, .. } => deploy = Some(ticket),
                                Claim::Never(why) => prop_assert!(false, "step {}: never: {}", at, why),
                            }
                        }
                    }
                    DeployStep::TakeBack => {
                        if let Some(ticket) = deploy.take() {
                            w.m.withdraw(ticket);
                            pass(&w.m, 1);
                        }
                    }
                    DeployStep::End(index) if !running.is_empty() => {
                        let (runner, _) = running.remove(index % running.len());
                        machine_ends(&w, &runner);
                        // Every machine here is the deploy's size or larger: the room one leaves is the deploy's.
                        if let Some(ticket) = deploy {
                            prop_assert!(w.m.ready(ticket), "step {}: the deploy did not get the room", at);
                        }
                        if let Some(ticket) = deploy
                            && w.m.ready(ticket)
                        {
                            deploy = None;
                            running.push((support::world::begin(&mut w, ticket, size).await, size));
                        }
                        // GitHub hands the ended machine's set its next job: it starts if nothing goes before it.
                        match w.m.claim_in_turn(Size::G4, None, turn_of(Reach::Pool)) {
                            Claim::Start(ticket) => running.push((support::world::begin(&mut w, ticket, Size::G4).await, Size::G4)),
                            // The host is full again, or a deploy goes first: GitHub takes it back in time.
                            Claim::Waits { ticket, .. } => w.m.withdraw(ticket),
                            Claim::Never(why) => prop_assert!(false, "step {}: never: {}", at, why),
                        }
                    }
                    DeployStep::End(_) => {}
                    DeployStep::Name(name) => {
                        named = name;
                        w.m.make_room_for(name);
                    }
                }
                pass(&w.m, 1);
                let snapshot = w.m.snapshot();
                prop_assert!(
                    snapshot.line.iter().filter(|job| job.size.is_deploy()).count() <= 1,
                    "step {}: {:?}", at, snapshot.line.iter().map(|job| job.size).collect::<Vec<_>>()
                );
                prop_assert!(
                    snapshot.every_room().all(|room| room.why != Some("making-room")),
                    "step {}: room made for a deploy", at
                );
                if deploy.is_none() {
                    prop_assert!(snapshot.line.is_empty(), "step {}", at);
                    prop_assert_ne!(snapshot.reason.as_str(), "assigned-first", "step {}", at);
                    if named.is_none() {
                        for every in Size::DEPLOY {
                            prop_assert_eq!(deploy_offer(&w, every).1, false, "step {}: {:?}", at, every);
                        }
                    }
                } else {
                    prop_assert_eq!(deploy_offer(&w, size), (0, false), "step {}: one place", at);
                }
            }
            if let Some(ticket) = deploy {
                w.m.withdraw(ticket);
            }
            Ok(())
        })?;
    }
}

/// A merge size gets the place a deploy gets: on a full headless host, whatever sizes it runs, only when the
/// console names it. The merge job GitHub hands there takes the next room, before the ended machine's set's next job,
/// and a deploy that comes meanwhile goes before it.
#[tokio::test]
async fn a_named_merge_size_gets_its_place_and_the_next_room_and_a_deploy_goes_before_it() {
    for size in Size::MERGE {
        let twin = size.started();
        let (w, runners) = {
            let mut w = World::on(gcp_settings());
            let mut runners = Vec::new();
            for _ in 0..3 {
                runners.push(w.running_sized(Size::G4).await);
            }
            pass(&w.m, 1);
            (w, runners)
        };
        assert!(w.m.snapshot().room(size).why.is_some(), "{size:?}: full");
        assert_eq!(deploy_offer(&w, size), (0, false), "{size:?}: not named");
        w.m.make_room_for(Some(size));
        assert_eq!(deploy_offer(&w, size), (1, true), "{size:?}: named");
        assert!(!deploy_offer(&w, twin).1, "{size:?}: its twin is not named");
        let merge = assigned(&w, size);
        assert_eq!(deploy_offer(&w, size), (0, false), "{size:?}: one place");
        let refill = assigned(&w, Size::G4);
        if size == Size::Merge6 {
            // One machine's end leaves too little for it: nothing smaller takes that room.
            machine_ends(&w, &runners[0]);
            assert!(!w.m.ready(merge) && !w.m.ready(refill));
            machine_ends(&w, &runners[1]);
            assert!(w.m.ready(merge), "the second leaves enough");
        } else {
            let deploy = assigned(&w, Size::Deploy4);
            machine_ends(&w, &runners[0]);
            assert!(w.m.ready(deploy), "{size:?}: the deploy first");
            assert!(!w.m.ready(merge) && !w.m.ready(refill));
            machine_ends(&w, &runners[1]);
            assert!(w.m.ready(merge), "{size:?}: then the merge job");
        }
        assert!(!w.m.ready(refill), "{size:?}: the ordinary job still waits");
    }
}
