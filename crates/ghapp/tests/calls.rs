//! The REST calls counted per credential and group of endpoints ([`GithubCalls`]), against a fake GitHub at the HTTP
//! edge: where each kind of answer lands, which group each public call counts under, and that totals only grow.

use std::sync::Arc;
use std::time::Duration;

use cf_fake_github::httpd::Reply;
use cf_fake_github::{FakeGithub, Options};
use cf_ghapp::{
    CallCount, Counts, Credential, Error, GitHubApp, GithubCalls, Group, Http, Installation, KeyTokens,
    Pending, PlainJit, Releases, RetryPolicy, TokenSource,
};
use cf_harness::{TestClock, fast, key_app, key_tokens};
use cf_secret::Secret;
use serde_json::json;

/// Tokens for any installation, made as the console makes them: GitHub's fake takes them for every repository.
struct AnyInstallation(FakeGithub);

impl TokenSource for AnyInstallation {
    fn installations(&self) -> Pending<'_, Vec<Installation>> {
        Box::pin(async { Ok(vec![Installation { id: 1 }, Installation { id: 2 }]) })
    }

    fn token<'a>(&'a self, _installation: i64, _repo: Option<&'a str>) -> Pending<'a, Secret<String>> {
        let (token, _) = self.0.mint_read_token();
        Box::pin(async move { Ok(Secret::new(token)) })
    }

    fn refused<'a>(
        &'a self,
        _installation: i64,
        _token: &'a Secret<String>,
    ) -> std::pin::Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
        Box::pin(async {})
    }

    fn repo_installation<'a>(&'a self, _repo: &'a str) -> Pending<'a, i64> {
        Box::pin(async { Ok(1) })
    }

    fn generate_jit_config<'a>(
        &'a self,
        _installation: i64,
        _repo: &'a str,
        _name: &'a str,
        _labels: &'a [String],
    ) -> Pending<'a, PlainJit> {
        Box::pin(async { Err(Error::Refused("not here".into())) })
    }

    fn now_epoch(&self) -> i64 {
        self.0.now_epoch()
    }
}

fn once() -> RetryPolicy {
    RetryPolicy { retries: 0, ..fast() }
}

struct World {
    fake: FakeGithub,
    calls: GithubCalls,
    /// Tokens from [`AnyInstallation`]: no call of the App's own.
    app: GitHubApp,
    /// Tokens signed with the App's key, counted into the same `calls`.
    keyed: GitHubApp,
    tokens: Arc<KeyTokens>,
}

async fn world(retry: RetryPolicy) -> World {
    let fake = FakeGithub::start(Options::default()).await;
    fake.add_repo("org/app", true);
    let calls = GithubCalls::new();
    let http = Http::new(Duration::from_secs(5), retry).counting_into(calls.clone());
    let app = GitHubApp::with_source(Arc::new(AnyInstallation(fake.clone())), &fake.url(), http.clone());
    let tokens = key_tokens(&fake, http.clone(), Arc::new(TestClock::default()));
    let keyed = key_app(&fake, &tokens, http);
    World {
        fake,
        calls,
        app,
        keyed,
        tokens,
    }
}

fn line(credential: Credential, group: Group, counts: [u64; 3]) -> CallCount {
    let [counted, not_modified, refused] = counts;
    CallCount {
        credential,
        group,
        counts: Counts {
            counted,
            not_modified,
            refused,
        },
    }
}

const REPOS: &str = "GET /installation/repositories";

fn rate_limited_403() -> Reply {
    Reply::status_json(
        403,
        &json!({"message": "API rate limit exceeded for installation ID 1."}),
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_kind_of_answer_lands_where_the_shape_says() {
    let w = world(once()).await;
    let one = Credential::Installation(1);
    w.app.repositories(1).await.expect("a 200");
    for reply in [
        rate_limited_403(),
        Reply::status_json(429, &json!({"message": "slow down"})),
        Reply::status_json(404, &json!({"message": "Not Found"})),
        Reply::status_json(500, &json!({"message": "oops"})),
    ] {
        w.fake.fail(REPOS, reply, 1);
        w.app.repositories(1).await.expect_err("an error");
    }
    // A primary limit's 403 that names no wait, and the hour's 403 with a wait, are refusals all the same.
    w.fake.fail(
        REPOS,
        Reply::status_json(403, &json!({"message": "x"})).with_header("retry-after", "1"),
        1,
    );
    w.app.repositories(1).await.expect_err("an error");
    // A 403 for a permission is counted.
    w.fake.fail(
        REPOS,
        Reply::status_json(403, &json!({"message": "Resource not accessible by integration"})),
        1,
    );
    w.app.repositories(1).await.expect_err("an error");
    w.fake.lose_answer(REPOS, 1);
    let lost = w.app.repositories(1).await.expect_err("no answer");
    assert!(matches!(lost, Error::Transport(_)), "{lost:?}");
    assert_eq!(
        w.calls.counts(),
        vec![line(one, Group::Repositories, [4, 0, 3])],
        "200, 404, 500 and a permission's 403 counted; two 403s and a 429 refused; the lost answer nowhere"
    );

    // The workflow folder's listing asked for again with its ETag: a 304.
    w.fake.set_workflow("org/app", "ci.yml", "on: push\n");
    w.app.workflow_files(1, "org/app", 1 << 20).await.expect("read");
    w.app
        .workflow_files(1, "org/app", 1 << 20)
        .await
        .expect("unchanged");
    assert_eq!(
        w.calls.counts(),
        vec![
            line(one, Group::Repositories, [4, 0, 3]),
            line(one, Group::Workflows, [2, 1, 0]),
        ],
        "the listing and the file, then a 304"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_try_of_a_call_tried_again_is_counted() {
    let w = world(fast()).await;
    w.fake.fail(REPOS, Reply::status_json(502, &json!({})), 1);
    w.fake.fail(
        REPOS,
        Reply::status_json(403, &json!({"message": "secondary rate limit"})).with_header("retry-after", "0"),
        1,
    );
    w.app.repositories(1).await.expect("the third try");
    assert_eq!(
        w.calls.counts(),
        vec![line(Credential::Installation(1), Group::Repositories, [2, 0, 1])],
        "the 502 and the 200 counted, the secondary limit refused"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn installations_and_the_apps_own_calls_stay_apart_in_a_stable_order() {
    let w = world(once()).await;
    // Installation 2 first: the order is by ID, not by the first call.
    w.app.repositories(2).await.expect("read");
    w.app.repositories(2).await.expect("read");
    w.app.repositories(1).await.expect("read");
    w.keyed.installations().await.expect("listed");
    let releases = Releases::new(&w.fake.url(), "org/app", once())
        .expect("releases")
        .counting_into(w.calls.clone());
    // The fake has no releases: a 404, counted.
    let _ = releases.page(1).await;
    assert_eq!(
        w.calls.counts(),
        vec![
            line(Credential::Installation(1), Group::Repositories, [1, 0, 0]),
            line(Credential::Installation(2), Group::Repositories, [2, 0, 0]),
            line(Credential::App, Group::Tokens, [1, 0, 0]),
            line(Credential::None, Group::Releases, [1, 0, 0]),
        ]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn totals_only_grow_and_since_stays() {
    let w = world(once()).await;
    let since = w.calls.since();
    assert!(w.calls.counts().is_empty(), "nothing called yet");
    let mut last = Vec::new();
    for round in 0..4 {
        w.app.repositories(1).await.expect("read");
        if round % 2 == 1 {
            w.fake.fail(REPOS, rate_limited_403(), 1);
            let _ = w.app.repositories(1).await;
        }
        let now = w.calls.counts();
        for before in &last {
            let before: &CallCount = before;
            let after = now
                .iter()
                .find(|l| (l.credential, l.group) == (before.credential, before.group))
                .expect("a line never goes");
            assert!(
                after.counts.counted >= before.counts.counted
                    && after.counts.not_modified >= before.counts.not_modified
                    && after.counts.refused >= before.counts.refused,
                "{before:?} then {after:?}"
            );
        }
        assert_eq!(w.calls.since(), since);
        last = now;
    }
    assert_eq!(
        last[0].counts,
        Counts {
            counted: 4,
            not_modified: 0,
            refused: 2
        }
    );
    // The process's own counts are one, begun once.
    assert_eq!(GithubCalls::process().since(), GithubCalls::process().since());
}

/// The lines whose totals a call changed, as (credential, group).
fn changed(before: &[CallCount], after: &[CallCount]) -> Vec<(Credential, Group)> {
    after
        .iter()
        .filter(|a| !before.contains(a))
        .map(|a| (a.credential, a.group))
        .collect()
}

macro_rules! groups_of {
    ($calls:expr, $call:expr) => {{
        let before = $calls.counts();
        let _ = $call.await;
        changed(&before, &$calls.counts())
    }};
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn every_public_call_counts_under_its_group() {
    let w = world(once()).await;
    let one = Credential::Installation(1);
    w.fake.set_workflow("org/app", "ci.yml", "on: push\n");
    w.fake.queue_job("org/app", &["self-hosted"], "build");
    let (app, keyed, tokens, calls) = (&w.app, &w.keyed, &w.tokens, &w.calls);
    // The App's token for installation 1, made once and kept.
    assert_eq!(
        groups_of!(calls, keyed.installation_token(1)),
        vec![(Credential::App, Group::Tokens)]
    );
    assert_eq!(
        groups_of!(calls, keyed.installations()),
        vec![(Credential::App, Group::Tokens)]
    );
    assert_eq!(
        groups_of!(calls, keyed.repo_installation("org/app")),
        vec![(Credential::App, Group::Tokens)]
    );
    assert_eq!(
        groups_of!(calls, app.repositories(1)),
        vec![(one, Group::Repositories)]
    );
    assert_eq!(
        groups_of!(calls, app.workflow_files(1, "org/app", 1 << 20)),
        vec![(one, Group::Workflows)]
    );
    assert_eq!(
        groups_of!(calls, app.variables(1, "org/app")),
        vec![(one, Group::Variables)]
    );
    assert_eq!(
        groups_of!(calls, app.waiting_jobs(1, "org/app")),
        vec![(one, Group::Queue)]
    );
    assert_eq!(
        groups_of!(calls, app.runner_busy(1, "org/app", 7)),
        vec![(one, Group::Runners)]
    );
    assert_eq!(
        groups_of!(calls, tokens.registration_token(1, "org/app")),
        vec![(one, Group::Runners)]
    );
    assert_eq!(
        groups_of!(
            calls,
            keyed.generate_jit_config(1, "org/app", "mac-a-j1", &["self-hosted".to_string()])
        ),
        vec![(one, Group::Runners)]
    );
    let releases = Releases::new(&w.fake.url(), "org/app", once())
        .expect("releases")
        .counting_into(calls.clone());
    for (what, groups) in [
        ("by_tag", groups_of!(calls, releases.by_tag("v1"))),
        ("page", groups_of!(calls, releases.page(1))),
        ("branch_head", groups_of!(calls, releases.branch_head("main"))),
        ("compare", groups_of!(calls, releases.compare("a", "b"))),
    ] {
        assert_eq!(groups, vec![(Credential::None, Group::Releases)], "{what}");
    }
    // Nothing went to `other`, and only these words travel.
    assert!(calls.counts().iter().all(|l| l.group != Group::Other));
}
