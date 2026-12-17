//! Deploy jobs (`cf-deploy`, `cf-deploy-4g`): the twin of a machine size under a label of its own. A deploy takes the
//! first turn after the jobs put first, and the owner may keep machines for deploys only
//! ([`Settings::deploy_reserve`]). With no reserve and no deploy job, nothing changes.

mod common;

use cf_budget::{
    Assigned, Budget, GIB, HostFacts, Kept, Limits, Refusal, Settings, SettingsError, Size, SlotId, Turn,
};
use common::*;
use proptest::prelude::*;

fn job(repo: &str) -> Turn {
    Turn {
        repo: repo.into(),
        ..Turn::default()
    }
}

/// A Mac nobody works at whose cap holds `machines` cf-2g machines, one vCPU each so the cap decides, keeping
/// `reserve` machines of each deploy size. A test size that never fits beside the kept machines gets more vCPUs than
/// the host has, so the host never runs it: a reserve that shuts a size out is refused at start.
fn host(machines: u64, reserve: [u32; 2]) -> Settings {
    runs_what_fits(loose_host(machines, reserve))
}

/// `settings` with each test size that never fits beside the kept machines given more vCPUs than the host has.
fn runs_what_fits(mut settings: Settings) -> Settings {
    let kept = settings.deploy_reserve.iter().sum();
    for (at, size) in Size::ALL.into_iter().enumerate() {
        if settings.can_run(size) == Err(Refusal::KeptForDeploys { machines: kept }) {
            settings.vcpus[at] = settings.away.cpus + 1;
        }
    }
    settings
}

/// [`host`] with every size it runs alone left in, whether or not it fits beside the kept machines.
fn loose_host(machines: u64, reserve: [u32; 2]) -> Settings {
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
fn a_waiting_deploy_that_does_not_fit_holds_the_host_as_any_waiting_job_does() {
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
fn a_waiting_deploy_holds_the_host_until_it_fits_and_starts_as_soon_as_it_does() {
    // 6 GB with a cf-4g running: a cf-deploy-4g does not fit, a cf-2g would.
    let mut budget = open(host(3, [0, 0]));
    let running = run(&mut budget, Size::G4, "acme/shop");
    let deploy = waits(budget.assign_in_turn(secs(60), Size::Deploy4, job("acme/hosts"))).0;
    let (test, why) = waits(budget.assign_in_turn(secs(60), Size::G2, job("acme/chat")));
    assert_eq!(why, Refusal::AssignedFirst { waiting: 1 });
    let hold = budget.settings().hold_wait.0 / 1000;
    let end = 60 + 10 * hold;
    let started = watch(&mut budget, 61, end, |reading| {
        reading.available_bytes = 64 * GIB;
    });
    assert_eq!(started, [], "nothing starts in the room the deploy needs");
    let status = budget.status(secs(end));
    let waiter = status.waiting.iter().find(|w| w.slot == deploy).unwrap();
    assert!(waiter.holds, "ten holds on, the deploy still holds the host");

    budget.release(running).unwrap();
    let started: Vec<SlotId> = watch(&mut budget, end + 1, end + 1, |_| {})
        .into_iter()
        .map(|(_, grant)| grant.slot)
        .collect();
    assert_eq!(
        started.first(),
        Some(&deploy),
        "the deploy starts the moment it fits"
    );
    // The cf-4g's 4 GB come back: the deploy takes them and the cf-2g fits beside it, in the same reading.
    assert_eq!(started, [deploy, test]);
    assert_eq!(budget.line(secs(end + 1)), []);
}

#[test]
fn room_made_for_a_size_is_never_the_kept_machine() {
    // 10 GB keeping a cf-deploy, three cf-2g running: a cf-4g fits only in the kept machine.
    let mut budget = open(host(5, [1, 0]));
    for repo in ["acme/a", "acme/b", "acme/c"] {
        run(&mut budget, Size::G2, repo);
    }
    let (cf4g, why) = waits(budget.assign_in_turn(secs(60), Size::G4, job("acme/big")));
    assert_eq!(why, Refusal::KeptForDeploys { machines: 1 });
    budget.make_room(Some(Size::G4));
    let hold = budget.settings().hold_wait.0 / 1000;
    // The loop catches kept room that stops counting only while room is made for the size; the line above, before
    // any room is made, would not.
    for at in 61..=60 + 10 * hold {
        let started = watch(&mut budget, at, at, |_| {});
        assert!(started.iter().all(|(_, grant)| grant.slot != cf4g), "at {at}");
        if at % 30 != 0 {
            continue;
        }
        let waiting = budget.status(secs(at)).waiting;
        let why = waiting
            .iter()
            .find(|waiter| waiter.slot == cf4g)
            .and_then(|waiter| waiter.why);
        assert_eq!(why, Some(Refusal::KeptForDeploys { machines: 1 }), "at {at}");
        assert_eq!(
            budget.fits(secs(at), Size::Deploy2),
            Ok(()),
            "a deploy goes before it, at {at}"
        );
    }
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
    assert!(
        Budget::new(host(5, [0, 1])).is_ok(),
        "one cf-4g machine kept of 10 GB leaves a cf-4g room beside it"
    );

    let settings = loose_host(2, [1, 1]);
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
fn a_reserve_that_shuts_out_a_size_the_host_runs_is_refused_with_the_numbers() {
    // 6 GB keeping a cf-4g machine: a cf-4g test job would never fit beside it, and its sets would go without a word.
    let settings = loose_host(3, [0, 1]);
    assert_eq!(
        settings.can_run(Size::G4),
        Err(Refusal::KeptForDeploys { machines: 1 })
    );
    let kept_bytes = settings.host_bytes(Size::G4);
    let refused = Budget::new(settings).map(|_| ()).unwrap_err();
    let SettingsError::DeployReserveShutsOut {
        machines,
        kept_bytes: said,
        size,
        why,
        cap_bytes,
        ..
    } = refused
    else {
        panic!("{refused:?}");
    };
    assert_eq!(
        (machines, said, size, why, cap_bytes),
        (1, kept_bytes, "cf-4g", "kept-for-deploys", 6 * GIB)
    );
    let text = refused.to_string();
    assert!(
        text.contains("no room for a cf-4g") && text.contains(&kept_bytes.to_string()),
        "{text}"
    );
}

/// A headless host with 4 CPUs and 7.5 GB, keeping `reserve`.
fn small_cloud_vm(reserve: [u32; 2]) -> Result<Settings, SettingsError> {
    Settings::for_headless(
        HostFacts {
            total_bytes: 15 * GIB / 2,
            cores: 4,
        },
        0,
    )
    .limited(&Limits {
        deploy_reserve: reserve,
        ..Limits::default()
    })
}

/// The size a refused reserve shuts out, and why.
fn shut_out(refused: Result<Settings, SettingsError>) -> (&'static str, &'static str) {
    match refused {
        Err(SettingsError::DeployReserveShutsOut { size, why, .. }) => (size, why),
        other => panic!("expected a reserve that shuts a size out, got {other:?}"),
    }
}

#[test]
fn on_a_small_cloud_vm_a_reserve_that_ends_other_sizes_is_refused() {
    // CI may use 2 of its CPUs, and a kept machine holds both: no test job would ever run there.
    let free = small_cloud_vm([0, 0]).unwrap();
    assert_eq!(
        [Size::G2, Size::G4].map(|size| free.can_run(size)),
        [Ok(()), Ok(())],
        "without a reserve it runs both"
    );
    for reserve in [[1, 0], [0, 1]] {
        assert_eq!(
            shut_out(small_cloud_vm(reserve)),
            ("cf-2g", "kept-for-deploys"),
            "{reserve:?}"
        );
    }
}

#[test]
fn a_reserve_of_every_machine_is_refused() {
    let at_most = |max_machines| {
        let mut settings = host(4, [1, 0]);
        settings.max_machines = Some(max_machines);
        Budget::new(settings).map(|budget| budget.settings().clone())
    };
    assert_eq!(shut_out(at_most(1)).0, "cf-2g");
    assert!(
        at_most(2).is_ok(),
        "one machine kept of two leaves one for other jobs"
    );
}

#[test]
fn a_reserve_that_leaves_a_macos_machine_no_room_is_refused() {
    // A Mac whose macOS machines take every CPU CI may use: beside a kept cf-deploy's vCPUs none would ever start.
    let mut settings = dedicated();
    settings.macos_vcpus = Some(settings.away.cpus);
    assert!(
        Budget::new(settings.clone()).is_ok(),
        "without a reserve it runs them"
    );
    settings.deploy_reserve = [1, 0];
    let refused = Budget::new(settings.clone()).map(|_| ()).unwrap_err();
    let SettingsError::DeployReserveShutsOut { size, why, .. } = refused else {
        panic!("{refused:?}");
    };
    assert_eq!((size, why), ("macOS machine", "kept-for-deploys"));
    assert!(
        refused.to_string().contains("no room for a macOS machine"),
        "{refused}"
    );

    // macOS machines of fewer vCPUs fit beside it.
    settings.macos_vcpus = Some(settings.away.cpus - 2);
    let mut budget = open(settings);
    let macos = Turn {
        macos: true,
        ..Turn::default()
    };
    assert_eq!(budget.fits_in_turn(secs(60), Size::G8, &macos), Ok(()));
    starts(budget.assign_in_turn(secs(60), Size::G8, macos));
}

#[derive(Clone, Debug)]
enum Step {
    /// A job GitHub assigned.
    Comes(Size),
    /// A claim, confirmed at once, as the daemon makes one for a job it was offered.
    Claims(Size),
    /// The room offered for a size is taken by a claim.
    Offered(Size),
    Ends(u8),
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let sizes = || prop::sample::select(vec![Size::G2, Size::G4, Size::Deploy2, Size::Deploy4]);
    prop::collection::vec(
        prop_oneof![
            3 => sizes().prop_map(Step::Comes),
            1 => sizes().prop_map(Step::Claims),
            1 => sizes().prop_map(Step::Offered),
            2 => any::<u8>().prop_map(Step::Ends),
        ],
        1..40,
    )
}

/// A Mac nobody works at with `cpus` for CI, a cap of `machines` cf-2g machines, the vCPUs of cf-2g and cf-4g, and
/// perhaps a CI memory of `ci` cf-2g machines with their overhead and a most machines at once, keeping `reserve`.
fn any_host(
    machines: u64,
    cpus: u32,
    vcpus: [u32; 2],
    ci: Option<u64>,
    max_machines: Option<u32>,
    reserve: [u32; 2],
) -> Settings {
    let mut settings = loose_host(machines, reserve);
    settings.away.cpus = cpus;
    settings.in_use = settings.away;
    settings.vcpus = [vcpus[0], vcpus[1], vcpus[1], vcpus[1]];
    settings.ci_bytes = ci.map(|ci| ci * settings.host_bytes(Size::G2));
    settings.max_machines = max_machines;
    runs_what_fits(settings)
}

/// What a set of machines books: memory, memory with each one's overhead, machines and vCPUs.
fn booked<'a>(settings: &Settings, sizes: impl Iterator<Item = &'a Size>) -> [u64; 4] {
    sizes.fold([0; 4], |[bytes, host, machines, vcpus], &size| {
        [
            bytes + size.vm_bytes(),
            host + settings.host_bytes(size),
            machines + 1,
            vcpus + u64::from(settings.vcpus_of(size)),
        ]
    })
}

proptest! {
    #![proptest_config(ProptestConfig { max_global_rejects: 100_000, ..ProptestConfig::default() })]

    /// Whatever comes, is claimed, is offered and ends on a host keeping deploy machines, under any vCPUs, CI memory
    /// and most machines: the running machines never pass the host's memory, CI memory, machines or CPUs; the other
    /// sizes never book what is kept for deploys; room offered is room a claim gets; and a deploy waits only behind
    /// another deploy, never behind a job that could wait.
    #[test]
    fn the_reserve_is_never_booked_by_another_size(
        machines in 2u64..=6,
        cpus in 2u32..=8,
        vcpus in (1u32..=3, 1u32..=4),
        ci in prop::option::of(2u64..=6),
        max_machines in prop::option::of(1u32..=6),
        reserve in (0u32..=2, 0u32..=1),
        steps in steps(),
    ) {
        let settings = any_host(machines, cpus, [vcpus.0, vcpus.1], ci, max_machines, [reserve.0, reserve.1]);
        let Ok(mut budget) = Budget::new(settings.clone()) else {
            prop_assume!(false);
            unreachable!();
        };
        let kept = std::iter::repeat_n(Size::Deploy2, reserve.0 as usize)
            .chain(std::iter::repeat_n(Size::Deploy4, reserve.1 as usize))
            .collect::<Vec<_>>();
        let reserved = booked(&settings, kept.iter());
        let host = [
            settings.away.cap_bytes,
            settings.ci_bytes.unwrap_or(u64::MAX),
            settings.max_machines.map_or(u64::MAX, u64::from),
            u64::from(settings.away.cpus),
        ];
        watch(&mut budget, 0, 60, |_| {});
        let mut running: Vec<(SlotId, Size)> = vec![];
        let mut waiting: Vec<(SlotId, Size)> = vec![];
        for (at, step) in (61u64..).zip(steps) {
            let now = secs(at);
            let deploy_waits = |waiting: &[(SlotId, Size)]| waiting.iter().any(|(_, size)| size.is_deploy());
            match step {
                Step::Comes(size) => match budget.assign_in_turn(now, size, job(&format!("acme/{at}"))) {
                    Assigned::Start(grant) => running.push((grant.slot, size)),
                    Assigned::Waits { slot, why } => {
                        prop_assert!(
                            !size.is_deploy() || !matches!(why, Refusal::AssignedFirst { .. }) || deploy_waits(&waiting),
                            "a deploy waits behind {waiting:?}"
                        );
                        waiting.push((slot, size));
                    }
                    Assigned::Never(_) => {}
                },
                Step::Claims(size) => match budget.claim(now, size) {
                    Ok(grant) => {
                        budget.confirm(grant.slot).unwrap();
                        running.push((grant.slot, size));
                    }
                    Err(why) => prop_assert!(
                        !size.is_deploy() || !matches!(why, Refusal::AssignedFirst { .. }) || deploy_waits(&waiting),
                        "a deploy's claim is told to wait behind {waiting:?}"
                    ),
                },
                Step::Offered(size) => {
                    if budget.free_of(now, size) > 0 {
                        let grant = budget.claim(now, size);
                        prop_assert!(grant.is_ok(), "{size:?} was offered and refused: {grant:?}");
                        let grant = grant.unwrap();
                        budget.confirm(grant.slot).unwrap();
                        running.push((grant.slot, size));
                    }
                }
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
            let all = booked(&settings, running.iter().map(|(_, size)| size));
            let others = booked(&settings, running.iter().map(|(_, size)| size).filter(|size| !size.is_deploy()));
            for (((all, others), reserved), host) in all.into_iter().zip(others).zip(reserved).zip(host) {
                prop_assert!(all <= host, "{all} booked of {host}: {running:?}");
                prop_assert!(
                    others + reserved <= host,
                    "{others} booked by other sizes and {reserved} kept of {host}: {running:?}"
                );
            }
            for waiter in budget.status(now).waiting {
                prop_assert!(
                    !waiter.size.is_deploy()
                        || !matches!(waiter.why, Some(Refusal::AssignedFirst { .. }))
                        || waiting.iter().any(|(slot, size)| *slot != waiter.slot && size.is_deploy()),
                    "a waiting deploy is held behind {waiting:?}: {:?}", waiter.why
                );
            }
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
                Step::Claims(size) | Step::Offered(size) => match budget.claim(secs(at), size) {
                    Ok(grant) => {
                        budget.confirm(grant.slot).unwrap();
                        running.push(grant.slot);
                    }
                    Err(why) => prop_assert_ne!(why.name(), "kept-for-deploys"),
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
    let settings = host(7, [0, 2]);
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
    let settings = loose_host(5, [0, 1]);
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
