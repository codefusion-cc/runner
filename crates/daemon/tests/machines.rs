//! The machines' side by itself, on the real budget and lifecycle with vm-hosts and a Mac a test scripts: every way
//! a machine ends and what is reported of it, two jobs that want the last slot, a job that can never fit, and a
//! daemon that starts again at every step of the loop.

mod support;

use cf_daemon::Reach;
use std::sync::{Arc, Barrier};
use std::time::Duration;

use cf_budget::{GIB, MIB, Millis, Pressure, Size};
use cf_daemon::names::job_name;
use cf_daemon::testing::pass;
use cf_daemon::{
    Answer, Claim, EndKind, EventKind, Events, Hosts, JobEvent, RESULT_WAIT, SizeRoom, Slots, Ticket,
};
use cf_guest_proto::{Pressure as Stalls, Psi, StopReason};
use cf_vmhost::{End, OutOfMemory};
use support::Log;
use support::world::{REPO, SET, SIZE, World, ids};

// --- the Mac's clock ---------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_clock_that_moves_on_while_the_mac_is_read_closes_nothing() {
    // A Mac laptop, 2026-10-11: a look whose reading crossed a millisecond was thrown away as one of another moment,
    // and each time the Mac was closed for another calm minute.
    let w = World::new(2);
    w.m.with_host(|host| host.read_takes(Millis(1), Millis::ZERO));
    pass(&w.m, 61);
    assert!(matches!(w.m.claim(SIZE, None), Claim::Start(_)));
}

/// What a vm-host that died left outside the state folder (a container engine's containers) is the vm-hosts' to
/// find: every tick asks them, and they decide how often to look.
#[test]
fn every_tick_asks_the_vm_hosts_to_tidy() {
    let w = World::new(2);
    let before = w.parts.vms.tidied();
    pass(&w.m, 3);
    assert_eq!(w.parts.vms.tidied() - before, 3);
}

#[test]
fn the_log_says_when_the_mac_opens_and_closes_and_why_and_says_it_once() {
    let mut w = World::new(2);
    let log = Log::start();
    // A Runner that has just started: a minute of looks that find nothing wrong, then the Mac opens.
    w.restart();
    pass(&w.m, 60);
    assert_eq!(
        log.lines("the host is"),
        ["the host is closed: a new job waits why=\"calming\" opens_in_s=60"]
    );
    pass(&w.m, 1);
    w.m.with_host(|host| host.set(|r| r.pressure = Pressure::Warning));
    pass(&w.m, 3);
    w.m.with_host(|host| host.set(|r| r.pressure = Pressure::Normal));
    pass(&w.m, 61);
    // What someone set closes it too, and ends with no calm time after.
    w.m.pause(true);
    pass(&w.m, 2);
    w.m.pause(false);
    pass(&w.m, 2);
    assert_eq!(
        log.lines("the host is")[1..],
        [
            "the host is open: a new job gets a machine",
            "the host is closed: a new job waits why=\"memory-pressure\"",
            "the host is closed: a new job waits why=\"calming\" opens_in_s=60",
            "the host is open: a new job gets a machine",
            "the host is closed: a new job waits why=\"paused\"",
            "the host is open: a new job gets a machine",
        ]
    );
}

#[tokio::test]
async fn a_machine_that_stands_is_not_taken_for_one_nobody_can_ask_about_memory() {
    let mut w = World::new(1);
    let runner = w.running().await;
    let job = job_name(&runner).to_string();
    pass(&w.m, 1);
    // GitHub's word that a job is over comes while its machine still stands: its end will say the rest.
    assert_eq!(w.m.out_of_memory(&job).await, OutOfMemory::NotSoFar);
    w.parts.vms.out_of_memory(&job);
    assert!(matches!(w.m.out_of_memory(&job).await, OutOfMemory::Yes(_)));
    w.parts.vms.hang(&job);
    let silent = w.m.out_of_memory(&job).await;
    assert_eq!(
        silent,
        OutOfMemory::Unknown {
            reason: "the vm-host does not answer".into()
        }
    );
}

// --- every end ---------------------------------------------------------------------------------------------------

#[tokio::test]
async fn a_job_that_succeeds_is_reported_once_with_what_was_measured_and_leaves_nothing() {
    let mut w = World::new(2);
    let runner = w.start().await;
    let job = job_name(&runner).to_string();
    assert_eq!(w.parts.vms.standing(), [job.as_str()]);
    assert_eq!(w.slots(), 1);
    w.github(EventKind::Started, &runner, "");
    w.parts.vms.usage(&job, 700 * MIB, 3 * MIB);
    pass(&w.m, 5);
    assert_eq!(ids(&w.reports()), [format!("{runner}/started")]);

    w.parts.vms.end(&job, End::Ok);
    w.github(EventKind::Completed, &runner, "succeeded");
    pass(&w.m, 2);

    let reports = w.reports();
    assert_eq!(
        ids(&reports),
        [format!("{runner}/started"), format!("{runner}/completed")]
    );
    let done = &reports[1];
    assert_eq!(done.end, Some(EndKind::Success));
    assert_eq!(done.github.result.as_deref(), Some("succeeded"));
    assert_eq!(done.github.run_id, 42);
    assert!(!done.out_of_memory);
    assert_eq!(done.machine.size, "cf-2g");
    assert_eq!(done.machine.memory_bytes, 2 * GIB);
    assert_eq!(done.machine.limit_bytes, 2 * GIB - 256 * MIB);
    assert_eq!(done.machine.cpus, 1);
    assert_eq!(done.machine.origin, "assigned");
    assert_eq!(done.machine.boot_ms, Some(1200));
    assert_eq!(done.machine.memory_peak_bytes, Some(700 * MIB));
    assert_eq!(done.machine.wall_ms, Some(4200));
    assert_eq!(w.slots(), 0, "the slot went back with the machine");
    assert_eq!(
        w.registered.len(),
        1,
        "the registration is the service's to remove"
    );
    w.assert_nothing_left();
    // Nothing is said twice, however long the daemon goes on.
    pass(&w.m, 300);
    assert_eq!(w.reports().len(), 2);
}

#[tokio::test]
async fn a_jobs_peak_without_cache_is_reported_as_the_guest_said_it_and_never_above_its_peak() {
    // (what the guest said, what the console is told); the kernel's peak is 700 MiB.
    for (said, told) in [
        (Some(300 * MIB), Some(300 * MIB)),
        (None, None),
        (Some(0), Some(0)),
        (Some(700 * MIB), Some(700 * MIB)),
        // A job can forge what its guest says; the sample is never more than the kernel's own peak.
        (Some(700 * MIB + 1), Some(700 * MIB)),
        (Some(u64::MAX), Some(700 * MIB)),
    ] {
        let mut w = World::new(2);
        let runner = w.start().await;
        let job = job_name(&runner).to_string();
        w.github(EventKind::Started, &runner, "");
        w.parts.vms.usage(&job, 700 * MIB, 3 * MIB);
        w.parts.vms.no_cache_peak(&job, said);
        pass(&w.m, 5);
        w.parts.vms.end(&job, End::Ok);
        w.github(EventKind::Completed, &runner, "succeeded");
        pass(&w.m, 2);
        let reports = w.reports();
        let done = reports.last().expect("the completion");
        assert_eq!(done.machine.memory_peak_bytes, Some(700 * MIB), "{said:?}");
        assert_eq!(done.machine.memory_peak_no_cache_bytes, told, "{said:?}");
    }
}

#[tokio::test]
async fn a_peak_without_cache_from_a_guest_with_no_kernel_peak_stays_and_never_passes_the_machines_size() {
    // A kernel without `memory.peak` reports a peak of 0, as does a job that forges it: (what the guest said,
    // what the console is told).
    for (said, told) in [
        (Some(300 * MIB), Some(300 * MIB)),
        (Some(u64::MAX), Some(SIZE.vm_bytes())),
        (None, None),
    ] {
        let mut w = World::new(2);
        let runner = w.start().await;
        let job = job_name(&runner).to_string();
        w.github(EventKind::Started, &runner, "");
        w.parts.vms.usage(&job, 0, 3 * MIB);
        w.parts.vms.no_cache_peak(&job, said);
        pass(&w.m, 5);
        w.parts.vms.end(&job, End::Ok);
        w.github(EventKind::Completed, &runner, "succeeded");
        pass(&w.m, 2);
        let reports = w.reports();
        let done = reports.last().expect("the completion");
        assert_eq!(done.machine.memory_peak_bytes, Some(0), "{said:?}");
        assert_eq!(done.machine.memory_peak_no_cache_bytes, told, "{said:?}");
    }
}

#[tokio::test]
async fn a_jobs_load_and_stalls_show_while_it_runs_and_its_worst_stalls_at_its_end() {
    let log = Log::start();
    let mut settings = cf_daemon::testing::settings_for(2);
    settings.vcpus[Size::G4.index()] = 2;
    let mut w = World::on(settings);
    let runner = w.running_sized(Size::G4).await;
    let job = job_name(&runner).to_string();
    let psi = |some, full| Psi { some, full };
    let frozen = Stalls {
        memory: psi(9000, 6500),
        cpu: psi(1200, 0),
        io: psi(300, 100),
    };
    let calm = Stalls {
        memory: psi(50, 0),
        cpu: psi(4000, 10),
        io: psi(0, 0),
    };
    w.parts.vms.usage(&job, 3 * GIB, 3 * MIB);
    w.parts.vms.strain(&job, 150, frozen, psi(2500, 300));
    pass(&w.m, 1);
    let snapshot = w.m.snapshot();
    let machine = snapshot
        .machines
        .iter()
        .find(|m| m.runner == runner)
        .expect("the machine");
    assert_eq!(machine.cpu_percent, Some(150), "one and a half CPUs");
    assert_eq!(
        (machine.pressure, machine.host_cpu),
        (Some(frozen), Some(psi(2500, 300)))
    );

    // A late heartbeat makes a little more than the machine's two CPUs, which it does not have.
    w.parts.vms.strain(&job, 206, calm, psi(100, 0));
    pass(&w.m, 1);
    let snapshot = w.m.snapshot();
    let machine = snapshot
        .machines
        .iter()
        .find(|m| m.runner == runner)
        .expect("the machine");
    assert_eq!(machine.cpu_percent, Some(200));

    w.parts.vms.disk(&job, 2 * GIB, MIB);
    pass(&w.m, 1);
    // The counts at the end are the job's, not the first look's.
    w.parts.vms.disk(&job, 5 * GIB, 3 * GIB);
    w.parts.vms.host_io(&job, psi(9900, 6150));
    w.parts.vms.end(&job, End::Ok);
    w.github(EventKind::Completed, &runner, "succeeded");
    pass(&w.m, 2);
    let reports = w.reports();
    let done = &reports.last().expect("the end").machine;
    assert_eq!(
        done.pressure_peak,
        Some(Stalls {
            memory: psi(9000, 6500),
            cpu: psi(4000, 10),
            io: psi(300, 100),
        })
    );
    assert_eq!(done.host_cpu_peak, Some(psi(2500, 300)));
    let record = w
        .parts
        .store
        .load()
        .into_iter()
        .find(|r| r.runner == runner)
        .expect("the record");
    let ended = record.ended.expect("its end");
    assert_eq!(
        (ended.disk_read_bytes, ended.disk_written_bytes),
        (Some(5 * GIB), Some(3 * GIB)),
        "the record keeps what the machine read and wrote by its end"
    );
    let gone = log.lines("machine gone");
    assert_eq!(gone.len(), 1, "{gone:?}");
    assert!(
        gone[0].ends_with(&format!(
            "disk_read_bytes={} disk_written_bytes={} host_io_peak=Some(Psi {{ some: 9900, full: 6150 }})",
            5 * GIB,
            3 * GIB
        )),
        "{}",
        gone[0]
    );
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_failed_and_a_cancelled_job_are_reported_as_github_names_them() {
    let mut w = World::new(2);
    let failed = w.running().await;
    let cancelled = w.running().await;
    w.parts.vms.end(job_name(&failed), End::Failed);
    w.github(EventKind::Completed, &failed, "failed");
    // GitHub cancels: its word comes first, the Actions runner ends its job and the machine goes by itself.
    w.github(EventKind::Completed, &cancelled, "canceled");
    pass(&w.m, 1);
    assert_eq!(w.ends(), [(failed.clone(), EndKind::Failure)]);
    w.parts.vms.end(job_name(&cancelled), End::Ok);
    pass(&w.m, 2);
    assert_eq!(
        w.ends(),
        [(failed, EndKind::Failure), (cancelled, EndKind::Cancelled)]
    );
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_machine_put_away_after_its_job_was_over_does_not_change_how_the_job_ended() {
    let mut w = World::new(1);
    let runner = w.running().await;
    w.github(EventKind::Completed, &runner, "succeeded");
    // Its guest may still write the job's cache out, for as long as it gives that.
    pass(&w.m, cf_guest_proto::CACHE_END.as_secs() + 10);
    assert_eq!(w.parts.vms.stopped(), [], "the cache's time is not over");
    // The Actions runner does not exit by itself: the daemon stops the machine when the time to finish is over.
    pass(&w.m, 200);
    assert_eq!(
        w.parts.vms.stopped().iter().map(|s| s.1).collect::<Vec<_>>(),
        [StopReason::Cancelled]
    );
    assert_eq!(w.ends(), [(runner, EndKind::Success)]);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_job_github_says_nothing_of_is_reported_with_what_the_mac_knows_after_the_wait() {
    let mut w = World::new(1);
    let runner = w.running().await;
    w.parts.vms.end(job_name(&runner), End::Ok);
    pass(&w.m, RESULT_WAIT.as_secs() - 1);
    assert_eq!(w.ends(), [], "GitHub's word may still come");
    assert_eq!(w.slots(), 0, "the slot does not wait for it");
    pass(&w.m, 3);
    assert_eq!(w.ends(), [(runner.clone(), EndKind::Finished)]);
    // Its word after that changes nothing and is not a second report.
    w.github(EventKind::Completed, &runner, "succeeded");
    pass(&w.m, 5);
    assert_eq!(w.ends().len(), 1);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_job_the_vm_host_ends_at_its_deadline_timed_out_whatever_github_calls_it() {
    let mut w = World::new(1);
    let runner = w.running().await;
    w.parts.vms.end(job_name(&runner), End::Timeout);
    w.github(EventKind::Completed, &runner, "failed");
    pass(&w.m, 2);
    assert_eq!(w.ends(), [(runner, EndKind::Timeout)]);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_vm_host_that_misses_its_own_deadline_is_stopped_with_grace_and_then_killed() {
    let mut w = World::new(1);
    let runner = w.running().await;
    let job = job_name(&runner).to_string();
    w.parts.vms.ignore_stops(true);
    let vm = cf_vmhost::Limits::for_deadline(Duration::from_secs(6 * 3600));
    // The vm-host's own longest life passes without a word of an end.
    pass(&w.m, vm.longest_life().as_secs() + 59);
    assert_eq!(w.parts.vms.stopped(), [], "its own time is not over");
    pass(&w.m, 3);
    assert_eq!(
        w.parts.vms.stopped(),
        [(job.clone(), StopReason::Timeout, vm.deadline_grace)]
    );
    assert_eq!(w.parts.vms.killed(), Vec::<String>::new(), "the grace runs");
    assert_eq!(w.slots(), 1, "its memory is held while it stands");
    pass(&w.m, 60);
    assert_eq!(w.parts.vms.killed(), [job]);
    pass(&w.m, RESULT_WAIT.as_secs() + 2);
    assert_eq!(w.ends(), [(runner, EndKind::Timeout)]);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_guest_that_is_lost_a_vm_host_that_is_killed_and_one_that_hangs_all_end_as_guest_lost() {
    let mut w = World::new(3);
    let lost = w.running().await;
    let killed = w.running().await;
    let hangs = w.running().await;
    w.parts.vms.end(job_name(&lost), End::GuestLost);
    w.parts.vms.die(job_name(&killed));
    w.parts.vms.hang(job_name(&hangs));
    pass(&w.m, 2);
    assert_eq!(w.slots(), 1, "the two that are gone gave their memory back");
    assert_eq!(
        w.parts.vms.files(),
        [job_name(&hangs).to_string()],
        "what the dead left is removed"
    );
    // A vm-host that answers nothing for a minute is ended by force.
    pass(&w.m, 55);
    assert_eq!(w.parts.vms.killed(), Vec::<String>::new());
    pass(&w.m, 10);
    assert_eq!(w.parts.vms.killed(), [job_name(&hangs).to_string()]);
    for runner in [&lost, &killed, &hangs] {
        w.github(EventKind::Completed, runner, "failed");
    }
    pass(&w.m, 2);
    let mut ends = w.ends();
    ends.sort();
    assert_eq!(
        ends,
        [
            (lost, EndKind::GuestLost),
            (killed, EndKind::GuestLost),
            (hangs, EndKind::GuestLost)
        ]
    );
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_job_that_lost_a_process_for_memory_says_so() {
    let mut w = World::new(1);
    let runner = w.running().await;
    let job = job_name(&runner).to_string();
    w.parts.vms.out_of_memory(&job);
    pass(&w.m, 1);
    assert!(!w.m.was_out_of_memory(&runner), "asked of machines that are gone");
    w.parts.vms.end(&job, End::Oom);
    w.github(EventKind::Completed, &runner, "failed");
    pass(&w.m, 2);
    let reports = w.reports();
    assert_eq!(reports[1].end, Some(EndKind::Failure));
    assert!(reports[1].out_of_memory);
    assert!(w.m.was_out_of_memory(&runner));
    w.assert_nothing_left();
}

#[tokio::test]
async fn when_the_mac_runs_out_of_memory_the_newest_job_is_stopped_and_only_one_at_a_time() {
    let mut w = World::new(3);
    let first = w.running().await;
    pass(&w.m, 1);
    let second = w.running().await;
    pass(&w.m, 1);
    let third = w.running().await;
    for runner in [&first, &second, &third] {
        w.parts.vms.usage(job_name(runner), 900 * MIB, MIB);
    }
    pass(&w.m, 2);
    let critical = w.m.settings().critical_for;
    w.m.with_host(|host| host.set(|r| r.pressure = Pressure::Critical));
    pass(&w.m, critical.0 / 1000 - 1);
    assert_eq!(w.parts.vms.stopped(), [], "a moment of pressure stops nothing");
    pass(&w.m, 3);
    assert_eq!(
        w.parts
            .vms
            .stopped()
            .iter()
            .map(|s| (s.0.as_str(), s.1))
            .collect::<Vec<_>>(),
        [(job_name(&third), StopReason::EvictedMemory)]
    );
    assert_eq!(w.ends(), [], "GitHub's word of the job is waited for");
    // The pressure stays: the next one goes only after the time between stopped jobs.
    let every = w.m.settings().evict_every;
    pass(&w.m, every.0 / 1000 - 5);
    assert_eq!(w.parts.vms.stopped().len(), 1);
    pass(&w.m, 8);
    assert_eq!(w.parts.vms.stopped().len(), 2);
    assert_eq!(w.parts.vms.stopped()[1].0, job_name(&second));
    w.m.with_host(|host| host.set(|r| r.pressure = Pressure::Normal));
    w.github(EventKind::Completed, &third, "failed");
    w.github(EventKind::Completed, &second, "failed");
    pass(&w.m, 2);
    assert_eq!(
        w.ends(),
        [(third, EndKind::EvictedMemory), (second, EndKind::EvictedMemory)]
    );
    assert_eq!(w.parts.vms.standing(), [job_name(&first).to_string()]);
    assert_eq!(w.slots(), 1);
}

/// A small host whose settings lower the disk limits: its jobs get the disk the settings give, a job starts with
/// free disk down to the hold and none under it, where the defaults took none at all.
#[tokio::test]
async fn a_small_disk_takes_jobs_down_to_the_hold_its_settings_give_with_the_disk_they_give() {
    let free = |w: &World, bytes: u64| {
        w.m.with_host(|host| host.set(|r| r.disk_free_bytes = bytes));
        pass(&w.m, 61);
    };
    let defaults = World::new(2);
    free(&defaults, 4 * GIB);
    assert!(
        matches!(defaults.m.claim(SIZE, None), Claim::Waits { why, .. } if why == "disk"),
        "the default hold of 25 GiB"
    );

    let limits = cf_budget::Limits {
        disk_hold_bytes: Some(3 * GIB),
        disk_evict_bytes: Some(GIB),
        job_disk_bytes: Some(6 * GIB),
        ..cf_budget::Limits::default()
    };
    let mut w = World::on(cf_daemon::testing::settings_for(2).limited(&limits).unwrap());
    free(&w, 3 * GIB);
    let first = w.running().await;
    assert_eq!(
        w.parts
            .vms
            .started()
            .iter()
            .map(|request| (request.job.as_str(), request.scratch_bytes))
            .collect::<Vec<_>>(),
        [(job_name(&first), 6 * GIB)]
    );
    free(&w, 3 * GIB - 1);
    assert!(matches!(w.m.claim(SIZE, None), Claim::Waits { why, .. } if why == "disk"));
    assert!(w.parts.vms.stopped().is_empty(), "above the stop the job goes on");
}

/// A host with nothing free, whose system would free as much as the hold, under a hold and a stop that are the same:
/// it is stopping a job for disk, so no scale set offers GitHub room for one more.
#[tokio::test]
async fn a_host_under_its_stop_offers_github_nothing_whatever_the_system_would_free() {
    let limits = cf_budget::Limits {
        disk_hold_bytes: Some(7 * GIB),
        disk_evict_bytes: Some(7 * GIB),
        job_disk_bytes: Some(6 * GIB),
        ..cf_budget::Limits::default()
    };
    let w = World::on(cf_daemon::testing::settings_for(2).limited(&limits).unwrap());
    let disk = |free: u64, reclaimable: u64| {
        w.m.with_host(|host| {
            host.set(|r| {
                r.disk_free_bytes = free;
                r.disk_reclaimable_bytes = reclaimable;
            })
        });
        pass(&w.m, 61);
    };
    disk(0, 7 * GIB);
    assert_eq!(
        w.m.offer_room(&(REPO.to_string(), SET), SIZE, None, Reach::Alone),
        0
    );
    disk(7 * GIB, 0);
    assert_eq!(
        w.m.offer_room(&(REPO.to_string(), SET), SIZE, None, Reach::Alone),
        1,
        "at the stop and the hold, room is offered again"
    );
}

#[tokio::test]
async fn when_the_disk_runs_out_the_job_with_the_most_on_it_is_stopped() {
    let mut w = World::new(2);
    let small = w.running().await;
    let large = w.running().await;
    w.parts.vms.usage(job_name(&small), 100 * MIB, GIB);
    w.parts.vms.usage(job_name(&large), 100 * MIB, 30 * GIB);
    pass(&w.m, 2);
    let below = w.m.settings().disk_evict_bytes - 1;
    w.m.with_host(|host| host.set(|r| r.disk_free_bytes = below));
    pass(&w.m, 2);
    assert_eq!(
        w.parts
            .vms
            .stopped()
            .iter()
            .map(|s| (s.0.as_str(), s.1))
            .collect::<Vec<_>>(),
        [(job_name(&large), StopReason::EvictedDisk)]
    );
    w.github(EventKind::Completed, &large, "failed");
    pass(&w.m, 2);
    assert_eq!(w.ends(), [(large, EndKind::EvictedDisk)]);
    assert_eq!(w.parts.vms.standing(), [job_name(&small).to_string()]);
}

#[tokio::test]
async fn a_mac_that_slept_long_ends_its_jobs_as_host_slept() {
    let mut w = World::new(1);
    let runner = w.running().await;
    w.m.with_host(|host| host.sleep(Millis::mins(30)));
    pass(&w.m, 2);
    assert_eq!(
        w.parts.vms.stopped().iter().map(|s| s.1).collect::<Vec<_>>(),
        [StopReason::HostSlept]
    );
    pass(&w.m, RESULT_WAIT.as_secs() + 2);
    assert_eq!(w.ends(), [(runner, EndKind::HostSlept)]);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_stop_for_every_machine_ends_jobs_as_stopped_and_a_drained_macs_cancelled_vm_host_as_host_shutdown()
{
    let mut w = World::new(2);
    let stopped = w.running().await;
    w.m.stop_all();
    pass(&w.m, 2);
    w.github(EventKind::Completed, &stopped, "canceled");
    pass(&w.m, 2);
    assert_eq!(w.ends(), [(stopped.clone(), EndKind::Stopped)]);

    // The Mac shuts down: the daemon drains and the system ends the vm-host, which calls that cancelled.
    let shut = w.running().await;
    w.m.drain();
    assert!(matches!(w.m.claim(SIZE, None), Claim::Waits { why, .. } if why == "draining"));
    w.parts.vms.end(job_name(&shut), End::Cancelled);
    pass(&w.m, RESULT_WAIT.as_secs() + 2);
    assert_eq!(
        w.ends(),
        [(stopped, EndKind::Stopped), (shut, EndKind::HostShutdown)]
    );
}

#[tokio::test]
async fn a_machine_that_never_comes_up_is_killed_frees_its_slot_and_three_in_a_row_close_the_mac() {
    let mut w = World::new(1);
    w.parts.vms.slow_boot(true);
    let start = cf_daemon::MachineConfig::new("mac-b", "x", "start-1", Duration::from_secs(6 * 3600))
        .limits
        .start;
    for round in 1..=3 {
        let runner = w.start().await;
        let job = job_name(&runner).to_string();
        pass(&w.m, start.0 / 1000 - 2);
        assert_eq!(w.parts.vms.standing(), [job.as_str()], "the start's time runs");
        assert_eq!(w.slots(), 1);
        pass(&w.m, 4);
        assert_eq!(w.parts.vms.killed().len(), round);
        assert_eq!(w.slots(), 0);
        assert_eq!(w.parts.vms.files(), Vec::<String>::new());
    }
    // No job ran on any of them: nothing to report, three registrations to remove.
    assert_eq!(w.reports(), []);
    assert_eq!(w.m.registrations_to_remove().len(), 3);
    assert_eq!(w.m.state(), (false, "start-failures".to_string()));
    assert!(matches!(w.m.claim(SIZE, None), Claim::Waits { why, .. } if why == "start-failures"));
}

#[tokio::test]
async fn a_slot_taken_back_for_room_before_its_machine_started_is_not_the_one_try_of_a_closed_mac() {
    let mut w = World::new(1);
    w.parts.vms.slow_boot(true);
    let start = cf_daemon::MachineConfig::new("mac-b", "x", "start-1", Duration::from_secs(6 * 3600))
        .limits
        .start;
    for _ in 1..=3 {
        w.start().await;
        pass(&w.m, start.0 / 1000 + 2);
    }
    // The one try after each wait fails too, and the wait doubles: 30 s to 15 minutes.
    for wait in [30, 60, 120, 240, 480] {
        pass(&w.m, wait);
        w.start().await;
        pass(&w.m, start.0 / 1000 + 2);
        assert_eq!(w.m.state(), (false, "start-failures".to_string()));
    }
    // The next try gets its slot, and the Mac runs out of memory before the machine is started.
    pass(&w.m, 900);
    let Claim::Start(_) = w.m.claim(SIZE, None) else {
        panic!("the one try");
    };
    assert_eq!(
        w.m.state(),
        (false, "start-failures".to_string()),
        "one try, not two"
    );
    let critical = w.m.settings().critical_for;
    w.m.with_host(|host| host.set(|r| r.pressure = Pressure::Critical));
    pass(&w.m, critical.0 / 1000 + 3);
    assert_eq!(w.slots(), 0, "the slot was taken back");
    w.m.with_host(|host| host.set(|r| r.pressure = Pressure::Normal));
    // The Mac is calm again long before a quarter of an hour is over. No start was tried, so none is awaited and
    // none failed: the try is still to be had.
    pass(&w.m, 300);
    assert_eq!(w.m.state(), (true, String::new()));
    assert!(matches!(w.m.claim(SIZE, None), Claim::Start(_)));
}

#[tokio::test]
async fn a_vm_host_that_does_not_die_keeps_its_memory_counted_and_closes_the_mac_until_it_is_gone() {
    let mut w = World::new(2);
    let runner = w.running().await;
    let job = job_name(&runner).to_string();
    w.parts.vms.ignore_stops(true);
    w.parts.vms.unkillable(&job, true);
    w.m.stop_all();
    pass(&w.m, 120);
    assert!(w.parts.vms.killed().len() > 1, "the kill is tried again");
    assert_eq!(w.m.snapshot().stuck, [job.as_str()]);
    assert_eq!(w.slots(), 1, "memory that is still held is still counted");
    assert_eq!(w.m.state(), (false, "start-failures".to_string()));
    assert_eq!(
        w.m.registrations_to_remove().len(),
        0,
        "its registration stays while it stands"
    );
    w.parts.vms.unkillable(&job, false);
    pass(&w.m, 15);
    assert_eq!(w.m.snapshot().stuck, Vec::<String>::new());
    assert_eq!(w.slots(), 0);
    pass(&w.m, RESULT_WAIT.as_secs());
    assert_eq!(w.ends(), [(runner, EndKind::Stopped)]);
    w.assert_nothing_left();
}

#[tokio::test]
async fn an_idle_machine_that_is_retired_reports_no_job() {
    let mut w = World::new(1);
    let runner = w.start().await;
    pass(&w.m, 3);
    w.m.stop(job_name(&runner));
    pass(&w.m, 2);
    assert_eq!(w.reports(), []);
    w.assert_nothing_left();
}

/// GitHub's word of a job that only its REST view had implied names the job, though the lifecycle does not move: the
/// name is written all the same, so a Runner that starts next reports the job's end under its name.
#[tokio::test]
async fn a_word_that_names_an_implied_job_is_written_though_the_machine_does_not_move() {
    let mut w = World::new(2);
    let runner = w.start().await;
    pass(&w.m, 2);
    w.m.answered(&runner, Answer::Busy);
    w.github(EventKind::Started, &runner, "");
    w.restart();
    w.registered.remove(&runner);
    w.parts.vms.end(job_name(&runner), cf_vmhost::End::Ok);
    pass(&w.m, RESULT_WAIT.as_secs() + 2);
    let completed: Vec<String> = w
        .reports()
        .into_iter()
        .filter(|r| r.kind == EventKind::Completed)
        .map(|r| r.github.job)
        .collect();
    assert_eq!(completed, ["build"]);
}

/// The scaler finds the same surplus at every pass until GitHub answers: the machines already asking count toward
/// it, so one machine too many asks once, not once a pass, and only idle machines of that scale set ask.
#[tokio::test]
async fn a_surplus_is_retired_once_while_its_removal_waits_for_an_answer() {
    let mut w = World::new(4);
    let (a, b, c) = (w.start().await, w.start().await, w.start().await);
    w.github(EventKind::Started, &c, "");
    pass(&w.m, 2);
    let asking = |w: &World| {
        let mut names: Vec<String> =
            w.m.registrations_to_remove()
                .into_iter()
                .map(|r| r.runner)
                .collect();
        names.sort();
        names
    };
    let all = [a.clone(), b.clone(), c.clone()];
    for _ in 0..3 {
        w.m.retire(REPO, SET, 1, &all);
    }
    assert_eq!(
        asking(&w),
        std::slice::from_ref(&a),
        "one surplus, one machine asking"
    );
    w.m.retire(REPO, SET + 1, 2, &all);
    w.m.retire("org/other", SET, 2, &all);
    assert_eq!(
        asking(&w),
        std::slice::from_ref(&a),
        "another scale set's surplus is not this one's"
    );
    w.m.retire(REPO, SET, 3, &all);
    assert_eq!(asking(&w), [a, b], "the running machine is never retired");
}

/// A machine retired as surplus whose registration is gone when the sweep removes it: its Actions runner took a job
/// the Runner never heard of and removed its own registration once the job was over. The job is reported as one that
/// finished by itself, not as one the Runner stopped.
#[tokio::test]
async fn a_job_over_before_its_machine_was_retired_is_reported_as_finished() {
    let mut w = World::new(1);
    let runner = w.start().await;
    w.parts.vms.ready(job_name(&runner));
    pass(&w.m, 2);
    w.retire(&runner);
    w.registered.remove(&runner);
    w.sweep();
    // The guest finishes (its cache's time and two minutes at most), and the wait for GitHub's word of the job is over.
    pass(
        &w.m,
        cf_guest_proto::CACHE_END.as_secs() + 120 + RESULT_WAIT.as_secs() + 60,
    );
    w.assert_nothing_left();
    assert_eq!(w.ends(), [(runner, EndKind::Finished)]);
}

/// A machine retired as surplus is stopped from the console before the sweep asked for the removal. Its Actions
/// runner had taken a job nobody heard of and removed its own registration once the job was over. The stop ends the
/// ask: nothing is removed while the machine is being stopped, and the 404 the sweep meets once it is gone and the
/// wait for GitHub's word is over is that job's. The console hears its start and end.
#[tokio::test]
async fn a_registration_found_gone_while_its_machine_is_being_stopped_is_a_job() {
    let mut w = World::new(1);
    let runner = w.start().await;
    w.parts.vms.ready(job_name(&runner));
    pass(&w.m, 2);
    w.retire(&runner);
    w.parts.vms.ignore_stops(true);
    w.m.stop(job_name(&runner));
    pass(&w.m, 1);
    assert_eq!(w.parts.vms.standing(), [job_name(&runner)], "still being stopped");
    w.registered.remove(&runner);
    assert!(w.m.registrations_to_remove().is_empty(), "a stop ends the ask");
    w.parts.vms.ignore_stops(false);
    pass(&w.m, 120 + RESULT_WAIT.as_secs() + 60);
    w.sweep();
    assert_eq!(
        ids(&w.reports()),
        [format!("{runner}/started"), format!("{runner}/completed")]
    );
    w.assert_nothing_left();
}

/// An idle machine is stopped from the console and the Runner dies; when it starts again nothing of the machine is
/// left, not even how long it took to boot. It was up, so its start may have gone unheard: GitHub is asked, and the
/// job its Actions runner ran is heard.
#[tokio::test]
async fn a_machine_stopped_after_it_came_up_and_gone_without_a_trace_is_asked_about() {
    let mut w = World::new(1);
    let runner = w.start().await;
    w.parts.vms.ready(job_name(&runner));
    pass(&w.m, 2);
    w.m.stop(job_name(&runner));
    w.parts.vms.forget(job_name(&runner));
    w.restart();
    // The job ran, its messages went with a session, and its Actions runner removed its own registration.
    w.registered.remove(&runner);
    pass(&w.m, RESULT_WAIT.as_secs() + 2);
    w.sweep();
    assert_eq!(
        ids(&w.reports()),
        [format!("{runner}/started"), format!("{runner}/completed")]
    );
}

/// The Runner never saw the guest up, and its job's messages went with a session. While no Runner runs, the job ends
/// and the vm-host writes that its workload ran to its end, so the machine was up: the Runner that starts next asks
/// GitHub, and the job its Actions runner ran is heard.
#[tokio::test]
async fn a_machine_whose_workload_ran_to_its_end_while_no_runner_was_there_was_up_and_is_asked_about() {
    for end in [End::Ok, End::Failed, End::Oom] {
        let mut w = World::new(1);
        w.parts.vms.slow_boot(true);
        let runner = w.start().await;
        pass(&w.m, 2);
        w.parts.vms.end(job_name(&runner), end);
        w.restart();
        // Its Actions runner removed its own registration when the job was over.
        w.registered.remove(&runner);
        pass(&w.m, RESULT_WAIT.as_secs() + 2);
        w.sweep();
        assert_eq!(
            ids(&w.reports()),
            [format!("{runner}/started"), format!("{runner}/completed")],
            "{end:?}"
        );
        w.assert_nothing_left();
    }
}

// --- slots -------------------------------------------------------------------------------------------------------

#[tokio::test]
async fn two_jobs_that_want_the_last_slot_get_it_one_after_the_other_in_the_order_they_came() {
    let mut w = World::new(1);
    // Eight scalers ask in the same instant.
    let barrier = Arc::new(Barrier::new(8));
    let claims: Vec<Claim> = std::thread::scope(|scope| {
        let asks: Vec<_> = (0..8)
            .map(|_| {
                let (m, barrier) = (w.m.clone(), barrier.clone());
                scope.spawn(move || {
                    barrier.wait();
                    m.claim(SIZE, None)
                })
            })
            .collect();
        asks.into_iter().map(|ask| ask.join().expect("claim")).collect()
    });
    let starts: Vec<Ticket> = claims
        .iter()
        .filter_map(|claim| match claim {
            Claim::Start(ticket) => Some(*ticket),
            _ => None,
        })
        .collect();
    let mut waits: Vec<Ticket> = claims
        .iter()
        .filter_map(|claim| match claim {
            Claim::Waits { ticket, why } => {
                // The first in line waits for room, the others for the ones before them.
                assert!(why == "full" || why == "assigned-first", "{why}");
                Some(*ticket)
            }
            _ => None,
        })
        .collect();
    assert_eq!((starts.len(), waits.len()), (1, 7), "one slot, one start");
    waits.sort();

    let mut runner = w.start_on(starts[0]).await.expect("start");
    for turn in 0..7 {
        pass(&w.m, 5);
        assert!(
            waits.iter().all(|t| !w.m.ready(*t)),
            "nobody starts while the slot is taken"
        );
        assert_eq!(w.parts.vms.standing().len(), 1);
        // A machine may not be started on a place in line whose turn has not come.
        let early = w.start_on(waits[turn]).await;
        assert!(early.is_err(), "started without a grant");
        let nudges = w.nudges();
        w.parts.vms.end(job_name(&runner), End::Ok);
        pass(&w.m, 3);
        let ready: Vec<Ticket> = waits.iter().copied().filter(|t| w.m.ready(*t)).collect();
        assert_eq!(ready, [waits[turn]], "the one that waited longest, and only it");
        assert!(w.nudges() > nudges, "the scalers are told");
        runner = w.start_on(waits[turn]).await.expect("its turn");
        assert_eq!(w.parts.vms.standing(), [job_name(&runner).to_string()]);
    }
    w.parts.vms.end(job_name(&runner), End::Ok);
    pass(&w.m, 3);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_job_that_can_never_fit_is_refused_at_once_and_holds_nothing() {
    let w = World::new(2);
    // Room for two of 2 GB: a machine of 8 GB fits no state of this Mac.
    let Claim::Never(why) = w.m.claim(Size::G8, None) else {
        panic!("a job that can never fit must not wait");
    };
    assert_eq!(why, "full");
    assert_eq!(w.slots(), 0);
    assert_eq!(w.m.snapshot().waiting, 0);
    assert_eq!(w.m.open_slots(Size::G8, Reach::Alone), 0);
    assert_eq!(
        w.m.open_slots(SIZE, Reach::Alone),
        2,
        "the jobs that fit are not in its way"
    );
}

#[tokio::test]
async fn a_place_in_line_that_is_given_up_is_nobodys_and_a_machines_slot_cannot_be_given_back_from_outside() {
    let mut w = World::new(1);
    let Claim::Start(ticket) = w.m.claim(SIZE, None) else {
        panic!("room");
    };
    let runner = w.start_on(ticket).await.expect("start");
    let Claim::Waits { ticket: waiting, .. } = w.m.claim(SIZE, None) else {
        panic!("full");
    };
    // The scaler's bookkeeping going wrong may not free memory a machine holds.
    w.m.release(ticket);
    w.m.withdraw(ticket);
    assert_eq!(w.slots(), 1);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    w.m.withdraw(waiting);
    assert_eq!(w.m.snapshot().waiting, 0);
    w.parts.vms.end(job_name(&runner), End::Ok);
    pass(&w.m, 5);
    assert!(!w.m.ready(waiting), "a place that was given up never gets a turn");
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 1);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_start_that_fails_leaves_a_registration_to_remove_and_no_machine() {
    let mut w = World::new(1);
    let Claim::Start(ticket) = w.m.claim(SIZE, None) else {
        panic!("room");
    };
    w.parts.vms.fail_start(1);
    let error = w.start_on(ticket).await.expect_err("the vm-host does not start");
    assert_eq!(error.0, "the vm-host did not start");
    assert_eq!(w.parts.vms.standing(), Vec::<String>::new());
    assert_eq!(w.m.registrations_to_remove().len(), 1);
    assert_eq!(w.m.registrations_to_remove()[0].runner_id, Some(1));
    // The slot is still the scaler's, which gives it back.
    assert_eq!(w.slots(), 1);
    w.m.release(ticket);
    w.assert_nothing_left();
}

// --- a daemon that starts again ----------------------------------------------------------------------------------

#[tokio::test]
async fn a_registration_that_was_only_intended_when_the_daemon_died_is_removed() {
    let mut w = World::new(1);
    let runner = w.name();
    w.m.registering(&runner, REPO, SET);
    // GitHub may have registered it or not: nobody heard the answer.
    w.registered.insert(runner.clone());
    assert_eq!(
        w.m.registrations_to_remove(),
        [],
        "it is being registered right now"
    );
    w.restart();
    let stale = w.m.registrations_to_remove();
    assert_eq!(stale.len(), 1);
    assert_eq!(
        (stale[0].runner.as_str(), stale[0].runner_id),
        (runner.as_str(), None)
    );
    assert_eq!((stale[0].repo.as_str(), stale[0].scale_set_id), (REPO, SET));
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_registration_github_refused_leaves_no_trace_and_one_nobody_heard_of_is_removed_by_name() {
    let mut w = World::new(1);
    let refused = w.name();
    w.m.registering(&refused, REPO, SET);
    w.m.not_registered(&refused);
    let unsure = w.name();
    w.m.registering(&unsure, REPO, SET);
    w.m.registration_unsure(&unsure);
    assert_eq!(
        w.m.registrations_to_remove()
            .iter()
            .map(|r| r.runner.clone())
            .collect::<Vec<_>>(),
        [unsure]
    );
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_daemon_that_died_before_its_vm_host_existed_ends_the_job_as_daemon_restart() {
    let mut w = World::new(1);
    let runner = w.start().await;
    w.parts.vms.forget(job_name(&runner));
    w.restart();
    assert_eq!(w.slots(), 0, "no machine, no memory");
    assert_eq!(w.m.registrations_to_remove().len(), 1);
    assert_eq!(w.m.registrations_to_remove()[0].runner_id, Some(1));
    // GitHub had given the job to it already.
    w.github(EventKind::Started, &runner, "");
    w.github(EventKind::Completed, &runner, "failed");
    pass(&w.m, 2);
    assert_eq!(w.ends(), [(runner, EndKind::DaemonRestart)]);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_machine_that_boots_or_runs_while_the_daemon_starts_again_is_adopted_and_its_job_goes_on() {
    let mut w = World::new(2);
    w.parts.vms.slow_boot(true);
    let booting = w.start().await;
    w.parts.vms.slow_boot(false);
    let runs = w.running().await;
    pass(&w.m, 2);

    w.restart();
    // Counted before anything else is decided.
    let snapshot = w.m.snapshot();
    assert_eq!(
        snapshot
            .budget
            .slots
            .iter()
            .map(|s| s.origin.name())
            .collect::<Vec<_>>(),
        ["adopted", "adopted"]
    );
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    assert_eq!(w.parts.vms.standing().len(), 2, "nothing was stopped");
    assert_eq!(w.parts.vms.killed(), Vec::<String>::new());
    let adopted: Vec<String> = w
        .parts
        .roster
        .runners(REPO, SET)
        .into_iter()
        .map(|r| r.name)
        .collect();
    assert_eq!(adopted, [booting.clone(), runs.clone()]);
    assert!(w.parts.roster.runners(REPO, SET).iter().all(|r| r.adopted));
    pass(&w.m, 61);
    let Claim::Waits { ticket: third, why } = w.m.claim(SIZE, None) else {
        panic!("adopted machines hold their memory");
    };
    assert_eq!(why, "full");
    w.m.withdraw(third);

    w.parts.vms.ready(job_name(&booting));
    pass(&w.m, 1);
    w.github(EventKind::Started, &booting, "");
    for runner in [&booting, &runs] {
        w.parts.vms.end(job_name(runner), End::Ok);
        w.github(EventKind::Completed, runner, "succeeded");
    }
    pass(&w.m, 2);
    let mut reported = ids(&w.reports());
    reported.sort();
    assert_eq!(
        reported,
        [
            format!("{booting}/completed"),
            format!("{booting}/started"),
            format!("{runs}/completed"),
            format!("{runs}/started")
        ],
        "each start and each end once, across the two daemons"
    );
    assert!(
        w.reports()
            .iter()
            .filter_map(|r| r.end)
            .all(|end| end == EndKind::Success)
    );
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_jobs_disk_figures_go_on_across_a_daemon_that_starts_again_and_end_in_its_record() {
    let mut w = World::new(2);
    let runner = w.running().await;
    let job = job_name(&runner).to_string();
    let psi = |some, full| Psi { some, full };
    let disk_of = |w: &World| {
        let snapshot = w.m.snapshot();
        let machine = snapshot
            .machines
            .iter()
            .find(|m| m.runner == runner)
            .expect("the machine");
        (machine.disk_read_bytes, machine.disk_written_bytes)
    };
    pass(&w.m, 1);
    assert_eq!(disk_of(&w), (None, None), "nothing read yet is none, not 0");
    w.parts.vms.disk(&job, 2 * GIB, GIB);
    w.parts.vms.host_io(&job, psi(9900, 6150));
    pass(&w.m, 1);
    assert_eq!(disk_of(&w), (Some(2 * GIB), Some(GIB)));

    w.restart();
    pass(&w.m, 1);
    assert_eq!(
        disk_of(&w),
        (Some(2 * GIB), Some(GIB)),
        "the adopted machine's totals go on"
    );
    w.parts.vms.disk(&job, 5 * GIB, u64::MAX);
    w.parts.vms.host_io(&job, psi(100, 0));
    pass(&w.m, 1);
    assert_eq!(disk_of(&w), (Some(5 * GIB), Some(u64::MAX)));
    w.parts.vms.end(&job, End::Ok);
    w.github(EventKind::Completed, &runner, "succeeded");
    pass(&w.m, 2);

    let reports = w.reports();
    let done = &reports.last().expect("the end").machine;
    assert_eq!(
        (done.disk_read_bytes, done.disk_written_bytes, done.host_io_peak),
        (Some(5 * GIB), Some(u64::MAX), Some(psi(9900, 6150))),
        "the end has the job's totals and the worst disk wait before the restart"
    );
    let record = w
        .parts
        .store
        .load()
        .into_iter()
        .find(|r| r.runner == runner)
        .expect("the record");
    let ended = record.ended.expect("its end");
    assert_eq!(
        (
            ended.disk_read_bytes,
            ended.disk_written_bytes,
            ended.host_io_peak
        ),
        (Some(5 * GIB), Some(u64::MAX), Some(psi(9900, 6150)))
    );
    w.assert_nothing_left();
}

#[tokio::test]
async fn machines_that_ended_while_no_daemon_ran_are_ended_with_what_their_vm_host_wrote() {
    let mut w = World::new(3);
    let finished = w.running().await;
    let killed = w.running().await;
    let silent = w.running().await;
    w.parts.vms.end(job_name(&finished), End::Ok);
    w.parts.vms.die(job_name(&killed));
    w.parts.vms.hang(job_name(&silent));

    w.restart();
    assert_eq!(
        w.parts.vms.killed(),
        [job_name(&silent).to_string()],
        "a silent vm-host is ended first"
    );
    assert_eq!(w.parts.vms.standing(), Vec::<String>::new());
    assert_eq!(
        w.parts.vms.files(),
        Vec::<String>::new(),
        "disk, socket and state are removed"
    );
    assert_eq!(w.slots(), 0);
    assert_eq!(w.m.registrations_to_remove().len(), 3);
    w.github(EventKind::Completed, &finished, "succeeded");
    pass(&w.m, RESULT_WAIT.as_secs() + 2);
    let mut ends = w.ends();
    ends.sort();
    assert_eq!(
        ends,
        [
            (finished, EndKind::Success),
            (killed, EndKind::GuestLost),
            (silent, EndKind::GuestLost)
        ]
    );
    w.assert_nothing_left();
}

#[tokio::test]
async fn after_the_mac_started_again_every_job_of_before_ended_as_host_shutdown() {
    let mut w = World::new(2);
    let ran = w.running().await;
    let idle = w.start().await;
    w.reboot();
    assert_eq!(w.slots(), 0);
    assert_eq!(w.parts.vms.files(), Vec::<String>::new());
    pass(&w.m, RESULT_WAIT.as_secs() + 2);
    // The one without a job has nothing to report.
    assert_eq!(w.ends(), [(ran, EndKind::HostShutdown)]);
    assert_eq!(w.m.registrations_to_remove().len(), 2);
    let _ = idle;
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_machine_nobody_has_a_record_of_is_ended_and_removed() {
    let mut w = World::new(1);
    let runner = w.start().await;
    w.parts.store.remove(job_name(&runner));
    w.restart();
    assert_eq!(w.parts.vms.killed(), [job_name(&runner).to_string()]);
    assert_eq!(w.parts.vms.standing(), Vec::<String>::new());
    assert_eq!(w.parts.vms.files(), Vec::<String>::new());
    assert_eq!(w.slots(), 0);
}

#[tokio::test]
async fn a_daemon_that_dies_between_a_machines_end_and_its_report_reports_it_once_after_it_starts_again() {
    let mut w = World::new(1);
    let runner = w.running().await;
    w.parts.vms.end(job_name(&runner), End::Failed);
    pass(&w.m, 2);
    assert_eq!(w.ends(), [], "GitHub's word is waited for");
    w.restart();
    w.restart();
    w.github(EventKind::Completed, &runner, "failed");
    pass(&w.m, 2);
    w.restart();
    pass(&w.m, RESULT_WAIT.as_secs() + 2);
    assert_eq!(w.ends(), [(runner.clone(), EndKind::Failure)]);
    // Reported, and the registration still at GitHub: it is still named for removal after another start.
    assert_eq!(w.m.registrations_to_remove().len(), 1);
    w.restart();
    assert_eq!(w.m.registrations_to_remove().len(), 1);
    w.assert_nothing_left();
    w.restart();
    assert_eq!(w.m.registrations_to_remove(), []);
    assert_eq!(w.ends().len(), 1);
}

/// One job's whole life, step by step, and whatever the world does next when the daemon is not there to see it.
#[tokio::test]
async fn a_daemon_that_dies_at_any_step_of_a_jobs_life_leaves_nothing_and_reports_the_job_once() {
    // The steps a job takes; the daemon dies after step `crash` and starts again.
    const STEPS: usize = 7;
    for crash in 0..=STEPS {
        for vm_survives in [true, false] {
            let mut w = World::new(1);
            let mut runner = None;
            let mut job_started = false;
            for step in 1..=STEPS {
                if step == crash + 1 {
                    if !vm_survives {
                        for job in w.parts.vms.standing() {
                            w.parts.vms.die(&job);
                        }
                    }
                    w.restart();
                    if step == 1 {
                        // A daemon that just started watches the Mac for a calm minute before it takes a job.
                        assert!(
                            matches!(w.m.claim(SIZE, None), Claim::Waits { ticket, .. } if { w.m.withdraw(ticket); true })
                        );
                        pass(&w.m, 61);
                    }
                }
                let alive = runner
                    .as_deref()
                    .is_some_and(|r: &str| w.parts.vms.standing().contains(&job_name(r).to_string()));
                match step {
                    1 => runner = Some(w.start().await),
                    2 => pass(&w.m, 3),
                    3 => {
                        // GitHub hands the job over only to an Actions runner that is there.
                        if alive {
                            w.github(EventKind::Started, runner.as_deref().expect("runner"), "");
                            job_started = true;
                        }
                    }
                    4 => pass(&w.m, 30),
                    5 => {
                        if alive {
                            w.parts
                                .vms
                                .end(job_name(runner.as_deref().expect("runner")), End::Ok);
                        }
                    }
                    6 => {
                        if job_started {
                            let result = if alive { "succeeded" } else { "failed" };
                            w.github(EventKind::Completed, runner.as_deref().expect("runner"), result);
                        }
                    }
                    _ => pass(&w.m, 2),
                }
                assert!(
                    w.parts.vms.standing().len() <= w.slots(),
                    "a machine without a grant"
                );
            }
            pass(&w.m, RESULT_WAIT.as_secs() + 5);
            let runner = runner.expect("runner");
            let expected: Vec<String> = if job_started {
                vec![format!("{runner}/started"), format!("{runner}/completed")]
            } else {
                vec![]
            };
            assert_eq!(
                ids(&w.reports()),
                expected,
                "crash after step {crash}, vm-host survives: {vm_survives}"
            );
            w.assert_nothing_left();
        }
    }
}

#[tokio::test]
async fn a_stop_in_the_moment_the_mac_wakes_is_not_put_off_by_the_time_it_slept() {
    let mut w = World::new(1);
    let runner = w.start().await;
    let job = job_name(&runner).to_string();
    pass(&w.m, 2);
    w.parts.vms.hang(&job);
    // The Mac sleeps for a few minutes and wakes; before the daemon's next look at it, the scaler retires the
    // machine. The time to its forced end runs from now, not from now plus the sleep.
    w.m.with_host(|host| host.sleep(Millis::mins(4)));
    w.m.stop(&job);
    pass(&w.m, 40);
    assert_eq!(w.parts.vms.killed(), [job.as_str()]);
    assert_eq!(w.slots(), 0);
    w.assert_nothing_left();
}

#[test]
fn a_pause_and_a_drain_tell_the_polls_in_flight_once() {
    let w = World::new(2);
    let before = w.nudges();
    w.m.pause(true);
    w.m.pause(true);
    assert_eq!(w.nudges(), before + 1);
    w.m.pause(false);
    assert_eq!(w.nudges(), before + 2);
    w.m.drain();
    w.m.drain();
    assert_eq!(w.nudges(), before + 3);
}

#[tokio::test]
async fn a_machine_lost_under_its_job_is_counted_until_github_lets_the_job_go() {
    let mut w = World::new(4);
    // One whose guest never came up dies: it took no job.
    let never_up = w.start().await;
    w.parts.vms.die(job_name(&never_up));
    // One came up and dies before any word of a job came for it.
    let idle = w.start().await;
    w.parts.vms.ready(job_name(&idle));
    pass(&w.m, 1);
    w.parts.vms.die(job_name(&idle));
    // Two die under their jobs.
    let (first, second) = (w.start().await, w.start().await);
    w.github(EventKind::Started, &first, "");
    w.github(EventKind::Started, &second, "");
    w.parts.vms.die(job_name(&first));
    w.parts.vms.die(job_name(&second));
    pass(&w.m, 2);
    assert_eq!(w.parts.vms.standing(), Vec::<String>::new());
    // A start can go with a session of GitHub's: the one that died idle counts until GitHub was asked about it, the
    // one that never came up does not.
    assert_eq!(w.m.lost_with_job(REPO, SET), 3);
    w.registered.remove(&idle);
    w.m.answered(&idle, cf_daemon::Answer::Removed);
    assert_eq!(w.m.lost_with_job(REPO, SET), 2, "GitHub still counts both jobs");
    assert_eq!(w.m.lost_with_job(REPO, SET + 1), 0, "and for this scale set only");
    assert_eq!(
        w.m.lost_with_job("org/other", SET),
        0,
        "not for another repository's scale set that has the same number"
    );
    // GitHub says how the first ended; the registration of the second is gone, and its job with it.
    w.github(EventKind::Completed, &first, "failed");
    assert_eq!(w.m.lost_with_job(REPO, SET), 1);
    w.registered.remove(&second);
    w.m.answered(&second, cf_daemon::Answer::Gone);
    assert_eq!(w.m.lost_with_job(REPO, SET), 0);
    w.assert_nothing_left();
}

/// A job whose end only GitHub's answer about the registration told (its messages went with a session) is over, and
/// the scaler's counts from before that answer still name it: it counts against those, and not against counts that
/// came after. A job whose end GitHub's messages told, and a removal with no job, count against none.
#[tokio::test]
async fn a_job_over_by_githubs_answer_alone_counts_against_counts_from_before_the_answer_only() {
    let mut w = World::new(4);
    // One came up, ran a job nobody heard of, and went.
    let unheard = w.start().await;
    w.parts.vms.ready(job_name(&unheard));
    pass(&w.m, 1);
    w.parts.vms.end(job_name(&unheard), End::Ok);
    // One ran a job GitHub told of, start and end.
    let told = w.start().await;
    w.github(EventKind::Started, &told, "");
    w.github(EventKind::Completed, &told, "succeeded");
    w.parts.vms.end(job_name(&told), End::Ok);
    // One came up and took no job, and one holds a job nobody heard of yet.
    let idle = w.start().await;
    w.parts.vms.ready(job_name(&idle));
    let busy = w.start().await;
    w.parts.vms.ready(job_name(&busy));
    pass(&w.m, 2);
    let before = w.m.unheard_mark();
    assert_eq!(
        w.m.ended_unheard(REPO, SET, before),
        0,
        "nothing is over by an answer yet"
    );
    // GitHub removed the registrations of the first two with their jobs, removes the idle one at the Runner's request,
    // and keeps the busy one's.
    for (runner, answer) in [
        (&unheard, Answer::Gone),
        (&told, Answer::Gone),
        (&idle, Answer::Removed),
        (&busy, Answer::Busy),
    ] {
        if !matches!(answer, Answer::Busy) {
            w.registered.remove(runner);
        }
        w.m.answered(runner, answer);
    }
    assert_eq!(w.m.ended_unheard(REPO, SET, before), 1);
    assert_eq!(
        w.m.ended_unheard(REPO, SET, before),
        1,
        "asking forgets nothing counts still name"
    );
    assert_eq!(
        w.m.ended_unheard(REPO, SET + 1, before),
        0,
        "for this scale set only"
    );
    assert_eq!(
        w.m.ended_unheard("org/other", SET, before),
        0,
        "not for another repository's scale set that has the same number"
    );
    let after = w.m.unheard_mark();
    assert_eq!(w.m.ended_unheard(REPO, SET + 1, after), 0);
    assert_eq!(
        w.m.ended_unheard(REPO, SET, before),
        1,
        "another scale set's newer counts forget nothing of this one's"
    );
    // The same answer again is no second job.
    w.m.answered(&unheard, Answer::Gone);
    assert_eq!(w.m.unheard_mark(), after, "no newer answer");
    assert_eq!(w.m.ended_unheard(REPO, SET, before), 1);
    // Counts that came after the answer no longer name the job, and it is forgotten.
    assert_eq!(w.m.ended_unheard(REPO, SET, after), 0);
    assert_eq!(w.m.ended_unheard(REPO, SET, before), 0);
}

#[tokio::test]
async fn a_machine_that_dies_before_it_was_seen_up_but_took_a_job_is_lost_and_not_a_failed_start() {
    let mut w = World::new(2);
    w.parts.vms.slow_boot(true);
    let runner = w.start().await;
    // The vm-host dies between two looks; GitHub's word that the job started arrives after.
    w.parts.vms.die(job_name(&runner));
    pass(&w.m, 2);
    w.github(EventKind::Started, &runner, "");
    w.github(EventKind::Completed, &runner, "failed");
    pass(&w.m, 1);
    assert_eq!(w.ends(), [(runner, EndKind::GuestLost)]);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_job_githubs_word_names_before_the_vm_host_wrote_anything_runs_to_its_end() {
    let mut w = World::new(2);
    w.parts.vms.late_state(true);
    let runner = w.start().await;
    // GitHub's word that the job started is here before the first look finds anything of the vm-host.
    w.github(EventKind::Started, &runner, "");
    pass(&w.m, 3);
    assert_eq!(
        w.m.snapshot()
            .machines
            .iter()
            .map(|m| m.state)
            .collect::<Vec<_>>(),
        ["running"],
        "a vm-host that has not written yet is no machine that is gone"
    );
    assert_eq!(w.parts.vms.killed(), Vec::<String>::new());
    w.parts.vms.written(job_name(&runner));
    pass(&w.m, 2);
    w.parts.vms.end(job_name(&runner), End::Ok);
    w.github(EventKind::Completed, &runner, "succeeded");
    pass(&w.m, 2);
    assert_eq!(w.ends(), [(runner, EndKind::Success)]);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_vm_host_that_never_writes_anything_under_a_job_is_ended_as_one_that_hangs() {
    let mut w = World::new(2);
    w.parts.vms.late_state(true);
    let runner = w.start().await;
    w.github(EventKind::Started, &runner, "");
    // The time a vm-host may be silent, and no more: no wait without an end.
    pass(&w.m, 59);
    assert_eq!(w.ends(), []);
    pass(&w.m, 30);
    w.github(EventKind::Completed, &runner, "failed");
    pass(&w.m, 30);
    assert_eq!(w.ends(), [(runner, EndKind::GuestLost)]);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_look_at_a_vm_host_that_does_not_answer_keeps_nobody_else_waiting() {
    let mut w = World::new(2);
    let runner = w.running().await;
    let held = w.parts.vms.hold_looks();
    let (m, ticking) = (w.m.clone(), w.m.clone());
    let tick = std::thread::spawn(move || ticking.tick());
    assert!(
        held.waiting(Duration::from_secs(10)),
        "the tick looks at the vm-host"
    );
    // What the listeners ask and tell meanwhile: a slot, the Mac's state, GitHub's word of a job.
    let (asked, answered) = std::sync::mpsc::channel();
    let name = runner.clone();
    let asking = std::thread::spawn(move || {
        let state = m.state();
        let claim = m.claim(SIZE, None);
        m.job(&JobEvent {
            kind: EventKind::Completed,
            runner: name,
            repo: REPO.into(),
            job: "build".into(),
            workflow: "ci.yml".into(),
            run_id: 42,
            event: "push".into(),
            queued_at: None,
            started_at: None,
            at: time::OffsetDateTime::UNIX_EPOCH,
            result: "succeeded".into(),
            out_of_memory: false,
        });
        let _ = asked.send((state, claim));
    });
    let got = answered.recv_timeout(Duration::from_secs(5));
    held.let_go();
    tick.join().expect("the tick");
    asking.join().expect("the asking");
    let (state, claim) = got.expect("an answer while the look still waits");
    assert_eq!(state, (true, String::new()));
    assert!(matches!(claim, Claim::Start(_)), "{claim:?}");
    // The look that waited is still told to the machine, and the word that came meanwhile is kept.
    w.parts.vms.end(job_name(&runner), End::Ok);
    pass(&w.m, 2);
    assert_eq!(w.ends(), [(runner, EndKind::Success)]);
}

#[tokio::test]
async fn a_vm_host_that_hangs_before_it_wrote_anything_is_ended_by_the_runner_that_starts_next() {
    let mut w = World::new(1);
    w.parts.vms.late_state(true);
    let runner = w.start().await;
    assert_eq!(
        w.parts.vms.standing(),
        [job_name(&runner)],
        "its process is there"
    );
    // The Runner dies; the one that starts finds a record and no state, and a process only the record names.
    w.restart();
    assert_eq!(
        w.parts.vms.standing(),
        Vec::<String>::new(),
        "the vm-host of before is ended, not left to boot a machine nobody counts"
    );
    assert_eq!(w.slots(), 0);
    w.github(EventKind::Started, &runner, "");
    w.github(EventKind::Completed, &runner, "failed");
    pass(&w.m, 2);
    assert_eq!(w.ends(), [(runner, EndKind::DaemonRestart)]);
    w.assert_nothing_left();
}

// --- the room the polls in flight offer ----------------------------------------------------------------------------

/// The memory the Mac's other programs leave: enough to stay open, too little for one machine of the test's size.
fn memory_for_no_machine(w: &World) -> u64 {
    w.parts.settings.away.floor_bytes + GIB
}

#[test]
fn the_last_slot_one_scale_set_takes_ends_the_polls_that_still_offer_it() {
    // A Mac laptop, 2026-10-12: eight scale sets each offered GitHub the one slot that was free, GitHub assigned a job
    // to several, and all but one waited in line for memory while the other Mac had room.
    let w = World::new(2);
    assert_eq!(
        w.m.open_slots(SIZE, Reach::Alone),
        2,
        "a listener begins its poll with room"
    );
    let before = w.nudges();
    assert!(matches!(w.m.claim(SIZE, None), Claim::Start(_)));
    assert_eq!(
        w.nudges(),
        before,
        "a slot is left: every poll's offer still holds"
    );
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 1);
    assert!(matches!(w.m.claim(SIZE, None), Claim::Start(_)));
    assert_eq!(w.nudges(), before + 1, "the last slot went: the polls are told");
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    // A job GitHub assigned all the same waits in line, and nobody is told twice of room that was gone already.
    assert!(matches!(w.m.claim(SIZE, None), Claim::Waits { .. }));
    assert_eq!(w.nudges(), before + 1);
}

#[test]
fn a_promise_for_the_last_slot_ends_the_polls_that_still_offer_it() {
    let w = World::new(1);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 1);
    let before = w.nudges();
    let ticket = w.m.reserve(SIZE).expect("a slot");
    assert_eq!(w.nudges(), before + 1);
    // The promise is made a machine's: nothing more went.
    assert!(matches!(w.m.claim(SIZE, Some(ticket)), Claim::Start(_)));
    assert_eq!(w.nudges(), before + 1);
}

#[test]
fn a_slot_no_poll_was_told_of_ends_no_poll() {
    let w = World::new(1);
    let before = w.nudges();
    assert!(matches!(w.m.claim(SIZE, None), Claim::Start(_)));
    assert_eq!(w.nudges(), before);
}

#[test]
fn room_that_went_or_came_back_with_the_macs_memory_is_told_at_the_next_look_and_every_five_seconds_at_most()
{
    let w = World::new(2);
    let short = memory_for_no_machine(&w);
    let set = |bytes: u64| w.m.with_host(|host| host.set(|r| r.available_bytes = bytes));
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 2);
    let before = w.nudges();
    pass(&w.m, 3);
    assert_eq!(w.nudges(), before, "nothing changed: no poll is ended");

    set(short);
    pass(&w.m, 1);
    assert_eq!(
        w.nudges(),
        before + 1,
        "room went: told at the first look that sees it"
    );
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    pass(&w.m, 10);
    assert_eq!(w.nudges(), before + 1, "and once");

    // The polls now offer nothing: room that comes back must end them too, or the Mac idles for the rest of a poll.
    set(64 * GIB);
    pass(&w.m, 1);
    assert_eq!(
        w.nudges(),
        before + 2,
        "room came back: told at the first look that sees it"
    );
    pass(&w.m, 10);
    assert_eq!(
        w.nudges(),
        before + 2,
        "and once, also while no listener has asked again"
    );

    // Memory that comes and goes ends the polls every five seconds at most.
    assert_eq!(
        w.m.open_slots(SIZE, Reach::Alone),
        2,
        "the listeners asked again and offer the room"
    );
    set(short);
    pass(&w.m, 1);
    assert_eq!(w.nudges(), before + 3);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    set(64 * GIB);
    pass(&w.m, 4);
    assert_eq!(
        w.nudges(),
        before + 3,
        "within five seconds of the last time: not yet"
    );
    pass(&w.m, 1);
    assert_eq!(w.nudges(), before + 4, "and then");

    // Room that went and came back within the wait is what the listeners heard: nothing is owed for it.
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 2);
    set(short);
    pass(&w.m, 2);
    set(64 * GIB);
    pass(&w.m, 10);
    assert_eq!(w.nudges(), before + 4);
}

#[test]
fn a_size_no_listener_asked_about_and_a_pause_the_listeners_heard_of_ring_no_bell_at_a_look() {
    let w = World::new(2);
    let before = w.nudges();
    w.m.with_host(|host| host.set(|r| r.available_bytes = w.parts.settings.away.floor_bytes + GIB));
    pass(&w.m, 10);
    assert_eq!(w.nudges(), before, "no poll offers anything");

    let w = World::new(2);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 2);
    let before = w.nudges();
    w.m.pause(true);
    assert_eq!(w.nudges(), before + 1);
    // The listeners ask again at once and hear that nothing fits.
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    pass(&w.m, 10);
    assert_eq!(
        w.nudges(),
        before + 1,
        "the pause told them: a look does not tell them again"
    );
}

#[test]
fn an_open_mac_with_no_room_for_a_size_says_so_once_and_when_one_fits_again() {
    // A 16 GB Mac, 2026-10-12: open for hours, "taking jobs", and not one job, because its other programs left room
    // for no machine of the only size it serves. Its log said nothing.
    let w = World::new(2);
    let log = Log::start();
    let set = |bytes: u64| w.m.with_host(|host| host.set(|r| r.available_bytes = bytes));
    set(memory_for_no_machine(&w));
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().short_of(SIZE), Some("memory"));
    for _ in 0..3 {
        assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
        pass(&w.m, 30);
    }
    let said = "the host is open, but no machine of this size fits now: its jobs stay at GitHub size=\"cf-2g\" why=\"memory\"";
    assert_eq!(log.lines("of this size"), [said]);
    assert_eq!(log.lines("the host is closed"), Vec::<String>::new());

    set(64 * GIB);
    pass(&w.m, 1);
    assert_eq!(w.m.snapshot().short_of(SIZE), None);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 2);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 2);
    assert_eq!(
        log.lines("of this size"),
        [said, "a machine of this size fits again size=\"cf-2g\""]
    );
}

#[test]
fn a_mac_its_own_machines_fill_and_a_closed_mac_are_not_said_to_be_short_of_memory() {
    let w = World::new(1);
    let log = Log::start();
    assert!(matches!(w.m.claim(SIZE, None), Claim::Start(_)));
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    assert_eq!(w.m.snapshot().short_of(SIZE), None, "full of its own machines");
    w.m.pause(true);
    w.m.with_host(|host| host.set(|r| r.available_bytes = w.parts.settings.away.floor_bytes + GIB));
    pass(&w.m, 1);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    assert_eq!(
        w.m.snapshot().short_of(SIZE),
        None,
        "closed: the Mac says why itself"
    );
    assert_eq!(log.lines("of this size"), Vec::<String>::new());
}

#[test]
fn room_one_listener_heard_is_gone_is_still_told_to_those_whose_polls_offer_it() {
    // Many scale sets of one size share the Mac, each with a poll of its own. One that asks again in the wait
    // after the listeners were last told hears what is true now; that must not pass for what the others heard.
    let w = World::new(2);
    let short = memory_for_no_machine(&w);
    let set = |bytes: u64| w.m.with_host(|host| host.set(|r| r.available_bytes = bytes));
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 2);
    let before = w.nudges();
    set(short);
    pass(&w.m, 1);
    assert_eq!(w.nudges(), before + 1);
    assert_eq!(
        w.m.open_slots(SIZE, Reach::Alone),
        0,
        "every listener asks again and offers nothing"
    );

    // Room comes back within the wait, and one listener, whose poll ended by itself, hears of it.
    set(64 * GIB);
    pass(&w.m, 1);
    assert_eq!(
        w.nudges(),
        before + 1,
        "within five seconds of the last time: not yet"
    );
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 2);
    pass(&w.m, 4);
    assert_eq!(
        w.nudges(),
        before + 2,
        "the others still offer nothing while there is room: they are told"
    );
    assert_eq!(
        w.m.open_slots(SIZE, Reach::Alone),
        2,
        "every listener asks again and offers the room"
    );

    // The same with room that goes: the others still offer a slot that is gone, and a job GitHub assigns to it
    // waits in line here.
    set(short);
    pass(&w.m, 1);
    assert_eq!(
        w.nudges(),
        before + 2,
        "within five seconds of the last time: not yet"
    );
    assert_eq!(
        w.m.open_slots(SIZE, Reach::Alone),
        0,
        "one listener asks and hears that the room is gone"
    );
    pass(&w.m, 4);
    assert_eq!(
        w.nudges(),
        before + 3,
        "the others still offer the slot: they are told"
    );
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    pass(&w.m, 10);
    assert_eq!(w.nudges(), before + 3, "and once");
}

#[test]
fn a_bell_rung_for_another_reason_leaves_nothing_owed_to_the_listeners() {
    // A slot given back rings every bell: each listener asks again, and what it heard before counts no more. A
    // look must not ring again for it.
    let w = World::new(1);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 1);
    let ticket = w.m.reserve(SIZE).expect("a slot");
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    let before = w.nudges();
    w.m.release(ticket);
    assert_eq!(w.nudges(), before + 1, "the slot is back: the listeners are told");
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 1);
    pass(&w.m, 10);
    assert_eq!(
        w.nudges(),
        before + 1,
        "they heard of it: no look tells them again"
    );
}

#[tokio::test]
async fn a_mac_whose_own_machine_takes_the_memory_is_not_said_to_be_short_of_it() {
    // One machine runs and the Mac's memory carries no second, although its cap would: that is a Mac full of its
    // own machines, which are there to see, and not one whose other programs leave no room.
    let mut w = World::new(2);
    let log = Log::start();
    let floor = w.parts.settings.away.floor_bytes;
    let machine = w.parts.settings.host_bytes(SIZE);
    let set = |w: &World, bytes: u64| w.m.with_host(|host| host.set(|r| r.available_bytes = bytes));
    let runner = w.running().await;
    // What is still to come for the machine that runs, and the floor, leave a second one a gigabyte too little.
    set(&w, floor + machine + GIB);
    pass(&w.m, 1);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    assert_eq!(room_of(&w, SIZE).free, Some(0));
    assert_eq!(
        w.m.snapshot().short_of(SIZE),
        None,
        "without its own machine a second would fit"
    );
    // The machine has taken most of its memory from the Mac: the same holds.
    let held = 1536 * MIB;
    w.parts.vms.usage(job_name(&runner), held, 0);
    set(&w, floor + machine + GIB - held);
    pass(&w.m, 2);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    assert_eq!(
        w.m.snapshot().short_of(SIZE),
        None,
        "what its own machine holds is not what else runs on the Mac"
    );
    assert_eq!(log.lines("of this size"), Vec::<String>::new());

    // The Mac's other programs take more: with what the machine holds given back, no machine would fit now.
    set(&w, floor + 256 * MIB);
    pass(&w.m, 1);
    assert_eq!(w.m.open_slots(SIZE, Reach::Alone), 0);
    assert_eq!(w.m.snapshot().short_of(SIZE), Some("memory"));
    assert_eq!(log.lines("of this size").len(), 1);
}

// --- what each size meets, for the console ----------------------------------------------------------------------------

/// What a size meets without memory figures: how many fit, `None` for never, and why.
fn said(size: Size, free: Option<u32>, why: Option<&'static str>) -> SizeRoom {
    SizeRoom {
        size,
        free,
        why,
        need_bytes: None,
        short_bytes: None,
    }
}

fn room_of(w: &World, size: Size) -> SizeRoom {
    *w.m.snapshot().room(size)
}

#[test]
fn every_size_is_said_once_with_how_many_fit_and_sizes_over_the_cap_are_never_run() {
    // An 8 GiB Mac given to CI: a cap of 5 GiB, so never a cf-6g or cf-8g machine, whatever it has available.
    let w = World::on(cf_budget::Settings::for_host(
        cf_budget::HostFacts {
            total_bytes: 8 * GIB,
            cores: 8,
        },
        cf_budget::Mode::Dedicated,
    ));
    w.m.with_host(|host| host.set(|r| r.available_bytes = 8 * GIB));
    pass(&w.m, 2);
    let never = |size| said(size, None, Some("never"));
    assert_eq!(
        w.m.snapshot().rooms,
        [
            said(Size::G2, Some(2), None),
            said(Size::G4, Some(1), None),
            never(Size::G6),
            never(Size::G8)
        ]
    );
    // A pause closes the sizes it runs, and a size it never runs stays never.
    w.m.pause(true);
    assert_eq!(
        w.m.snapshot().rooms,
        [
            said(Size::G2, Some(0), Some("paused")),
            said(Size::G4, Some(0), Some("paused")),
            never(Size::G6),
            never(Size::G8)
        ]
    );
}

#[test]
fn a_size_its_other_programs_leave_no_memory_for_says_how_much_it_needs_and_lacks() {
    let w = World::new(2);
    let settings = &w.parts.settings;
    let available = memory_for_no_machine(&w);
    w.m.with_host(|host| host.set(|r| r.available_bytes = available));
    pass(&w.m, 1);
    let room = room_of(&w, SIZE);
    // One machine of its size and the floor, where it has the floor and a gigabyte.
    let need = settings.host_bytes(SIZE) + settings.away.floor_bytes;
    assert_eq!(
        (room.free, room.why, room.need_bytes, room.short_bytes),
        (Some(0), Some("memory"), Some(need), Some(need - available))
    );
}

#[test]
fn a_mac_its_own_machines_fill_says_full_for_the_size() {
    let w = World::new(1);
    assert!(matches!(w.m.claim(SIZE, None), Claim::Start(_)));
    let room = room_of(&w, SIZE);
    assert_eq!(
        (room.free, room.why, room.need_bytes, room.short_bytes),
        (Some(0), Some("full"), None, None)
    );
}

#[tokio::test]
async fn the_minis_second_machine_its_first_keeps_out_is_full_with_what_it_needs() {
    // A 16 GB Mac host of 2026-10-13 with its first cf-4g machine: a second one needs 6515 MiB available. Short of that
    // because of the first, the Mac is full, not short of memory, and the console hears both numbers.
    let (w, _) = mac16::with_one(mac16::PEAK, Some(mac16::HELD)).await;
    let available = mac16::needed(mac16::HELD) - GIB;
    assert!(!mac16::second_fits(&w, available));
    let room = room_of(&w, Size::G4);
    assert_eq!(
        (room.free, room.why, room.need_bytes, room.short_bytes),
        (Some(0), Some("full"), Some(6515 * MIB), Some(GIB))
    );
    // Its other programs take all but 100 MiB over the floor: with what the first holds given back, a second still
    // would not fit.
    let available = mac16::settings().away.floor_bytes + 100 * MIB;
    assert!(!mac16::second_fits(&w, available));
    let room = room_of(&w, Size::G4);
    assert_eq!(
        (room.free, room.why, room.need_bytes, room.short_bytes),
        (
            Some(0),
            Some("memory"),
            Some(6515 * MIB),
            Some(6515 * MIB - available)
        )
    );
}

// --- what the Mac holds for a machine --------------------------------------------------------------------------------

/// A 16 GB Mac host of 2026-10-13: 16 GB, dedicated (a cap of 12 GB, a floor of 2 GB, 6 vCPUs), one cf-4g machine at a
/// time while every repository's CI waited for it. Its machine's Virtualization process had a footprint of 4109 MiB a
/// minute after its start (the guest's kernel and page cache had touched 4061 MiB of its 4096), while the job's own
/// peak said 1.54 GiB. The budget took the job's peak for what the Mac held, so it counted 2.6 GiB as still to come
/// that the Mac had already given, and refused a second machine whenever 6.4 to 8.8 GiB were available.
mod mac16 {
    use super::*;
    pub use support::world::{
        MAC16_HELD as HELD, MAC16_PEAK as PEAK, mac16 as settings, mac16_with_one as with_one,
    };

    /// Whether a second cf-4g machine gets a slot with this much memory available.
    pub fn second_fits(w: &World, available: u64) -> bool {
        w.m.with_host(|host| host.set(|r| r.available_bytes = available));
        pass(&w.m, 2);
        w.m.open_slots(Size::G4, Reach::Alone) > 0
    }

    /// What a second cf-4g machine needs available beside a first the Mac holds `held` of: what the first may still
    /// take, all of the second, and the floor.
    pub fn needed(held: u64) -> u64 {
        let settings = settings();
        let machine = settings.host_bytes(Size::G4);
        machine.saturating_sub(held) + machine + settings.away.floor_bytes
    }
}

#[tokio::test]
async fn a_second_machine_is_counted_against_what_the_mac_holds_for_the_first_not_its_jobs_peak() {
    let (w, _) = mac16::with_one(mac16::PEAK, Some(mac16::HELD)).await;
    // 4288 MiB a machine with its overhead, 179 MiB of the first still to come, and the floor: 6515 MiB, where the
    // job's peak would have asked for 9047 MiB.
    let needed = mac16::needed(mac16::HELD);
    assert_eq!(needed, 6515 * MIB);
    assert!(!mac16::second_fits(&w, needed - 1), "a byte under is not enough");
    assert!(mac16::second_fits(&w, needed), "to the byte is");
    let Claim::Start(_) = w.m.claim(Size::G4, None) else {
        panic!("the second machine got no slot");
    };
}

#[tokio::test]
async fn the_minis_own_reading_carries_no_second_machine() {
    // 11:35 that day: the first machine held 4136 MiB, and the Mac had 3.59 GiB available. Its other programs leave
    // no second machine room, however it is counted.
    let (w, _) = mac16::with_one(mac16::PEAK, Some(4136 * MIB)).await;
    assert!(!mac16::second_fits(&w, 3676 * MIB));
    assert_eq!(
        w.m.snapshot().short_of(Size::G4),
        None,
        "the Mac's own machine is what is in the way"
    );
}

#[tokio::test]
async fn a_machine_whose_hold_is_not_known_counts_by_its_jobs_peak_and_says_so() {
    // A vm-host that could not read its machine's process, or one of a Runner from before: the job's peak is the
    // least the machine holds, so the rest of its size is still to come.
    let log = Log::start();
    let (w, runner) = mac16::with_one(mac16::PEAK, None).await;
    assert!(!mac16::second_fits(&w, 7 * GIB));
    assert!(!mac16::second_fits(&w, mac16::needed(mac16::PEAK) - 1));
    assert!(mac16::second_fits(&w, mac16::needed(mac16::PEAK)));
    assert_eq!(
        log.lines("is not known"),
        [format!(
            "what the host holds for a machine is not known: it counts by its job's peak job=\"{}\"",
            job_name(&runner)
        )],
        "said once"
    );
}

#[tokio::test]
async fn a_machine_that_holds_more_than_it_is_counted_with_takes_no_more_off_and_says_so() {
    // A footprint above the machine's size and overhead would mean the overhead is too low: the budget takes off
    // at most what it counts the machine with, and the log says what the machine holds.
    let log = Log::start();
    let (w, runner) = mac16::with_one(mac16::PEAK, Some(6 * GIB)).await;
    let counted = mac16::settings().host_bytes(Size::G4);
    assert!(!mac16::second_fits(&w, mac16::needed(counted) - 1));
    assert!(mac16::second_fits(&w, mac16::needed(counted)));
    assert_eq!(
        log.lines("more than it is counted with"),
        [format!(
            "a machine holds more than it is counted with job=\"{}\" held_mib=6144 counted_mib=4288",
            job_name(&runner)
        )],
        "said once"
    );
}

#[tokio::test]
async fn a_hold_not_known_is_said_once_the_guest_is_up_and_again_when_it_is_lost() {
    let log = Log::start();
    let mut w = World::on(mac16::settings());
    w.parts.vms.slow_boot(true);
    let runner = w.start_sized(Size::G4).await;
    let job = job_name(&runner).to_string();
    pass(&w.m, 3);
    assert_eq!(
        log.lines("is not known").len(),
        0,
        "a machine that boots has no process to read yet"
    );
    w.parts.vms.ready(&job);
    pass(&w.m, 3);
    assert_eq!(log.lines("is not known").len(), 1, "said once the guest is up");
    w.parts.vms.resident(&job, Some(mac16::HELD));
    pass(&w.m, 3);
    w.parts.vms.resident(&job, None);
    pass(&w.m, 3);
    assert_eq!(
        log.lines("is not known").len(),
        2,
        "said again when it was known and is lost"
    );
}

#[tokio::test]
async fn a_hold_not_known_is_said_again_by_a_daemon_that_starts_again() {
    // A Runner updated under a running machine of the one before: its vm-host never says what the machine holds,
    // and the log of the new daemon says so once.
    let log = Log::start();
    let (mut w, _) = mac16::with_one(mac16::PEAK, None).await;
    assert_eq!(log.lines("is not known").len(), 1);
    w.restart();
    pass(&w.m, 3);
    assert_eq!(log.lines("is not known").len(), 2, "said once by each daemon");
}

#[tokio::test]
async fn a_machine_on_its_way_down_is_not_said_to_have_a_hold_not_known() {
    // Once the guest is done or the machine is stopped by force, its process may be gone before the vm-host is.
    let log = Log::start();
    let (w, runner) = mac16::with_one(mac16::PEAK, Some(mac16::HELD)).await;
    for stage in [cf_vmhost::Stage::Done, cf_vmhost::Stage::Killing] {
        w.parts.vms.stage(job_name(&runner), stage);
        w.parts.vms.resident(job_name(&runner), None);
        pass(&w.m, 2);
        w.parts.vms.resident(job_name(&runner), Some(mac16::HELD));
        pass(&w.m, 2);
    }
    assert_eq!(log.lines("is not known").len(), 0);
}

#[tokio::test]
async fn a_machine_that_holds_exactly_what_it_is_counted_with_is_not_said_to_hold_more() {
    let log = Log::start();
    let counted = mac16::settings().host_bytes(Size::G4);
    let (w, runner) = mac16::with_one(mac16::PEAK, Some(counted)).await;
    pass(&w.m, 2);
    assert_eq!(log.lines("more than it is counted with").len(), 0);
    w.parts.vms.resident(job_name(&runner), Some(counted + 1));
    pass(&w.m, 2);
    assert_eq!(log.lines("more than it is counted with").len(), 1);
}

// --- what GitHub said agrees with the lifecycle at every write ------------------------------------------------------

/// The facts a record holds disagree ([`cf_daemon::Record::agrees`]): for one, a job GitHub said started or
/// completed beside a lifecycle that still waits for one, or one that does not know a job ran.
fn disagreement(w: &World, runner: &str) -> Option<String> {
    let record = w.parts.store.load().into_iter().find(|r| r.runner == runner)?;
    (!record.agrees()).then(|| format!("{:?} beside {:?}", record.slot.map(|s| s.saved()), record.github))
}

/// Sol 3: a Runner from before wrote GitHub's word that the job started while the machine was still booting, and
/// died before the lifecycle took it. The Runner that starts next sees the machine come up: the job runs there.
#[tokio::test]
async fn a_start_written_while_booting_by_a_runner_before_is_a_running_job_once_it_is_up() {
    let mut w = World::new(2);
    w.parts.vms.slow_boot(true);
    let runner = w.start().await;
    pass(&w.m, 1);
    let mut record = w.parts.store.load().pop().expect("a record");
    assert_eq!(
        record.slot.expect("a slot").saved().phase,
        cf_lifecycle::Phase::Starting
    );
    record.github = Some(cf_daemon::GithubJob {
        repo: REPO.into(),
        job: "build".into(),
        ..cf_daemon::GithubJob::default()
    });
    record.start_reported = true;
    record.rules = 0;
    cf_daemon::Store::save(w.parts.store.as_ref(), &record);
    w.restart();
    pass(&w.m, 1);
    w.parts.vms.ready(job_name(&runner));
    pass(&w.m, 2);
    assert_eq!(disagreement(&w, &runner), None);
}

/// Sol 4: a job's start went with a session, and its completion arrives while the machine is still booting (its
/// `ready` not yet seen). The completion is kept: once the machine is up, it is a machine whose job is over.
#[tokio::test]
async fn a_completion_heard_while_booting_is_kept_until_the_machine_is_up() {
    let mut w = World::new(2);
    w.parts.vms.slow_boot(true);
    let runner = w.start().await;
    pass(&w.m, 1);
    w.github(EventKind::Completed, &runner, "succeeded");
    assert_eq!(disagreement(&w, &runner), None, "at the completion");
    w.parts.vms.ready(job_name(&runner));
    pass(&w.m, 2);
    assert_eq!(disagreement(&w, &runner), None, "once up");
}

/// Sol 2: a machine whose job's start and end went with a session ended under a Runner before, which wrote it as
/// one GitHub need not be asked about (the Runner of main had no such field; a build of this branch wrote it so for
/// a surplus it was removing) and may have settled it. The registration is gone, removed by its own Actions runner
/// once the job was over: after the upgrade the removal meets 404, and the job is heard, never forgotten.
#[tokio::test]
async fn a_machine_a_runner_before_wrote_as_not_to_ask_about_is_asked_about() {
    for settled in [false, true] {
        let mut w = World::new(1);
        let runner = w.start().await;
        w.parts.vms.ready(job_name(&runner));
        pass(&w.m, 2);
        w.registered.remove(&runner);
        w.parts.vms.end(job_name(&runner), End::Ok);
        pass(&w.m, 2);
        for mut record in w.parts.store.load() {
            record.end_reported = settled;
            record.rules = 0;
            cf_daemon::Store::save(w.parts.store.as_ref(), &record);
        }
        w.restart();
        for _ in 0..3 {
            pass(&w.m, RESULT_WAIT.as_secs() + 2);
            w.sweep();
        }
        let ids = ids(&w.reports());
        assert!(
            ids.contains(&format!("{runner}/started")) && ids.contains(&format!("{runner}/completed")),
            "settled before: {settled}; reports: {ids:?}; records: {:?}",
            w.parts.store.load()
        );
    }
}

/// GitHub removed an idle machine's registration at the Runner's asking, and the machine is gone; a word of a job
/// for it then still comes, within the wait for one. The job ran: its end is not reported as one without a job.
#[tokio::test]
async fn a_word_of_a_job_after_its_machine_ended_without_one_is_not_reported_as_no_job() {
    let mut w = World::new(1);
    let runner = w.start().await;
    w.parts.vms.ready(job_name(&runner));
    pass(&w.m, 2);
    w.retire(&runner);
    w.sweep();
    pass(&w.m, 30);
    assert_eq!(w.parts.vms.standing(), Vec::<String>::new());
    w.github(EventKind::Started, &runner, "");
    pass(&w.m, RESULT_WAIT.as_secs() + 2);
    assert_eq!(
        ids(&w.reports()),
        [format!("{runner}/started"), format!("{runner}/completed")]
    );
    assert_eq!(w.ends(), [(runner, EndKind::Stopped)]);
    w.assert_nothing_left();
}

#[tokio::test]
async fn a_second_removal_that_finds_the_registration_gone_reports_no_job_for_a_machine_that_was_idle() {
    let mut w = World::new(2);
    let idle = w.start().await;
    w.parts.vms.ready(job_name(&idle));
    pass(&w.m, 1);
    w.retire(&idle);
    // Two sweeps read the registration to remove before either is answered: the first removes it, the second finds
    // it gone, which says nothing more of a machine whose removal was heard.
    let first = w.m.registrations_to_remove();
    let second = w.m.registrations_to_remove();
    assert_eq!(first.len(), 1);
    assert_eq!(second.len(), 1);
    w.registered.remove(&idle);
    w.m.answered(&idle, cf_daemon::Answer::Removed);
    w.m.answered(&idle, cf_daemon::Answer::Gone);
    pass(&w.m, 2);
    assert_eq!(ids(&w.reports()), Vec::<String>::new(), "no job ran there");
    w.assert_nothing_left();
    assert_eq!(ids(&w.reports()), Vec::<String>::new(), "no job ran there");
}
