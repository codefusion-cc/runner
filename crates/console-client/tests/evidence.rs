//! The report's evidence for following one job across hosts: the identity of waiting and held jobs, the jobs that left a
//! host unstarted and how Actions runners of a job's own ended. Optional on the wire both ways: a report with none of
//! it reads and is written as before, and a console that does not know it reads the rest.

mod support;

use cf_console_client::{HeldJobs, JobRef, LeftJob, MAX_JOB_NAME_CHARS, OwnRunnerEnd, Status, WaitingJob};
use proptest::prelude::*;
use serde_json::{Value, json};
use support::*;

#[test]
fn a_waiting_and_a_held_job_without_their_identity_are_written_as_before() {
    let waiting = WaitingJob {
        size: "cf-6g".into(),
        since: "2026-12-06T01:37:47Z".into(),
        lacks: None,
        holds: false,
        job: None,
    };
    assert_eq!(
        serde_json::to_string(&waiting).unwrap(),
        r#"{"size":"cf-6g","since":"2026-12-06T01:37:47Z","holds":false}"#
    );
    let held = HeldJobs {
        repo: "org/app".into(),
        labels: vec!["cf-6g".into()],
        jobs: 1,
        oldest_wait_seconds: 120,
        oldest_job: None,
    };
    assert_eq!(
        serde_json::to_string(&held).unwrap(),
        r#"{"repo":"org/app","labels":["cf-6g"],"jobs":1,"oldestWaitSeconds":120}"#
    );
}

#[test]
fn a_report_with_nothing_new_has_no_new_key_and_an_older_report_reads() {
    let status = status("mac-a");
    let written = serde_json::to_value(&status).unwrap();
    for key in ["leftJobs", "ownRunnerEnds"] {
        assert_eq!(written.get(key), None, "{key}");
    }
    // A Runner from before wrote none of them, nor the identities: it reads as one with none.
    let older = json!({"size": "cf-6g", "since": "2026-12-06T01:37:47Z", "holds": true});
    let read: WaitingJob = serde_json::from_value(older).unwrap();
    assert_eq!(read.job, None);
    let older = json!({"repo": "org/app", "labels": [], "jobs": 2, "oldestWaitSeconds": 9});
    let read: HeldJobs = serde_json::from_value(older).unwrap();
    assert_eq!(read.oldest_job, None);
    let mut older: Value = serde_json::to_value(&status).unwrap();
    older.as_object_mut().unwrap().remove("waitingJobs");
    let read: Status = serde_json::from_value(older).unwrap();
    assert_eq!((read.left_jobs.len(), read.own_runner_ends.len()), (0, 0));
}

#[test]
fn a_job_is_named_with_what_github_calls_it_in_camel_case_and_nothing_it_lacks() {
    let job = JobRef::of_message("org/app".into(), 20_123, "test (2/4)", 0);
    assert_eq!(
        serde_json::to_value(&job).unwrap(),
        json!({"repo": "org/app", "runId": 20_123, "name": "test (2/4)"})
    );
    let job = JobRef::of_message("org/app".into(), 0, "", 77);
    assert_eq!(
        serde_json::to_value(&job).unwrap(),
        json!({"repo": "org/app", "requestId": 77})
    );
    let job = JobRef::of_rest("org/app".into(), 145_906_808_884);
    assert_eq!(
        serde_json::to_value(&job).unwrap(),
        json!({"repo": "org/app", "jobId": 145_906_808_884_i64})
    );
    let left = LeftJob {
        job,
        size: "cf-6g".into(),
        assigned_at: Some("2026-12-06T01:38:00Z".into()),
        left_at: "2026-12-06T01:43:30Z".into(),
        why: "taken-back".into(),
    };
    let keys: Vec<String> = serde_json::to_value(&left)
        .unwrap()
        .as_object()
        .unwrap()
        .keys()
        .cloned()
        .collect();
    assert_eq!(keys, ["assignedAt", "job", "leftAt", "size", "why"]);
}

#[test]
fn a_job_name_is_cut_at_its_bound_in_characters_never_inside_one() {
    let at = "ż".repeat(MAX_JOB_NAME_CHARS);
    assert_eq!(
        JobRef::of_message("o/r".into(), 1, &at, 0).name.unwrap(),
        at,
        "the bound itself is kept whole"
    );
    let past = format!("{at}x");
    assert_eq!(JobRef::of_message("o/r".into(), 1, &past, 0).name.unwrap(), at);
    assert_eq!(
        JobRef::of_message("o/r".into(), -1, "", -5),
        JobRef {
            repo: "o/r".into(),
            job_id: None,
            run_id: None,
            name: None,
            request_id: None,
        }
    );
}

/// Whether a JSON value holds a `null` anywhere: a field left out is never written as one.
fn has_null(value: &Value) -> bool {
    match value {
        Value::Null => true,
        Value::Array(items) => items.iter().any(has_null),
        Value::Object(fields) => fields.values().any(has_null),
        _ => false,
    }
}

fn job_ref() -> impl Strategy<Value = JobRef> {
    (
        "[a-z]{1,8}/[a-z]{1,8}",
        proptest::option::of(any::<i64>()),
        proptest::option::of(any::<i64>()),
        proptest::option::of("\\PC{0,40}"),
        proptest::option::of(any::<i64>()),
    )
        .prop_map(|(repo, job_id, run_id, name, request_id)| JobRef {
            repo,
            job_id,
            run_id,
            name,
            request_id,
        })
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, failure_persistence: None, ..ProptestConfig::default() })]

    #[test]
    fn the_evidence_reads_back_as_it_was_written(
        job in job_ref(),
        held_job in proptest::option::of(job_ref()),
        waiting_job in proptest::option::of(job_ref()),
        took in proptest::option::of(job_ref()),
        assigned_at in proptest::option::of("\\PC{0,30}"),
        why in "[a-z-]{0,12}",
        labels in proptest::collection::vec("[a-z0-9-]{1,10}", 0..5),
    ) {
        let left = LeftJob { job, size: "cf-2g".into(), assigned_at, left_at: "2026-12-06T02:00:00Z".into(), why };
        let text = serde_json::to_string(&left).unwrap();
        prop_assert!(!has_null(&serde_json::from_str(&text).unwrap()), "{}", text);
        prop_assert_eq!(serde_json::from_str::<LeftJob>(&text).unwrap(), left);

        let end = OwnRunnerEnd {
            repo: "org/app".into(),
            labels: labels.clone(),
            name: "mac-a-j1".into(),
            started: "2026-12-06T01:40:00Z".into(),
            ended: "2026-12-06T01:45:00Z".into(),
            outcome: "waited-out".into(),
            end: "no-job".into(),
            job: took,
        };
        let text = serde_json::to_string(&end).unwrap();
        prop_assert_eq!(serde_json::from_str::<OwnRunnerEnd>(&text).unwrap(), end);

        let held = HeldJobs { repo: "org/app".into(), labels, jobs: 3, oldest_wait_seconds: 5, oldest_job: held_job };
        let text = serde_json::to_string(&held).unwrap();
        prop_assert_eq!(serde_json::from_str::<HeldJobs>(&text).unwrap(), held);

        let waiting = WaitingJob { size: "cf-6g".into(), since: "x".into(), lacks: None, holds: true, job: waiting_job };
        let text = serde_json::to_string(&waiting).unwrap();
        prop_assert_eq!(serde_json::from_str::<WaitingJob>(&text).unwrap(), waiting);
    }
}
