//! macOS jobs (`cf-macos-gpu`): their machine runs the store's image, and a Mac runs at most the `macos` settings'
//! `max_jobs` of them at once, never past Apple's two, until the machine is gone. Every other job is as before.

mod support;

use cf_budget::Refusal as BudgetRefusal;
use cf_daemon::names::job_name;
use cf_daemon::testing::pass;
use cf_daemon::{Capped, Claim, EventKind, Slots};
use cf_guest_proto::Workload;
use cf_vmhost::macos::MacOsSettings;
use cf_vmhost::{End, GuestKind, JobRequest};
use std::path::PathBuf;
use support::world::{SIZE, World};

const MACOS_FULL: &str = "macos-full";

fn settings(max_jobs: usize) -> MacOsSettings {
    MacOsSettings {
        store: PathBuf::from("/Volumes/External/codefusion-runner/macos"),
        image: "v1".into(),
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
