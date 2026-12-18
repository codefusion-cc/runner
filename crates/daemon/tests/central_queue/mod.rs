use super::*;

fn offer(rig: &Rig, name: &str) -> Value {
    let labels = ["cf-2g".to_owned(), "self-hosted".to_owned()];
    let (id, jit) = rig
        .github
        .mint_plain_jit(REPO, name, &labels)
        .expect("registered");
    json!({"runner": name, "runnerId": id, "encodedJitConfig": jit, "labels": labels, "repo": REPO, "size": "cf-2g"})
}

fn reply(rig: &Rig, offers: &[Value], revoke: &[&str]) {
    rig.console.queue_reply(Reply::json(
        &json!({"offers":offers, "revoke": revoke, "pollAfterS":0}),
    ));
}

async fn central() -> Rig {
    let mut rig = Rig::new(1).await;
    rig.stop_pump().await;
    rig.console.central(MACHINE, true);
    rig.service.report().await;
    rig.service.discover().await;
    rig
}

#[tokio::test]
async fn a_queue_offer_uses_the_registered_name_and_the_last_slot_once() {
    let rig = central().await;
    let name = "mac-b-jabcdef0";
    reply(&rig, &[offer(&rig, name)], &[]);
    rig.service.look_at_queue().await;
    assert_eq!(
        rig.machines
            .snapshot()
            .machines
            .iter()
            .map(|m| m.runner.as_str())
            .collect::<Vec<_>>(),
        [name]
    );
    assert!(rig.service.sets().is_empty());
    assert!(rig.github.scale_sets().is_empty());
    let polls = rig.console.polls();
    assert_eq!(polls[0]["protocol"], 1);
    assert_eq!(polls[0]["room"][0], json!({"size":"cf-2g","free":1}));
    assert_eq!(polls[0]["scope"]["repos"], json!([REPO]));
    rig.service.look_at_queue().await;
    let polls = rig.console.polls();
    assert_eq!(polls[1]["holding"], json!([name]));
    assert_eq!(polls[1]["room"], json!([]));
    assert_eq!(rig.machines.snapshot().machines.len(), 1);
}

#[tokio::test]
async fn switching_back_restores_the_scale_sets() {
    let rig = central().await;
    assert!(rig.service.sets().is_empty());
    rig.service.report().await;
    assert_eq!(rig.console.reports().last().unwrap()["status"]["queue"], true);
    rig.console.central(MACHINE, false);
    rig.service.report().await;
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 1);
    rig.service.report().await;
    assert_eq!(
        rig.console.reports().last().unwrap()["status"]["queue"],
        Value::Null
    );
    rig.service.shutdown().await;
}

#[tokio::test]
async fn a_denied_offer_is_declined_without_booking_the_slot() {
    let rig = central().await;
    let name = "mac-b-jabcdef1";
    let good = offer(&rig, name);
    for (field, value) in [
        ("labels", json!(["trusted", "cf-2g"])),
        ("labels", json!(["cf-docker", "cf-2g"])),
        ("labels", json!(["cf-deploy"])),
        ("labels", json!(["cf-elsewhere", "cf-2g"])),
        ("repo", json!("outside/project")),
        ("size", json!("cf-4g")),
    ] {
        let mut bad = good.clone();
        bad[field] = value;
        reply(&rig, &[bad], &[]);
        rig.service.look_at_queue().await;
        assert!(rig.parts.vms.started().is_empty(), "{field}");
        rig.later(Duration::from_secs(2));
        rig.service.look_at_queue().await;
        assert_eq!(rig.console.polls().last().unwrap()["declined"], json!([name]));
    }
    rig.parts.vms.fail_start(1);
    reply(&rig, &[good], &[]);
    rig.service.look_at_queue().await;
    rig.later(Duration::from_secs(2));
    reply(&rig, &[offer(&rig, "mac-b-jabcdef2")], &[]);
    rig.service.look_at_queue().await;
    assert_eq!(rig.console.polls().last().unwrap()["declined"], json!([name]));
    assert_eq!(rig.standing(), ["mac-b-jabcdef2"]);
}

#[tokio::test]
async fn only_the_idle_registration_is_taken_back() {
    let mut rig = central().await;
    let name = "mac-b-jabcdef3";
    reply(&rig, &[offer(&rig, name)], &[]);
    rig.service.look_at_queue().await;
    rig.pump();
    rig.settles("idle", || {
        rig.machines.snapshot().machines.iter().any(|m| m.state == "idle")
    })
    .await;
    reply(&rig, &[], &[name]);
    rig.service.look_at_queue().await;
    rig.settles("the unused registration gone", || rig.standing().is_empty())
        .await;
    assert!(rig.events().is_empty());
}

#[tokio::test]
async fn a_late_revoke_never_stops_a_job_that_github_gave_the_registration() {
    let mut rig = central().await;
    let name = "mac-b-jabcdef4";
    let job = rig.github.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    reply(&rig, &[offer(&rig, name)], &[]);
    rig.service.look_at_queue().await;
    rig.github.start_job(name);
    assert_eq!(rig.github.job_state(job), Some(JobState::Running(name.into())));
    rig.pump();
    rig.settles("idle before the host knows", || {
        rig.machines.snapshot().machines.iter().any(|m| m.state == "idle")
    })
    .await;
    reply(&rig, &[], &[name]);
    rig.service.look_at_queue().await;
    rig.settles("the job heard through the refused removal", || {
        heard(&rig, name) == (true, false)
    })
    .await;
    assert!(rig.parts.vms.stopped().is_empty());
    assert_eq!(rig.standing(), [name]);
    rig.finish(name, "succeeded");
    rig.settles("one start and end", || heard(&rig, name) == (true, true))
        .await;
    assert_eq!(rig.events().len(), 2);
}

#[tokio::test]
async fn a_broken_queue_falls_back_then_probes_without_offering_room_before_returning() {
    let rig = central().await;
    for seconds in [0, 119] {
        rig.later(Duration::from_secs(seconds));
        rig.console.queue_reply(Reply::text(503, "offline"));
        rig.service.look_at_queue().await;
        rig.service.discover().await;
        assert!(rig.service.sets().is_empty());
    }
    rig.later(Duration::from_secs(1));
    rig.service.look_at_queue_if_due().await;
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 1);
    assert_eq!(rig.console.polls().len(), 2);
    for seconds in [15, 280, 20] {
        rig.later(Duration::from_secs(seconds));
        rig.service.look_at_queue().await;
        assert_eq!(rig.console.polls().last().unwrap()["room"], json!([]));
        rig.service.discover().await;
        assert_eq!(rig.service.sets().len(), usize::from(seconds != 20));
    }
}

#[tokio::test]
async fn a_malformed_or_foreign_reply_runs_nothing_and_a_pause_offers_no_room() {
    let rig = central().await;
    let value = offer(&rig, "mac-b-jabcdef5");
    reply(&rig, &[value.clone(), value.clone()], &[]);
    rig.service.look_at_queue().await;
    rig.later(Duration::from_secs(6));
    reply(&rig, &[value], &["other-jabcdef5"]);
    rig.service.look_at_queue().await;
    assert_eq!(rig.console.polls().len(), 2);
    assert!(rig.parts.vms.started().is_empty());
    rig.console.pause(true);
    rig.service.report().await;
    rig.later(Duration::from_secs(6));
    rig.service.look_at_queue().await;
    assert_eq!(rig.console.polls().len(), 2);
}

#[tokio::test]
async fn the_first_report_selects_the_queue_before_any_github_workflow_or_queue_read() {
    let mut rig = Rig::new(2).await;
    rig.stop_pump().await;
    rig.service.look_at_docker();
    let check = rig.parts.vms.started().last().unwrap().job.clone();
    pass(&rig.machines, 1);
    rig.parts.vms.end(&check, End::Ok);
    pass(&rig.machines, 1);
    rig.console.central(MACHINE, true);
    let name = "mac-b-jabcdef6";
    reply(&rig, &[offer(&rig, name)], &[]);
    let (stop, stopped) = cf_scaleset::shutdown();
    let service = rig.service.clone();
    let running = tokio::spawn(async move { service.run(stopped).await });
    until("the central offer", || rig.machines.knows(name)).await;
    stop.trigger();
    running.await.expect("stopped");
    assert!(rig.machines.knows(name), "{:?}", rig.console.polls());
    assert_eq!(rig.github.count("/actions/runs"), 0);
    assert_eq!(rig.github.count("/contents/.github/workflows"), 0);
    assert!(rig.github.scale_sets().is_empty());
}

#[tokio::test]
async fn switching_off_reclaims_an_idle_queue_machine() {
    let mut rig = central().await;
    let name = "mac-b-jabcdef7";
    reply(&rig, &[offer(&rig, name)], &[]);
    rig.service.look_at_queue().await;
    rig.pump();
    rig.settles("idle", || {
        rig.machines.snapshot().machines.iter().any(|m| m.state == "idle")
    })
    .await;
    rig.console.central(MACHINE, false);
    rig.service.report().await;
    rig.service.discover().await;
    rig.settles("slot returned", || rig.standing().is_empty()).await;
    rig.service.shutdown().await;
}

#[tokio::test]
async fn a_long_retry_after_holds_the_probe_but_not_the_fallback() {
    let rig = central().await;
    rig.console
        .queue_reply(Reply::text(429, "busy").with_header("retry-after", "600"));
    rig.service.look_at_queue().await;
    rig.later(Duration::from_secs(120));
    rig.service.look_at_queue_if_due().await;
    rig.service.discover().await;
    assert_eq!(rig.service.sets().len(), 1);
    rig.later(Duration::from_secs(479));
    rig.service.look_at_queue().await;
    assert_eq!(rig.console.polls().len(), 1);
    rig.later(Duration::from_secs(1));
    rig.service.look_at_queue().await;
    assert_eq!(rig.console.polls().len(), 2);
    assert_eq!(rig.console.polls().last().unwrap()["room"], json!([]));
    rig.service.shutdown().await;
}
