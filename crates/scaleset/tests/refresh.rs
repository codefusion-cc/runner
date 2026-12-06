//! A session's token that the service refuses costs one refresh, whatever happens while the refresh is on its way:
//! a nudge that ends the wait, another user of the session refused at the same moment, a listener that stops. Seen
//! on a host of 48 sessions whose hourly refresh went to the console three times in three seconds: each slot taken
//! rang every listener's bell, each bell dropped the poll in the middle of its refresh, the token that came back was
//! thrown away and the next poll was refused again. The fakes and the clients are the real ones; GitHub is made slow.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use cf_fake_github::Options;
use cf_fake_github::httpd::Reply;
use cf_scaleset::{
    Error, MAX_RETRY_AFTER, REFRESH_FAILED_WAIT, REFRESH_GAP, ScaleSet, listen_nudged, shutdown,
};
use serde_json::json;
use support::recorder::Recorder;
use support::*;
use tokio::sync::Notify;

fn polls(h: &Harness, set: &ScaleSet) -> usize {
    h.fake.count(&poll_line(set))
}

fn poll_line(set: &ScaleSet) -> String {
    format!("GET /svc/_apis/runtime/runnerscalesets/{}/messages", set.id)
}

/// The token each poll of the scale set carried, in order.
fn poll_tokens(h: &Harness, set: &ScaleSet) -> Vec<String> {
    tokens(h, &poll_line(set))
}

/// The token each request whose line is `line` carried, in order.
fn tokens(h: &Harness, line: &str) -> Vec<String> {
    h.fake
        .requests()
        .into_iter()
        .filter(|r| r.line == line)
        .map(|r| r.authorization.unwrap_or_default())
        .collect()
}

fn acquire_line(set: &ScaleSet) -> String {
    format!("POST /svc/_apis/runtime/runnerscalesets/{}/acquirejobs", set.id)
}

fn refresh_line(set: &ScaleSet) -> String {
    format!("PATCH /svc/_apis/runtime/runnerscalesets/{}/sessions", set.id)
}

/// The refreshes the console was asked for, refused ones too.
fn console_refreshes(h: &Harness) -> usize {
    h.console
        .scaleset_audit()
        .iter()
        .filter(|row| row.kind == "session-refresh")
        .count()
}

#[tokio::test]
async fn a_nudge_during_the_refresh_costs_no_second_refresh_and_the_next_poll_has_the_new_token() {
    let h = harness().await;
    let (set, session) = with_session(&h).await;
    h.fake.set_poll_timeout(Duration::from_secs(30));
    let nudge = Arc::new(Notify::new());
    let mut scaler = Recorder::new(1);
    let seen = scaler.clone();
    let (trigger, stop) = shutdown();
    let task = tokio::spawn({
        let (session, nudge) = (session.clone(), nudge.clone());
        async move { listen_nudged(&session, &mut scaler, stop, &nudge).await }
    });
    until("the first wait", || polls(&h, &set) == 1).await;
    h.fake.expire_session_token(set.id);
    // GitHub takes two seconds for the new token, so that a busy host still rings the second bell inside them.
    let making = Duration::from_secs(2);
    h.fake.delay(&refresh_line(&set), making, 10);
    // A slot opened: the wait ends, the next poll is refused and the refresh goes out.
    let asked = Instant::now();
    nudge.notify_one();
    until("the refresh to reach GitHub", || {
        h.fake.count(&refresh_line(&set)) == 1
    })
    .await;
    // Another slot opened while GitHub makes the new token.
    nudge.notify_one();
    assert!(
        asked.elapsed() < making,
        "the second bell rang after the refresh had its answer, which shows nothing: {:?}",
        asked.elapsed()
    );
    until("the next wait with the new token", || polls(&h, &set) == 3).await;
    // The wait has the new token: a job queued now arrives on it.
    h.fake.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    until("the job's message", || seen.messages().len() == 1).await;
    assert_eq!(h.fake.count(&refresh_line(&set)), 1, "one expiry, one refresh");
    assert_eq!(console_refreshes(&h), 1);
    let tokens = poll_tokens(&h, &set);
    assert_eq!(tokens[0], tokens[1], "the wait and the refused poll");
    assert_ne!(tokens[1], tokens[2], "the wait after the nudge has the new token");
    assert!(
        tokens[2..].iter().all(|token| *token == tokens[2]),
        "{} polls",
        tokens.len()
    );
    trigger.trigger();
    task.await.unwrap().unwrap();
}

// The night's host: 48 sessions whose tokens ran out together, and bells ringing every 100 ms for three seconds as
// machines start. Each session refreshes once, and every one of them polls with its new token after.
#[tokio::test]
async fn forty_eight_sessions_expiring_together_under_nudges_every_100_ms_refresh_48_times() {
    const SESSIONS: usize = 48;
    let h = harness().await;
    h.fake.set_poll_timeout(Duration::from_secs(30));
    let (trigger, stop) = shutdown();
    let mut listeners = vec![];
    for i in 0..SESSIONS {
        let set = h
            .client
            .ensure_scale_set(&format!("mac-a--s{i:02}"), &labels(&["self-hosted", "cf-2g"]))
            .await
            .expect("scale set");
        let session = h.client.open_session(set.id).await.expect("session");
        let bell = Arc::new(Notify::new());
        let mut scaler = Recorder::new(1);
        let seen = scaler.clone();
        let task = tokio::spawn({
            let (bell, stop) = (bell.clone(), stop.clone());
            async move { listen_nudged(&session, &mut scaler, stop, &bell).await }
        });
        listeners.push((set, bell, seen, task));
    }
    until("every first wait", || {
        listeners.iter().all(|(set, ..)| polls(&h, set) == 1)
    })
    .await;
    // GitHub takes a while for each new token, longer than the time between two bells.
    h.fake.delay(
        "PATCH /svc/_apis/runtime/runnerscalesets/",
        Duration::from_millis(250),
        usize::MAX,
    );
    for (set, ..) in &listeners {
        h.fake.expire_session_token(set.id);
    }
    for _ in 0..30 {
        for (_, bell, ..) in &listeners {
            bell.notify_one();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Every wait now has a token the service takes: a job queued now is offered to each scale set.
    h.fake.queue_job(REPO, &["self-hosted", "cf-2g"], "build");
    let deaf = until_empty(|| {
        listeners
            .iter()
            .filter(|(_, _, seen, task)| seen.messages().is_empty() && !task.is_finished())
            .map(|(set, ..)| set.id)
            .collect()
    })
    .await;
    assert!(
        deaf.is_empty(),
        "scale sets that never heard of the job: {deaf:?}"
    );
    let refreshes: Vec<usize> = listeners
        .iter()
        .map(|(set, ..)| h.fake.count(&refresh_line(set)))
        .collect();
    assert_eq!(refreshes, vec![1; SESSIONS], "one refresh per session");
    assert_eq!(console_refreshes(&h), SESSIONS);
    trigger.trigger();
    for (set, _, _, task) in listeners {
        assert_eq!(task.await.unwrap(), Ok(()), "the listener of {} failed", set.id);
    }
}

// The listener and the scaler use one session: both refused in the same moment wait for one refresh, and both go on
// with its token.
#[tokio::test]
async fn two_users_refused_in_the_same_moment_share_one_refresh() {
    let h = harness().await;
    let (set, session) = with_session(&h).await;
    h.fake.set_poll_timeout(Duration::from_millis(100));
    h.fake.expire_session_token(set.id);
    h.fake.delay(&refresh_line(&set), Duration::from_millis(300), 1);
    let (polled, acquired) = tokio::join!(session.poll(0, 1), session.acquire_jobs(&[42]));
    assert_eq!(polled, Ok(None));
    assert_eq!(acquired, Ok(vec![]));
    assert_eq!(h.fake.count(&refresh_line(&set)), 1);
    assert_eq!(console_refreshes(&h), 1);
    let (polls, acquires) = (poll_tokens(&h, &set), tokens(&h, &acquire_line(&set)));
    assert_eq!(polls.len(), 2, "refused, then with the new token");
    assert_eq!(acquires.len(), 2, "refused, then with the new token");
    assert_eq!(polls[0], acquires[0]);
    assert_ne!(polls[1], polls[0]);
    assert_eq!(polls[1], acquires[1], "both went on with the one new token");
}

// A user refused with a token another user's refresh already replaced goes on with the new one and asks for none.
#[tokio::test]
async fn a_refusal_of_a_token_replaced_since_asks_for_no_refresh() {
    let h = harness().await;
    let (set, session) = with_session(&h).await;
    h.fake.set_poll_timeout(Duration::from_millis(100));
    h.fake.expire_session_token(set.id);
    // The acquire reaches GitHub with the old token and is answered only after the poll's refresh is done.
    h.fake.delay(&acquire_line(&set), Duration::from_millis(800), 1);
    let acquiring = tokio::spawn({
        let session = session.clone();
        async move { session.acquire_jobs(&[42]).await }
    });
    until("the acquire to reach GitHub", || {
        h.fake.count(&acquire_line(&set)) == 1
    })
    .await;
    assert_eq!(session.poll(0, 1).await, Ok(None));
    assert_eq!(h.fake.count(&refresh_line(&set)), 1);
    assert_eq!(acquiring.await.unwrap(), Ok(vec![]));
    assert_eq!(
        h.fake.count(&refresh_line(&set)),
        1,
        "the acquire's refusal asked for none"
    );
    let acquires = tokens(&h, &acquire_line(&set));
    assert_eq!(acquires.len(), 2);
    assert_eq!(
        acquires[1],
        poll_tokens(&h, &set)[1],
        "it went on with the poll's new token"
    );
}

// A listener asked to stop while its refresh is on its way stops at once; the refresh still ends and its token is
// kept, so the session's next call, the close or a poll, asks for none.
#[tokio::test]
async fn a_refresh_that_returns_while_the_listener_stops_is_kept() {
    let h = harness().await;
    let (set, session) = with_session(&h).await;
    h.fake.set_poll_timeout(Duration::from_secs(30));
    let nudge = Arc::new(Notify::new());
    let mut scaler = Recorder::new(1);
    let (trigger, stop) = shutdown();
    let task = tokio::spawn({
        let (session, nudge) = (session.clone(), nudge.clone());
        async move { listen_nudged(&session, &mut scaler, stop, &nudge).await }
    });
    until("the first wait", || polls(&h, &set) == 1).await;
    h.fake.expire_session_token(set.id);
    // GitHub takes three seconds for the new token: a stop that waited for it shows, however busy the host is.
    let making = Duration::from_secs(3);
    h.fake.delay(&refresh_line(&set), making, 1);
    let asked = Instant::now();
    nudge.notify_one();
    until("the refresh to reach GitHub", || {
        h.fake.count(&refresh_line(&set)) == 1
    })
    .await;
    trigger.trigger();
    assert_eq!(task.await.unwrap(), Ok(()));
    assert!(
        asked.elapsed() < making - Duration::from_secs(1),
        "the stop waited for the refresh: {:?}",
        asked.elapsed()
    );
    h.fake.set_poll_timeout(Duration::from_millis(100));
    assert_eq!(
        session.poll(0, 1).await,
        Ok(None),
        "the session has a token the service takes"
    );
    assert_eq!(h.fake.count(&refresh_line(&set)), 1);
    let tokens = poll_tokens(&h, &set);
    assert_eq!(
        tokens.len(),
        3,
        "the wait, the refused poll, the poll after the stop"
    );
    assert_ne!(tokens[2], tokens[1]);
}

// A token the service refuses again within REFRESH_GAP of its refresh is the caller's error: no second refresh, also
// for a call that began after the one that refreshed gave up (a nudge dropped it), and for two users at once.
#[tokio::test]
async fn a_refreshed_token_refused_again_is_an_error_with_no_second_refresh() {
    let h = harness().await;
    let (set, session) = with_session(&h).await;
    let refused = Reply::status_json(401, &json!({"message": "no"}));
    h.fake.fail_until_recovered(&poll_line(&set), refused.clone());
    h.fake.fail_until_recovered(&acquire_line(&set), refused);
    h.fake.delay(&refresh_line(&set), Duration::from_millis(300), 1);
    let polling = tokio::spawn({
        let session = session.clone();
        async move { session.poll(0, 1).await }
    });
    until("the refresh to reach GitHub", || {
        h.fake.count(&refresh_line(&set)) == 1
    })
    .await;
    // The poll with the new token is slow to be refused, and is dropped before it is.
    h.fake.delay(&poll_line(&set), Duration::from_secs(5), 1);
    until("the poll with the new token", || polls(&h, &set) == 2).await;
    polling.abort();
    let error = session.poll(0, 1).await.unwrap_err();
    assert_eq!(error.status(), Some(401));
    let (polled, acquired) = tokio::join!(session.poll(0, 1), session.acquire_jobs(&[42]));
    assert_eq!(polled.unwrap_err().status(), Some(401));
    assert_eq!(acquired.unwrap_err().status(), Some(401));
    assert_eq!(h.fake.count(&refresh_line(&set)), 1, "one refresh in all");
    assert_eq!(polls(&h, &set), 4);
    assert_eq!(h.fake.count(&acquire_line(&set)), 1);
}

// A refresh the console refuses for its rate (429 with `Retry-After`) is not asked for again before the wait is
// over: a refusal meanwhile brings the same error back with no call. After the wait the refresh goes.
#[tokio::test]
async fn a_refresh_refused_with_a_retry_after_is_not_asked_for_again_before_it() {
    let h = harness().await;
    let (set, session) = with_session(&h).await;
    h.fake.set_poll_timeout(Duration::from_millis(100));
    h.fake.expire_session_token(set.id);
    h.clock.hold();
    let wait = REFRESH_FAILED_WAIT + Duration::from_secs(1);
    h.console.fail_next_waiting(1, 429, wait.as_secs() as u32);
    let calls = h.console.calls();
    let error = session.poll(0, 1).await.unwrap_err();
    assert_eq!(error.status(), Some(429));
    assert_eq!(error.retry_after(), Some(wait));
    assert_eq!(h.console.calls() - calls, 1);
    let again = session.poll(0, 1).await.unwrap_err();
    assert_eq!(again, error, "the refresh's error, with its wait");
    h.clock.advance(wait - Duration::from_millis(1));
    assert_eq!(session.poll(0, 1).await.unwrap_err(), error);
    assert_eq!(h.console.calls() - calls, 1, "no call before the wait was over");
    h.clock.advance(Duration::from_millis(1));
    assert_eq!(session.poll(0, 1).await, Ok(None));
    assert_eq!(h.console.calls() - calls, 2);
    assert_eq!(
        h.fake.count(&refresh_line(&set)),
        1,
        "the refused one never reached GitHub"
    );
}

// A console that fails (503 with no wait) is tried again by the console client, then the refresh is held back for
// REFRESH_FAILED_WAIT: no refresh of the session is asked for sooner.
#[tokio::test]
async fn a_refresh_that_fails_with_a_5xx_holds_back_the_next_one() {
    let h = harness().await;
    let (set, session) = with_session(&h).await;
    h.fake.set_poll_timeout(Duration::from_millis(100));
    h.fake.expire_session_token(set.id);
    h.clock.hold();
    h.console.fail_next(3, 503);
    let calls = h.console.calls();
    let error = session.poll(0, 1).await.unwrap_err();
    assert!(error.is_transient() && error.retry_after().is_none(), "{error:?}");
    assert_eq!(
        h.console.calls() - calls,
        3,
        "the first try and the console client's two retries"
    );
    h.clock.advance(REFRESH_FAILED_WAIT - Duration::from_millis(1));
    assert_eq!(session.poll(0, 1).await.unwrap_err(), error);
    assert_eq!(h.console.calls() - calls, 3, "no call within the wait");
    h.clock.advance(Duration::from_millis(1));
    assert_eq!(session.poll(0, 1).await, Ok(None));
    assert_eq!(h.console.calls() - calls, 4);
    assert_eq!(h.fake.count(&refresh_line(&set)), 1);
}

// A console that answers too late: each try times out and is tried again by the console client, and each reached
// GitHub, which replaced the token every time. The session keeps none of them, says so, and asks for no refresh
// within REFRESH_FAILED_WAIT.
#[tokio::test]
async fn a_refresh_that_times_out_is_an_error_and_holds_back_the_next_one() {
    let h = harness_with(Options::default(), fast(), Duration::from_millis(400)).await;
    let (set, session) = with_session(&h).await;
    h.fake.set_poll_timeout(Duration::from_millis(100));
    h.fake.expire_session_token(set.id);
    h.fake.delay(&refresh_line(&set), Duration::from_millis(700), 3);
    let error = session.poll(0, 1).await.unwrap_err();
    assert!(
        matches!(error, Error::Api(cf_ghapp::Error::Transport(_))),
        "{error:?}"
    );
    let tries = fast().retries as usize + 1;
    until("every try to reach GitHub", || {
        h.fake.count(&refresh_line(&set)) == tries
    })
    .await;
    assert_eq!(session.poll(0, 1).await.unwrap_err(), error);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        h.fake.count(&refresh_line(&set)),
        tries,
        "no refresh within the wait"
    );
}

// A token the service took once runs out as any does: its refusal an hour later brings a refresh again.
#[tokio::test]
async fn a_new_token_the_service_took_is_refreshed_again_when_it_runs_out() {
    let h = harness().await;
    let (set, session) = with_session(&h).await;
    h.fake.set_poll_timeout(Duration::from_millis(100));
    h.clock.hold();
    for expiry in 1..=3 {
        h.clock.advance(Duration::from_secs(60 * 60));
        h.fake.expire_session_token(set.id);
        assert_eq!(session.poll(0, 1).await, Ok(None), "expiry {expiry}");
        assert_eq!(h.fake.count(&refresh_line(&set)), expiry);
    }
    let tokens = poll_tokens(&h, &set);
    assert_eq!(
        tokens.len(),
        6,
        "each expiry: one refused poll, one with the new token"
    );
    assert_eq!(tokens.iter().collect::<std::collections::HashSet<_>>().len(), 4);
}

// A host that holds the key reads GitHub's `Retry-After` as it comes. A refresh refused with a wait no clock can add
// is the refresh's error, and holds back the next one, for an hour at most, as every wait obeyed here.
#[tokio::test]
async fn a_refresh_refused_with_a_wait_past_any_clock_is_its_error_and_holds_back_the_next() {
    let h = harness().await;
    let client = keyed(&h, MACHINE);
    let set = client
        .ensure_scale_set(&format!("{MACHINE}--cf-2g"), &labels(&["self-hosted", "cf-2g"]))
        .await
        .expect("a scale set");
    let session = client.open_session(set.id).await.expect("a session");
    h.fake.set_poll_timeout(Duration::from_millis(100));
    h.fake.expire_session_token(set.id);
    let refused = Reply::status_json(429, &json!({"message": "slow down"}))
        .with_header("retry-after", &u64::MAX.to_string());
    h.fake.fail(&refresh_line(&set), refused, 1);
    h.clock.hold();
    let error = session.poll(0, 1).await.unwrap_err();
    assert_eq!(error.status(), Some(429), "{error:?}");
    h.clock.advance(MAX_RETRY_AFTER - Duration::from_millis(1));
    assert_eq!(session.poll(0, 1).await.unwrap_err(), error, "held back");
    assert_eq!(h.fake.count(&refresh_line(&set)), 1);
    h.clock.advance(Duration::from_millis(1));
    assert_eq!(session.poll(0, 1).await, Ok(None), "refreshed after the hour");
    assert_eq!(h.fake.count(&refresh_line(&set)), 2);
}

// A service that takes a new token and refuses it again at once, over and over (a token one of its hosts takes and
// the other refuses, a broken GitHub), would cost a refresh for every second call, as fast as the calls go, and spend
// the machine's session calls at the console for all its scale sets. A token is refreshed again only REFRESH_GAP
// after the refresh that brought it; a refusal sooner is the caller's error, and the listener opens the session again
// after its backoff.
#[tokio::test]
async fn a_token_taken_and_refused_again_at_once_is_not_refreshed_before_the_gap() {
    let h = harness().await;
    let (set, session) = with_session(&h).await;
    h.fake.set_poll_timeout(Duration::from_millis(50));
    h.clock.hold();
    let refused = Reply::status_json(401, &json!({"message": "no"}));
    h.fake.fail(&poll_line(&set), refused.clone(), 1);
    assert_eq!(session.poll(0, 1).await, Ok(None), "refused, refreshed, taken");
    assert_eq!(h.fake.count(&refresh_line(&set)), 1);
    for round in 0..10 {
        h.fake.fail(&poll_line(&set), refused.clone(), 1);
        let error = session.poll(0, 1).await.unwrap_err();
        assert_eq!(error.status(), Some(401), "round {round}");
        assert_eq!(session.poll(0, 1).await, Ok(None), "the token still works");
    }
    assert_eq!(h.fake.count(&refresh_line(&set)), 1, "no refresh within the gap");
    assert_eq!(console_refreshes(&h), 1);
    h.clock.advance(REFRESH_GAP - Duration::from_millis(1));
    h.fake.fail(&poll_line(&set), refused.clone(), 1);
    assert_eq!(session.poll(0, 1).await.unwrap_err().status(), Some(401));
    assert_eq!(h.fake.count(&refresh_line(&set)), 1);
    h.clock.advance(Duration::from_millis(1));
    h.fake.fail(&poll_line(&set), refused, 1);
    assert_eq!(
        session.poll(0, 1).await,
        Ok(None),
        "refreshed once the gap is over"
    );
    assert_eq!(h.fake.count(&refresh_line(&set)), 2);
}

// On a busy host every slot taken rings every listener, so an idle scale set's long polls can all be dropped before
// GitHub answers one: no call ever comes back with the new token, though GitHub took it for an hour of waits. When it
// runs out, it is refreshed as any token is, and the wait goes on.
#[tokio::test]
async fn a_new_token_whose_every_wait_was_dropped_is_refreshed_when_it_runs_out() {
    let h = harness().await;
    let (set, session) = with_session(&h).await;
    h.clock.hold();
    h.fake.set_poll_timeout(Duration::from_secs(30));
    h.fake.expire_session_token(set.id);
    let polling = tokio::spawn({
        let session = session.clone();
        async move { session.poll(0, 1).await }
    });
    until("the wait with the new token", || polls(&h, &set) == 2).await;
    polling.abort();
    assert_eq!(h.fake.count(&refresh_line(&set)), 1);
    h.clock.advance(Duration::from_secs(60 * 60));
    h.fake.set_poll_timeout(Duration::from_millis(100));
    h.fake.expire_session_token(set.id);
    assert_eq!(
        session.poll(0, 1).await,
        Ok(None),
        "refreshed, and the wait went on"
    );
    assert_eq!(h.fake.count(&refresh_line(&set)), 2);
}
