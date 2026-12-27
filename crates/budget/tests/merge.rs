//! Merge jobs (`cf-merge-2g`, `cf-merge-4g`, `cf-merge-6g`): they go before ordinary jobs, after the jobs put first and
//! the deploys, and in all else each is a job of its twin's size.

mod common;

use cf_budget::{Budget, DEFER_LIMIT, GIB, HOLD_WAIT, Refusal, Settings, Size, SlotId, Turn};
use common::*;

fn job(repo: &str) -> Turn {
    Turn {
        repo: repo.into(),
        ..Turn::default()
    }
}

/// A Mac nobody works at whose cap holds `gb`, one vCPU a machine so that the cap decides.
fn host(gb: u64) -> Settings {
    let mut settings = one_vcpu(dedicated());
    settings.away.cap_bytes = gb * GIB;
    settings.in_use = settings.away;
    settings
}

/// The jobs that start in the second after `slot` ends, at `at`.
fn after_end(budget: &mut Budget, slot: SlotId, at: u64) -> Vec<SlotId> {
    budget.release(slot).unwrap();
    watch(budget, at, at, |_| {})
        .into_iter()
        .map(|(_, grant)| grant.slot)
        .collect()
}

fn assigned(budget: &mut Budget, at: u64, size: Size, repo: &str) -> SlotId {
    waits(budget.assign_in_turn(secs(at), size, job(repo))).0
}

#[test]
fn a_full_host_with_ordinary_jobs_waiting_starts_the_merge_job_next_at_each_size() {
    for size in Size::MERGE {
        let twin = size.machine();
        let mut budget = open(host(2 * twin.vm_bytes() / GIB));
        let running = [0, 1].map(|_| starts(budget.assign_in_turn(secs(60), twin, job("acme/shop"))).slot);
        let ordinary =
            ["acme/shop", "acme/web", "acme/chat"].map(|repo| assigned(&mut budget, 60, twin, repo));
        let main = Turn {
            urgent: true,
            ..job("acme/main")
        };
        let main = waits(budget.assign_in_turn(secs(60), twin, main)).0;
        let merge = assigned(&mut budget, 60, size, "acme/shop");
        assert_eq!(
            budget.line(secs(60))[..2],
            [merge, main],
            "{size:?}: it came last"
        );
        assert_eq!(after_end(&mut budget, running[0], 61), [merge], "{size:?}");
        assert_eq!(after_end(&mut budget, running[1], 62), [main], "{size:?}");
        assert!(ordinary.iter().all(|slot| budget.line(secs(62)).contains(slot)));
    }
}

#[test]
fn a_job_put_first_and_a_deploy_still_go_before_a_merge_job() {
    let mut budget = open(host(2));
    let running = starts(budget.assign(secs(60), Size::G2)).slot;
    let ordinary = assigned(&mut budget, 60, Size::G2, "acme/shop");
    let merge = assigned(&mut budget, 60, Size::Merge2, "acme/shop");
    let deploy = assigned(&mut budget, 60, Size::Deploy2, "acme/shop");
    let gate = Turn {
        first: true,
        ..job("acme/shop")
    };
    // One put first has a machine beyond the counts: the second waits for it.
    let first = starts(budget.assign_in_turn(secs(60), Size::G2, gate.clone())).slot;
    let gate = waits(budget.assign_in_turn(secs(60), Size::G2, gate)).0;
    assert_eq!(budget.line(secs(60)), [gate, deploy, merge, ordinary]);
    budget.release(first).unwrap();
    assert_eq!(after_end(&mut budget, running, 61), [gate]);
    assert_eq!(after_end(&mut budget, gate, 62), [deploy]);
    assert_eq!(after_end(&mut budget, deploy, 63), [merge]);
    assert_eq!(after_end(&mut budget, merge, 64), [ordinary]);
}

/// A waiting ordinary job of another size never keeps out a merge job that fits, and a merge job that waits keeps out
/// no deploy.
#[test]
fn a_waiting_job_behind_never_holds_back_one_that_goes_before_it() {
    let mut budget = open(host(6));
    let running = starts(budget.assign(secs(60), Size::G2)).slot;
    assigned(&mut budget, 60, Size::G6, "acme/big");
    assert_eq!(
        budget.fits(secs(60), Size::G2),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    assert_eq!(budget.free_of(secs(60), Size::Merge2), 2);
    assert_eq!(budget.status(secs(60)).free_merges, [2, 1, 0]);
    let merge = starts(budget.assign(secs(60), Size::Merge2)).slot;

    let waiting = assigned(&mut budget, 60, Size::Merge6, "acme/shop");
    assert_eq!(
        budget.fits(secs(60), Size::Merge2),
        Err(Refusal::AssignedFirst { waiting: 1 })
    );
    starts(budget.assign(secs(60), Size::Deploy2));
    assert_eq!(budget.line(secs(60))[0], waiting);
    budget.release(running).unwrap();
    budget.release(merge).unwrap();
}

/// Machines kept for deploys are not for merge jobs, and a size a host is too small for has no twin there.
#[test]
fn a_merge_job_takes_no_machine_kept_for_deploys_and_none_the_host_never_runs() {
    let mut settings = host(6);
    settings.deploy_reserve = [1, 0];
    settings.vcpus[Size::G6.index()] = settings.away.cpus + 1;
    settings.vcpus[Size::G8.index()] = settings.away.cpus + 1;
    let mut budget = open(settings);
    starts(budget.assign(secs(60), Size::Merge4));
    let kept = Refusal::KeptForDeploys { machines: 1 };
    assert_eq!(budget.fits(secs(60), Size::Merge2), Err(kept));
    assert_eq!(
        budget.status(secs(60)).kept[0].free,
        1,
        "a merge job books none of them"
    );
    assert_eq!(budget.fits(secs(60), Size::Deploy2), Ok(()));
    let settings = budget.settings();
    assert!(settings.can_run(Size::Merge6).is_err());
    assert_eq!(settings.can_run(Size::Merge6), settings.can_run(Size::G6));
}

/// It holds the host until it fits, as a deploy does: smaller jobs would else take each piece of the room it needs. Nor
/// does room made for an ordinary size, or an ordinary job that waited long, go before it.
#[test]
fn a_waiting_merge_job_holds_the_host_until_it_fits() {
    let mut budget = open(host(6));
    let running = [Size::G2, Size::G4].map(|size| starts(budget.assign(secs(60), size)).slot);
    let ordinary = assigned(&mut budget, 60, Size::G4, "acme/shop");
    let merge = assigned(&mut budget, 61, Size::Merge6, "acme/shop");
    budget.make_room(Some(Size::G4));
    let late = 61 + (DEFER_LIMIT.0 + HOLD_WAIT.0) / 1000;
    watch(&mut budget, 62, late, |_| {});
    assert_eq!(budget.line(secs(late)), [merge, ordinary]);
    assert_eq!(after_end(&mut budget, running[1], late + 1), [], "4 GB are free");
    // Before a cf-4g go the merge job and the cf-4g that waits, with room made for the size or not.
    for (made, size, waiting) in [
        (Some(Size::G4), Size::G4, 2),
        (Some(Size::G4), Size::Merge2, 1),
        (None, Size::G2, 2),
    ] {
        budget.make_room(made);
        let first = Err(Refusal::AssignedFirst { waiting });
        assert_eq!(budget.fits(secs(late + 1), size), first, "{size:?}");
    }
    assert_eq!(budget.fits(secs(late + 1), Size::Deploy2), Ok(()));
    assert_eq!(after_end(&mut budget, running[0], late + 2), [merge]);
}

/// Room made for an ordinary size, which its job GitHub took back may come for, keeps no merge job out.
#[test]
fn room_made_for_an_ordinary_size_holds_no_merge_job_back() {
    let mut budget = open(host(6));
    starts(budget.assign(secs(60), Size::G2));
    budget.make_room(Some(Size::G6));
    let made = Err(Refusal::MakingRoom { size: Size::G6 });
    assert_eq!(budget.fits(secs(60), Size::G2), made);
    assert_eq!(budget.fits(secs(60), Size::Merge2), Ok(()));
    let free = |size| budget.free_of(secs(60), size);
    assert_eq!((free(Size::G2), free(Size::Merge2)), (0, 2));
    starts(budget.assign(secs(60), Size::Merge2));
}

/// A merge job that fits does not start past a deploy that waits for more room: it would take a piece of it.
#[test]
fn a_merge_job_that_fits_waits_behind_a_deploy_that_does_not() {
    let mut budget = open(host(6));
    let running = starts(budget.assign(secs(60), Size::G4)).slot;
    let deploy = assigned(&mut budget, 60, Size::Deploy4, "acme/shop");
    let first = Err(Refusal::AssignedFirst { waiting: 1 });
    assert_eq!(budget.fits(secs(60), Size::Merge2), first, "2 GB are free");
    let merge = assigned(&mut budget, 60, Size::Merge2, "acme/shop");
    assert_eq!(after_end(&mut budget, running, 61), [deploy, merge]);
}
