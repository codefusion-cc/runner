//! New settings while machines run (`Budget::set_settings`): the console changes the budget's numbers without a
//! restart. Running machines keep what they were granted, and from then on the budget decides exactly as one started
//! on the new numbers that holds the same machines.

mod common;

use cf_budget::{Budget, GIB, HostFacts, Limits, Settings, Size};
use common::*;
use proptest::prelude::*;

/// A headless host of 32 GB and 8 cores.
const HOST: HostFacts = HostFacts {
    total_bytes: 32 * GIB,
    cores: 8,
};

/// What the console may set, as the budget's limits.
fn limits() -> impl Strategy<Value = Limits> {
    (
        prop::option::of(1u32..=6),
        prop::option::of(1u32..=8),
        prop::array::uniform4(prop::option::of(1u32..=4)),
        prop::option::of(100u32..=200),
        prop::option::of(4u64..=28),
        prop::option::of(5u32..=40),
    )
        .prop_map(|(machines, cpus, vcpus, percent, ci_gb, floor)| Limits {
            max_machines: machines,
            ci_cpus: cpus,
            vcpus,
            cpu_overcommit_percent: percent,
            ci_bytes: ci_gb.map(|gb| gb * GIB),
            floor_percent: floor,
            ..Limits::default()
        })
}

/// The settings of a headless host with these limits, when it takes them.
fn settings(limits: &Limits) -> Option<Settings> {
    Settings::for_headless(HOST, 0).limited(limits).ok()
}

fn size() -> impl Strategy<Value = Size> {
    prop::sample::select(Size::ALL.to_vec())
}

/// Readings of a host whose cores are 10% busy, from `from` to `to` seconds.
fn read(budget: &mut Budget, from: u64, to: u64) {
    read_busy(budget, from, to, 30 * GIB, Some(10));
}

/// Machines of `sizes` started one by one where they fit, a minute apart; says each one's size and vCPUs.
fn start(budget: &mut Budget, at: &mut u64, sizes: &[Size]) -> Vec<(Size, u32)> {
    let mut started = Vec::new();
    for &size in sizes {
        if let Ok(grant) = budget.claim(secs(*at), size) {
            budget.confirm(grant.slot).expect("a slot just granted");
            started.push((size, grant.cpus));
        }
        read(budget, *at + 1, *at + 60);
        *at += 60;
    }
    started
}

/// What the budget holds: its machines' memory and vCPUs and how many there are.
fn held(budget: &Budget) -> (u64, u32, usize) {
    (budget.committed_bytes(), budget.cpus_committed(), budget.slots())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Any run of new settings between machines that start: no new settings stops, withdraws or shrinks a running
    /// machine, and at the end the budget decides every size exactly as a budget started on the last settings that
    /// holds the same machines with the vCPUs they were given.
    #[test]
    fn live_settings_decide_as_a_budget_started_on_them(
        first in limits(),
        changes in prop::collection::vec((limits(), prop::collection::vec(size(), 0..4)), 1..5),
        running in prop::collection::vec(size(), 0..5),
    ) {
        let Some(first) = settings(&first) else { return Ok(()) };
        let mut live = Budget::new(first).expect("settings it takes");
        read(&mut live, 0, 60);
        let mut at = 60;
        let mut machines = start(&mut live, &mut at, &running);
        let mut last = live.settings().clone();
        for (limits, more) in changes {
            let Some(next) = settings(&limits) else { continue };
            let before = held(&live);
            live.set_settings(next.clone()).expect("settings it takes");
            prop_assert_eq!(held(&live), before, "nothing stopped or shrunk");
            last = next;
            machines.extend(start(&mut live, &mut at, &more));
        }

        let mut fresh = Budget::new(last).expect("settings it takes");
        for &(size, cpus) in &machines {
            fresh.adopt_booked(size, cpus);
        }
        // Both see the same host for the last minutes, past every grant's window.
        at += 600;
        read(&mut live, at - 120, at);
        read(&mut fresh, at - 120, at);
        prop_assert_eq!(held(&live), held(&fresh));
        for size in Size::ALL {
            prop_assert_eq!(live.fits(secs(at), size), fresh.fits(secs(at), size), "{:?}", size);
        }
    }
}

/// Fewer machines at once while more run: none is stopped, nothing new starts until enough have ended, and more
/// again start at the very next decision.
#[test]
fn fewer_admit_nothing_until_the_running_fit_and_more_admit_at_once() {
    let wide = settings(&Limits::default()).expect("the defaults");
    let narrow = settings(&Limits {
        max_machines: Some(1),
        ..Limits::default()
    })
    .expect("one machine");
    let mut budget = Budget::new(wide.clone()).expect("settings");
    read(&mut budget, 0, 60);
    let a = budget.claim(secs(60), Size::G2).expect("room");
    budget.confirm(a.slot).expect("granted");
    let b = budget.claim(secs(60), Size::G2).expect("room");
    budget.confirm(b.slot).expect("granted");
    read(&mut budget, 61, 200);

    budget.set_settings(narrow).expect("taken");
    assert_eq!(budget.slots(), 2, "both run on");
    assert!(budget.fits(secs(200), Size::G2).is_err());
    budget.release(a.slot).expect("ended");
    assert!(
        budget.fits(secs(200), Size::G2).is_err(),
        "one runs: still the most"
    );
    budget.release(b.slot).expect("ended");
    assert_eq!(budget.fits(secs(200), Size::G2), Ok(()), "none runs: one fits");

    let c = budget.claim(secs(200), Size::G2).expect("room");
    budget.confirm(c.slot).expect("granted");
    assert!(budget.fits(secs(200), Size::G2).is_err());
    budget.set_settings(wide).expect("taken");
    assert_eq!(
        budget.fits(secs(200), Size::G2),
        Ok(()),
        "more at once fits at the next decision"
    );
}

/// A machine keeps the vCPUs it was granted when its size's vCPUs change, and one adopted after a restart counts
/// with the vCPUs it was started with.
#[test]
fn a_running_machine_keeps_its_vcpus_through_new_settings_and_a_restart() {
    let mut two = [None; 4];
    two[Size::G4.index()] = Some(2);
    let mut four = [None; 4];
    four[Size::G4.index()] = Some(4);
    let small = settings(&Limits {
        vcpus: two,
        ..Limits::default()
    })
    .expect("settings");
    let large = settings(&Limits {
        vcpus: four,
        ..Limits::default()
    })
    .expect("settings");
    let mut budget = Budget::new(small).expect("settings");
    read(&mut budget, 0, 60);
    let grant = budget.claim(secs(60), Size::G4).expect("room");
    assert_eq!(grant.cpus, 2);
    budget.confirm(grant.slot).expect("granted");
    budget.set_settings(large.clone()).expect("taken");
    assert_eq!(budget.cpus_committed(), 2);

    let mut restarted = Budget::new(large).expect("settings");
    assert_eq!(restarted.adopt_booked(Size::G4, 2).cpus, 2);
    assert_eq!(restarted.cpus_committed(), 2);
    assert_eq!(
        restarted.adopt(Size::G4).cpus,
        4,
        "one found with no record of its vCPUs: its size's now"
    );
}
