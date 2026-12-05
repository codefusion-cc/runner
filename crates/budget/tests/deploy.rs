//! Deploy jobs (`cf-deploy`, `cf-deploy-4g`): the twin of a machine size under a label of its own. A deploy takes the
//! first turn after the jobs put first, and the owner may keep machines for deploys only
//! ([`Settings::deploy_reserve`]). With no reserve and no deploy job, nothing changes.

mod common;

use cf_budget::{Assigned, Budget, Kept, Refusal, Settings, SettingsError, Size, SlotId, Turn};
use common::*;
use proptest::prelude::*;

fn job(repo: &str) -> Turn {
    Turn {
        repo: repo.into(),
        ..Turn::default()
    }
}

/// A Mac nobody works at whose cap holds `machines` cf-2g machines, one vCPU each so the cap decides, keeping
/// `reserve` machines of each deploy size.
fn host(machines: u64, reserve: [u32; 2]) -> Settings {
    let mut settings = one_vcpu(dedicated());
    settings.away.cap_bytes = machines * Size::G2.vm_bytes();
    settings.in_use = settings.away;
    settings.deploy_reserve = reserve;
    settings
}

fn run(budget: &mut Budget, size: Size, repo: &str) -> SlotId {
    starts(budget.assign_in_turn(secs(60), size, job(repo))).slot
}

#[test]
fn a_deploy_and_a_test_job_wait_with_room_for_one_and_the_deploy_starts() {
    let mut budget = open(host(2, [0, 0]));
    let running = [
        run(&mut budget, Size::G2, "acme/shop"),
        run(&mut budget, Size::G2, "acme/web"),
    ];
    let test = waits(budget.assign_in_turn(secs(60), Size::G2, job("acme/chat"))).0;
    let deploy = waits(budget.assign_in_turn(secs(60), Size::Deploy2, job("acme/hosts"))).0;
    assert_eq!(
        budget.line(secs(60)),
        [deploy, test],
        "the deploy came later and goes first"
    );

    budget.release(running[0]).unwrap();
    let started: Vec<SlotId> = watch(&mut budget, 61, 61, |_| {})
        .into_iter()
        .map(|(_, grant)| grant.slot)
        .collect();
    assert_eq!(started, [deploy]);
    assert_eq!(
        budget
            .status(secs(61))
            .waiting
            .iter()
            .map(|w| w.slot)
            .collect::<Vec<_>>(),
        [test]
    );
}

#[test]
fn a_waiting_job_of_another_size_never_holds_back_a_deploy_that_fits() {
    // 6 GB: a cf-2g runs and a cf-6g waits for it, so no cf-2g test job starts; a deploy does.
    let mut budget = open(host(3, [0, 0]));
    run(&mut budget, Size::G2, "acme/shop");
    let (_, why) = waits(budget.assign_in_turn(secs(60), Size::G6, job("acme/big")));
    assert!(
        matches!(why, Refusal::Full { .. } | Refusal::Memory { .. }),
        "{why:?}"
    );
    assert_eq!(
        budget.fits(secs(60), Size::G2),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    assert_eq!(budget.free_of(secs(60), Size::G2), 0);
    assert_eq!(budget.free_of(secs(60), Size::Deploy2), 2);

    starts(budget.assign_in_turn(secs(60), Size::Deploy2, job("acme/hosts")));
}

#[test]
fn a_waiting_deploy_that_does_not_fit_holds_the_host_as_a_first_turn_does() {
    let mut budget = open(host(2, [0, 0]));
    run(&mut budget, Size::G2, "acme/shop");
    run(&mut budget, Size::G2, "acme/web");
    let deploy = waits(budget.assign_in_turn(secs(60), Size::Deploy2, job("acme/hosts"))).0;
    let (test, why) = waits(budget.assign_in_turn(secs(60), Size::G2, job("acme/chat")));
    assert_eq!(why, Refusal::AssignedFirst { waiting: 1 });
    assert_eq!(budget.free_of(secs(60), Size::Deploy2), 0);
    assert_eq!(budget.line(secs(60)), [deploy, test]);
}

#[test]
fn room_for_the_reserve_only_turns_a_test_job_away_and_starts_a_deploy() {
    let mut budget = open(host(2, [1, 0]));
    run(&mut budget, Size::G2, "acme/shop");
    assert_eq!(
        budget.fits(secs(60), Size::G2),
        Err(Refusal::KeptForDeploys { machines: 1 })
    );
    assert_eq!(Refusal::KeptForDeploys { machines: 1 }.name(), "kept-for-deploys");
    assert_eq!(budget.free(secs(60)).of(Size::G2), 0);
    assert_eq!(budget.free_of(secs(60), Size::Deploy2), 1);
    let (test, why) = waits(budget.assign_in_turn(secs(60), Size::G2, job("acme/chat")));
    assert_eq!(why, Refusal::KeptForDeploys { machines: 1 });

    let deploy = starts(budget.assign_in_turn(secs(60), Size::Deploy2, job("acme/hosts")));
    let status = budget.status(secs(60));
    assert_eq!(
        status.kept,
        [Kept {
            size: Size::Deploy2,
            count: 1,
            free: 0
        }]
    );
    assert_eq!(status.waiting.iter().map(|w| w.slot).collect::<Vec<_>>(), [test]);
    assert_eq!(budget.slots(), 2, "no machine beyond the cap");
    budget.release(deploy.slot).unwrap();
    assert_eq!(
        watch(&mut budget, 61, 70, |_| {}),
        [],
        "the test job still finds the slot kept"
    );
}

#[test]
fn a_running_deploy_books_the_reserve_before_the_rest() {
    let mut budget = open(host(3, [1, 0]));
    run(&mut budget, Size::Deploy2, "acme/hosts");
    assert_eq!(
        budget.status(secs(60)).kept,
        [Kept {
            size: Size::Deploy2,
            count: 1,
            free: 0
        }]
    );
    run(&mut budget, Size::G2, "acme/shop");
    run(&mut budget, Size::G2, "acme/web");
    assert!(matches!(
        budget.fits(secs(60), Size::G2),
        Err(Refusal::Full { .. })
    ));
}

#[test]
fn a_smaller_deploy_may_take_a_larger_kept_machine_and_a_larger_never_counts_on_a_smaller() {
    // 8 GB keeping one cf-4g machine; a cf-4g test job runs.
    let mut budget = open(host(4, [0, 1]));
    run(&mut budget, Size::G4, "acme/shop");
    assert_eq!(
        budget.fits(secs(60), Size::G2),
        Err(Refusal::KeptForDeploys { machines: 1 })
    );
    starts(budget.assign_in_turn(secs(60), Size::Deploy2, job("acme/hosts")));
    assert_eq!(
        budget.status(secs(60)).kept,
        [Kept {
            size: Size::Deploy4,
            count: 1,
            free: 0
        }]
    );

    // 6 GB keeping one cf-2g machine; a cf-2g test job runs: 2 GB left beside the kept one, not 4.
    let mut budget = open(host(3, [1, 0]));
    run(&mut budget, Size::G2, "acme/shop");
    assert_eq!(budget.fits(secs(60), Size::Deploy2), Ok(()));
    let (_, why) = waits(budget.assign_in_turn(secs(60), Size::Deploy4, job("acme/hosts")));
    assert_eq!(why, Refusal::KeptForDeploys { machines: 1 });
}

#[test]
fn what_a_smaller_deploy_leaves_of_a_larger_kept_machine_stays_kept() {
    // 10 GB keeping one cf-4g machine: a cf-deploy in it leaves 2 GB of it kept, so one cf-4g test job runs, not two,
    // and none is left over the kept machine once the deploy ends.
    let mut budget = open(host(5, [0, 1]));
    let deploy = run(&mut budget, Size::Deploy2, "acme/hosts");
    run(&mut budget, Size::G4, "acme/shop");
    assert_eq!(
        budget.fits(secs(60), Size::G4),
        Err(Refusal::KeptForDeploys { machines: 1 })
    );
    assert_eq!(
        budget.fits(secs(60), Size::Deploy2),
        Ok(()),
        "a second deploy beside the first"
    );
    budget.release(deploy).unwrap();
    assert_eq!(
        budget.fits(secs(60), Size::G4),
        Err(Refusal::KeptForDeploys { machines: 1 })
    );
}

#[test]
fn two_deploys_with_one_kept_machine_the_second_waits_its_turn_and_nothing_is_booked_twice() {
    let mut budget = open(host(2, [1, 0]));
    run(&mut budget, Size::G2, "acme/shop");
    let first = starts(budget.assign_in_turn(secs(60), Size::Deploy2, job("acme/hosts")));
    let (second, why) = waits(budget.assign_in_turn(secs(60), Size::Deploy2, job("acme/infra")));
    assert!(matches!(why, Refusal::Full { .. }), "{why:?}");
    let (test, why) = waits(budget.assign_in_turn(secs(60), Size::G2, job("acme/chat")));
    assert_eq!(
        why,
        Refusal::AssignedFirst { waiting: 1 },
        "the waiting deploy holds the host"
    );
    assert_eq!(budget.slots(), 2);

    budget.release(first.slot).unwrap();
    let started: Vec<SlotId> = watch(&mut budget, 61, 61, |_| {})
        .into_iter()
        .map(|(_, grant)| grant.slot)
        .collect();
    assert_eq!(started, [second]);
    assert_eq!(budget.line(secs(61)), [test]);
    assert_eq!(budget.slots(), 2);
}

#[test]
fn with_no_reserve_a_deploy_is_its_twin_and_nothing_is_kept() {
    let mut budget = open(host(4, [0, 0]));
    run(&mut budget, Size::G2, "acme/shop");
    let status = budget.status(secs(60));
    assert_eq!(status.kept, []);
    assert_eq!(
        status.free_deploys,
        [status.free.of(Size::G2), status.free.of(Size::G4)]
    );
    assert_eq!(status.free.of(Size::G2), 3);
    assert_eq!(budget.settings().can_run(Size::G2), Ok(()));
}

#[test]
fn a_reserve_the_host_never_holds_is_refused_with_the_numbers() {
    let settings = host(2, [0, 1]);
    assert!(Budget::new(settings).is_ok(), "one cf-4g machine fits 4 GB");

    let settings = host(2, [1, 1]);
    let kept_bytes = settings.host_bytes(Size::G2) + settings.host_bytes(Size::G4);
    let refused = Budget::new(settings).map(|_| ()).unwrap_err();
    let SettingsError::DeployReserve {
        machines,
        kept_bytes: said,
        kept_cpus,
        cap_bytes,
        ..
    } = refused
    else {
        panic!("{refused:?}");
    };
    assert_eq!(
        (machines, said, kept_cpus, cap_bytes),
        (2, kept_bytes, 2, 4 * cf_budget::GIB)
    );
    let text = refused.to_string();
    assert!(
        text.contains("keeps 2 machines") && text.contains(&kept_bytes.to_string()),
        "{text}"
    );
}

#[test]
fn a_size_only_the_reserve_keeps_out_is_never_offered() {
    // 6 GB keeping a cf-4g machine: a cf-4g test job never fits beside it.
    let settings = host(3, [0, 1]);
    assert_eq!(
        settings.can_run(Size::G4),
        Err(Refusal::KeptForDeploys { machines: 1 })
    );
    assert_eq!(settings.can_run(Size::G2), Ok(()));
    assert_eq!(settings.can_run(Size::Deploy4), Ok(()));
}

#[derive(Clone, Debug)]
enum Step {
    Comes(Size),
    Ends(u8),
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let sizes = prop::sample::select(vec![Size::G2, Size::G4, Size::Deploy2, Size::Deploy4]);
    prop::collection::vec(
        prop_oneof![3 => sizes.prop_map(Step::Comes), 2 => any::<u8>().prop_map(Step::Ends)],
        1..40,
    )
}

proptest! {
    /// Whatever comes and ends on a host keeping deploy machines: the running machines never pass the cap, and the
    /// other sizes never book the room kept for deploys, whatever deploys run.
    #[test]
    fn the_reserve_is_never_booked_by_another_size(
        machines in 2u64..=5,
        reserve in (0u32..=2, 0u32..=1),
        steps in steps(),
    ) {
        let settings = host(machines, [reserve.0, reserve.1]);
        let cap = settings.away.cap_bytes;
        let reserved = u64::from(reserve.0) * Size::Deploy2.vm_bytes() + u64::from(reserve.1) * Size::Deploy4.vm_bytes();
        let Ok(mut budget) = Budget::new(settings.clone()) else {
            prop_assume!(false);
            unreachable!();
        };
        watch(&mut budget, 0, 60, |_| {});
        let mut running: Vec<(SlotId, Size)> = vec![];
        let mut waiting: Vec<(SlotId, Size)> = vec![];
        for (at, step) in (61u64..).zip(steps) {
            match step {
                Step::Comes(size) => match budget.assign_in_turn(secs(at), size, job(&format!("acme/{at}"))) {
                    Assigned::Start(grant) => running.push((grant.slot, size)),
                    Assigned::Waits { slot, .. } => waiting.push((slot, size)),
                    Assigned::Never(_) => {}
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
            let booked: u64 = running.iter().map(|(_, size)| size.vm_bytes()).sum();
            let others: u64 = running
                .iter()
                .filter(|(_, size)| !size.is_deploy())
                .map(|(_, size)| size.vm_bytes())
                .sum();
            prop_assert!(booked <= cap, "{booked} booked of {cap}");
            prop_assert!(others + reserved <= cap, "{others} booked by other sizes and {reserved} kept of {cap}: {running:?}");
            prop_assert_eq!(budget.slots(), running.len());
        }
    }

    /// With no reserve, no decision names it and no machine is kept.
    #[test]
    fn with_no_reserve_nothing_is_ever_kept(machines in 2u64..=5, steps in steps()) {
        let mut budget = open(host(machines, [0, 0]));
        let mut running: Vec<SlotId> = vec![];
        for (at, step) in (61u64..).zip(steps) {
            match step {
                Step::Comes(size) => match budget.assign_in_turn(secs(at), size, job("acme/shop")) {
                    Assigned::Start(grant) => running.push(grant.slot),
                    Assigned::Waits { why, .. } | Assigned::Never(why) => {
                        prop_assert_ne!(why.name(), "kept-for-deploys");
                    }
                },
                Step::Ends(n) => {
                    if !running.is_empty() {
                        budget.release(running.remove(usize::from(n) % running.len())).unwrap();
                    }
                }
            }
            running.extend(watch(&mut budget, at, at, |_| {}).into_iter().map(|(_, grant)| grant.slot));
            prop_assert_eq!(budget.status(secs(at)).kept, vec![]);
        }
    }
}

#[test]
fn a_deploy_never_waits_for_machines_kept_for_deploys_like_it_when_memory_runs_short() {
    // Two cf-4g machines kept, and the person's apps leave memory for one machine alone: a deploy starts in it, and
    // a cf-2g test job does not.
    let settings = host(5, [0, 2]);
    let available = settings.away.floor_bytes + settings.host_bytes(Size::G4) + cf_budget::GIB / 2;
    let mut budget = open(settings);
    read_busy(&mut budget, 61, 70, available, None);
    let (_, why) = waits(budget.assign_in_turn(secs(70), Size::G2, job("acme/shop")));
    assert_eq!(why, Refusal::KeptForDeploys { machines: 2 });
    starts(budget.assign_in_turn(secs(70), Size::Deploy4, job("acme/hosts")));
}

#[test]
fn a_size_that_fits_once_our_machines_end_counts_the_machines_kept_for_deploys() {
    // 10 GB keeping a cf-4g machine, and memory for a cf-8g alone: it would fit with nothing kept, and never does.
    let settings = host(5, [0, 1]);
    let available = settings.away.floor_bytes + settings.host_bytes(Size::G8) + cf_budget::GIB / 2;
    assert_eq!(
        cf_budget::admit(&settings, &settings.away, available, &[], Size::G8),
        Ok(())
    );
    assert_eq!(
        cf_budget::admit_alone(&settings, &settings.away, available, Size::G8),
        Err(Refusal::KeptForDeploys { machines: 1 })
    );
    assert_eq!(
        cf_budget::admit_alone(&settings, &settings.away, available, Size::Deploy4),
        Ok(())
    );
}
