//! A scale set whose jobs go first ([`First`]), on a Mac with room for two machines that other repositories' jobs
//! keep full: the Mac host of 2026-11-30, where a `[cf-2g, cf-ops]` job waited one to three hours behind them.

mod support;

use cf_daemon::Reach;
use std::sync::Arc;

use cf_budget::{Size, Turn};
use cf_daemon::first::First;
use cf_daemon::names::job_name;
use cf_daemon::testing::pass;
use cf_daemon::{Claim, EventKind, SetKey, Slots, Ticket};
use cf_vmhost::End;
use support::world::{REPO, SET, World};

fn ops_set() -> SetKey {
    ("acme/hosts".into(), 3)
}

/// The turn of a job that asks for a label put first, as the scaler gives it.
fn put_first() -> Turn {
    Turn {
        repo: "acme/hosts".into(),
        first: true,
        ..Turn::default()
    }
}

/// Two jobs run, and two more GitHub assigned wait for room: the host is closed to every new job.
async fn full_with_a_line() -> (World, [String; 2], [Ticket; 2]) {
    let mut w = World::new(2);
    let running = [w.running().await, w.running().await];
    let mut line = vec![];
    for _ in 0..2 {
        match w.m.claim(Size::G2, None) {
            Claim::Waits { ticket, why } => {
                assert!(why == "full" || why == "assigned-first", "{why}");
                line.push(ticket);
            }
            other => panic!("expected a job that waits, got {other:?}"),
        }
    }
    pass(&w.m, 1);
    (w, running, [line[0], line[1]])
}

fn ended(w: &World, runner: &str) {
    w.parts.vms.end(job_name(runner), End::Ok);
    w.github(EventKind::Completed, runner, "succeeded");
    pass(&w.m, 2);
}

#[tokio::test]
async fn both_slots_full_with_a_line_a_job_put_first_is_offered_room_and_gets_a_machine_and_nothing_stops() {
    let (mut w, running, line) = full_with_a_line().await;
    let ops = First::new(w.m.clone());
    let set = (REPO.to_string(), SET);
    assert_eq!(
        w.m.offer_room(&set, Size::G2, None, Reach::Alone),
        0,
        "the others' polls offer nothing"
    );
    assert_eq!(
        ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone),
        1,
        "its poll offers room"
    );
    assert!(
        !ops.offers_place(Size::G2, Reach::Alone),
        "room, not a place in line"
    );

    // GitHub assigns it: it starts beside the two.
    let Claim::Start(ticket) = ops.claim_in_turn(Size::G2, None, put_first()) else {
        panic!("a job put first starts at once");
    };
    let runner = w.start_on(ticket).await.expect("its machine starts");
    pass(&w.m, 5);
    let standing = w.parts.vms.standing();
    assert_eq!(standing.len(), 3, "{standing:?}");
    for job in running.iter().chain([&runner]) {
        assert!(standing.iter().any(|s| s == job_name(job)), "{job} stands");
    }
    assert_eq!(w.ends(), [], "nothing that ran was stopped");
    assert!(
        !line.iter().any(|ticket| w.m.ready(*ticket)),
        "the line still waits"
    );
    // Its room is taken: the next poll offers none.
    assert_eq!(ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone), 0);
}

#[tokio::test]
async fn a_job_put_first_that_was_promised_room_gets_it_while_the_line_waits() {
    let (w, _, _) = full_with_a_line().await;
    let ops = First::new(w.m.clone());
    assert_eq!(
        w.m.reserve(Size::G2).map_err(|e| e.0),
        Err("assigned-first".into())
    );
    let promised = ops.reserve(Size::G2).expect("a promise beside the line");
    assert_eq!(
        ops.claim_in_turn(Size::G2, Some(promised), put_first()),
        Claim::Start(promised)
    );
}

#[tokio::test]
async fn two_jobs_put_first_at_once_the_second_takes_the_next_slot_before_the_line() {
    let (mut w, running, line) = full_with_a_line().await;
    let ops = First::new(w.m.clone());
    let Claim::Start(first) = ops.claim_in_turn(Size::G2, None, put_first()) else {
        panic!("the first starts at once");
    };
    let first = w.start_on(first).await.expect("its machine");
    let Claim::Waits { ticket: second, .. } = ops.claim_in_turn(Size::G2, None, put_first()) else {
        panic!("the second waits");
    };
    assert_eq!(
        ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone),
        0,
        "no third offer while one waits"
    );

    ended(&w, &running[0]);
    assert!(w.m.ready(second), "the second job put first got the slot");
    assert!(
        !line.iter().any(|ticket| w.m.ready(*ticket)),
        "not the line, which came earlier"
    );
    let second = w.start_on(second).await.expect("its machine");

    // Both end: the line runs again, two at a time.
    ended(&w, &first);
    ended(&w, &second);
    assert!(w.m.ready(line[0]) || w.m.ready(line[1]));
    assert_eq!(w.ends().len(), 3, "only the jobs that ended: {:?}", w.ends());
}

#[tokio::test]
async fn without_a_job_put_first_the_line_takes_every_slot_that_frees_and_no_third_machine() {
    let (w, running, line) = full_with_a_line().await;
    // Nothing was put first: the room beyond the counts stays unused for as long as the line waits.
    pass(&w.m, 300);
    assert!(!line.iter().any(|ticket| w.m.ready(*ticket)));
    assert_eq!(w.parts.vms.standing().len(), 2);
    ended(&w, &running[0]);
    assert_eq!(
        line.iter().filter(|ticket| w.m.ready(**ticket)).count(),
        1,
        "a slot that frees goes to the line"
    );
}

#[tokio::test]
async fn a_paused_host_offers_a_scale_set_whose_jobs_go_first_nothing() {
    let (w, _, _) = full_with_a_line().await;
    let ops = First::new(Arc::clone(&w.m));
    w.m.pause(true);
    pass(&w.m, 1);
    assert!(ops.held());
    assert_eq!(ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone), 0);
    assert!(ops.reserve(Size::G2).is_err());
}

#[tokio::test]
async fn a_job_that_asks_for_only_some_of_the_labels_takes_no_room_beyond_the_counts() {
    let (w, _, line) = full_with_a_line().await;
    let ops = First::new(w.m.clone());
    // GitHub hands the scale set's offer to a job of its repository that asks for `[cf-2g]` alone.
    let promised = ops.reserve(Size::G2).expect("the offer's promise");
    let plain = Turn {
        repo: "acme/hosts".into(),
        ..Turn::default()
    };
    match ops.claim_in_turn(Size::G2, Some(promised), plain) {
        Claim::Waits { ticket, why } => {
            assert_eq!(why, "assigned-first", "behind the line, as any job");
            assert!(!w.m.ready(ticket));
        }
        other => panic!("expected a job that waits, got {other:?}"),
    }
    assert_eq!(w.slots(), 2, "the promise beyond the counts went back");
    assert!(!line.iter().any(|ticket| w.m.ready(*ticket)));
}

#[tokio::test]
async fn with_nothing_of_its_own_queued_it_offers_what_any_scale_set_does_and_asks_again_when_a_job_comes() {
    let (w, _, _) = full_with_a_line().await;
    let ops = First::new(w.m.clone());
    assert_eq!(
        ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone),
        1,
        "nobody read the queue yet: room of its own"
    );
    let nudges = w.nudges();
    w.m.set_demand([(ops_set(), false)].into());
    assert_eq!(
        ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone),
        0,
        "nothing queued: the host is full for it"
    );
    assert_eq!(w.nudges(), nudges);
    w.m.set_demand([(ops_set(), true)].into());
    assert!(w.nudges() > nudges, "its poll asks again at once");
    assert_eq!(ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone), 1);
}

#[tokio::test]
async fn a_job_without_the_label_put_first_that_waits_draws_no_more_jobs_to_a_full_host() {
    let (w, _, _) = full_with_a_line().await;
    let ops = First::new(w.m.clone());
    let plain = Turn {
        repo: "acme/hosts".into(),
        ..Turn::default()
    };
    // Nobody could read the queue: the poll offers the room beyond the counts, and GitHub hands it a `[cf-2g]` job.
    assert_eq!(ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone), 1);
    let promised = ops.reserve(Size::G2).expect("the offer's promise");
    let Claim::Waits { ticket, .. } = ops.claim_in_turn(Size::G2, Some(promised), plain.clone()) else {
        panic!("it waits behind the line");
    };
    assert_eq!(
        ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone),
        0,
        "while it waits, the room beyond the counts draws no more of them to a full host"
    );

    // Its place comes to stand for a job put first: that one starts beyond the counts at once.
    ops.set_turn(ticket, put_first());
    pass(&w.m, 1);
    assert!(w.m.ready(ticket), "the place put first starts");
    w.m.withdraw(ticket);

    // Another such job, taken back by GitHub: the room is offered again.
    let Claim::Waits { ticket, .. } = ops.claim_in_turn(Size::G2, None, plain) else {
        panic!("it waits behind the line");
    };
    assert_eq!(ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone), 0);
    ops.withdraw(ticket);
    assert_eq!(ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone), 1);
}

/// A scale set that does not go first may still be handed a job whose labels name `cf-ops`: GitHub matches labels
/// without regard to case, and a set's own label may be one GitHub takes for it (`cf-opſ`). Its turn says first, but
/// only a scale set the host put first gives room beyond the counts.
#[tokio::test]
async fn a_job_put_first_in_a_scale_set_that_does_not_go_first_takes_its_turn_as_any_other() {
    let (w, _, line) = full_with_a_line().await;
    match w.m.claim_in_turn(Size::G2, None, put_first()) {
        Claim::Waits { ticket, why } => {
            assert_eq!(why, "assigned-first", "behind the line, as any job");
            assert!(!w.m.ready(ticket));
            w.m.set_turn(ticket, put_first());
            pass(&w.m, 1);
            assert!(
                !w.m.ready(ticket),
                "a new turn puts it first no more than its claim did"
            );
        }
        other => panic!("expected a job that waits, got {other:?}"),
    }
    assert_eq!(w.slots(), 2, "no machine beyond the counts");
    assert!(!line.iter().any(|ticket| w.m.ready(*ticket)));
}

#[tokio::test]
async fn a_place_put_first_that_comes_to_stand_for_a_job_not_put_first_draws_no_more_jobs() {
    let (mut w, _, _) = full_with_a_line().await;
    let ops = First::new(w.m.clone());
    let Claim::Start(first) = ops.claim_in_turn(Size::G2, None, put_first()) else {
        panic!("the first starts at once");
    };
    let first = w.start_on(first).await.expect("its machine");
    let Claim::Waits { ticket, .. } = ops.claim_in_turn(Size::G2, None, put_first()) else {
        panic!("the second waits");
    };
    // GitHub gave the job put first to another machine: the place stands for a `[cf-2g]` job of the set.
    let plain = Turn {
        repo: "acme/hosts".into(),
        ..Turn::default()
    };
    ops.set_turn(ticket, plain);
    ended(&w, &first);
    assert!(!w.m.ready(ticket), "it waits behind the line");
    assert_eq!(
        ops.offer_room(&ops_set(), Size::G2, None, Reach::Alone),
        0,
        "the room beyond the counts draws no more of them while it waits"
    );
}

// added: a scale set whose jobs go first sees room made again for a size as any other does, so its place past the place
// limit still counts while that room is made.
#[tokio::test]
async fn a_scale_set_whose_jobs_go_first_sees_room_made_again_for_its_size() {
    let (w, _) =
        support::world::mac16_with_one(support::world::MAC16_PEAK, Some(support::world::MAC16_HELD)).await;
    w.m.with_host(|host| host.set(|r| r.available_bytes = 5 * cf_budget::GIB));
    let ops = First::new(w.m.clone());
    let plain = Turn {
        repo: "acme/hosts".into(),
        ..Turn::default()
    };
    let Claim::Waits { .. } = ops.claim_in_turn(Size::G6, None, plain) else {
        panic!("a cf-6g never fits beside the cf-4g: it waits");
    };
    pass(&w.m, 719);
    assert!(!w.m.makes_room_again(Size::G6), "11:59: no room made again yet");
    assert!(!ops.makes_room_again(Size::G6));
    pass(&w.m, 1);
    assert!(w.m.makes_room_again(Size::G6), "12:00: room made again");
    assert!(ops.makes_room_again(Size::G6), "its scale set sees it too");
}
