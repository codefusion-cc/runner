//! A host that overcommits its CPUs fills up: a machine past the CPUs starts while the busy cores, with half a core
//! for each vCPU the reading cannot show yet, stay within 90% of the CPUs; a job that waits only for CPUs does not
//! close the host; and no job that waits holds it for more than `HOLD_WAIT`, as on a host at 100.

mod common;

use Size::{G2, G4, G6, G8};
use cf_budget::{
    Assigned, Budget, CPU_WINDOW, GIB, HOLD_WAIT, HostFacts, Level, Limits, Millis, Refusal, Settings, Size,
    SlotId, Usage,
};
use common::*;

/// The Google CI machines: 8 CPUs, 31 GB, `ci_cpus: 8`, `ci_memory_gb: 30`, a cf-4g of 2 vCPUs, at `percent`.
fn gcp(percent: u32) -> Settings {
    let mut vcpus = [None; 4];
    vcpus[G4.index()] = Some(2);
    Settings::for_headless(
        HostFacts {
            total_bytes: 31 * GIB,
            cores: 8,
        },
        0,
    )
    .limited(&Limits {
        ci_bytes: Some(30 * GIB),
        ci_cpus: Some(8),
        vcpus,
        cpu_overcommit_percent: Some(percent),
        ..Limits::default()
    })
    .expect("the settings the Google machines run with")
}

/// The seconds after a grant when the host's busy share shows the machine whole.
const SHOWN: u64 = CPU_WINDOW.0 / 1000;

/// A budget of `settings` that runs four cf-2g the readings show (8 vCPUs, the CPUs full), each holding all it may,
/// open at second 60 with `busy` percent of its cores busy.
fn full_cpus(settings: Settings, busy: u32) -> (Budget, Vec<SlotId>) {
    let total = settings.total_bytes;
    let mut budget = Budget::new(settings).unwrap();
    let running: Vec<SlotId> = (0..4).map(|_| budget.adopt(G2).slot).collect();
    for &slot in &running {
        let resident_bytes = budget.host_bytes(slot).unwrap();
        let usage = Usage {
            resident_bytes,
            scratch_bytes: 0,
        };
        budget.usage(secs(0), slot, usage).unwrap();
    }
    read_busy(&mut budget, 0, 60, total, Some(busy));
    (budget, running)
}

#[test]
fn past_the_cpus_a_machine_starts_up_to_90_percent_with_half_a_core_for_each_young_vcpu() {
    let settings = gcp(200);
    assert_eq!(
        (
            settings.vcpus_of(G4),
            settings.vcpus_of(G6),
            settings.booked_cpus(8)
        ),
        (2, 4, 16)
    );
    // The busiest share each machine still starts at: by vCPUs of the new one, then by young machines of 2 vCPUs.
    let most = |new: u32, young: usize| match (new, young) {
        (2, 0) => 77,
        (2, 1) => 65,
        (2, 2) => 52,
        (4, 0) => 65,
        (4, 1) => 52,
        (4, 2) => 40,
        _ => unreachable!(),
    };
    for (size, new) in [(G4, 2), (G6, 4)] {
        for young in 0..=2 {
            for busy in [0, 25, 50, 64, 65, 66, 77, 78, 90, 100] {
                let (mut budget, _) = full_cpus(settings.clone(), 0);
                // Young machines start on idle cores at second 60; the reading a second later is `busy`.
                for _ in 0..young {
                    let grant = budget.claim(secs(60), G2).unwrap();
                    budget.confirm(grant.slot).unwrap();
                }
                read_busy(&mut budget, 61, 61, settings.total_bytes, Some(busy));
                let expected = if busy <= most(new, young) {
                    Ok(())
                } else {
                    Err(Refusal::CpusBusy {
                        busy_percent: Some(busy),
                    })
                };
                assert_eq!(
                    budget.fits(secs(61), size),
                    expected,
                    "{new} vCPUs beside {young} young machines at {busy}% busy"
                );
            }
        }
    }
}

#[test]
fn past_the_cpus_nothing_starts_without_a_reading_of_the_cores_nor_past_the_booked_vcpus() {
    let settings = gcp(200);
    let total = settings.total_bytes;
    let (mut budget, _) = full_cpus(settings.clone(), 0);
    watch(&mut budget, 61, 61, |reading| reading.available_bytes = total);
    assert_eq!(
        budget.fits(secs(61), G2),
        Err(Refusal::CpusBusy { busy_percent: None })
    );
    // On idle cores, the vCPUs reach the 16 booked and not one more, a window apart so none counts young.
    let (mut budget, _) = full_cpus(settings, 0);
    let mut at = 60;
    for _ in 0..4 {
        let grant = budget.claim(secs(at), G2).unwrap();
        budget.confirm(grant.slot).unwrap();
        read_busy(&mut budget, at + 1, at + SHOWN, total, Some(0));
        at += SHOWN;
    }
    assert_eq!(budget.cpus_committed(), 16);
    assert_eq!(
        budget.fits(secs(at), G2),
        Err(Refusal::Cpus {
            cap: 16,
            committed: 16
        })
    );
}

/// A cf-6g of 4 vCPUs assigned to [`full_cpus`] at 70% busy: refused for the cores alone, with its memory there.
fn cpu_waiter(percent: u32) -> (Budget, SlotId) {
    let (mut budget, _) = full_cpus(gcp(percent), 70);
    let Assigned::Waits { slot, why } = budget.assign(secs(60), G6) else {
        panic!("the cf-6g should wait");
    };
    let expected = if percent > 100 {
        Refusal::CpusBusy {
            busy_percent: Some(70),
        }
    } else {
        Refusal::Cpus { cap: 8, committed: 8 }
    };
    assert_eq!(why, expected);
    (budget, slot)
}

#[test]
fn a_job_that_waits_only_for_cpus_lets_other_sizes_start_beside_it() {
    let (mut budget, waiter) = cpu_waiter(200);
    let total = budget.settings().total_bytes;
    // 70% of 8 is 560: a cf-2g's half a core a vCPU, 100, stays under 720; the cf-6g's 200 does not.
    let small = budget
        .claim(secs(60), G2)
        .expect("a cf-2g beside the job that waits for cores");
    budget.confirm(small.slot).unwrap();
    assert_eq!(budget.waiting(), 1);
    // A window on, the cf-2g shows in the busy share (still 70% here), and a cf-4g starts as well.
    read_busy(&mut budget, 61, 60 + SHOWN, total, Some(70));
    let at = 60 + SHOWN;
    let status = budget.status(secs(at));
    assert_eq!(status.closed_by, None, "the host is not closed for it");
    assert_eq!(
        status.waiting[0].why,
        Some(Refusal::CpusBusy {
            busy_percent: Some(70)
        })
    );
    let medium = budget.claim(secs(at), G4).expect("a cf-4g beside it");
    budget.confirm(medium.slot).unwrap();
    // The cores calm down: the next reading starts it before anything else.
    let started = read_busy_started(&mut budget, at + 1, at + SHOWN, total, Some(20));
    assert_eq!(started, [waiter]);
    assert_eq!(budget.waiting(), 0);
}

#[test]
fn a_job_that_waits_for_cpus_goes_first_the_moment_it_fits() {
    let settings = gcp(200);
    let total = settings.total_bytes;
    let (mut budget, running) = full_cpus(settings, 0);
    // Four more cf-2g past the CPUs, a window apart, book all 16 vCPUs.
    let mut at = 60;
    for _ in 0..4 {
        let grant = budget.claim(secs(at), G2).unwrap();
        budget.confirm(grant.slot).unwrap();
        read_busy(&mut budget, at + 1, at + SHOWN, total, Some(0));
        at += SHOWN;
    }
    let Assigned::Waits { slot, why } = budget.assign(secs(at), G6) else {
        panic!("the cf-6g should wait");
    };
    assert_eq!(
        why,
        Refusal::Cpus {
            cap: 16,
            committed: 16
        }
    );
    // Two machines end: 12 booked, and the cf-6g's 4 fit now. Nothing newer takes them before it starts.
    budget.release(running[0]).unwrap();
    budget.release(running[1]).unwrap();
    assert_eq!(
        budget.claim(secs(at), G2),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    assert_eq!(budget.free(secs(at)).of(G2), 0);
    let Assigned::Waits { slot: newer, .. } = budget.assign(secs(at), G2) else {
        panic!("an assigned cf-2g goes after the cf-6g that fits");
    };
    let started = read_busy_started(&mut budget, at + 1, at + 1, total, Some(0));
    assert_eq!(started, [slot], "the cf-6g first, and the cf-2g has no room left");
    assert_eq!(budget.withdraw(newer), Ok(G2));
}

/// [`full_cpus`] at 70% busy whose host has room for a cf-2g and not for a cf-6g, and a cf-6g assigned to it.
fn memory_waiter() -> (Budget, SlotId, u64) {
    let settings = gcp(200);
    let available = settings.away.floor_bytes + settings.host_bytes(G2) + GIB;
    let (mut budget, _) = full_cpus(settings, 70);
    read_busy(&mut budget, 61, 61, available, Some(70));
    let Assigned::Waits { slot, .. } = budget.assign(secs(61), G6) else {
        panic!("the cf-6g should wait");
    };
    assert_eq!(
        budget.fits(secs(61), G2),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    (budget, slot, available)
}

#[test]
fn a_job_that_lacks_memory_as_well_closes_the_host_as_before() {
    let (budget, _, _) = memory_waiter();
    assert_eq!(budget.free(secs(61)), Default::default());
    assert_eq!(
        budget.status(secs(61)).closed_by,
        Some(Refusal::AssignedFirst { waiting: 1 })
    );
}

#[test]
fn a_job_that_waits_holds_an_overcommitting_host_for_two_minutes_at_most() {
    let (mut budget, slot, available) = memory_waiter();
    let limit = HOLD_WAIT.0 / 1000;
    assert_eq!(limit, 120);
    read_busy(&mut budget, 62, 61 + limit - 1, available, Some(70));
    assert_eq!(
        budget.claim(secs(61 + limit - 1), G2),
        Err(Refusal::AssignedFirst { waiting: 1 }),
        "1 min 59 s"
    );
    read_busy(&mut budget, 61 + limit, 61 + limit, available, Some(70));
    let status = budget.status(secs(61 + limit));
    assert_eq!(status.closed_by, None);
    assert_eq!(status.waiting.len(), 1, "it keeps its place");
    assert!(budget.claim(secs(61 + limit), G2).is_ok(), "2 min");
    assert_eq!(budget.withdraw(slot), Ok(G6));
}

#[test]
fn at_100_percent_a_job_that_waits_for_cpus_closes_the_host_for_the_hold_time() {
    let (mut budget, slot) = cpu_waiter(100);
    let total = budget.settings().total_bytes;
    // One of the four ends: a cf-2g would fit on the CPUs (8 of 8), and the cf-6g's 4 vCPUs (10) would not.
    let running: Vec<SlotId> = budget
        .status(secs(60))
        .slots
        .iter()
        .map(|held| held.slot)
        .collect();
    budget.release(running[0]).unwrap();
    // It began to wait at second 60: it holds the host until 2 minutes later, as on any host.
    for (from, at) in [(61, 61), (62, 60 + 119)] {
        read_busy(&mut budget, from, at, total, Some(70));
        assert_eq!(
            budget.claim(secs(at), G2),
            Err(Refusal::AssignedFirst { waiting: 1 }),
            "{at}"
        );
        assert_eq!(budget.free(secs(at)), Default::default());
    }
    read_busy(&mut budget, 180, 180, total, Some(70));
    assert!(budget.claim(secs(180), G2).is_ok(), "2 min");
    // The same at 200 lets the cf-2g start.
    let (mut over, _) = cpu_waiter(200);
    assert!(over.claim(secs(60), G2).is_ok());
    assert_eq!(budget.withdraw(slot), Ok(G6));
}

/// [`read_busy`], with the jobs that waited and started, by name.
fn read_busy_started(
    budget: &mut Budget,
    from: u64,
    to: u64,
    available: u64,
    busy: Option<u32>,
) -> Vec<SlotId> {
    watch(budget, from, to, |reading| {
        reading.available_bytes = available;
        reading.cpu_busy_percent = busy;
    })
    .into_iter()
    .map(|(_, grant)| grant.slot)
    .collect()
}

#[test]
fn only_a_host_that_books_a_vcpu_past_its_cpus_counts_as_overcommitting() {
    // 2 CPUs at 120% book 2.4, rounded down to 2: no vCPU past them, so a job that waits holds the host as at 100.
    let at = |cpus: u32, percent: u32| {
        Settings::for_headless(
            HostFacts {
                total_bytes: 16 * GIB,
                cores: 8,
            },
            0,
        )
        .limited(&Limits {
            ci_cpus: Some(cpus),
            cpu_overcommit_percent: Some(percent),
            ..Limits::default()
        })
        .unwrap()
        .overcommits()
    };
    assert!(!at(2, 100));
    assert!(!at(2, 120));
    assert!(!at(2, 149));
    assert!(at(2, 150));
    assert!(at(8, 113));
    assert!(!at(8, 112));
}

#[test]
fn a_job_put_first_that_lacks_only_cpus_is_fitted_with_its_extra_machine() {
    // Six machines at once at most, six running with 12 vCPUs, two of them just started: a job put first may take
    // a seventh, with its 4 vCPUs on top of the CPUs it is given. On cores 100% busy, with the 8 young vCPUs at half
    // a core, that is 1200 of 1080: only the cores keep it out.
    let mut settings = gcp(200);
    settings.max_machines = Some(6);
    let total = settings.total_bytes;
    let (mut budget, _) = full_cpus(settings, 0);
    for _ in 0..2 {
        let grant = budget.claim(secs(60), G2).unwrap();
        budget.confirm(grant.slot).unwrap();
    }
    let at = 61;
    read_busy(&mut budget, at, at, total, Some(100));
    let first = cf_budget::Turn {
        first: true,
        ..cf_budget::Turn::default()
    };
    let Assigned::Waits { slot, why } = budget.assign_in_turn(secs(at), G6, first) else {
        panic!("the cf-6g put first should wait for the cores");
    };
    assert_eq!(
        why,
        Refusal::CpusBusy {
            busy_percent: Some(100)
        }
    );
    // It holds nobody up, so the host stays open; a claim would take the machine it needs, and does not pass it.
    assert_eq!(budget.level(secs(at)), Level::Open);
    assert_eq!(
        budget.claim(secs(at), G2).map(|_| ()),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    assert_eq!(budget.withdraw(slot), Ok(G6));
}

/// The case the property test found (`properties.proptest-regressions`, 496a2d1c): a headless host of 4 CPUs and
/// 16 GiB at 150%, with no busy share read, runs a cf-2g; a cf-8g of 4 vCPUs waits for CPUs alone (6 vCPUs past the
/// 4 a host with no reading lets run), its memory there.
fn cpu_waiter_on_a_small_host() -> (Budget, SlotId) {
    cpu_waiter_with(Limits::default(), (2, 2, 4))
}

/// [`cpu_waiter_on_a_small_host`] with the owner's `limits` laid over it, its cf-2g, cf-4g and cf-8g of `vcpus`.
fn cpu_waiter_with(limits: Limits, vcpus: (u32, u32, u32)) -> (Budget, SlotId) {
    let settings = Settings::for_headless(
        HostFacts {
            total_bytes: 16 * GIB,
            cores: 4,
        },
        0,
    )
    .limited(&Limits {
        cpu_overcommit_percent: Some(150),
        ..limits
    })
    .unwrap();
    assert_eq!(
        (
            settings.vcpus_of(G2),
            settings.vcpus_of(G4),
            settings.vcpus_of(G8)
        ),
        vcpus
    );
    let total = settings.total_bytes;
    let mut budget = Budget::new(settings).unwrap();
    read_busy(&mut budget, 0, 60, total, None);
    assert!(matches!(budget.assign(secs(60), G2), Assigned::Start(_)));
    let Assigned::Waits { slot, why } = budget.assign(secs(60), G8) else {
        panic!("the cf-8g should wait");
    };
    assert!(matches!(why, Refusal::CpusBusy { .. }), "{why:?}");
    assert_eq!(budget.level(secs(60)), Level::Open, "it lacks only CPUs");
    (budget, slot)
}

#[test]
fn a_job_that_waits_for_cpus_is_passed_only_by_one_that_leaves_it_its_memory() {
    let (mut budget, _) = cpu_waiter_on_a_small_host();
    // A cf-4g beside the cf-2g would leave the cf-8g short of memory, which our jobs then hold: it does not pass.
    assert_eq!(
        budget.fits(secs(60), G4),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    assert_eq!(budget.free(secs(60)).of(G4), 0);
    assert_eq!(
        budget.claim(secs(60), G4).map(|_| ()),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    // A cf-2g leaves it room, and passes; the host stays open.
    assert!(budget.claim(secs(60), G2).is_ok());
    assert_eq!(budget.level(secs(60)), Level::Open);
}

#[test]
fn a_job_that_waits_for_cpus_keeps_its_memory_for_the_hold_and_two_minutes_at_least() {
    for (hold, kept) in [(0, 120), (120, 120), (300, 300)] {
        let limits = Limits {
            hold_wait: Some(Millis::secs(hold)),
            ..Limits::default()
        };
        let (mut budget, _) = cpu_waiter_with(limits, (2, 2, 4));
        let total = budget.settings().total_bytes;
        let at = 60 + kept - 1;
        read_busy(&mut budget, 61, at, total, None);
        assert_eq!(
            budget.claim(secs(at), G4).map(|_| ()),
            Err(Refusal::AssignedFirst { waiting: 1 }),
            "a cf-4g would leave the cf-8g short of memory, {}s into a hold of {hold}s",
            kept - 1
        );
        read_busy(&mut budget, at + 1, at + 1, total, None);
        assert!(
            budget.claim(secs(at + 1), G4).is_ok(),
            "{kept}s into a hold of {hold}s it keeps no memory"
        );
    }
}

#[test]
fn a_place_whose_job_was_taken_back_keeps_no_memory_from_a_job_that_runs() {
    // GitHub took its job back and no new counts withdrew the place: four hours on, it lacks only CPUs still.
    let (mut budget, cf8g) = cpu_waiter_on_a_small_host();
    let total = budget.settings().total_bytes;
    read_busy(&mut budget, 61, 60 + 4 * 3600, total, None);
    let at = secs(60 + 4 * 3600);
    assert!(budget.claim(at, G4).is_ok(), "a cf-4g starts beside it");
    let status = budget.status(at);
    assert_eq!((status.waiting[0].slot, status.waiting[0].holds), (cf8g, false));
}

#[test]
fn a_job_in_line_behind_one_that_waits_for_cpus_starts_only_if_it_leaves_it_its_memory() {
    let (mut budget, cf8g) = cpu_waiter_on_a_small_host();
    let Assigned::Waits { slot: cf4g, .. } = budget.assign(secs(60), G4) else {
        panic!("the cf-4g should wait behind the cf-8g");
    };
    let total = budget.settings().total_bytes;
    let started: Vec<SlotId> = watch(&mut budget, 61, 61, |reading| {
        reading.available_bytes = total;
        reading.cpu_busy_percent = None;
    })
    .into_iter()
    .map(|(_, grant)| grant.slot)
    .collect();
    assert!(started.is_empty(), "the cf-4g would take the cf-8g's memory");
    assert_eq!(budget.withdraw(cf4g), Ok(G4));
    assert_eq!(budget.withdraw(cf8g), Ok(G8));
}

#[test]
fn a_job_kept_out_by_one_that_waits_for_cpus_holds_up_those_behind_it() {
    let (mut budget, cf8g) = cpu_waiter_on_a_small_host();
    let Assigned::Waits { slot: cf4g, .. } = budget.assign(secs(60), G4) else {
        panic!("the cf-4g should wait behind the cf-8g");
    };
    let Assigned::Waits { slot: cf2g, .. } = budget.assign(secs(60), G2) else {
        panic!("the cf-2g should wait behind the cf-4g");
    };
    let total = budget.settings().total_bytes;
    let started: Vec<SlotId> = watch(&mut budget, 61, 61, |reading| {
        reading.available_bytes = total;
        reading.cpu_busy_percent = None;
    })
    .into_iter()
    .map(|(_, grant)| grant.slot)
    .collect();
    assert!(
        started.is_empty(),
        "the cf-2g would pass the cf-4g that waited longer"
    );
    let whys: Vec<(SlotId, Option<Refusal>)> = budget
        .status(secs(61))
        .waiting
        .into_iter()
        .map(|waiting| (waiting.slot, waiting.why))
        .collect();
    assert_eq!(whys[1], (cf4g, Some(Refusal::AssignedFirst { waiting: 1 })));
    assert_eq!(whys[2], (cf2g, Some(Refusal::AssignedFirst { waiting: 1 })));
    assert_eq!(budget.withdraw(cf8g), Ok(G8));
}

#[test]
fn room_offered_together_leaves_a_job_that_waits_for_cpus_its_memory() {
    // A cf-2g of one vCPU: CPUs would let two more start beside the cf-2g, but two take the cf-8g's memory.
    let (budget, _) = cpu_waiter_with(
        Limits {
            vcpus: [Some(1), None, None, None],
            ..Limits::default()
        },
        (1, 2, 4),
    );
    assert!(budget.fits(secs(60), G2).is_ok());
    assert_eq!(budget.free(secs(60)).of(G2), 1);
    assert!(!budget.fits_beside(secs(60), &[G2], G2, &Default::default()));
    assert_eq!(budget.free_beside(secs(60), &[G2]).of(G2), 0);
}

#[test]
fn a_deploy_that_fits_starts_before_a_job_behind_it_that_waits_for_cpus() {
    // The deploy is ahead of the cf-8g in line: held back, it would start first the moment the CPUs come and take the
    // memory then, so it waits for nothing and the cf-8g gains nothing. It starts now.
    let (mut budget, cf8g) = cpu_waiter_on_a_small_host();
    assert_eq!(budget.fits(secs(60), Size::Deploy4), Ok(()));
    assert_eq!(budget.free_of(secs(60), Size::Deploy4), 1);
    let Assigned::Start(_) = budget.assign(secs(60), Size::Deploy4) else {
        panic!("the cf-deploy-4g should start");
    };
    // Now our machines hold the memory the cf-8g needs: it holds up those behind it for the hold, as any job that
    // waits for memory does, and lacks memory, not CPUs alone, so a slot that passes it from then on counts towards
    // room made again for its size.
    assert_eq!(
        budget.fits(secs(60), G2),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    let status = budget.status(secs(60));
    let waiter = status
        .waiting
        .iter()
        .find(|waiter| waiter.slot == cf8g)
        .expect("it waits");
    assert!(waiter.holds, "{waiter:?}");
    assert!(
        matches!(waiter.why, Some(Refusal::Memory { .. } | Refusal::Full { .. })),
        "{waiter:?}"
    );
    assert_eq!(budget.withdraw(cf8g), Ok(G8));
}

#[test]
fn a_kept_machine_and_a_job_that_waits_for_cpus_never_take_each_others_room() {
    // The small host with a cf-deploy kept and its cores idle: a cf-8g waits for the kept machine's vCPUs alone, the
    // cf-2g, the kept machine and it booking 8 of the 6 the host allows; its memory is there beside the kept machine.
    let settings = Settings::for_headless(
        HostFacts {
            total_bytes: 16 * GIB,
            cores: 4,
        },
        0,
    )
    .limited(&Limits {
        cpu_overcommit_percent: Some(150),
        deploy_reserve: [1, 0],
        ..Limits::default()
    })
    .unwrap();
    let total = settings.total_bytes;
    let mut budget = Budget::new(settings).unwrap();
    read_busy(&mut budget, 0, 60, total, Some(0));
    assert!(matches!(budget.assign(secs(60), G2), Assigned::Start(_)));
    let Assigned::Waits { slot: cf8g, why } = budget.assign(secs(60), G8) else {
        panic!("the cf-8g should wait");
    };
    assert_eq!(why, Refusal::KeptForDeploys { machines: 1 });
    assert_eq!(budget.level(secs(60)), Level::Open, "it lacks only CPUs");
    // A cf-2g finds no kept machine to take, so it would take the cf-8g's memory: it does not pass.
    assert_eq!(
        budget.fits(secs(60), G2),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    assert_eq!(budget.free_of(secs(60), G2), 0);
    // A cf-deploy takes the kept machine and leaves the cf-8g its memory.
    assert_eq!(budget.fits(secs(60), Size::Deploy2), Ok(()));
    assert!(budget.claim(secs(60), Size::Deploy2).is_ok());
    assert_eq!(budget.level(secs(60)), Level::Open, "it still lacks only CPUs");
    assert_eq!(budget.withdraw(cf8g), Ok(G8));
}

/// [`full_cpus`] at 70% busy whose host has room for a cf-2g and not for a cf-4g, and a job of `size` and `turn`
/// assigned to it, which lacks memory: our cf-2g hold it.
fn waits_for_memory(size: Size, turn: cf_budget::Turn) -> (Budget, SlotId, u64) {
    let settings = gcp(200);
    let available = settings.away.floor_bytes + settings.host_bytes(G2) + GIB;
    let (mut budget, running) = full_cpus(settings, 70);
    read_busy(&mut budget, 61, 61, available, Some(70));
    let Assigned::Waits { slot, why } = budget.assign_in_turn(secs(61), size, turn) else {
        panic!("the {size:?} should wait");
    };
    assert!(
        matches!(why, Refusal::Memory { .. } | Refusal::Full { .. }),
        "{why:?}"
    );
    assert_eq!(
        budget.fits(secs(61), G2),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    assert_eq!(running.len(), 4);
    (budget, slot, available)
}

#[test]
fn on_an_overcommitting_host_a_deploy_that_lacks_memory_holds_it_until_it_fits() {
    let (mut budget, deploy, available) = waits_for_memory(Size::Deploy4, cf_budget::Turn::default());
    let total = budget.settings().total_bytes;
    let end = 61 + 10 * (budget.settings().hold_wait.0 / 1000);
    // A cf-2g behind it fits in the memory there is: it starts the second the deploy stops holding the host.
    let (test, why) = waits(budget.assign(secs(61), G2));
    assert_eq!(why, Refusal::AssignedFirst { waiting: 1 });
    let started = read_busy_started(&mut budget, 62, end, available, Some(70));
    assert_eq!(
        started,
        [],
        "no test job starts in the memory the deploy waits for"
    );
    // Our machines give their memory back: the deploy starts the moment it fits, before the cf-2g behind it.
    let started = read_busy_started(&mut budget, end + 1, end + 1, total, Some(70));
    // The deploy's 2 vCPUs, young, leave a cf-2g room up to 65% busy: at 70 it waits for the cores, not the deploy.
    assert_eq!(started, [deploy]);
    assert_eq!(budget.line(secs(end + 1)), [test]);
}

#[test]
fn on_an_overcommitting_host_a_job_put_first_that_lacks_memory_holds_it_for_the_hold_only() {
    let turn = cf_budget::Turn {
        first: true,
        ..cf_budget::Turn::default()
    };
    let (mut budget, first, available) = waits_for_memory(G4, turn);
    let hold = budget.settings().hold_wait.0 / 1000;
    read_busy(&mut budget, 62, 61 + hold - 1, available, Some(70));
    assert_eq!(
        budget.claim(secs(61 + hold - 1), G2).map(|_| ()),
        Err(Refusal::AssignedFirst { waiting: 1 }),
        "a second before the hold ends"
    );
    read_busy(&mut budget, 61 + hold, 61 + hold, available, Some(70));
    assert!(budget.claim(secs(61 + hold), G2).is_ok(), "the hold is over");
    let status = budget.status(secs(61 + hold));
    assert_eq!((status.waiting[0].slot, status.waiting[0].holds), (first, false));
}

#[test]
fn on_an_overcommitting_host_a_deploy_that_lacks_only_cpus_closes_it_to_nobody() {
    // Eight vCPUs on the eight CPUs at 95% busy: a cf-deploy-4g has its memory, not the cores.
    let (mut budget, _) = full_cpus(gcp(200), 95);
    let total = budget.settings().total_bytes;
    let (deploy, why) = waits(budget.assign(secs(60), Size::Deploy4));
    assert_eq!(
        why,
        Refusal::CpusBusy {
            busy_percent: Some(95)
        }
    );
    let end = 60 + 10 * (budget.settings().hold_wait.0 / 1000);
    for at in 60..=end {
        read_busy(&mut budget, at, at, total, Some(95));
        if ![60, 60 + HOLD_WAIT.0 / 1000, end].contains(&at) {
            continue;
        }
        let status = budget.status(secs(at));
        assert_eq!(status.closed_by, None, "at {at}");
        assert_eq!(
            (status.waiting[0].slot, status.waiting[0].holds),
            (deploy, false),
            "at {at}"
        );
        // A cf-2g leaves it its memory: what keeps it out is the cores, as the deploy.
        assert_eq!(
            budget.fits(secs(at), G2),
            Err(Refusal::CpusBusy {
                busy_percent: Some(95)
            }),
            "at {at}"
        );
    }
    let started = read_busy_started(&mut budget, end + 1, end + SHOWN, total, Some(20));
    assert_eq!(
        started.first(),
        Some(&deploy),
        "the cores calm down: it goes first"
    );
}
