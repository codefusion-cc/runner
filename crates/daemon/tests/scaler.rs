//! The scaler's behaviour, ported case by case from the Go manager's scaler tests (HANDOVER.md has the mapping),
//! plus what the HTTP edge adds: what GitHub is left holding when this machine refuses or loses a job.

mod support;

use cf_daemon::Reach;
use std::time::Duration;

use cf_daemon::testing::{pass, settings_for};
use cf_daemon::{Claim, EventKind, IDLE_GRACE, JobInfo, PROMISE_TTL, Room, Runner, Slots, Ticket};
use cf_fake_github::httpd::Reply;
use cf_fake_github::{JobState, Options};
use cf_scaleset::{JobBase, JobCompleted, JobStarted, Message, Scaler as _, Statistics};
use support::*;

fn names(h: &Harness) -> Vec<String> {
    h.hosts.started().into_iter().map(|(n, _, _)| n).collect()
}

fn started(runner: &str, job: JobBase) -> Message {
    Message {
        started: vec![JobStarted {
            job,
            runner_name: runner.into(),
        }],
        ..Message::default()
    }
}

fn completed(runner: &str, result: &str, job: JobBase) -> JobCompleted {
    JobCompleted {
        job,
        result: result.into(),
        runner_name: runner.into(),
    }
}

#[tokio::test]
async fn initial_statistics_start_one_runner_per_assigned_job() {
    let mut h = harness(3).await;
    let capacity = h.scaler.scale(Some(&stats(2))).await.unwrap();
    let started = h.hosts.started();
    assert_eq!(started.len(), 2);
    for (name, runner_id, _) in &started {
        assert!(name.starts_with("mac-b-j"), "{name} does not say the machine");
        assert_ne!(*runner_id, 0);
    }
    let mut registered = h.fake.runners();
    registered.sort();
    let mut expected = names(&h);
    expected.sort();
    assert_eq!(registered, expected, "every machine has a registration at GitHub");
    assert_eq!(capacity, 3, "2 runners and 1 free slot");
    assert_eq!(h.slots.claimed(), 2);
}

#[tokio::test]
async fn redelivered_statistics_start_nothing_more() {
    let mut h = harness(3).await;
    h.scaler.scale(Some(&stats(2))).await.unwrap();
    h.scaler.scale(Some(&stats(2))).await.unwrap();
    h.scaler.scale(None).await.unwrap();
    assert_eq!(h.hosts.started().len(), 2);
    assert_eq!(h.fake.runners().len(), 2);
}

#[tokio::test]
async fn assigned_jobs_beyond_the_machine_wait_for_a_slot() {
    let mut h = harness(2).await;
    h.scaler.scale(Some(&stats(5))).await.unwrap();
    assert_eq!(h.hosts.started().len(), 2, "a machine of 2 starts 2");
    // An Actions runner finishes and its machine is gone: the next quiet poll starts a waiting job.
    let first = names(&h)[0].clone();
    h.hosts.gone(&first);
    h.scaler.scale(None).await.unwrap();
    assert_eq!(h.hosts.started().len(), 3);
}

#[tokio::test]
async fn acquires_only_what_fits() {
    let mut h = harness(2).await;
    let ids: Vec<i64> = (1..=3)
        .map(|i| {
            h.fake
                .queue_job(REPO, &["self-hosted", "cf-2g"], &format!("job {i}"))
        })
        .collect();
    let message = next_messages(&h, 3, 5).await;
    assert_eq!(message.available.len(), 3);
    h.scaler.scale(Some(&message)).await.unwrap();
    assert_eq!(h.fake.job_state(ids[0]), Some(JobState::Acquired(h.set.id)));
    assert_eq!(h.fake.job_state(ids[1]), Some(JobState::Acquired(h.set.id)));
    assert_eq!(
        h.fake.job_state(ids[2]),
        Some(JobState::Available),
        "the third waits at GitHub for a free machine"
    );
    assert!(h.slots.reserve(SIZE).is_err(), "acquired jobs hold their slots");
    assert_eq!(
        h.scaler.capacity(),
        2,
        "the promised slots count, and no free one is left to offer"
    );
}

#[tokio::test]
async fn jobs_offered_twice_in_one_message_are_acquired_once() {
    let mut h = harness(3).await;
    let id = h.fake.queue_job(REPO, &["self-hosted", "cf-2g"], "job");
    let mut message = next_message(&h, 3).await;
    message.available.push(message.available[0].clone());
    h.scaler.scale(Some(&message)).await.unwrap();
    assert_eq!(h.fake.job_state(id), Some(JobState::Acquired(h.set.id)));
    assert_eq!(h.slots.used(), 1, "one job, one slot");
    assert!(
        h.slots.released().is_empty(),
        "no second slot was promised and given back"
    );
    assert_eq!(h.fake.count("acquirejobs"), 1);
}

#[tokio::test]
async fn jobs_taken_elsewhere_free_their_slots() {
    let mut h = harness(3).await;
    let ids: Vec<i64> = (1..=3)
        .map(|i| {
            h.fake
                .queue_job(REPO, &["self-hosted", "cf-2g"], &format!("job {i}"))
        })
        .collect();
    let message = next_messages(&h, 3, 3).await;
    // Another machine's Actions runner takes two of them between the offer and the acquire.
    h.fake.take_job(ids[1]);
    h.fake.take_job(ids[2]);
    h.scaler.scale(Some(&message)).await.unwrap();
    assert_eq!(h.fake.job_state(ids[0]), Some(JobState::Acquired(h.set.id)));
    assert_eq!(h.slots.used(), 1, "only the job this machine got holds a slot");
    assert_eq!(h.slots.released().len(), 2);
}

#[tokio::test]
async fn an_acquire_failure_gives_the_slots_back_and_fails_the_poll() {
    let mut h = harness(2).await;
    for i in 1..=2 {
        h.fake
            .queue_job(REPO, &["self-hosted", "cf-2g"], &format!("job {i}"));
    }
    let message = next_messages(&h, 2, 2).await;
    h.fake.fail("acquirejobs", Reply::text(503, "down"), 10);
    let err = h
        .scaler
        .scale(Some(&message))
        .await
        .expect_err("the message must come back");
    assert_eq!(err.status(), Some(503));
    assert_eq!(h.slots.used(), 0, "slots of a failed acquire are free again");
}

#[tokio::test]
async fn a_paused_machine_acquires_nothing_and_an_assigned_job_waits_in_line() {
    let mut h = harness(2).await;
    h.slots.set_open(false);
    let id = h.fake.queue_job(REPO, &["self-hosted", "cf-2g"], "job");
    let message = next_message(&h, 1).await;
    h.scaler.scale(Some(&message)).await.unwrap();
    assert_eq!(
        h.fake.count("acquirejobs"),
        0,
        "a closed machine does not even ask"
    );
    assert_eq!(
        h.fake.job_state(id),
        Some(JobState::Available),
        "the refused job stays offered at GitHub"
    );
    assert_eq!(h.slots.used(), 0);
    // A job GitHub assigned all the same holds a place in line: a hold keeps every job out. The polls offer it no
    // room, so that GitHub, once it takes the job back, hands it to a machine that runs it.
    let capacity = h.scaler.scale(Some(&stats(1))).await.unwrap();
    assert!(
        h.hosts.started().is_empty(),
        "a machine was started on a paused Mac"
    );
    assert_eq!(h.machines.snapshot().waiting, 1);
    assert_eq!(capacity, 0, "a paused Mac offered room for the job in line");
    // Asked again, the same job does not take a second place.
    h.scaler.scale(None).await.unwrap();
    assert_eq!(h.machines.snapshot().waiting, 1);
    h.slots.set_open(true);
    let nudges = h.parts.nudges.load(std::sync::atomic::Ordering::Relaxed);
    pass(&h.machines, 1);
    assert_eq!(
        h.parts.nudges.load(std::sync::atomic::Ordering::Relaxed),
        nudges + 1,
        "the scalers are told that the job's turn came"
    );
    h.scaler.scale(None).await.unwrap();
    assert_eq!(h.hosts.started().len(), 1);
    assert_eq!((h.machines.snapshot().waiting, h.slots.used()), (0, 1));
}

#[tokio::test]
async fn a_mac_held_for_an_update_or_stopping_offers_github_only_the_jobs_it_runs() {
    for hold in ["update", "stop"] {
        let (mut h, _running) = busy_mac().await;
        h.scaler
            .scale(Some(&assigned(vec![pull_job(REPO, 2)], 2)))
            .await
            .unwrap();
        assert_eq!(h.machines.snapshot().waiting, 1);
        match hold {
            "update" => h.machines.hold_for_restart(true),
            _ => h.machines.drain(),
        }
        let capacity = h.scaler.scale(None).await.unwrap();
        assert_eq!(
            capacity, 1,
            "held for {hold}: the running job only, not the one in line"
        );
    }
}

#[tokio::test]
async fn a_job_in_line_for_ten_minutes_is_offered_no_more_room_even_when_github_hands_it_here_again() {
    let (mut h, _running) = busy_mac().await;
    let waits = pull_job(REPO, 2);
    let capacity = h
        .scaler
        .scale(Some(&assigned(vec![waits.clone()], 2)))
        .await
        .unwrap();
    assert_eq!(capacity, 2, "the running job and the one in line");
    h.clock.advance(cf_daemon::PLACE_LIMIT - Duration::from_secs(1));
    assert_eq!(
        h.scaler.scale(None).await.unwrap(),
        2,
        "given up before ten minutes"
    );
    h.clock.advance(Duration::from_secs(1));
    assert_eq!(
        h.scaler.scale(None).await.unwrap(),
        1,
        "a job that waited ten minutes still had room offered: GitHub hands it back here at each take-back"
    );
    // GitHub takes it back (a cancel with no Actions runner) and, with room offered elsewhere none, hands it here
    // again: it keeps the age it had, so the polls still offer it nothing.
    let taken_back = Message {
        completed: vec![completed("", "canceled", waits.clone())],
        statistics: counts(1),
        ..Message::default()
    };
    h.scaler.scale(Some(&taken_back)).await.unwrap();
    let capacity = h.scaler.scale(Some(&assigned(vec![waits], 2))).await.unwrap();
    assert_eq!(h.machines.snapshot().waiting, 1, "it still waits here for room");
    assert_eq!(capacity, 1, "handed here again, it was offered room as a new job");
    // Another job assigned now is new: its place counts.
    let capacity = h
        .scaler
        .scale(Some(&assigned(vec![pull_job(REPO, 3)], 3)))
        .await
        .unwrap();
    assert_eq!(capacity, 2);
}

/// GitHub's assignments name no request ID, so a re-run of a job (the same run, the same name) reads as that job: one
/// that went elsewhere and came back as a re-run long after has waited in no line here.
#[tokio::test]
async fn a_re_run_of_a_job_that_waited_ten_minutes_and_ran_elsewhere_is_offered_room_as_a_new_job() {
    let (mut h, _running) = busy_mac().await;
    let waits = pull_job(REPO, 2);
    h.scaler
        .scale(Some(&assigned(vec![waits.clone()], 2)))
        .await
        .unwrap();
    h.clock.advance(cf_daemon::PLACE_LIMIT);
    assert_eq!(h.scaler.scale(None).await.unwrap(), 1, "it waited ten minutes");
    // GitHub takes it back and another machine runs it, which this scale set never hears of.
    let taken_back = Message {
        completed: vec![completed("", "canceled", waits.clone())],
        statistics: counts(1),
        ..Message::default()
    };
    h.scaler.scale(Some(&taken_back)).await.unwrap();
    h.clock.advance(Duration::from_secs(60 * 60));
    let capacity = h.scaler.scale(Some(&assigned(vec![waits], 2))).await.unwrap();
    assert_eq!(h.machines.snapshot().waiting, 1);
    assert_eq!(
        capacity, 2,
        "a re-run an hour later was offered no room, as if it had waited ten minutes"
    );
}

#[tokio::test]
async fn a_mac_someone_works_on_acquires_nothing_but_runs_what_it_has() {
    use cf_budget::{Mode, Settings};
    let mut settings = Settings::for_host(cf_daemon::testing::TEST_MAC, Mode::Workstation);
    settings.vcpus = [1; 4];
    // The fake Mac's person has only just stopped typing.
    let mut h = harness_on(settings, Options::default()).await;
    let id = h.fake.queue_job(REPO, &["self-hosted", "cf-2g"], "job");
    let message = next_message(&h, 1).await;
    h.scaler.scale(Some(&message)).await.unwrap();
    assert_eq!(
        h.fake.count("acquirejobs"),
        0,
        "no job is asked for while the person is there"
    );
    assert_eq!(h.fake.job_state(id), Some(JobState::Available));
    assert_eq!(h.slots.state(), (false, "person-there".to_string()));
    // A job that is this Mac's already still gets its Actions runner.
    let capacity = h.scaler.scale(Some(&stats(1))).await.unwrap();
    assert_eq!(
        h.hosts.started().len(),
        1,
        "an assigned job was left without a runner"
    );
    assert_eq!(capacity, 1, "just its runner, no free slot offered");
    let held = h.machines.snapshot().budget.slots;
    assert_eq!(
        held.iter().map(|slot| slot.origin.name()).collect::<Vec<_>>(),
        ["assigned-in-use"]
    );
}

#[tokio::test]
async fn a_job_whose_size_the_settings_rule_out_is_said_to_never_fit_and_holds_nothing() {
    let mut settings = settings_for(2);
    // No room for even one machine of the scale set's size, whatever the Mac reads.
    settings.away.cap_bytes = cf_budget::GIB;
    settings.in_use = settings.away;
    let mut h = harness_on(settings, Options::default()).await;
    let never = h.scaler.never_handle();
    let id = h.fake.queue_job(REPO, &["self-hosted", "cf-2g"], "job");
    let message = next_message(&h, 1).await;
    let capacity = h.scaler.scale(Some(&message)).await.unwrap();
    assert_eq!(
        h.fake.count("acquirejobs"),
        0,
        "a job that cannot fit is not asked for"
    );
    assert_eq!(h.fake.job_state(id), Some(JobState::Available));
    assert_eq!(capacity, 0);
    assert_eq!(*never.lock().unwrap(), None, "nothing is assigned yet");
    // GitHub assigns one all the same.
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    h.scaler.scale(None).await.unwrap();
    assert!(h.hosts.started().is_empty());
    assert!(
        h.fake.runners().is_empty(),
        "an Actions runner was registered for a job that cannot run"
    );
    let snapshot = h.machines.snapshot();
    assert_eq!((snapshot.waiting, snapshot.budget.slots.len()), (0, 0));
    assert_eq!(never.lock().unwrap().as_deref(), Some("full"));
    // The job went away: the reason goes with it.
    h.scaler.scale(Some(&stats(0))).await.unwrap();
    assert_eq!(*never.lock().unwrap(), None);
}

#[tokio::test]
async fn a_failed_start_unregisters_and_frees_the_slot() {
    let mut h = harness(1).await;
    h.hosts.fail_start(1);
    let err = h
        .scaler
        .scale(Some(&stats(1)))
        .await
        .expect_err("a failed start fails the poll");
    assert!(err.to_string().contains("did not start"), "{err}");
    assert!(h.fake.runners().is_empty(), "the registration was left behind");
    assert_eq!(h.slots.used(), 0);
    h.scaler.scale(None).await.unwrap();
    assert_eq!(
        h.hosts.started().len(),
        1,
        "the slot of the failed start was given back"
    );
}

#[tokio::test]
async fn a_registration_failure_starts_no_machine() {
    let mut h = harness(1).await;
    h.fake.fail("generatejitconfig", Reply::text(500, "boom"), 10);
    let err = h
        .scaler
        .scale(Some(&stats(1)))
        .await
        .expect_err("a failed registration fails the poll");
    // GitHub's 5xx reaches the Runner as the console's 503 `github_busy`.
    assert_eq!(err.status(), Some(503));
    assert!(h.hosts.started().is_empty());
    assert_eq!(h.slots.used(), 0, "slot held after a failed registration");
}

#[tokio::test]
async fn a_taken_runner_name_is_registered_again_under_another() {
    let mut h = harness(1).await;
    h.fake.fail("generatejitconfig", Reply::text(409, "exists"), 1);
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    assert_eq!(h.hosts.started().len(), 1);
    assert_eq!(h.fake.runners().len(), 1);
}

/// A 409 with a wait is the console's word that no trusted job is queued for a trusted machine's Actions runner: no
/// name is taken and nothing was made, so no other name is tried, no machine starts and nothing is left to remove.
#[tokio::test]
async fn a_409_that_says_when_to_ask_again_is_no_taken_name() {
    let mut h = harness(1).await;
    let calls = h.console.calls();
    h.console.answer_next(
        Reply::status_json(
            409,
            &serde_json::json!({"error": "No trusted job is queued", "code": "no_trusted_job"}),
        )
        .with_header("retry-after", "15"),
    );
    let err = h.scaler.scale(Some(&stats(1))).await.expect_err("no job yet");
    assert_eq!(err.status(), Some(409));
    assert_eq!(err.retry_after(), Some(Duration::from_secs(15)), "{err:?}");
    assert_eq!(h.console.calls(), calls + 1, "another name was tried");
    assert_eq!(h.fake.count("generatejitconfig"), 0);
    assert!(h.hosts.started().is_empty());
    assert_eq!(h.slots.used(), 0, "slot held after no registration");
    assert!(h.machines.registrations_to_remove().is_empty());
}

#[tokio::test]
async fn a_completed_job_is_not_replaced_and_its_runner_is_left_to_exit() {
    let mut h = harness(2).await;
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    let name = names(&h)[0].clone();
    let busy = Message {
        statistics: Some(Statistics {
            total_assigned_jobs: 1,
            total_running_jobs: 1,
            ..Default::default()
        }),
        ..started(&name, JobBase::default())
    };
    h.scaler.scale(Some(&busy)).await.unwrap();
    assert!(h.roster.get(&name).unwrap().busy);
    let done = Message {
        completed: vec![completed(&name, "succeeded", JobBase::default())],
        statistics: Some(Statistics::default()),
        ..Message::default()
    };
    h.clock.advance(IDLE_GRACE * 2);
    h.scaler.scale(Some(&done)).await.unwrap();
    assert_eq!(h.hosts.started().len(), 1, "one job, one runner");
    assert!(
        h.hosts.retired().is_empty(),
        "a finishing runner is not removed as surplus"
    );
    assert_eq!(h.fake.runners(), vec![name]);
}

#[tokio::test]
async fn surplus_runners_are_retired_after_the_grace_period() {
    let mut h = harness(4).await;
    h.scaler.scale(Some(&stats(3))).await.unwrap();
    let all = h.hosts.started();
    let busy = all[0].0.clone();
    h.roster.mark_busy(
        REPO,
        h.set.id,
        &busy,
        JobInfo {
            repo: REPO.into(),
            name: "j".into(),
            workflow: String::new(),
            run_id: 1,
            started: h.clock_now(),
        },
    );
    h.roster.adopt(Runner {
        name: "adopted".into(),
        handle: "adopted".into(),
        runner_id: 99,
        repo: REPO.into(),
        scale_set_id: h.set.id,
        ticket: None,
        started: h.clock_now() - Duration::from_secs(3600),
        busy: false,
        adopted: true,
        done: None,
        job: None,
    });
    // The two idle jobs were cancelled: only the busy Actions runner's job is assigned.
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    assert!(
        h.hosts.retired().is_empty(),
        "retired runners still inside their grace period"
    );

    // Only a machine that came up asks for its removal.
    h.hosts.boot_all();
    h.clock.advance(IDLE_GRACE);
    h.scaler.scale(None).await.unwrap();
    let mut idle: Vec<String> = all.iter().skip(1).map(|(n, ..)| n.clone()).collect();
    idle.sort();
    let retired = |h: &Harness| {
        let mut retired = h.hosts.retired();
        retired.sort();
        retired
    };
    assert_eq!(
        retired(&h),
        idle,
        "the idle runners retire, the busy and the adopted one stay"
    );
    // Retiring is asking: nothing is stopped and nothing changes at GitHub until the sweep has GitHub's answer.
    assert_eq!(h.fake.runners().len(), 3);
    h.scaler.scale(None).await.unwrap();
    assert_eq!(
        retired(&h),
        idle,
        "a runner that retires is not retired again, and counts"
    );
    assert_eq!(h.slots.used(), 3, "a slot went back before its machine was gone");
    // GitHub removed one at the sweep's request; the other's removal GitHub has not answered.
    h.machines.answered(&idle[0], cf_daemon::Answer::Removed);
    for kept in [&busy, &"adopted".to_string(), &idle[1]] {
        assert!(h.roster.get(kept).is_some(), "{kept} must stay");
    }
    pass(&h.machines, 1);
    assert_eq!(
        h.slots.used(),
        2,
        "the retired runner's slot is back once its machine is gone"
    );
    assert!(
        h.slots.released().is_empty(),
        "the scaler gave back a slot a machine held"
    );
}

#[tokio::test]
async fn a_job_cancelled_after_its_runner_was_registered_leaves_a_surplus_that_goes() {
    let mut h = harness_with(
        2,
        cf_fake_github::Options {
            auto_assign: true,
            ..Default::default()
        },
    )
    .await;
    // GitHub hands a job out at its queue event, against room two polls showed it.
    h.fake.set_poll_timeout(std::time::Duration::from_millis(100));
    for _ in 0..2 {
        assert_eq!(h.session.poll(0, 1).await.expect("poll"), None);
    }
    let id = h.fake.queue_job(REPO, &["self-hosted", "cf-2g"], "job");
    let assigned = next_message(&h, 1).await;
    assert_eq!(assigned.statistics.unwrap().assigned(), 1);
    h.scaler.scale(Some(&assigned)).await.unwrap();
    assert_eq!(h.hosts.started().len(), 1);
    // The job is cancelled before the Actions runner took it.
    h.fake.cancel_job(id);
    let cancelled = next_message(&h, 1).await;
    h.scaler.scale(Some(&cancelled)).await.unwrap();
    assert!(
        h.hosts.retired().is_empty(),
        "inside the grace period the runner may still be wanted"
    );
    // Only a machine that came up asks for its removal.
    h.hosts.boot_all();
    h.clock.advance(IDLE_GRACE);
    h.scaler.scale(None).await.unwrap();
    let name = h.hosts.started()[0].0.clone();
    assert_eq!(h.hosts.retired(), vec![name.clone()]);
    assert_eq!(
        h.machines
            .registrations_to_remove()
            .iter()
            .map(|r| r.runner.clone())
            .collect::<Vec<_>>(),
        vec![name.clone()],
        "the sweep removes its registration"
    );
    h.machines.answered(&name, cf_daemon::Answer::Removed);
    pass(&h.machines, 1);
    assert_eq!(h.slots.used(), 0);
}

#[tokio::test]
async fn job_events_name_the_repository_job_and_run() {
    let mut h = harness(2).await;
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    let name = names(&h)[0].clone();
    let job = JobBase {
        owner_name: "org".into(),
        repository_name: "app".into(),
        job_display_name: "test (2/4)".into(),
        job_workflow_ref: "org/app/.github/workflows/ci.yml@refs/heads/main".into(),
        workflow_run_id: 77,
        event_name: "push".into(),
        ..JobBase::default()
    };
    h.scaler.scale(Some(&started(&name, job.clone()))).await.unwrap();
    let done = Message {
        completed: vec![
            completed(&name, "failed", job.clone()),
            completed("", "canceled", job),
        ],
        ..Message::default()
    };
    h.scaler.scale(Some(&done)).await.unwrap();
    let events = h.events.jobs();
    assert_eq!(
        events.len(),
        2,
        "started and completed, none for a job no runner of this machine had: {events:?}"
    );
    assert_eq!(
        (events[0].kind, events[0].runner.as_str(), events[0].repo.as_str()),
        (EventKind::Started, name.as_str(), REPO)
    );
    assert_eq!(
        (
            events[0].job.as_str(),
            events[0].run_id,
            events[0].event.as_str(),
            events[0].result.as_str()
        ),
        ("test (2/4)", 77, "push", "")
    );
    assert_eq!(
        (events[1].kind, events[1].result.as_str()),
        (EventKind::Completed, "failed")
    );
    let runner = h.roster.get(&name).unwrap();
    let job = runner.job.expect("the runner carries its job");
    assert_eq!(
        (job.repo.as_str(), job.name.as_str(), job.run_id),
        (REPO, "test (2/4)", 77)
    );
    assert!(runner.done.is_some());
    assert_eq!(
        h.scaler.statistics_handle().lock().unwrap().unwrap().assigned(),
        1,
        "the counts are the service's own: a completion without counts changes none of them"
    );
}

#[tokio::test]
async fn jobs_without_a_listener_still_run() {
    let mut h = harness(1).await;
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    let name = names(&h)[0].clone();
    h.scaler
        .scale(Some(&started(&name, JobBase::default())))
        .await
        .unwrap();
    assert!(h.roster.get(&name).unwrap().busy);
}

#[tokio::test]
async fn a_job_that_ran_out_of_memory_is_reported_as_such() {
    let asked = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
    let mut h = harness(2).await;
    let log = asked.clone();
    h.scaler = h.scaler.with_out_of_memory_check(std::sync::Arc::new(move |r| {
        log.lock().unwrap().push(r.to_string());
        false
    }));
    h.scaler.scale(Some(&stats(2))).await.unwrap();
    let (killed, fine) = (names(&h)[0].clone(), names(&h)[1].clone());
    h.hosts.mark_out_of_memory(&killed);
    let job = JobBase {
        owner_name: "org".into(),
        repository_name: "app".into(),
        job_display_name: "build".into(),
        workflow_run_id: 38058951666,
        ..JobBase::default()
    };
    let done = Message {
        completed: vec![
            completed(&killed, "failed", job.clone()),
            completed(&fine, "failed", job.clone()),
            completed("", "canceled", job.clone()),
            completed("mac-b-j0000000", "failed", job),
        ],
        ..Message::default()
    };
    h.scaler.scale(Some(&done)).await.unwrap();
    let events = h.events.jobs();
    assert_eq!(events.len(), 3, "the cancelled job has no runner and no event");
    assert!(events[0].out_of_memory && events[0].runner == killed);
    assert!(!events[1].out_of_memory && !events[2].out_of_memory);
    let oom = h.events.out_of_memory();
    assert_eq!(oom.len(), 1);
    assert_eq!(
        (oom[0].runner.as_str(), oom[0].run_id, oom[0].job.as_str()),
        (killed.as_str(), 38058951666, "build")
    );
    assert_eq!(
        *asked.lock().unwrap(),
        vec![fine.clone(), "mac-b-j0000000".to_string()],
        "a machine that still runs cannot rule it out and one that is gone cannot say: whoever watches machines go is asked"
    );
}

#[tokio::test]
async fn a_host_that_does_not_answer_is_not_out_of_memory() {
    let mut h = harness(1).await;
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    let name = names(&h)[0].clone();
    h.hosts.mark_out_of_memory(&name);
    h.hosts.leave_out_of_memory_unanswered();
    let done = Message {
        completed: vec![completed(&name, "failed", JobBase::default())],
        ..Message::default()
    };
    h.scaler.scale(Some(&done)).await.unwrap();
    let events = h.events.jobs();
    assert_eq!(events.len(), 1);
    assert!(!events[0].out_of_memory);
    assert!(h.events.out_of_memory().is_empty());
}

#[tokio::test]
async fn a_job_whose_machine_is_gone_is_still_out_of_memory() {
    let mut h = harness(1).await;
    h.scaler = h
        .scaler
        .with_out_of_memory_check(std::sync::Arc::new(|r| r == "mac-b-gone"));
    let done = Message {
        completed: vec![
            completed("mac-b-gone", "failed", JobBase::default()),
            completed("mac-b-other", "failed", JobBase::default()),
        ],
        ..Message::default()
    };
    h.scaler.scale(Some(&done)).await.unwrap();
    let events = h.events.jobs();
    assert_eq!(events.len(), 2);
    assert!(events[0].out_of_memory && !events[1].out_of_memory);
    assert_eq!(h.events.out_of_memory().len(), 1);
}

#[tokio::test]
async fn a_runner_whose_job_is_done_is_never_retired_as_surplus() {
    let mut h = harness(3).await;
    h.scaler.scale(Some(&stats(2))).await.unwrap();
    let (finished, idle) = (names(&h)[0].clone(), names(&h)[1].clone());
    let done = Message {
        completed: vec![completed(&finished, "succeeded", JobBase::default())],
        statistics: Some(Statistics {
            total_assigned_jobs: 1,
            ..Statistics::default()
        }),
        ..Message::default()
    };
    h.scaler.scale(Some(&done)).await.unwrap();
    // Both assigned jobs are gone from the counts, long past the grace period.
    // Only a machine that came up asks for its removal.
    h.hosts.boot_all();
    h.clock.advance(IDLE_GRACE * 3);
    h.scaler.scale(Some(&stats(0))).await.unwrap();
    assert_eq!(
        h.hosts.retired(),
        vec![idle],
        "only the idle runner goes; the finished one exits by itself"
    );
    assert!(h.roster.get(&finished).is_some());
}

// added: what the scaler owes the machine's slots

/// One job offered and acquired, and the slot promised to it.
async fn acquired_job(h: &mut Harness) -> (i64, cf_daemon::Ticket) {
    let id = h.fake.queue_job(REPO, &["self-hosted", "cf-2g"], "job");
    let message = next_message(h, 2).await;
    h.scaler.scale(Some(&message)).await.unwrap();
    assert_eq!(h.fake.job_state(id), Some(JobState::Acquired(h.set.id)));
    (id, *h.slots.held().last().expect("a promised slot"))
}

#[tokio::test]
async fn a_slot_promised_to_a_job_that_is_never_assigned_goes_back_after_two_minutes() {
    let mut h = harness(2).await;
    acquired_job(&mut h).await;
    assert_eq!(h.scaler.capacity(), 2, "the promise and one free slot");

    h.clock.advance(PROMISE_TTL - Duration::from_secs(5));
    assert_eq!(h.scaler.scale(None).await.unwrap(), 2);
    assert_eq!(h.slots.used(), 1, "the promise still stands");

    h.clock.advance(Duration::from_secs(10));
    assert_eq!(
        h.scaler.scale(None).await.unwrap(),
        1,
        "a promise nobody will claim is no longer offered to the service as room"
    );
    assert_eq!(h.slots.used(), 0);
    assert_eq!(h.slots.released().len(), 1);
    assert!(h.hosts.started().is_empty());
}

#[tokio::test]
async fn a_job_assigned_late_still_runs_in_the_slot_promised_to_it() {
    let mut h = harness(1).await;
    let (_, promised) = acquired_job(&mut h).await;
    // No poll came back for three minutes; the next one brings the assignment.
    h.clock.advance(PROMISE_TTL + Duration::from_secs(60));
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    let started = h.hosts.started();
    assert_eq!(started.len(), 1);
    assert_eq!(
        started[0].2, promised,
        "the runner took another slot than the promised one"
    );
    assert!(h.slots.released().is_empty());
    assert_eq!(h.slots.used(), 1);
}

#[tokio::test]
async fn a_scaler_that_goes_away_gives_its_promises_back_and_leaves_its_runners_their_slots() {
    let mut h = harness(3).await;
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    acquired_job(&mut h).await;
    assert_eq!(h.slots.held().len(), 2);
    let running = h.hosts.started()[0].2;
    drop(h.scaler);
    assert_eq!(
        h.slots.held(),
        vec![running],
        "a runner's slot is its machine's, not the scaler's"
    );
}

#[tokio::test]
async fn an_acquire_that_is_given_up_on_does_not_lose_the_slot_it_promised() {
    let mut h = harness(2).await;
    let id = h.fake.queue_job(REPO, &["self-hosted", "cf-2g"], "job");
    let message = next_message(&h, 2).await;
    h.fake.fail("acquirejobs", Reply::Hang, 1);
    let given_up = tokio::time::timeout(Duration::from_millis(200), h.scaler.scale(Some(&message))).await;
    assert!(given_up.is_err(), "the acquire was to hang");
    assert_eq!(h.fake.job_state(id), Some(JobState::Available));
    assert_eq!(h.slots.used(), 1);
    assert_eq!(
        h.scaler.capacity(),
        2,
        "the scaler still knows the promise it made"
    );
    h.clock.advance(PROMISE_TTL);
    h.scaler.scale(None).await.unwrap();
    assert_eq!(
        h.slots.used(),
        0,
        "the slot of the abandoned acquire is lost to the machine"
    );
}

#[tokio::test]
async fn a_completed_job_without_new_counts_gets_no_second_runner() {
    let mut h = harness(3).await;
    h.scaler.scale(Some(&stats(2))).await.unwrap();
    let (first, second) = (names(&h)[0].clone(), names(&h)[1].clone());
    let done = |runner: &str| Message {
        completed: vec![completed(runner, "succeeded", JobBase::default())],
        ..Message::default()
    };

    h.scaler.scale(Some(&done(&first))).await.unwrap();
    assert_eq!(
        h.hosts.started().len(),
        2,
        "a runner started for a job that is over"
    );

    // The same completion again, one without an Actions runner and one of an Actions runner nobody knows take nothing
    // off: the second job keeps its Actions runner however long it waits.
    h.clock.advance(IDLE_GRACE + Duration::from_secs(1));
    for runner in [first.as_str(), "", "mac-b-stranger"] {
        h.scaler.scale(Some(&done(runner))).await.unwrap();
    }
    assert_eq!(h.hosts.started().len(), 2);
    assert!(
        h.hosts.retired().is_empty(),
        "the runner of a job still assigned was retired"
    );
    assert_eq!(
        h.roster.active(REPO, h.set.id),
        1,
        "the second job still has its runner"
    );

    h.scaler.scale(Some(&done(&second))).await.unwrap();
    assert_eq!(h.hosts.started().len(), 2);
    assert!(h.hosts.retired().is_empty());

    // Only the service's own counts bring new Actions runners.
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    assert_eq!(h.hosts.started().len(), 3);
}

#[tokio::test]
async fn a_completion_after_counts_that_left_the_job_out_takes_nothing_more_off() {
    let mut h = harness(2).await;
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    let name = names(&h)[0].clone();
    // The service's counts already left the job out; its completion comes after, without counts.
    h.scaler.scale(Some(&stats(0))).await.unwrap();
    let done = Message {
        completed: vec![completed(&name, "succeeded", JobBase::default())],
        ..Message::default()
    };
    h.scaler.scale(Some(&done)).await.unwrap();
    assert_eq!(h.hosts.started().len(), 1, "a count below zero started runners");
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    assert_eq!(h.hosts.started().len(), 2);
}

#[tokio::test]
async fn a_message_that_names_a_runner_of_another_scale_set_leaves_that_runner_alone() {
    let mut h = harness(2).await;
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    // Whoever may register Actions runners in this scale set's repository chooses their names, also the name of an
    // Actions runner this machine has for another repository.
    h.roster.add(Runner {
        name: "mac-b-theirs".into(),
        handle: "vm-theirs".into(),
        runner_id: 9,
        repo: REPO.into(),
        scale_set_id: h.set.id + 1,
        ticket: None,
        started: h.clock_now(),
        busy: false,
        adopted: false,
        done: None,
        job: None,
    });
    h.scaler
        .scale(Some(&started("mac-b-theirs", JobBase::default())))
        .await
        .unwrap();
    let done = Message {
        completed: vec![completed("mac-b-theirs", "succeeded", JobBase::default())],
        ..Message::default()
    };
    h.clock.advance(IDLE_GRACE + Duration::from_secs(1));
    h.scaler.scale(Some(&done)).await.unwrap();

    let theirs = h.roster.get("mac-b-theirs").unwrap();
    assert!(!theirs.busy && theirs.job.is_none(), "marked busy: {theirs:?}");
    assert_eq!(theirs.done, None, "marked done");
    assert!(
        h.hosts.retired().is_empty(),
        "the completion counted against this scale set's own job"
    );
}

#[tokio::test]
async fn a_host_that_does_not_answer_leaves_the_verdict_to_who_watched_the_machine() {
    let mut h = harness(2).await;
    h.scaler.scale(Some(&stats(2))).await.unwrap();
    let (killed, fine) = (names(&h)[0].clone(), names(&h)[1].clone());
    let watched = killed.clone();
    h.scaler = h
        .scaler
        .with_out_of_memory_check(std::sync::Arc::new(move |r| r == watched));
    h.hosts.leave_out_of_memory_unanswered();
    let done = Message {
        completed: vec![
            completed(&killed, "failed", JobBase::default()),
            completed(&fine, "failed", JobBase::default()),
        ],
        ..Message::default()
    };
    h.scaler.scale(Some(&done)).await.unwrap();
    let events = h.events.jobs();
    assert_eq!(
        (events[0].out_of_memory, events[1].out_of_memory),
        (true, false),
        "a job that ran out of memory was reported as an ordinary failure"
    );
    assert_eq!(h.events.out_of_memory().len(), 1);
}

#[tokio::test]
async fn a_surplus_machine_that_does_not_stop_keeps_its_slot() {
    let mut h = harness(2).await;
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    let (name, _, ticket) = h.hosts.started()[0].clone();
    // Only a machine that came up asks for its removal.
    h.hosts.boot_all();
    h.clock.advance(IDLE_GRACE);
    h.scaler.scale(Some(&stats(0))).await.unwrap();
    assert_eq!(h.hosts.retired(), vec![name.clone()]);
    // GitHub removed its registration at the sweep's request; the machine is told to stop and still stands.
    h.machines.answered(&name, cf_daemon::Answer::Removed);
    assert_eq!(
        h.slots.held(),
        vec![ticket],
        "the slot of a machine that may still stand was given to the next job"
    );
    assert_eq!(h.roster.active(REPO, h.set.id), 0, "it waits for no job any more");
    assert!(
        h.roster.get(&name).is_some(),
        "whoever watches the machines still finds it"
    );

    // A new job gets its own Actions runner and slot beside it, and the watcher's word frees the old one.
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    assert_eq!(h.hosts.started().len(), 2);
    assert_eq!(h.slots.used(), 2);
    h.hosts.gone(&name);
    assert_eq!(h.slots.used(), 1);
}

#[tokio::test]
async fn only_a_vm_host_that_cannot_say_is_worth_a_warning_about_memory() {
    let mut h = harness(2).await;
    h.scaler.scale(Some(&stats(2))).await.unwrap();
    let names = names(&h);
    let log = support::Log::start();
    // The usual order: GitHub's word of the end comes while the machine still stands.
    let done = Message {
        completed: vec![completed(&names[0], "succeeded", JobBase::default())],
        ..Message::default()
    };
    h.scaler.scale(Some(&done)).await.unwrap();
    assert_eq!(log.lines("out of memory"), Vec::<String>::new());
    h.hosts.leave_out_of_memory_unanswered();
    let done = Message {
        completed: vec![completed(&names[1], "succeeded", JobBase::default())],
        ..Message::default()
    };
    h.scaler.scale(Some(&done)).await.unwrap();
    assert_eq!(
        log.lines("out of memory"),
        [format!(
            "the job's vm-host could not say whether the job ran out of memory; what the Runner recorded of its \
             machine is used runner={} reason=the vm-host does not answer recorded=false",
            names[1]
        )]
    );
}

#[tokio::test]
async fn the_log_names_a_jobs_start_by_githubs_time_and_says_how_late_its_word_came() {
    let mut h = harness(2).await;
    h.scaler.scale(Some(&stats(2))).await.unwrap();
    let names = names(&h);
    let log = support::Log::start();
    let now = time::OffsetDateTime::from(cf_ghapp::Clock::now(&*h.clock));
    let job = JobBase {
        job_display_name: "build".into(),
        runner_assign_time: Some(now - time::Duration::seconds(41)),
        ..JobBase::default()
    };
    h.scaler.scale(Some(&started(&names[0], job))).await.unwrap();
    // GitHub names no time: the start counts as now.
    h.scaler
        .scale(Some(&started(&names[1], JobBase::default())))
        .await
        .unwrap();
    let at = |at: time::OffsetDateTime| cf_daemon::iso(at.unix_timestamp());
    assert_eq!(
        log.lines("job started"),
        [
            format!(
                "job started runner={} job=build at={} heard_after_s=41",
                names[0],
                at(now - time::Duration::seconds(41))
            ),
            format!(
                "job started runner={} job= at={} heard_after_s=0",
                names[1],
                at(now)
            ),
        ]
    );
}

// --- two repositories whose scale sets have the same number --------------------------------------------------------

/// An Actions runner this Mac has for another repository's scale set, which GitHub gave the number this one has:
/// GitHub counts scale sets within a repository. Two Mac hosts, 2026-10-12: four repositories' scale sets
/// were number 6 on one and number 7 on the other.
fn of_another_repository(h: &Harness, name: &str, ticket: Option<Ticket>, age: Duration) -> Runner {
    Runner {
        name: name.into(),
        handle: name.into(),
        runner_id: 9,
        repo: "org/other".into(),
        scale_set_id: h.set.id,
        ticket,
        started: h.clock_now() - age,
        busy: ticket.is_some(),
        adopted: false,
        done: None,
        job: None,
    }
}

#[tokio::test]
async fn another_repositorys_runner_under_the_same_number_is_not_offered_to_github_as_room() {
    let mut h = harness(1).await;
    let Claim::Start(ticket) = h.machines.claim(SIZE, None) else {
        panic!("the Mac has a slot");
    };
    h.roster.add(of_another_repository(
        &h,
        "mac-b-theirs",
        Some(ticket),
        Duration::ZERO,
    ));
    let capacity = h.scaler.scale(Some(&stats(0))).await.unwrap();
    assert_eq!(
        capacity, 0,
        "the Mac is full: GitHub must not be told this scale set takes a job"
    );
}

#[tokio::test]
async fn a_job_assigned_while_another_repository_has_a_runner_under_the_same_number_gets_its_own() {
    let mut h = harness(2).await;
    let Claim::Start(ticket) = h.machines.claim(SIZE, None) else {
        panic!("the Mac has a slot");
    };
    h.roster.add(of_another_repository(
        &h,
        "mac-b-theirs",
        Some(ticket),
        Duration::ZERO,
    ));
    let capacity = h.scaler.scale(Some(&stats(1))).await.unwrap();
    assert_eq!(
        h.hosts.started().len(),
        1,
        "the assigned job has no Actions runner"
    );
    assert_eq!(capacity, 1, "its own Actions runner, and no room beside the two");
    assert_eq!(h.roster.active(REPO, h.set.id), 1);
    assert_eq!(h.roster.active("org/other", h.set.id), 1);
}

#[tokio::test]
async fn another_repositorys_idle_runner_under_the_same_number_is_not_retired_as_surplus() {
    let mut h = harness(2).await;
    h.roster.add(of_another_repository(
        &h,
        "mac-b-theirs",
        None,
        IDLE_GRACE + Duration::from_secs(1),
    ));
    h.scaler.scale(Some(&stats(0))).await.unwrap();
    assert!(h.hosts.retired().is_empty(), "{:?}", h.hosts.retired());
    assert_eq!(h.roster.active("org/other", h.set.id), 1);
    // Nor does a word about a runner of that name in this repository touch it.
    assert!(!h.roster.mark_done(REPO, h.set.id, "mac-b-theirs", h.clock_now()));
}

// --- who goes first: the main branch and deploys, repositories in turn, nobody for ever -----------------------------

const OTHER: &str = "org/other";

/// A job as GitHub assigns it: no request ID, no times (`the_real_services_assigned_job_has_no_request_id_and_no_times`).
fn job_at(repo: &str, run: i64, git_ref: &str, event: &str) -> JobBase {
    let (owner, name) = repo.split_once('/').expect("owner/name");
    JobBase {
        owner_name: owner.into(),
        repository_name: name.into(),
        job_display_name: "check".into(),
        job_workflow_ref: format!("{repo}/.github/workflows/ci.yml@{git_ref}"),
        workflow_run_id: run,
        event_name: event.into(),
        request_labels: vec!["self-hosted".into(), "cf-2g".into()],
        ..JobBase::default()
    }
}

fn pull_job(repo: &str, run: i64) -> JobBase {
    job_at(repo, run, &format!("refs/pull/{run}/merge"), "pull_request")
}

fn main_job(repo: &str, run: i64) -> JobBase {
    job_at(repo, run, "refs/heads/main", "push")
}

fn counts(assigned: i64) -> Option<Statistics> {
    Some(Statistics {
        total_assigned_jobs: assigned,
        ..Statistics::default()
    })
}

/// GitHub assigns these jobs to the scale set, which has `assigned` jobs with them.
fn assigned(jobs: Vec<JobBase>, assigned: i64) -> Message {
    Message {
        assigned: jobs,
        statistics: counts(assigned),
        ..Message::default()
    }
}

fn started_repos(h: &Harness) -> Vec<String> {
    h.hosts.started_repos()
}

/// The newest Actions runner started.
fn newest(h: &Harness) -> String {
    names(h).last().expect("a runner").clone()
}

/// The Actions runner's job is done, `left` jobs stay assigned to its scale set, and its machine goes: the room it
/// held goes to the first in line.
async fn finish(hosts: &Spy, scaler: &mut TestScaler, runner: &str, job: JobBase, left: i64) {
    let done = Message {
        completed: vec![completed(runner, "succeeded", job)],
        statistics: counts(left),
        ..Message::default()
    };
    scaler.scale(Some(&done)).await.unwrap();
    hosts.gone(runner);
}

/// A Mac of one machine, running a pull request job of [`REPO`]: its Actions runner.
async fn busy_mac() -> (Harness, String) {
    let mut h = harness(1).await;
    let first = pull_job(REPO, 1);
    h.scaler
        .scale(Some(&assigned(vec![first.clone()], 1)))
        .await
        .unwrap();
    let runner = newest(&h);
    h.hosts.boot_all();
    h.scaler.scale(Some(&started(&runner, first))).await.unwrap();
    (h, runner)
}

#[tokio::test]
async fn a_main_job_behind_five_pull_request_jobs_starts_first() {
    let (mut h, running) = busy_mac().await;
    let mut other = h.another_repository(OTHER).await;
    let pulls: Vec<JobBase> = (10..15).map(|run| pull_job(OTHER, run)).collect();
    other.scale(Some(&assigned(pulls, 5))).await.unwrap();
    h.scaler
        .scale(Some(&assigned(vec![main_job(REPO, 2)], 2)))
        .await
        .unwrap();
    assert_eq!(h.machines.snapshot().waiting, 6);

    finish(&h.hosts, &mut h.scaler, &running, pull_job(REPO, 1), 1).await;
    other.scale(None).await.unwrap();
    h.scaler.scale(None).await.unwrap();
    assert_eq!(
        started_repos(&h),
        [REPO, REPO],
        "the main job came last and went first"
    );
    assert_eq!(h.machines.snapshot().waiting, 5);
}

#[tokio::test]
async fn within_one_scale_set_the_place_of_the_main_job_goes_first() {
    // GitHub hands a scale set's jobs to its Actions runners itself; the place that stands for the main job is the
    // one that starts first.
    let (mut h, running) = busy_mac().await;
    let mut jobs: Vec<JobBase> = (10..15).map(|run| pull_job(REPO, run)).collect();
    jobs.push(main_job(REPO, 2));
    h.scaler.scale(Some(&assigned(jobs, 7))).await.unwrap();
    let line = h.machines.snapshot().budget.waiting;
    assert_eq!(line.len(), 6);
    finish(&h.hosts, &mut h.scaler, &running, pull_job(REPO, 1), 6).await;
    h.scaler.scale(None).await.unwrap();
    let (_, _, ticket) = *h.hosts.started().last().expect("a runner");
    assert_eq!(ticket, line[0].slot, "the line named it first");
    assert_eq!(
        h.slots.held().last(),
        Some(&ticket),
        "and it is the sixth place taken"
    );
}

#[tokio::test]
async fn a_pull_request_job_passed_over_for_the_defer_limit_beats_a_fresh_main_job() {
    let (mut h, running) = busy_mac().await;
    let mut other = h.another_repository(OTHER).await;
    other
        .scale(Some(&assigned(vec![pull_job(OTHER, 10)], 1)))
        .await
        .unwrap();
    pass(&h.machines, cf_budget::DEFER_LIMIT.0 / 1000);
    h.scaler
        .scale(Some(&assigned(vec![main_job(REPO, 2)], 2)))
        .await
        .unwrap();
    finish(&h.hosts, &mut h.scaler, &running, pull_job(REPO, 1), 1).await;
    h.scaler.scale(None).await.unwrap();
    other.scale(None).await.unwrap();
    assert_eq!(started_repos(&h), [REPO, OTHER]);
}

#[tokio::test]
async fn two_repositories_take_turns() {
    let (mut h, running) = busy_mac().await;
    let mut other = h.another_repository(OTHER).await;
    let ours: Vec<JobBase> = (20..23).map(|run| pull_job(REPO, run)).collect();
    let theirs: Vec<JobBase> = (30..33).map(|run| pull_job(OTHER, run)).collect();
    h.scaler.scale(Some(&assigned(ours.clone(), 4))).await.unwrap();
    other.scale(Some(&assigned(theirs.clone(), 3))).await.unwrap();
    // The busy repository's job ran last, so the other goes first; then each in turn.
    let (mut ours, mut theirs) = (ours.into_iter(), theirs.into_iter());
    let (mut left_ours, mut left_theirs) = (3, 3);
    finish(&h.hosts, &mut h.scaler, &running, pull_job(REPO, 1), left_ours).await;
    for _ in 0..6 {
        h.scaler.scale(None).await.unwrap();
        other.scale(None).await.unwrap();
        let runner = newest(&h);
        if started_repos(&h).last().map(String::as_str) == Some(REPO) {
            left_ours -= 1;
            finish(&h.hosts, &mut h.scaler, &runner, ours.next().unwrap(), left_ours).await;
        } else {
            left_theirs -= 1;
            finish(&h.hosts, &mut other, &runner, theirs.next().unwrap(), left_theirs).await;
        }
    }
    assert_eq!(started_repos(&h), [REPO, OTHER, REPO, OTHER, REPO, OTHER, REPO]);
}

#[tokio::test]
async fn an_empty_line_waits_for_nothing() {
    let mut h = harness(1).await;
    let capacity = h.scaler.scale(Some(&assigned(vec![], 0))).await.unwrap();
    assert_eq!(capacity, 1, "the free machine is offered");
    assert!(h.hosts.started().is_empty());
    assert_eq!(h.machines.snapshot().waiting, 0);
    // The first job assigned starts at once.
    h.scaler
        .scale(Some(&assigned(vec![pull_job(REPO, 1)], 1)))
        .await
        .unwrap();
    assert_eq!(h.hosts.started().len(), 1);
}

#[tokio::test]
async fn a_main_job_cancelled_while_it_waits_gives_its_place_back_and_the_next_goes() {
    let (mut h, running) = busy_mac().await;
    let mut other = h.another_repository(OTHER).await;
    other
        .scale(Some(&assigned(vec![pull_job(OTHER, 10)], 1)))
        .await
        .unwrap();
    h.scaler
        .scale(Some(&assigned(vec![main_job(REPO, 2)], 2)))
        .await
        .unwrap();
    // Cancelled before any Actions runner had it: it completes without one.
    let cancelled = Message {
        completed: vec![completed("", "canceled", main_job(REPO, 2))],
        statistics: counts(1),
        ..Message::default()
    };
    h.scaler.scale(Some(&cancelled)).await.unwrap();
    assert_eq!(h.machines.snapshot().waiting, 1);
    finish(&h.hosts, &mut h.scaler, &running, pull_job(REPO, 1), 0).await;
    h.scaler.scale(None).await.unwrap();
    other.scale(None).await.unwrap();
    assert_eq!(started_repos(&h), [REPO, OTHER]);
}

#[tokio::test]
async fn an_assignment_heard_twice_is_one_job() {
    let (mut h, running) = busy_mac().await;
    let mut other = h.another_repository(OTHER).await;
    other
        .scale(Some(&assigned(vec![pull_job(OTHER, 10)], 1)))
        .await
        .unwrap();
    let main = assigned(vec![main_job(REPO, 2)], 2);
    h.scaler.scale(Some(&main)).await.unwrap();
    h.scaler.scale(Some(&main)).await.unwrap();
    assert_eq!(h.machines.snapshot().waiting, 2, "one place for the main job");
    // A pull request job comes after it. Had the main job been counted twice, its place would be the main job's.
    h.scaler
        .scale(Some(&assigned(vec![pull_job(REPO, 3)], 3)))
        .await
        .unwrap();
    finish(&h.hosts, &mut h.scaler, &running, pull_job(REPO, 1), 2).await;
    h.scaler.scale(None).await.unwrap();
    let main_runner = newest(&h);
    finish(&h.hosts, &mut h.scaler, &main_runner, main_job(REPO, 2), 1).await;
    h.scaler.scale(None).await.unwrap();
    other.scale(None).await.unwrap();
    assert_eq!(
        started_repos(&h),
        [REPO, REPO, OTHER],
        "the other repository's pull request job goes before ours: ours started last"
    );
}

#[tokio::test]
async fn offered_jobs_that_do_not_all_fit_are_taken_main_first() {
    let mut h = harness(1).await;
    let labels = ["self-hosted", "cf-2g"];
    let pulls: Vec<i64> = (1..=5)
        .map(|n| {
            h.fake.queue_job_at(
                REPO,
                &labels,
                &format!("check {n}"),
                &format!("refs/pull/{n}/merge"),
            )
        })
        .collect();
    let main = h.fake.queue_job(REPO, &labels, "check");
    let message = next_messages(&h, 6, 1).await;
    h.scaler.scale(Some(&message)).await.unwrap();
    assert_eq!(h.fake.job_state(main), Some(JobState::Acquired(h.set.id)));
    for id in pulls {
        assert_eq!(
            h.fake.job_state(id),
            Some(JobState::Available),
            "it waits at GitHub"
        );
    }
}

#[tokio::test]
async fn an_offered_job_passed_over_for_the_defer_limit_is_taken_before_a_main_job() {
    let mut h = harness(1).await;
    let labels = ["self-hosted", "cf-2g"];
    h.slots.set_open(false);
    let old = h.fake.queue_job_at(REPO, &labels, "check", "refs/pull/1/merge");
    let first = next_message(&h, 1).await;
    h.scaler.scale(Some(&first)).await.unwrap();
    h.clock.advance(Duration::from_millis(cf_budget::DEFER_LIMIT.0));
    h.slots.set_open(true);
    pass(&h.machines, 1);
    let main = h.fake.queue_job(REPO, &labels, "check");
    // The old job's offer was not taken, so it comes again, with the new one's.
    let again = next_messages(&h, 2, 1).await;
    assert_eq!(again.available.len(), 2);
    h.scaler.scale(Some(&again)).await.unwrap();
    assert_eq!(h.fake.job_state(old), Some(JobState::Acquired(h.set.id)));
    assert_eq!(h.fake.job_state(main), Some(JobState::Available));
}

#[tokio::test]
async fn a_main_job_that_went_elsewhere_between_offer_and_acquire_gives_its_slot_back() {
    let mut h = harness(1).await;
    let labels = ["self-hosted", "cf-2g"];
    let pull = h.fake.queue_job_at(REPO, &labels, "check", "refs/pull/1/merge");
    let main = h.fake.queue_job(REPO, &labels, "check");
    let message = next_messages(&h, 2, 1).await;
    h.fake.take_job(main);
    h.scaler.scale(Some(&message)).await.unwrap();
    assert_eq!(h.fake.job_state(main), Some(JobState::TakenElsewhere));
    assert_eq!(
        h.fake.job_state(pull),
        Some(JobState::Available),
        "the job passed over is still offered, not lost"
    );
    assert_eq!((h.slots.used(), h.slots.released().len()), (0, 1));
    // Offered again, it is taken.
    let mut again = message;
    again.available.retain(|offer| offer.runner_request_id == pull);
    h.scaler.scale(Some(&again)).await.unwrap();
    assert_eq!(h.fake.job_state(pull), Some(JobState::Acquired(h.set.id)));
}

#[tokio::test]
async fn a_main_job_offered_twice_is_acquired_once_and_the_next_slot_goes_to_the_next_job() {
    let mut h = harness(2).await;
    let labels = ["self-hosted", "cf-2g"];
    let pull = h.fake.queue_job_at(REPO, &labels, "check", "refs/pull/1/merge");
    let main = h.fake.queue_job(REPO, &labels, "check");
    let mut message = next_messages(&h, 2, 2).await;
    let offered_again = message.available[1].clone();
    message.available.insert(0, offered_again);
    h.scaler.scale(Some(&message)).await.unwrap();
    assert_eq!(h.fake.job_state(main), Some(JobState::Acquired(h.set.id)));
    assert_eq!(h.fake.job_state(pull), Some(JobState::Acquired(h.set.id)));
    assert_eq!((h.slots.used(), h.fake.count("acquirejobs")), (2, 1));
    assert!(h.slots.released().is_empty(), "no slot was promised to the copy");
}

#[tokio::test]
async fn a_place_in_line_takes_the_turn_of_the_job_it_stands_for_when_another_goes() {
    let (mut h, running) = busy_mac().await;
    let mut other = h.another_repository(OTHER).await;
    other
        .scale(Some(&assigned(vec![pull_job(OTHER, 10)], 1)))
        .await
        .unwrap();
    // A pull request job and then a main job wait; the pull request job is cancelled. The newest place goes, so the
    // one left now stands for the main job.
    h.scaler
        .scale(Some(&assigned(vec![pull_job(REPO, 2), main_job(REPO, 3)], 3)))
        .await
        .unwrap();
    let cancelled = Message {
        completed: vec![completed("", "canceled", pull_job(REPO, 2))],
        statistics: counts(2),
        ..Message::default()
    };
    h.scaler.scale(Some(&cancelled)).await.unwrap();
    assert_eq!(h.machines.snapshot().waiting, 2);
    finish(&h.hosts, &mut h.scaler, &running, pull_job(REPO, 1), 1).await;
    h.scaler.scale(None).await.unwrap();
    other.scale(None).await.unwrap();
    assert_eq!(started_repos(&h), [REPO, REPO]);
}

#[tokio::test]
async fn an_offered_job_passed_over_keeps_its_age_however_many_other_offers_come_and_go() {
    let mut h = harness(1).await;
    let labels = ["self-hosted", "cf-2g"];
    h.slots.set_open(false);
    let old = h.fake.queue_job_at(REPO, &labels, "check", "refs/pull/1/merge");
    let first = next_message(&h, 1).await;
    h.scaler.scale(Some(&first)).await.unwrap();
    // A thousand jobs are offered once each, and taken elsewhere, while the old one waits.
    for n in 0..1000 {
        let gone = Message {
            available: vec![JobBase {
                runner_request_id: 100_000 + n,
                ..pull_job(REPO, 100_000 + n)
            }],
            ..first.clone()
        };
        h.scaler.scale(Some(&gone)).await.unwrap();
    }
    h.clock.advance(Duration::from_millis(cf_budget::DEFER_LIMIT.0));
    h.slots.set_open(true);
    pass(&h.machines, 1);
    let main = h.fake.queue_job(REPO, &labels, "check");
    let again = next_messages(&h, 2, 1).await;
    h.scaler.scale(Some(&again)).await.unwrap();
    assert_eq!(h.fake.job_state(old), Some(JobState::Acquired(h.set.id)));
    assert_eq!(h.fake.job_state(main), Some(JobState::Available));
}

// added: the held-job check counts only room a machine fits in: a Mac with a free slot says so with what its poll
// offers, and a full one, which offers only what runs, says it has none.
#[tokio::test]
async fn a_poll_says_whether_it_offered_room_a_machine_fits_in() {
    let mut h = harness(2).await;
    let room = h.scaler.room_handle();
    let capacity = h.scaler.scale(None).await.unwrap();
    assert_eq!(capacity, 1, "an empty Mac offers a slot");
    assert_eq!(*room.lock().unwrap(), Room::Offered, "a free slot is room");

    let (mut h, _running) = busy_mac().await;
    let room = h.scaler.room_handle();
    assert_eq!(h.scaler.scale(None).await.unwrap(), 1, "the running job only");
    assert_eq!(*room.lock().unwrap(), Room::None, "a full Mac offers no room");
}

/// A headless host that overcommits: 2 CPUs for CI, 4 vCPUs booked, a cf-2g of 2 vCPUs, whose cores do not say how
/// busy they are, so a second cf-2g lacks only CPUs.
async fn overcommitting_host_with_one_running() -> (Harness, String) {
    let settings = cf_budget::Settings::for_headless(cf_daemon::testing::TEST_MAC, 0)
        .limited(&cf_budget::Limits {
            ci_cpus: Some(2),
            cpu_overcommit_percent: Some(200),
            ..cf_budget::Limits::default()
        })
        .unwrap();
    let mut h = harness_on(settings, Options::default()).await;
    let first = pull_job(REPO, 1);
    h.scaler
        .scale(Some(&assigned(vec![first.clone()], 1)))
        .await
        .unwrap();
    let runner = newest(&h);
    h.hosts.boot_all();
    h.scaler.scale(Some(&started(&runner, first))).await.unwrap();
    (h, runner)
}

// added: on a host that overcommits its CPUs, a job that waited two minutes no longer holds the host, but it keeps its
// place in line: its scale set still counts it and offers room as before, and it starts here once CPUs free.
#[tokio::test]
async fn on_a_host_that_overcommits_a_job_in_line_past_two_minutes_keeps_its_place() {
    let (mut h, running) = overcommitting_host_with_one_running().await;
    let waits = pull_job(REPO, 2);
    let capacity = h
        .scaler
        .scale(Some(&assigned(vec![waits.clone()], 2)))
        .await
        .unwrap();
    assert_eq!(h.machines.snapshot().waiting, 1, "the second waits for cores");
    assert_eq!(capacity, 2, "the running job and the one in line");
    // Two minutes pass for GitHub's side and for the host's budget alike.
    h.clock.advance(Duration::from_millis(cf_budget::HOLD_WAIT.0));
    pass(&h.machines, cf_budget::HOLD_WAIT.0 / 1000);
    assert_eq!(h.machines.snapshot().waiting, 1, "2 min: it still waits here");
    assert_eq!(
        h.scaler.scale(None).await.unwrap(),
        2,
        "2 min: the place still counts, and the offer stands"
    );
    h.clock.advance(Duration::from_secs(30));
    pass(&h.machines, 30);
    assert_eq!(h.scaler.scale(None).await.unwrap(), 2, "2 min 30 s");
    finish(&h.hosts, &mut h.scaler, &running, pull_job(REPO, 1), 1).await;
    h.scaler.scale(None).await.unwrap();
    assert_eq!(h.machines.snapshot().waiting, 0, "the CPUs freed: it starts here");
    assert_eq!(h.hosts.started().len(), 2);
}

/// A Mac of two cf-2g machines, one running, and a cf-4g job that waits for the memory ours hold beside it: one whose
/// scale set no message ever tells of again, so nothing withdraws its place.
async fn a_cf4g_in_line_beside_one_running() -> (Harness, Ticket) {
    let mut h = harness(2).await;
    let first = pull_job(REPO, 1);
    h.scaler
        .scale(Some(&assigned(vec![first.clone()], 1)))
        .await
        .unwrap();
    let runner = newest(&h);
    h.hosts.boot_all();
    h.scaler.scale(Some(&started(&runner, first))).await.unwrap();
    let Claim::Waits { ticket, why } = h.machines.claim(cf_budget::Size::G4, None) else {
        panic!("the cf-4g job got a machine");
    };
    assert_eq!(why, "full");
    (h, ticket)
}

// added: on a host at 100%, a job in line holds it for two minutes: the scale sets of other sizes offer no room until
// then, and room for one more at two minutes, while the job keeps its place.
#[tokio::test]
async fn a_job_in_line_closes_a_full_host_to_other_offers_for_two_minutes_and_no_longer() {
    let (mut h, cf4g) = a_cf4g_in_line_beside_one_running().await;
    let room = h.scaler.room_handle();
    assert_eq!(h.scaler.scale(None).await.unwrap(), 1, "the running job only");
    assert_eq!(*room.lock().unwrap(), Room::None);
    h.clock.advance(Duration::from_secs(119));
    pass(&h.machines, 119);
    assert_eq!(h.scaler.scale(None).await.unwrap(), 1, "1 min 59 s");
    assert_eq!(*room.lock().unwrap(), Room::None);
    h.clock.advance(Duration::from_secs(1));
    pass(&h.machines, 1);
    assert_eq!(
        h.scaler.scale(None).await.unwrap(),
        2,
        "2 min: the running job and room for one more cf-2g"
    );
    assert_eq!(*room.lock().unwrap(), Room::Offered);
    let line = h.machines.snapshot().line;
    assert_eq!(
        line.iter().map(|job| (job.size, job.holds)).collect::<Vec<_>>(),
        [(cf_budget::Size::G4, false)],
        "it keeps its place and holds the host no more"
    );
    h.machines.withdraw(cf4g);
}

// added: a place whose job GitHub took back stays in line until the service's counts drop, which a take-back that
// comes without new counts does not do; the place held the host for as long. Now it holds it two minutes at most.
#[tokio::test]
async fn a_place_whose_job_was_taken_back_without_new_counts_holds_the_host_two_minutes_at_most() {
    let (mut h, _running) = busy_mac().await;
    let waits = pull_job(REPO, 2);
    h.scaler
        .scale(Some(&assigned(vec![waits.clone()], 2)))
        .await
        .unwrap();
    assert_eq!(h.machines.snapshot().waiting, 1);
    let taken_back = Message {
        completed: vec![completed("", "canceled", waits)],
        ..Message::default()
    };
    h.scaler.scale(Some(&taken_back)).await.unwrap();
    h.clock.advance(Duration::from_secs(119));
    pass(&h.machines, 119);
    h.scaler.scale(None).await.unwrap();
    let holds = |h: &Harness| {
        h.machines
            .snapshot()
            .line
            .iter()
            .map(|job| job.holds)
            .collect::<Vec<_>>()
    };
    assert_eq!(holds(&h), [true], "1 min 59 s: the place outlived its job");
    h.clock.advance(Duration::from_secs(1));
    pass(&h.machines, 1);
    h.scaler.scale(None).await.unwrap();
    assert_eq!(holds(&h), [false], "2 min");
    // Past the place limit it is still there: only new counts take it away.
    h.clock.advance(cf_daemon::PLACE_LIMIT);
    pass(&h.machines, cf_daemon::PLACE_LIMIT.as_secs());
    h.scaler.scale(None).await.unwrap();
    assert_eq!(holds(&h), [false]);
    h.scaler.scale(Some(&stats(1))).await.unwrap();
    assert_eq!(h.machines.snapshot().waiting, 0, "new counts give the place back");
}

/// How long the cf-2g jobs of [`a_cf6g_passed_by_cf2g_jobs`] run.
const LOAD_JOB_S: u64 = 10 * 60;

/// What a cf-6g's scale set offered GitHub at one poll while room was made again for it.
#[derive(Debug)]
struct Offer {
    second: u64,
    offered: usize,
}

/// The Mac host under a steady cf-2g load of another scale set, three 10-minute jobs a third apart, and a cf-6g job its
/// own scale set is assigned once the load is steady: smaller jobs pass it until room is made again, past
/// [`cf_daemon::PLACE_LIMIT`]. The scale set polls every 5 s. With `take_back`, GitHub takes the job back after 5
/// minutes in line, and hands it here again at the first poll that offers room for it. Says what each poll offered
/// while room was made again, and after how many seconds the cf-6g's machine started.
async fn a_cf6g_passed_by_cf2g_jobs(take_back: bool) -> (Vec<Offer>, Option<u64>) {
    let h = harness_on(support::world::mac16(), Options::default()).await;
    let mut cf6g = h.scaler_of_size(cf_budget::Size::G6);
    let mut w = support::world::World::beside(h.parts.clone(), h.clock.clone(), h.machines.clone());
    let load = support::world::Load::thirds(cf_budget::Size::G2, LOAD_JOB_S);
    let mut steady = support::world::Steady::start(&mut w, &load, true).await;
    let job = pull_job(REPO, 2);
    let capacity = cf6g.scale(Some(&assigned(vec![job.clone()], 1))).await.unwrap();
    assert_eq!(capacity, 1, "its place in line");
    assert_eq!(h.machines.snapshot().waiting, 1, "a full host: it waits");
    let (mut came, mut away) = (0, false);
    let mut offers = Vec::new();
    for second in 1..=3 * LOAD_JOB_S {
        steady.pass(&w, 1);
        if second % 5 == 0 {
            if take_back && !away && second - came >= 300 {
                let taken_back = Message {
                    completed: vec![completed("", "canceled", job.clone())],
                    statistics: counts(0),
                    ..Message::default()
                };
                cf6g.scale(Some(&taken_back)).await.unwrap();
                away = true;
            }
            let offered = cf6g.scale(None).await.unwrap();
            if !h.hosts.started().is_empty() {
                return (offers, Some(second));
            }
            if h.machines.makes_room_again(cf_budget::Size::G6) {
                offers.push(Offer { second, offered });
            }
            if away && offered > 0 {
                cf6g.scale(Some(&assigned(vec![job.clone()], 1))).await.unwrap();
                (came, away) = (second, false);
            }
        }
        steady.settle(&mut w).await;
    }
    (offers, None)
}

/// What the polls offered while room was made again: the job's place, no less and no more. The room made is for it,
/// so a slot of the size that opens is its, not one more to offer.
fn offered_its_place_and_no_more(offers: &[Offer]) {
    assert!(!offers.is_empty(), "room was never made again");
    for offer in offers {
        assert_eq!(offer.offered, 1, "{offer:?}");
    }
}

// added: a cf-6g that smaller jobs pass is past the place limit by the time room is made again for it; its scale set
// still offers GitHub its place while that room is made, and it starts within the bound.
#[tokio::test]
async fn a_cf6g_passed_past_the_place_limit_keeps_its_offer_while_room_is_made_again() {
    let (offers, started) = a_cf6g_passed_by_cf2g_jobs(false).await;
    offered_its_place_and_no_more(&offers);
    let after = started.expect("the cf-6g job never started");
    assert_eq!(
        offers.last().map(|offer| offer.second),
        Some(after - 5),
        "offered at every poll of the room until it started"
    );
    assert!(
        after <= support::world::passed_bound(LOAD_JOB_S),
        "the cf-6g job waited {after} s"
    );
}

// added: the same with GitHub taking the job back every 5 minutes: handed here again at the next poll that offers
// room for it, it starts within the bound.
#[tokio::test]
async fn a_cf6g_taken_back_past_the_place_limit_is_offered_room_again_and_starts() {
    let (offers, started) = a_cf6g_passed_by_cf2g_jobs(true).await;
    offered_its_place_and_no_more(&offers);
    let after = started.unwrap_or_else(|| panic!("the cf-6g job never started: {offers:?}"));
    assert!(
        after <= support::world::passed_bound(LOAD_JOB_S),
        "the cf-6g job waited {after} s"
    );
}

/// What a cf-6g scale set with `places` jobs in line offers GitHub on the Mac host beside a cf-4g, whose job holds the
/// memory a cf-6g needs: at 9:59, at 10:00 when they are past the place limit, at 11:59, at 12:00 when room is made again for the
/// size, at 41:59, and at 42:00 when that room ends.
async fn offers_past_the_place_limit(places: i64) -> Vec<usize> {
    let h = harness_on(support::world::mac16(), Options::default()).await;
    let mut cf6g = h.scaler_of_size(cf_budget::Size::G6);
    let mut w = support::world::World::beside(h.parts.clone(), h.clock.clone(), h.machines.clone());
    let runner = w.running_sized(cf_budget::Size::G4).await;
    let job = cf_daemon::names::job_name(&runner);
    w.parts.vms.usage(job, support::world::MAC16_PEAK, 0);
    w.parts.vms.resident(job, Some(support::world::MAC16_HELD));
    h.machines
        .with_host(|host| host.set(|r| r.available_bytes = 5 * cf_budget::GIB));
    pass(&h.machines, 1);
    let jobs = (0..places).map(|i| pull_job(REPO, 2 + i)).collect();
    let capacity = cf6g.scale(Some(&assigned(jobs, places))).await.unwrap();
    assert_eq!(capacity, places as usize, "their places in line");
    let mut offers = Vec::new();
    let mut at = 0;
    for second in [599, 600, 719, 720, 2519, 2520] {
        h.clock.advance(Duration::from_secs(second - at));
        pass(&h.machines, second - at);
        at = second;
        offers.push(cf6g.scale(None).await.unwrap());
        let making = h.machines.makes_room_again(cf_budget::Size::G6);
        assert_eq!(
            making,
            (720..2520).contains(&second),
            "room made again at {second} s"
        );
        if making {
            assert_eq!(
                h.machines.open_slots(cf_budget::Size::G6, Reach::Alone),
                0,
                "no cf-6g fits at {second} s"
            );
        }
    }
    assert!(h.hosts.started().is_empty());
    offers
}

// added: the place is spared only while room is made again. A cf-6g that never fits beside a cf-4g on the Mac host is past
// the place limit at 10:00 and offered nothing, as on main; room is made again at 12:00 and its place is offered for
// the 30 minutes of it; at 42:00 that room ends and the place is past the limit again.
#[tokio::test]
async fn a_place_past_the_place_limit_is_offered_only_while_room_is_made_again_for_its_size() {
    assert_eq!(offers_past_the_place_limit(1).await, [1, 0, 0, 1, 1, 0]);
}

// added: of two places of the size past the place limit, only one is spared while room is made again: the room is
// for one job, and the other is GitHub's to run elsewhere.
#[tokio::test]
async fn of_two_places_past_the_place_limit_one_is_offered_while_room_is_made_again() {
    assert_eq!(offers_past_the_place_limit(2).await, [2, 0, 0, 1, 1, 0]);
}

// --- what the report says of assigned jobs: which job waits in line, and those that left before they started ------

/// What the report would carry now of the jobs that left this host unstarted.
fn left_jobs(h: &Harness) -> Vec<cf_console_client::LeftJob> {
    use cf_ghapp::Clock as _;
    h.machines.evidence().left_jobs(h.clock.now())
}

fn iso_now(h: &Harness) -> String {
    use cf_ghapp::Clock as _;
    let secs = h
        .clock
        .now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    cf_daemon::iso(i64::try_from(secs).unwrap())
}

/// GitHub's word that a job ended with no Actions runner, as its end names it: with its request ID.
fn ended_unstarted(job: &JobBase, request: i64, assigned_now: i64) -> Message {
    let mut named = job.clone();
    named.runner_request_id = request;
    Message {
        completed: vec![completed("", "canceled", named)],
        statistics: counts(assigned_now),
        ..Message::default()
    }
}

#[tokio::test]
async fn a_job_in_line_is_named_and_one_github_takes_back_is_reported_as_left_with_its_times() {
    let (mut h, running) = busy_mac().await;
    let waits = pull_job(REPO, 2);
    h.scaler
        .scale(Some(&assigned(vec![waits.clone()], 2)))
        .await
        .unwrap();
    let given = iso_now(&h);
    let line = h.machines.snapshot().line;
    assert_eq!(line.len(), 1);
    assert_eq!(
        line[0].job,
        Some(cf_console_client::JobRef {
            repo: REPO.into(),
            job_id: None,
            run_id: Some(2),
            name: Some("check".into()),
            request_id: None,
        }),
        "the place in line names the job it stands for, as the assignment named it"
    );
    // GitHub takes it back five minutes later: a cancel with no Actions runner.
    h.clock.advance(Duration::from_secs(5 * 60));
    h.scaler
        .scale(Some(&ended_unstarted(&waits, 42, 1)))
        .await
        .unwrap();
    let left = left_jobs(&h);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(
        left[0],
        cf_console_client::LeftJob {
            job: cf_console_client::JobRef {
                repo: REPO.into(),
                job_id: None,
                run_id: Some(2),
                name: Some("check".into()),
                request_id: Some(42),
            },
            size: "cf-2g".into(),
            assigned_at: Some(given),
            left_at: iso_now(&h),
            why: "taken-back".into(),
        }
    );
    assert!(h.machines.snapshot().line.is_empty(), "it waits no more");
    // The job that started here and completes is no job that left unstarted, nor is a redelivered end.
    h.scaler
        .scale(Some(&Message {
            completed: vec![completed(&running, "succeeded", pull_job(REPO, 1))],
            ..Message::default()
        }))
        .await
        .unwrap();
    h.scaler
        .scale(Some(&ended_unstarted(&waits, 42, 0)))
        .await
        .unwrap();
    assert_eq!(left_jobs(&h).len(), 1);
}

#[tokio::test]
async fn a_cancel_sooner_reads_as_a_cancel_and_a_job_the_counts_drop_as_unknown() {
    let (mut h, _running) = busy_mac().await;
    let cancelled = pull_job(REPO, 2);
    let dropped = pull_job(REPO, 3);
    h.scaler
        .scale(Some(&assigned(vec![cancelled.clone(), dropped.clone()], 3)))
        .await
        .unwrap();
    h.clock.advance(Duration::from_secs(4 * 60 - 1));
    h.scaler
        .scale(Some(&ended_unstarted(&cancelled, 0, 2)))
        .await
        .unwrap();
    // The counts say one job fewer, and no message named it.
    h.clock.advance(Duration::from_secs(1));
    let counted = Message::initial(Statistics {
        total_assigned_jobs: 1,
        total_running_jobs: 1,
        ..Statistics::default()
    });
    h.scaler.scale(Some(&counted)).await.unwrap();
    let left = left_jobs(&h);
    let seen: Vec<(Option<i64>, &str, Option<i64>)> = left
        .iter()
        .map(|left| (left.job.run_id, left.why.as_str(), left.job.request_id))
        .collect();
    // The counts name no job, so the report names none: the scaler lets go of its oldest, which may not be the one.
    assert_eq!(seen, [(Some(2), "cancelled", None), (None, "unknown", None)]);
    assert_eq!(
        left[1].job,
        cf_console_client::JobRef::of_message(REPO.to_string(), 0, "", 0)
    );
    assert_eq!(left[1].job.name, None);
    assert!(left[0].assigned_at.is_some());
    assert_eq!(left[1].assigned_at, None);
}

#[tokio::test]
async fn a_job_assigned_and_started_here_never_reads_as_left() {
    let (mut h, running) = busy_mac().await;
    h.clock.advance(Duration::from_secs(10 * 60));
    h.scaler
        .scale(Some(&Message {
            completed: vec![completed(&running, "succeeded", pull_job(REPO, 1))],
            statistics: counts(0),
            ..Message::default()
        }))
        .await
        .unwrap();
    assert_eq!(left_jobs(&h), []);
}

/// The Mac host with a cf-4g machine of 2 vCPUs of another scale set running, holding 4109 MiB, and a cf-6g scale set of
/// `reach` that polls every 5 s for 15 minutes. Its first poll finds room, GitHub assigns it its job, and the Mac's
/// other programs take the memory before the job starts; GitHub takes the job back a minute later. Says what each
/// poll offered after that, and whether the host held the other sizes back for the job while it was here and after.
async fn a_cf6g_job_taken_back(reach: Reach) -> (Vec<usize>, bool, bool) {
    let mut settings = support::world::mac16();
    settings.vcpus[cf_budget::Size::G4.index()] = 2;
    let h = harness_on(settings, Options::default()).await;
    let mut w = support::world::World::beside(h.parts.clone(), h.clock.clone(), h.machines.clone());
    let runner = w.running_sized(cf_budget::Size::G4).await;
    w.parts
        .vms
        .usage(cf_daemon::names::job_name(&runner), support::world::MAC16_PEAK, 0);
    w.parts.vms.resident(
        cf_daemon::names::job_name(&runner),
        Some(support::world::MAC16_HELD),
    );
    h.machines
        .with_host(|host| host.set(|r| r.available_bytes = 14 * cf_budget::GIB));
    cf_daemon::testing::pass(&h.machines, 1);
    let mut cf6g = h.scaler_reaching(cf_budget::Size::G6, reach);
    assert_eq!(cf6g.scale(None).await.unwrap(), 1, "a cf-6g fits");
    h.machines
        .with_host(|host| host.set(|r| r.available_bytes = 5 * cf_budget::GIB));
    cf_daemon::testing::pass(&h.machines, 1);
    let job = pull_job(REPO, 2);
    assert_eq!(
        cf6g.scale(Some(&assigned(vec![job.clone()], 1))).await.unwrap(),
        1,
        "its place"
    );
    assert_eq!(h.machines.snapshot().waiting, 1, "it waits for memory");
    let making = |h: &Harness| h.machines.snapshot().room(cf_budget::Size::G2).why == Some("making-room");
    let (mut offers, mut held_here, mut held_after) = (Vec::new(), true, false);
    for second in 1..=15 * 60 {
        h.clock.advance(Duration::from_secs(1));
        cf_daemon::testing::pass(&h.machines, 1);
        if second < 60 {
            held_here &= making(&h);
        } else if second == 60 {
            let taken_back = Message {
                completed: vec![completed("", "canceled", job.clone())],
                statistics: counts(0),
                ..Message::default()
            };
            cf6g.scale(Some(&taken_back)).await.unwrap();
        } else {
            held_after |= making(&h);
        }
        if second > 60 && second % 5 == 0 {
            offers.push(cf6g.scale(None).await.unwrap());
        }
    }
    (offers, held_here, held_after)
}

// A Mac offers a place in line, and keeps room for a job GitHub took back, only to a scale set no headless host
// serves (`ScalerConfig::reach`): the scaler carries the set's reach to its polls and to its jobs' places.
#[tokio::test]
async fn on_a_mac_room_for_a_job_taken_back_and_its_place_are_kept_only_for_a_set_no_headless_host_serves() {
    let (offers, held_here, held_after) = a_cf6g_job_taken_back(Reach::Pool).await;
    assert!(held_here, "room is made while the job is here");
    assert!(!held_after, "room kept for a pool job GitHub took back");
    assert!(
        offers.iter().all(|offered| *offered == 0),
        "a pool set's place: {offers:?}"
    );

    let (offers, held_here, held_after) = a_cf6g_job_taken_back(Reach::Alone).await;
    assert!(held_here && held_after);
    assert_eq!(
        offers.first(),
        Some(&1),
        "its place while GitHub has the job back"
    );
}
