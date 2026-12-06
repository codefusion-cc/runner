//! `chase` in the console's answer: the key left out, `null` and a group are three different words, each read and
//! written back as it came, and a value that is none of them loses nothing else of the answer.

mod support;

use cf_console_client::{Answer, Chase, ChaseGroup, JobRef};
use serde_json::{Value, json};
use support::*;

fn answer_with(chase: Option<Value>) -> Value {
    let mut answer = json!({
        "paused": true,
        "reportEvery": 5,
        "commands": [{"id": "c-1", "kind": "restart"}],
        "makeRoomFor": "cf-6g",
    });
    if let Some(chase) = chase {
        answer["chase"] = chase;
    }
    answer
}

fn read(answer: &Value) -> Answer {
    serde_json::from_value(answer.clone()).expect("an answer")
}

fn group(repo: &str, labels: &[&str]) -> ChaseGroup {
    ChaseGroup {
        repo: repo.into(),
        labels: labels.iter().map(|label| (*label).to_string()).collect(),
        size: None,
        job: None,
    }
}

/// The rest of the answer, whatever `chase` said.
fn assert_the_rest(answer: &Answer) {
    assert!(answer.paused);
    assert_eq!(answer.report_every, 5);
    assert_eq!(answer.commands.len(), 1);
    assert_eq!(answer.commands[0].id, "c-1");
    assert_eq!(answer.make_room_for.as_deref(), Some("cf-6g"));
}

#[test]
fn the_key_left_out_is_none_and_is_written_without_the_key() {
    let wire = answer_with(None);
    let answer = read(&wire);
    assert_eq!(answer.chase, None);
    assert_the_rest(&answer);
    let written = serde_json::to_value(&answer).expect("written");
    assert_eq!(written.get("chase"), None, "no key: {written}");
    assert_eq!(written, wire);
}

#[test]
fn null_is_nothing_and_is_written_as_null() {
    let wire = answer_with(Some(Value::Null));
    let answer = read(&wire);
    assert_eq!(answer.chase, Some(Chase::Nothing));
    assert_the_rest(&answer);
    let written = serde_json::to_value(&answer).expect("written");
    assert_eq!(written.get("chase"), Some(&Value::Null));
    assert_eq!(read(&written), answer);
}

#[test]
fn a_group_is_read_with_its_size_and_job_and_written_back_as_it_came() {
    let wire = answer_with(Some(json!({
        "repo": "Org/App",
        "labels": ["cf-4g", "self-hosted"],
        "size": "cf-4g",
        "job": {"repo": "Org/App", "jobId": 41},
    })));
    let answer = read(&wire);
    assert_eq!(
        answer.chase,
        Some(Chase::Group(ChaseGroup {
            size: Some("cf-4g".into()),
            job: Some(JobRef {
                repo: "Org/App".into(),
                job_id: Some(41),
                run_id: None,
                name: None,
                request_id: None,
            }),
            ..group("Org/App", &["cf-4g", "self-hosted"])
        }))
    );
    assert_the_rest(&answer);
    assert_eq!(serde_json::to_value(&answer).expect("written"), wire);
    // Without size and job.
    let bare = answer_with(Some(json!({"repo": "org/app", "labels": ["cf-2g"]})));
    let answer = read(&bare);
    assert_eq!(answer.chase, Some(Chase::Group(group("org/app", &["cf-2g"]))));
    assert_eq!(serde_json::to_value(&answer).expect("written"), bare);
}

#[test]
fn keys_the_runner_does_not_know_are_ignored() {
    let answer = read(&answer_with(Some(json!({
        "repo": "org/app", "labels": ["cf-2g"], "why": "oldest wait", "score": 3,
    }))));
    assert_eq!(answer.chase, Some(Chase::Group(group("org/app", &["cf-2g"]))));
}

#[test]
fn a_size_or_job_that_cannot_be_read_is_left_out_and_the_group_stands() {
    let answer = read(&answer_with(Some(json!({
        "repo": "org/app", "labels": ["cf-2g"], "size": 4, "job": "the oldest",
    }))));
    assert_eq!(answer.chase, Some(Chase::Group(group("org/app", &["cf-2g"]))));
}

#[test]
fn a_value_that_is_no_group_is_kept_as_it_came_and_loses_nothing_else() {
    for chase in [
        json!("org/app"),
        json!(7),
        json!(true),
        json!(["org/app"]),
        json!({"repo": "org/app"}),
        json!({"labels": ["cf-2g"]}),
        json!({"repo": "org/app", "labels": ["cf-2g", 4]}),
        json!({"repo": "org/app", "labels": "cf-2g"}),
        json!({"repo": 12, "labels": ["cf-2g"]}),
        json!({}),
    ] {
        let wire = answer_with(Some(chase.clone()));
        let answer = read(&wire);
        assert_eq!(answer.chase, Some(Chase::Unreadable(chase.clone())), "{chase}");
        assert_the_rest(&answer);
        assert_eq!(serde_json::to_value(&answer).expect("written"), wire, "{chase}");
    }
}

#[tokio::test]
async fn the_client_reads_each_word_the_fake_console_answers_a_mac_with() {
    let w = world().await;
    let answer = w.client.report(&report("mac-a")).await.expect("answer");
    assert_eq!(answer.chase, None, "no word for a Mac not named");
    w.fake.chase("mac-a", Some(Value::Null));
    let answer = w.client.report(&report("mac-a")).await.expect("answer");
    assert_eq!(answer.chase, Some(Chase::Nothing));
    w.fake.chase_group("mac-a", "org/app", &["self-hosted", "cf-2g"]);
    w.fake.chase_group("mac-z", "org/other", &["cf-8g"]);
    let answer = w.client.report(&report("mac-a")).await.expect("answer");
    assert_eq!(
        answer.chase,
        Some(Chase::Group(group("org/app", &["self-hosted", "cf-2g"]))),
        "its own word, not another Mac's"
    );
    w.fake.chase("mac-a", Some(json!(3)));
    w.fake.pause(true);
    let answer = w.client.report(&report("mac-a")).await.expect("answer");
    assert_eq!(answer.chase, Some(Chase::Unreadable(json!(3))));
    assert!(answer.paused, "the rest of the answer is read");
    w.fake.chase("mac-a", None);
    let answer = w.client.report(&report("mac-a")).await.expect("answer");
    assert_eq!(answer.chase, None);
}
