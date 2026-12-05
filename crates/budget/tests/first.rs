//! Jobs put first ([`Turn::first`]): a short, light job of a scale set the owner named, such as the plan and apply of
//! the hosts' infrastructure, on a Mac whose two slots other repositories' assigned jobs keep full. It goes before
//! every job that waits and may take one machine of its size beyond the owner's counts, never past the memory the Mac
//! keeps for itself, and nothing that runs is stopped for it. Without such a job nothing changes.

mod common;

use cf_budget::{Assigned, Budget, GIB, Hold, Refusal, Settings, Size, SlotId, Turn};
use common::*;
use proptest::prelude::*;

/// A job of another repository's pull request.
fn other(repo: &str) -> Turn {
    Turn {
        repo: repo.into(),
        ..Turn::default()
    }
}

/// A job put first.
fn ops() -> Turn {
    Turn {
        repo: "acme/hosts".into(),
        first: true,
        ..Turn::default()
    }
}

/// A Mac nobody works at whose cap holds two cf-2g machines, with one vCPU each so the cap decides.
fn two_slots() -> Settings {
    let mut settings = one_vcpu(dedicated());
    settings.away.cap_bytes = 2 * Size::G2.vm_bytes();
    settings.in_use = settings.away;
    settings
}

/// Two jobs of other repositories run and two more wait: the Mac of 2026-11-30. The running slots, the waiting ones.
fn full_with_a_line(settings: Settings) -> (Budget, [SlotId; 2], [SlotId; 2]) {
    let mut budget = open(settings);
    let running = [
        starts(budget.assign_in_turn(secs(60), Size::G2, other("acme/shop"))).slot,
        starts(budget.assign_in_turn(secs(60), Size::G2, other("acme/web"))).slot,
    ];
    let line = [
        waits(budget.assign_in_turn(secs(60), Size::G2, other("acme/shop"))).0,
        waits(budget.assign_in_turn(secs(60), Size::G2, other("acme/chat"))).0,
    ];
    (budget, running, line)
}

#[test]
fn both_slots_full_and_a_line_behind_them_a_job_put_first_starts_at_once_and_nothing_stops() {
    let (mut budget, running, line) = full_with_a_line(two_slots());
    assert_eq!(
        budget.fits(secs(61), Size::G2),
        Err(Refusal::AssignedFirst { waiting: 2 })
    );

    let grant = starts(budget.assign_in_turn(secs(61), Size::G2, ops()));
    assert_eq!((grant.size, grant.expires), (Size::G2, None));
    assert_eq!(budget.slots(), 3, "one machine beyond the cap");
    for second in 61..=600 {
        let observed = budget.observe(secs(second), Some(calm(secs(second))));
        assert_eq!(
            observed.evict, None,
            "nothing that runs is stopped, at second {second}"
        );
        assert_eq!(observed.started, [], "the line still waits for a slot of the cap");
    }
    let held: Vec<SlotId> = budget
        .status(secs(600))
        .slots
        .iter()
        .map(|held| held.slot)
        .collect();
    assert_eq!(held, [running[0], running[1], grant.slot]);
    let waiting: Vec<SlotId> = budget.status(secs(600)).waiting.iter().map(|w| w.slot).collect();
    assert_eq!(waiting, line, "the line keeps its order");
}

#[test]
fn a_scale_set_whose_jobs_go_first_is_offered_room_while_the_others_get_none() {
    let (mut budget, _, _) = full_with_a_line(two_slots());
    assert_eq!(budget.free(secs(61)).of(Size::G2), 0);
    assert_eq!(
        budget.claim(secs(61), Size::G2),
        Err(Refusal::AssignedFirst { waiting: 2 })
    );
    assert_eq!(budget.fits_first(secs(61), Size::G2), Ok(()));
    let grant = budget.claim_first(secs(61), Size::G2).expect("room of its own");
    assert!(
        grant.expires.is_some(),
        "a promise, which runs out unless its job comes"
    );
    // That room is taken now: one machine beyond the counts, not one per claim.
    assert!(matches!(
        budget.claim_first(secs(61), Size::G2),
        Err(Refusal::Full { .. })
    ));
    budget.confirm_in_turn(grant.slot, &ops()).expect("its job came");
    assert_eq!(budget.slots(), 3);
}

/// Each of the owner's counts alone holds two cf-2g machines: the job put first gets a third under each.
#[test]
fn every_count_the_owner_sets_gives_way_by_one_machine_and_no_more() {
    let base = || {
        let mut settings = one_vcpu(dedicated());
        settings.away.cap_bytes = 12 * GIB;
        settings.in_use = settings.away;
        settings
    };
    let cap = two_slots();
    let mut machines = base();
    machines.max_machines = Some(2);
    let mut ci_memory = base();
    ci_memory.ci_bytes = Some(2 * ci_memory.host_bytes(Size::G2));
    let mut cpus = base();
    cpus.vcpus = [2; 4];
    cpus.away.cpus = 4;
    cpus.in_use = cpus.away;
    for (name, settings) in [
        ("cap", cap),
        ("max machines", machines),
        ("CI memory", ci_memory),
        ("CPUs", cpus),
    ] {
        let (mut budget, _, _) = full_with_a_line(settings);
        assert!(budget.fits(secs(61), Size::G2).is_err(), "{name}");
        starts(budget.assign_in_turn(secs(61), Size::G2, ops()));
        let (_, why) = waits(budget.assign_in_turn(secs(61), Size::G2, ops()));
        assert_ne!(
            why,
            Refusal::AssignedFirst { waiting: 2 },
            "{name}: the second waits for room, not the line"
        );
        assert_eq!(budget.slots(), 3, "{name}");
    }
}

#[test]
fn two_jobs_put_first_one_takes_the_room_beyond_the_counts_the_other_the_next_slot_before_the_line() {
    let (mut budget, running, line) = full_with_a_line(two_slots());
    let first = starts(budget.assign_in_turn(secs(61), Size::G2, ops())).slot;
    let (second, why) = waits(budget.assign_in_turn(secs(61), Size::G2, ops()));
    assert!(matches!(why, Refusal::Full { .. }), "{why:?}");
    assert_eq!(budget.status(secs(61)).waiting[0].slot, second, "first in line");

    // A job of the line ends: the second job put first takes its slot, though the line came earlier.
    budget.release(running[0]).unwrap();
    let started = watch(&mut budget, 62, 62, |_| {});
    assert_eq!(
        started.iter().map(|(_, grant)| grant.slot).collect::<Vec<_>>(),
        [second]
    );

    // The first one ends: its room was beyond the counts, so the line waits on until the Mac is under the cap.
    budget.release(first).unwrap();
    assert_eq!(watch(&mut budget, 63, 70, |_| {}), []);
    budget.release(running[1]).unwrap();
    let started = watch(&mut budget, 71, 71, |_| {});
    // The line's own order: the repository that has not started a job yet goes first.
    assert_eq!(
        started.iter().map(|(_, grant)| grant.slot).collect::<Vec<_>>(),
        [line[1]]
    );
}

#[test]
fn without_a_job_put_first_the_room_beyond_the_counts_keeps_nobody_waiting_and_runs_none_of_theirs() {
    let (mut budget, running, line) = full_with_a_line(two_slots());
    // The room beyond the counts is for jobs put first only: none of the line takes it, now or later.
    assert_eq!(watch(&mut budget, 61, 179, |_| {}), []);
    assert!(matches!(
        budget.claim(secs(179), Size::G2),
        Err(Refusal::AssignedFirst { waiting: 2 })
    ));
    // Two minutes on the line holds the Mac no more, and a claim meets the cap the line waits for.
    assert_eq!(watch(&mut budget, 180, 400, |_| {}), []);
    assert!(matches!(
        budget.claim(secs(400), Size::G2),
        Err(Refusal::Full { .. })
    ));
    // And holding it back for one that may come keeps nobody waiting: a job that ends gives its slot to the line.
    budget.release(running[0]).unwrap();
    let started = watch(&mut budget, 401, 401, |_| {});
    assert_eq!(
        started.iter().map(|(_, grant)| grant.slot).collect::<Vec<_>>(),
        [line[0]]
    );
    budget.release(running[1]).unwrap();
    let started = watch(&mut budget, 402, 402, |_| {});
    assert_eq!(
        started.iter().map(|(_, grant)| grant.slot).collect::<Vec<_>>(),
        [line[1]]
    );
}

#[test]
fn a_job_put_first_never_takes_the_memory_the_mac_keeps_for_itself() {
    let (mut budget, _, _) = full_with_a_line(two_slots());
    // Other programs took the memory: two machines may still grow to their size, and no third fits above the floor.
    let short = |r: &mut cf_budget::HostReading| r.available_bytes = 6 * GIB;
    watch(&mut budget, 61, 61, short);
    assert!(matches!(
        budget.fits_first(secs(61), Size::G2),
        Err(Refusal::Memory { .. })
    ));
    let (slot, why) = waits(budget.assign_in_turn(secs(61), Size::G2, ops()));
    assert!(matches!(why, Refusal::Memory { .. }), "{why:?}");
    assert_eq!(budget.slots(), 2);
    // The memory comes back: it starts, before the line.
    let started = watch(&mut budget, 62, 62, |_| {});
    assert_eq!(
        started.iter().map(|(_, grant)| grant.slot).collect::<Vec<_>>(),
        [slot]
    );
}

#[test]
fn a_job_put_first_that_waits_keeps_its_place_before_a_later_smaller_one_put_first() {
    let (mut budget, _, _) = full_with_a_line(two_slots());
    // The Mac's memory leaves room for a third cf-2g machine, not for a cf-4g one.
    let room = (6..=16)
        .map(|gib| gib * GIB)
        .find(|&available| {
            let mut probe = budget.clone();
            watch(&mut probe, 61, 61, |r| r.available_bytes = available);
            probe.fits_first(secs(61), Size::G2).is_ok()
        })
        .expect("some memory leaves room for a cf-2g");
    watch(&mut budget, 61, 61, |r| r.available_bytes = room);
    assert!(matches!(
        budget.fits_first(secs(61), Size::G4),
        Err(Refusal::Memory { .. })
    ));
    let (larger, _) = waits(budget.assign_in_turn(secs(61), Size::G4, ops()));
    assert_eq!(
        budget.fits_first(secs(61), Size::G2),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    let (_, why) = waits(budget.assign_in_turn(secs(61), Size::G2, ops()));
    assert_eq!(
        why,
        Refusal::AssignedFirst { waiting: 1 },
        "behind the one put first before it"
    );
    let waiting: Vec<SlotId> = budget.status(secs(61)).waiting.iter().map(|w| w.slot).collect();
    assert_eq!(waiting[0], larger, "first in line");
}

#[test]
fn a_hold_keeps_out_a_job_put_first_as_any_other() {
    let (mut budget, _, _) = full_with_a_line(two_slots());
    budget.hold(Hold::Paused, true);
    assert_eq!(
        budget.fits_first(secs(61), Size::G2),
        Err(Refusal::Held(Hold::Paused))
    );
    let (_, why) = waits(budget.assign_in_turn(secs(61), Size::G2, ops()));
    assert_eq!(why, Refusal::Held(Hold::Paused));
}

#[test]
fn room_made_for_a_larger_size_holds_back_no_job_put_first() {
    let mut budget = open(dedicated());
    budget.make_room(Some(Size::G8));
    assert_eq!(
        budget.claim(secs(60), Size::G2),
        Err(Refusal::MakingRoom { size: Size::G8 })
    );
    assert_eq!(budget.fits_first(secs(60), Size::G2), Ok(()));
    starts(budget.assign_in_turn(secs(60), Size::G2, ops()));
}

#[derive(Clone, Debug)]
enum Step {
    /// A job of another repository is assigned.
    Other(u8),
    /// A job put first is assigned.
    First,
    /// The `n`th machine that runs ends.
    Ends(u8),
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    prop::collection::vec(
        prop_oneof![
            3 => (0u8..3).prop_map(Step::Other),
            1 => Just(Step::First),
            3 => any::<u8>().prop_map(Step::Ends),
        ],
        1..60,
    )
}

proptest! {
    /// Whatever comes and ends: no more than one machine runs beyond the cap, and only while a job put first runs;
    /// a job put first waits only while three run; another job waits only while two run or a job put first waits.
    #[test]
    fn one_machine_beyond_the_cap_and_only_for_a_job_put_first(steps in steps()) {
        let mut budget = open(two_slots());
        let mut running: Vec<(SlotId, bool)> = vec![];
        let mut waiting: Vec<(SlotId, bool)> = vec![];
        for (at, step) in (61u64..).zip(steps) {
            match step {
                Step::Other(repo) => match budget.assign_in_turn(secs(at), Size::G2, other(&format!("acme/{repo}"))) {
                    Assigned::Start(grant) => running.push((grant.slot, false)),
                    Assigned::Waits { slot, .. } => waiting.push((slot, false)),
                    Assigned::Never(why) => prop_assert!(false, "{why:?}"),
                },
                Step::First => match budget.assign_in_turn(secs(at), Size::G2, ops()) {
                    Assigned::Start(grant) => running.push((grant.slot, true)),
                    Assigned::Waits { slot, .. } => waiting.push((slot, true)),
                    Assigned::Never(why) => prop_assert!(false, "{why:?}"),
                },
                Step::Ends(n) => {
                    if !running.is_empty() {
                        let (slot, _) = running.remove(usize::from(n) % running.len());
                        budget.release(slot).unwrap();
                    }
                }
            }
            for (_, grant) in watch(&mut budget, at, at, |_| {}) {
                let at = waiting.iter().position(|(slot, _)| *slot == grant.slot).expect("a job that waited");
                running.push(waiting.remove(at));
            }
            let firsts = running.iter().filter(|(_, first)| *first).count();
            prop_assert!(running.len() <= 3, "{running:?}");
            prop_assert!(running.len() <= 2 || firsts > 0, "beyond the cap without a job put first: {running:?}");
            if waiting.iter().any(|(_, first)| *first) {
                prop_assert_eq!(running.len(), 3, "a job put first waits while there is room: {:?}", running);
            }
            if waiting.iter().any(|(_, first)| !*first) {
                prop_assert!(
                    running.len() >= 2 || waiting.iter().any(|(_, first)| *first),
                    "a job waits while there is room: {:?}", running
                );
            }
        }
    }
}
