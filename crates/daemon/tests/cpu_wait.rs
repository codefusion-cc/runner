//! The CPU wait of a host that overcommits, from the vm-hosts' readings to the budget: each machine's wait for the
//! host's CPUs, with when its vm-host read it, reaches the budget at every look, and a machine past the CPUs waits
//! while the machines wait too long for them.

mod support;

use cf_budget::{GIB, Millis, Size};
use cf_daemon::PASSED_LIMIT;
use cf_daemon::Reach;
use cf_daemon::names::job_name;
use cf_daemon::testing::pass;
use cf_daemon::{Claim, Slots};
use cf_guest_proto::Psi;
use support::world::World;

/// A host of 8 CPUs and 64 GB, all for CI, a cf-2g of 2 vCPUs, booking up to 16 vCPUs, its cores idle, with four
/// cf-2g machines on its 8 CPUs.
async fn four_on_eight() -> (World, Vec<String>) {
    let mut vcpus = [None; 4];
    vcpus[Size::G2.index()] = Some(2);
    let settings = cf_budget::Settings::for_headless(
        cf_budget::HostFacts {
            total_bytes: 64 * GIB,
            cores: 8,
        },
        0,
    )
    .limited(&cf_budget::Limits {
        ci_cpus: Some(8),
        vcpus,
        cpu_overcommit_percent: Some(200),
        ..cf_budget::Limits::default()
    })
    .expect("settings");
    let mut w = World::on(settings);
    w.m.with_host(|host| host.set(|r| r.cpu_busy_percent = Some(0)));
    let mut jobs = Vec::new();
    for _ in 0..4 {
        let runner = w.running_sized(Size::G2).await;
        jobs.push(job_name(&runner).to_string());
    }
    // Past the time in which a new machine's wait is its boot's.
    pass(&w.m, 21);
    (w, jobs)
}

/// Every machine's vm-host publishes `some` now, as of the budget's clock, and the look after reads it.
fn publish(w: &World, jobs: &[String], some: u32) {
    let at = w.m.now().elapsed.0;
    for job in jobs {
        w.parts.vms.host_cpu_wait(job, Psi { some, full: 0 }, at);
    }
    pass(&w.m, 1);
}

#[tokio::test]
async fn the_machines_wait_reaches_the_budget_and_stops_a_machine_past_the_cpus_until_it_falls() {
    let (w, jobs) = four_on_eight().await;
    assert_eq!(w.m.snapshot().room(Size::G2).why, None, "idle, a fifth fits");
    assert_eq!(w.m.snapshot().budget.cpu_wait, None, "no machine said");

    publish(&w, &jobs, 6000);
    pass(&w.m, 9);
    // The same state looked at for 9 s is one reading; a second is needed.
    assert_eq!(w.m.snapshot().budget.cpu_wait, None);
    publish(&w, &jobs, 6000);
    // The budget closes at its next look, as it reads the host.
    pass(&w.m, 1);
    let snapshot = w.m.snapshot();
    assert_eq!(snapshot.budget.cpu_wait, Some(6000));
    assert_eq!(
        snapshot.budget.cpu_wait_limit_percent, 35,
        "closed, it opens at 35%"
    );
    assert_eq!(snapshot.room(Size::G2).why, Some("cpus-waiting"));
    // A deploy is held to the busy rule only: on these idle cores the console's sizes give it room.
    for deploy in Size::DEPLOY {
        assert_eq!(snapshot.room(deploy).why, None, "{deploy:?}");
    }
    // A merge job is held to the wait as an ordinary one is.
    for merge in Size::MERGE {
        assert_eq!(snapshot.room(merge).why, Some("cpus-waiting"), "{merge:?}");
    }

    // The wait falls under the limit of 40% but not 5 points under it: the host stays closed.
    pass(&w.m, 8);
    publish(&w, &jobs, 0);
    let snapshot = w.m.snapshot();
    assert_eq!(snapshot.budget.cpu_wait, Some(4000));
    assert_eq!(snapshot.room(Size::G2).why, Some("cpus-waiting"));
    // At the next publish the mean is 20%: the room is back, and the limit is 40% again.
    pass(&w.m, 8);
    publish(&w, &jobs, 0);
    pass(&w.m, 1);
    let snapshot = w.m.snapshot();
    assert_eq!(snapshot.budget.cpu_wait, Some(2000));
    assert_eq!(snapshot.budget.cpu_wait_limit_percent, 40);
    assert_eq!(snapshot.room(Size::G2).why, None);
}

#[tokio::test]
async fn a_vm_host_that_stops_publishing_stops_nothing_for_long() {
    let (w, jobs) = four_on_eight().await;
    publish(&w, &jobs, 9000);
    pass(&w.m, 9);
    publish(&w, &jobs, 9000);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("cpus-waiting"));
    // The vm-hosts answer with the same state, its readings growing old: no word once fewer than two are fresh.
    pass(&w.m, 18);
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("cpus-waiting"), "29 s");
    pass(&w.m, 2);
    assert_eq!(w.m.snapshot().budget.cpu_wait, None);
    assert_eq!(w.m.snapshot().room(Size::G2).why, None);
}

#[tokio::test]
async fn a_reading_without_its_time_is_no_word() {
    let (w, jobs) = four_on_eight().await;
    // A vm-host from before says how long its machine waited, but not when it read it.
    for job in &jobs {
        w.parts.vms.usage(job, GIB, GIB);
        w.parts.vms.strain(
            job,
            100,
            Default::default(),
            Psi {
                some: 10_000,
                full: 0,
            },
        );
    }
    pass(&w.m, 11);
    assert_eq!(w.m.snapshot().budget.cpu_wait, None);
    assert_eq!(w.m.snapshot().room(Size::G2).why, None);
}

#[tokio::test]
async fn a_job_kept_out_by_the_wait_makes_no_room_and_offers_no_place() {
    let (w, jobs) = four_on_eight().await;
    publish(&w, &jobs, 9000);
    pass(&w.m, 9);
    publish(&w, &jobs, 9000);
    // The console names the size whose job the wait keeps out, a cf-4g, larger than every machine that runs: room
    // made for it would hold the cf-2g back.
    w.m.make_room_for(Some(Size::G4));
    let ticket = match w.m.claim(Size::G4, None) {
        Claim::Waits { ticket, why } => {
            assert_eq!(why, "cpus-waiting");
            ticket
        }
        other => panic!("expected a job that waits, got {other:?}"),
    };
    pass(&w.m, 1);
    // Room made would free no CPUs: no size is held back for it, and no place is offered for one more.
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("cpus-waiting"));
    assert!(!w.m.offers_place(Size::G4, Reach::Alone));
    // Nor is its size passed: past `PASSED_LIMIT`, the wait still over its limit, no room is made again for it.
    let mut waited = 1;
    while Millis::secs(waited) <= PASSED_LIMIT {
        publish(&w, &jobs, 9000);
        pass(&w.m, 9);
        waited += 10;
    }
    assert_eq!(w.m.snapshot().room(Size::G2).why, Some("cpus-waiting"));
    assert!(!w.m.offers_place(Size::G4, Reach::Alone));
    w.m.withdraw(ticket);
}

/// What the host decides with a machine's disk figures present, at any value: the budget's account, whether it is
/// open and why, each size's room and the answer to a claim. The figures only measure; none of them reaches a decision.
async fn decisions_with(figures: Option<(u64, u64, Psi)>) -> String {
    let (w, jobs) = four_on_eight().await;
    if let Some((read, written, host_io)) = figures {
        for job in &jobs {
            w.parts.vms.disk(job, read, written);
            w.parts.vms.host_io(job, host_io);
        }
    }
    // The figures are in the same states the vm-hosts publish their CPU wait with, read at the same looks.
    publish(&w, &jobs, 2000);
    publish(&w, &jobs, 2000);
    let snapshot = w.m.snapshot();
    let rooms: Vec<String> = Size::ALL
        .iter()
        .map(|size| format!("{:?}", snapshot.room(*size)))
        .collect();
    let claim = w.m.claim(Size::G2, None);
    format!(
        "{:?}\n{} {:?}\n{rooms:?}\n{:?}",
        snapshot.budget, snapshot.open, snapshot.reason, claim
    )
}

#[tokio::test]
async fn no_disk_figure_changes_what_the_host_admits() {
    let without = decisions_with(None).await;
    let psi = |some, full| Psi { some, full };
    for figures in [
        (0, 0, psi(0, 0)),
        (1, 1, psi(1, 1)),
        (5 << 30, 40 << 30, psi(9900, 6150)),
        (u64::MAX, u64::MAX, psi(10_000, 10_000)),
    ] {
        assert_eq!(decisions_with(Some(figures)).await, without, "{figures:?}");
    }
}
