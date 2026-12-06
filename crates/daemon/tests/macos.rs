//! macOS jobs (`cf-macos-gpu`): their machine runs the store's image, and a Mac runs at most the `macos` settings'
//! `max_jobs` of them at once, never past Apple's two, until the machine is gone. Every other job is as before.

mod support;

use cf_budget::GIB;
use cf_budget::Refusal as BudgetRefusal;
use cf_daemon::MachineConfig;
use cf_daemon::Reach;
use cf_daemon::names::job_name;
use cf_daemon::testing::pass;
use cf_daemon::{Capped, Claim, EventKind, Slots};
use cf_guest_proto::StopReason;
use cf_guest_proto::Workload;
use cf_vmhost::macos::{MacOsSettings, MacWaits};
use cf_vmhost::{End, GuestKind, JobRequest};
use std::path::PathBuf;
use std::time::Duration;
use support::world::{SIZE, World};

const MACOS_FULL: &str = "macos-full";

fn settings(max_jobs: usize) -> MacOsSettings {
    MacOsSettings {
        store: PathBuf::from("/Volumes/External/codefusion-runner/macos"),
        image: "v1".into(),
        image_sha256: "ab".repeat(32),
        max_jobs,
    }
}

/// A Mac with room for three machines and these macOS settings.
fn world(macos: Option<MacOsSettings>) -> World {
    let mut w = World::new(3);
    w.m = w.parts.machines_with(|config| config.macos = macos);
    w
}

fn last_start(w: &World) -> JobRequest {
    w.parts
        .vms
        .started()
        .last()
        .cloned()
        .expect("a machine was started")
}

#[tokio::test]
async fn a_macos_jobs_machine_runs_the_stores_image_and_holds_its_place_until_it_is_gone() {
    let mut w = world(Some(settings(1)));
    let ticket =
        w.m.reserve_capped(SIZE, Capped::MacOs)
            .expect("room for a macOS job");
    let Claim::Start(ticket) = w.m.claim(SIZE, Some(ticket)) else {
        panic!("the promise is claimed");
    };
    let runner = w.start_on(ticket).await.expect("the machine starts");
    let request = last_start(&w);
    assert_eq!(request.guest, GuestKind::MacOs);
    assert_eq!(request.image, "v1", "the store's image, not the Linux one");
    assert_eq!(request.macos_store, Some(settings(1).store));
    assert!(!request.docker && request.trusted.is_none() && request.env.is_empty());
    assert!(matches!(request.workload, Workload::ActionsRunner { .. }));
    assert!(request.check().is_ok(), "the vm-host takes it");
    assert_eq!(
        w.parts.store.load().iter().filter(|record| record.macos).count(),
        1,
        "the record says which machine runs macOS"
    );
    pass(&w.m, 2);
    assert_eq!(
        w.m.capped_room(Capped::MacOs),
        0,
        "a running macOS job holds the place"
    );
    assert_eq!(
        w.m.reserve_capped(SIZE, Capped::MacOs)
            .map_err(|refusal| refusal.0),
        Err(MACOS_FULL.to_string())
    );
    assert!(w.m.reserve(SIZE).is_ok(), "a Linux job still fits");

    w.parts.vms.end(job_name(&runner), End::Ok);
    w.github(EventKind::Completed, &runner, "succeeded");
    pass(&w.m, 2);
    assert_eq!(
        w.m.capped_room(Capped::MacOs),
        1,
        "the place is free once the machine is gone"
    );
}

#[tokio::test]
async fn the_cap_is_the_settings_max_jobs_and_never_more_than_apples_two() {
    for (max_jobs, room) in [(1, 1), (2, 2), (3, 2)] {
        let w = world(Some(settings(max_jobs)));
        assert_eq!(w.m.capped_room(Capped::MacOs), room, "max_jobs {max_jobs}");
        for _ in 0..room {
            w.m.reserve_capped(SIZE, Capped::MacOs).expect("within the cap");
        }
        assert_eq!(
            w.m.reserve_capped(SIZE, Capped::MacOs)
                .map_err(|refusal| refusal.0),
            Err(MACOS_FULL.to_string()),
            "max_jobs {max_jobs}"
        );
    }
    assert_eq!(BudgetRefusal::MacOs { cap: 2 }.name(), MACOS_FULL);
}

#[tokio::test]
async fn a_host_without_macos_settings_takes_no_macos_job_and_its_other_jobs_are_linux_as_before() {
    let mut w = world(None);
    assert_eq!(w.m.capped_room(Capped::MacOs), 0);
    assert_eq!(
        w.m.reserve_capped(SIZE, Capped::MacOs)
            .map_err(|refusal| refusal.0),
        Err(MACOS_FULL.to_string())
    );
    w.start().await;
    let plain = last_start(&w);
    assert_eq!(
        (plain.guest, plain.macos_store.clone(), plain.image.as_str()),
        (GuestKind::Linux, None, "2026.10.1")
    );
    let json = serde_json::to_value(&plain).expect("json");
    assert!(
        json.get("guest").is_none() && json.get("macos_store").is_none(),
        "{json}"
    );

    // On a host with macOS settings, a job that asked for no macOS is Linux all the same.
    let mut w = world(Some(settings(2)));
    w.start().await;
    let plain = last_start(&w);
    assert_eq!(
        (plain.guest, plain.macos_store.clone(), plain.image.as_str()),
        (GuestKind::Linux, None, "2026.10.1")
    );
    assert!(w.parts.store.load().iter().all(|record| !record.macos));
}

/// A stop gives the vm-host the job's grace and the stop's slack before it is killed: in that time it asks the guest
/// to shut down, stops the machine, kills its process and removes the job's folder, the registration in it too.
#[test]
fn the_daemon_kills_a_macos_vm_host_only_after_it_had_its_waits_a_kill_and_the_folders_removal() {
    for hours in [1, 6, 72] {
        let deadline = Duration::from_secs(hours * 3600);
        let vm = cf_vmhost::Limits::for_deadline(deadline);
        let waits = MacWaits::of(&vm);
        let daemon = MachineConfig::new("mac-1", "2026.10.1", "boot", deadline).limits;
        let killed_at = Duration::from_millis(daemon.grace.0 + daemon.stop.0);
        // The vm-host kills a machine that hangs in its stop at once; `vm.kill` is left for that and the removal.
        let done_by = waits.request + waits.stop + vm.kill;
        assert!(
            done_by <= killed_at,
            "{hours} h: the vm-host is done by {done_by:?}, the daemon kills it at {killed_at:?}"
        );
        assert!(
            waits.request >= vm.deadline_grace,
            "the guest gets a Linux job's grace"
        );
        // At its deadline the vm-host ends the job well before the daemon's own backstop.
        assert!(deadline + done_by < Duration::from_millis(daemon.job.0));
    }
}

/// A store with image `v1` whose disk and auxiliary storage are this large (sparse: they take no disk here).
fn store_of(disk: u64, aux: u64) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let image = cf_vmhost::macos::MacStore::new(dir.path()).image("v1");
    std::fs::create_dir_all(&image).unwrap();
    for (name, bytes) in [(cf_vmhost::macos::DISK, disk), (cf_vmhost::macos::AUX, aux)] {
        std::fs::File::create(image.join(name))
            .unwrap()
            .set_len(bytes)
            .unwrap();
    }
    dir
}

fn free(w: &World, bytes: u64) {
    w.m.with_host(|host| host.set(|r| r.disk_free_bytes = bytes));
    pass(&w.m, 61);
}

/// Each clone may grow to its image's whole size on the store's volume: a macOS job starts only with that free above
/// the hold, and a second one only with room for what the first may still grow by, too.
#[tokio::test]
async fn a_macos_job_starts_only_with_its_images_whole_size_free_above_the_hold() {
    let store = store_of(10 * GIB, GIB);
    let mut w = world(Some(MacOsSettings {
        store: store.path().to_path_buf(),
        ..settings(2)
    }));
    let hold = w.m.settings().disk_hold_bytes;
    free(&w, hold + 11 * GIB - 1);
    assert_eq!(
        w.m.reserve_capped(SIZE, Capped::MacOs)
            .map(|_| ())
            .map_err(|refusal| refusal.0),
        Err("disk".to_string())
    );
    assert!(w.m.reserve(SIZE).is_ok(), "a Linux job has its own disk");
    free(&w, hold + 11 * GIB);
    let ticket =
        w.m.reserve_capped(SIZE, Capped::MacOs)
            .expect("room for its image");
    let Claim::Start(ticket) = w.m.claim(SIZE, Some(ticket)) else {
        panic!("the promise is claimed");
    };
    let runner = w.start_on(ticket).await.expect("the machine starts");
    // The first clone took 3 GiB of its 11 so far: a second needs 11 GiB and the first's 8 still to come.
    w.parts.vms.scratch(job_name(&runner), 3 * GIB);
    pass(&w.m, 2);
    free(&w, hold + 19 * GIB - 1);
    assert_eq!(
        w.m.reserve_capped(SIZE, Capped::MacOs)
            .map(|_| ())
            .map_err(|refusal| refusal.0),
        Err("disk".to_string())
    );
    free(&w, hold + 19 * GIB);
    assert!(w.m.reserve_capped(SIZE, Capped::MacOs).is_ok());
}

/// A macOS machine has no guest that counts its disk: its vm-host reads its clones, and when the store fills, the
/// macOS job is the one stopped, not a Linux job with less on the disk.
#[tokio::test]
async fn a_macos_job_filling_the_store_is_the_one_stopped_for_disk() {
    let store = store_of(GIB, GIB);
    let mut w = world(Some(MacOsSettings {
        store: store.path().to_path_buf(),
        ..settings(1)
    }));
    let linux = w.running().await;
    w.parts.vms.usage(job_name(&linux), 100 << 20, GIB);
    let ticket = w.m.reserve_capped(SIZE, Capped::MacOs).expect("room");
    let Claim::Start(ticket) = w.m.claim(SIZE, Some(ticket)) else {
        panic!("the promise is claimed");
    };
    let macos = w.start_on(ticket).await.expect("the machine starts");
    w.github(EventKind::Started, &macos, "");
    w.parts.vms.ready(job_name(&macos));
    w.parts.vms.scratch(job_name(&macos), 30 * GIB);
    pass(&w.m, 2);
    let below = w.m.settings().disk_evict_bytes - 1;
    w.m.with_host(|host| host.set(|r| r.disk_free_bytes = below));
    pass(&w.m, 2);
    assert_eq!(
        w.parts
            .vms
            .stopped()
            .iter()
            .map(|s| (s.0.clone(), s.1))
            .collect::<Vec<_>>(),
        [(job_name(&macos).to_string(), StopReason::EvictedDisk)]
    );
}

/// A Mac that gives CI 8 CPUs, with macOS machines of 6 vCPUs and cf-2g ones of 3.
fn six_vcpus() -> World {
    let mut budget = cf_daemon::testing::settings_for(3);
    budget.away.cpus = 8;
    budget.in_use.cpus = 8;
    budget.vcpus[cf_budget::Size::G2.index()] = 3;
    budget.macos_vcpus = Some(6);
    let mut w = World::on(budget);
    w.m = w.parts.machines_with(|config| config.macos = Some(settings(1)));
    w
}

/// A macOS machine gets the macOS vCPUs, promised or assigned, and after a restart counts with them still: a Linux
/// job that would take the vCPUs past the 8 CI may use is refused beside it.
#[tokio::test]
async fn a_macos_machine_gets_its_own_vcpus_and_the_budget_counts_them() {
    let mut w = six_vcpus();
    let ticket =
        w.m.reserve_capped(SIZE, Capped::MacOs)
            .expect("room for a macOS job");
    let Claim::Start(ticket) = w.m.claim(SIZE, Some(ticket)) else {
        panic!("the promise is claimed");
    };
    w.start_on(ticket).await.expect("the machine starts");
    assert_eq!(last_start(&w).cpus, 6, "the machine has the macOS vCPUs");
    assert_eq!(w.m.settings().vcpus_of(SIZE), 3);
    let refused = |w: &World| w.m.reserve(SIZE).map(|_| ()).map_err(|refusal| refusal.0);
    assert_eq!(refused(&w), Err("cpus".to_string()), "6 + 3 is past 8");
    w.restart();
    pass(&w.m, 61);
    assert_eq!(refused(&w), Err("cpus".to_string()), "adopted with its 6 vCPUs");

    let mut w = six_vcpus();
    let macos = cf_budget::Turn {
        macos: true,
        ..cf_budget::Turn::default()
    };
    let Claim::Start(ticket) = w.m.claim_in_turn(SIZE, None, macos) else {
        panic!("an assigned macOS job starts");
    };
    w.m.mark_capped(ticket, Capped::MacOs);
    w.start_on(ticket).await.expect("the machine starts");
    assert_eq!(last_start(&w).cpus, 6);
    assert_eq!(refused(&w), Err("cpus".to_string()));
}

/// The jobs GitHub assigns a macOS scale set get the macOS vCPUs from its scaler's turn, without a promise.
#[tokio::test]
async fn an_assigned_macos_job_gets_the_macos_vcpus() {
    use cf_scaleset::Scaler as _;
    use support::{Parts, harness_on, scaler_capped, stats};
    let mut budget = cf_daemon::testing::settings_for(3);
    budget.macos_vcpus = Some(6);
    let mut h = harness_on(budget, cf_fake_github::Options::default()).await;
    h.machines = h.parts.machines_with(|config| config.macos = Some(settings(1)));
    h.slots = support::Spy::new(h.machines.clone());
    h.hosts = h.slots.clone();
    h.scaler = scaler_capped(
        &Parts {
            client: &h.client,
            set: &h.set,
            session: &h.session,
            slots: &h.slots,
            hosts: &h.hosts,
            roster: &h.roster,
            clock: &h.clock,
            events: &h.events,
        },
        support::REPO,
        Some(Capped::MacOs),
    );
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    let started = h.slots.machines.vms().started();
    assert_eq!(
        started.iter().map(|request| request.cpus).collect::<Vec<_>>(),
        [6]
    );
}

/// A macOS scale set offers GitHub room only for a machine of the macOS vCPUs, and a Linux one of the same size
/// still for its own: 6 of 8 CPUs taken, a macOS machine of 6 has no room where a Linux cf-2g of 2 has. A macOS
/// set passed over goes first, as any set does, so the Linux set asks before it.
#[tokio::test]
async fn a_macos_scale_set_offers_room_by_the_macos_vcpus() {
    let mut budget = cf_daemon::testing::settings_for(3);
    budget.away.cpus = 8;
    budget.in_use.cpus = 8;
    budget.vcpus[cf_budget::Size::G2.index()] = 2;
    budget.macos_vcpus = Some(6);
    let mut w = World::on(budget);
    w.m = w.parts.machines_with(|config| config.macos = Some(settings(2)));
    let set = |id: i64| -> cf_daemon::SetKey { (support::world::REPO.to_string(), id) };
    assert_eq!(
        w.m.offer_room(&set(1), SIZE, Some(Capped::MacOs), Reach::Alone),
        1,
        "6 of 8 free"
    );
    w.m.withdraw_offer(&set(1));
    let ticket =
        w.m.reserve_capped(SIZE, Capped::MacOs)
            .expect("room for a macOS job");
    let Claim::Start(ticket) = w.m.claim(SIZE, Some(ticket)) else {
        panic!("the promise is claimed");
    };
    w.start_on(ticket).await.expect("the machine starts");
    assert_eq!(
        w.m.offer_room(&set(2), SIZE, None, Reach::Alone),
        1,
        "a Linux cf-2g of 2 fits"
    );
    w.m.withdraw_offer(&set(2));
    assert_eq!(
        w.m.offer_room(&set(1), SIZE, Some(Capped::MacOs), Reach::Alone),
        0,
        "6 more past 8"
    );
}
