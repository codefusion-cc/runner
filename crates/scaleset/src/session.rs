use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cf_console_client::OpenedSession;
use cf_ghapp::Response;
use cf_secret::Secret;
use reqwest::Method;
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::watch;

use crate::client::{API_VERSION, ScaleSetClient, decode, encode};
use crate::error::Error;
use crate::listener::MAX_RETRY_AFTER;
use crate::types::{Message, RawMessage, Statistics};

struct State {
    session_id: String,
    queue_url: String,
    token: Secret<String>,
    /// The Actions service's address, where `acquirejobs` goes with the session's token.
    service_url: String,
    /// Counts the tokens the session has had. A refusal of one that was replaced since asks for no refresh.
    generation: u64,
    /// The refresh on its way, which every user refused with the token of now waits for instead of asking again.
    refreshing: Option<Refreshing>,
    /// Whether the service took the token of now at least once. A token from a refresh that it refuses before it
    /// took it is not refreshed again.
    taken: bool,
    /// The last refresh of the token of now failed with this error; none is asked for again before the instant.
    failed: Option<(Instant, Error)>,
    /// When the refresh that brought the token of now ended; none of the session's tokens before.
    refreshed_at: Option<Instant>,
}

/// How a refresh ended, once it did.
type Outcome = Option<Result<(), Error>>;

#[derive(Clone)]
struct Refreshing(watch::Receiver<Outcome>);

/// How long a failed refresh holds back the next one of the session, the first step of
/// [`crate::Backoff::standard`]; a `Retry-After` that asks for more is obeyed, up to [`MAX_RETRY_AFTER`]. The console client's own retries of a
/// 5xx or a timeout came before the refresh failed.
pub const REFRESH_FAILED_WAIT: Duration = Duration::from_secs(5);

/// The least time between two refreshes of a session's token, which lasts an hour. A token refused sooner after the
/// refresh that brought it is the caller's error, so a service that takes a token and refuses it again at once costs
/// a refresh a minute at most, not one every other call.
pub const REFRESH_GAP: Duration = Duration::from_secs(60);

struct Inner {
    client: ScaleSetClient,
    scale_set_id: i64,
    initial: Statistics,
    state: Mutex<State>,
}

/// A message session of one scale set: the service's queue of what happened to its jobs. Cheap to clone; the
/// listener polls it and the scaler acquires jobs through it.
#[derive(Clone)]
pub struct MessageSession {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for MessageSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MessageSession")
            .field("scale_set_id", &self.inner.scale_set_id)
            .finish_non_exhaustive()
    }
}

#[derive(Deserialize)]
struct Acquired {
    #[serde(default, deserialize_with = "crate::types::null_default")]
    value: Vec<i64>,
}

/// A queue the service no longer has means the session is gone: the caller opens a new one.
fn lost(error: Error) -> Error {
    if error.status() == Some(404) {
        Error::SessionLost("the service has no queue for the session".into())
    } else {
        error
    }
}

impl MessageSession {
    pub(crate) fn new(client: ScaleSetClient, scale_set_id: i64, opened: OpenedSession) -> MessageSession {
        let c = opened.counts;
        MessageSession {
            inner: Arc::new(Inner {
                client,
                scale_set_id,
                initial: Statistics {
                    total_available_jobs: c.total_available_jobs,
                    total_acquired_jobs: c.total_acquired_jobs,
                    total_assigned_jobs: c.total_assigned_jobs,
                    total_running_jobs: c.total_running_jobs,
                    total_registered_runners: c.total_registered_runners,
                    total_busy_runners: c.total_busy_runners,
                    total_idle_runners: c.total_idle_runners,
                },
                state: Mutex::new(State {
                    session_id: opened.session_id,
                    queue_url: opened.queue_url,
                    token: opened.queue_token,
                    service_url: opened.service_url.trim_end_matches('/').to_string(),
                    generation: 0,
                    refreshing: None,
                    taken: true,
                    failed: None,
                    refreshed_at: None,
                }),
            }),
        }
    }

    /// The scale set's counts at the moment the session opened.
    pub fn initial_statistics(&self) -> Statistics {
        self.inner.initial
    }

    /// The scale set the session belongs to.
    pub fn scale_set_id(&self) -> i64 {
        self.inner.scale_set_id
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.inner.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn snapshot(&self) -> (u64, String, String, Secret<String>, Option<Refreshing>) {
        let s = self.state();
        (
            s.generation,
            s.session_id.clone(),
            s.queue_url.clone(),
            s.token.clone(),
            s.refreshing.clone(),
        )
    }

    fn service_url(&self) -> String {
        self.state().service_url.clone()
    }

    /// Replaces the token of `generation`, which the service refused with `refusal`. A token replaced since is not
    /// refreshed again, and a refresh on its way is waited for rather than asked for again. A token from a refresh
    /// that the service never took, or took less than [`REFRESH_GAP`] after it came, is not refreshed again: the
    /// refusal is the caller's error. Within [`REFRESH_FAILED_WAIT`] of a failed refresh, or the `Retry-After` it met,
    /// none is asked for: its error comes back.
    ///
    /// The refresh runs as a task of its own, so its token is kept even when every caller waiting for it gave up
    /// (a nudge that ended the wait, a listener that stops): the console counted the call, and GitHub has replaced
    /// the token.
    async fn renew(&self, generation: u64, refusal: Error) -> Result<(), Error> {
        let waiting = {
            let now = self.inner.client.now();
            let mut s = self.state();
            if s.generation != generation {
                return Ok(());
            }
            let too_soon = s.refreshed_at.is_some_and(|at| now < at + REFRESH_GAP);
            match (&s.refreshing, &s.failed) {
                (Some(refreshing), _) => refreshing.clone(),
                (None, _) if !s.taken || too_soon => return Err(refusal),
                (None, Some((until, error))) if now < *until => return Err(error.clone()),
                (None, _) => {
                    let (tell, waiting) = watch::channel(None);
                    s.refreshing = Some(Refreshing(waiting.clone()));
                    tokio::spawn(self.clone().refresh(tell));
                    Refreshing(waiting)
                }
            }
        };
        self.outcome(waiting).await
    }

    /// Waits for a refresh on its way to end.
    async fn outcome(&self, Refreshing(mut waiting): Refreshing) -> Result<(), Error> {
        let ended = waiting
            .wait_for(Option::is_some)
            .await
            .ok()
            .and_then(|outcome| outcome.clone());
        if let Some(outcome) = ended {
            return outcome;
        }
        // The task ended without a word: its runtime is going away. The next refusal asks again.
        let mut s = self.state();
        if s.refreshing.as_ref().is_some_and(|r| r.0.same_channel(&waiting)) {
            s.refreshing = None;
        }
        Err(Error::Api(cf_ghapp::Error::Transport(
            "the refresh of the session's token ended without an answer".into(),
        )))
    }

    /// Asks for a new token and keeps it, then tells whoever waits.
    async fn refresh(self, tell: watch::Sender<Outcome>) {
        let session_id = self.state().session_id.clone();
        let refreshed = self
            .inner
            .client
            .refresh_session(self.inner.scale_set_id, &session_id)
            .await;
        let outcome = {
            let mut s = self.state();
            s.refreshing = None;
            match refreshed {
                Ok(info) => {
                    s.token = info.queue_token;
                    if let Some(queue) = info.queue_url {
                        s.queue_url = queue;
                    }
                    s.service_url = info.service_url.trim_end_matches('/').to_string();
                    s.generation += 1;
                    s.taken = false;
                    s.failed = None;
                    s.refreshed_at = Some(self.inner.client.now());
                    Ok(())
                }
                Err(error) => {
                    // An hour at most, as every wait obeyed here: a `Retry-After` past any clock must not panic.
                    let wait =
                        (error.retry_after().unwrap_or_default()).clamp(REFRESH_FAILED_WAIT, MAX_RETRY_AFTER);
                    s.failed = Some((self.inner.client.now() + wait, error.clone()));
                    Err(error)
                }
            }
        };
        tell.send_replace(Some(outcome));
    }

    /// Sends the request `url` names for the session as it is now. A token the service refuses is replaced once and
    /// the request made again; a second refusal is the caller's error. A refresh another user of the session began
    /// is waited for first, and counts as this call's one.
    async fn call(
        &self,
        method: Method,
        url: impl Fn(&str, &str) -> String,
        body: Option<&Value>,
        timeout: Option<Duration>,
        capacity: Option<usize>,
    ) -> Result<Response, Error> {
        let mut refreshed = false;
        loop {
            let (generation, session_id, queue_url, token, refreshing) = self.snapshot();
            // Once this call had its refresh, one another user began since is not waited for.
            if let Some(refreshing) = refreshing.filter(|_| !refreshed) {
                refreshed = true;
                self.outcome(refreshing).await?;
                continue;
            }
            let url = url(&session_id, &queue_url);
            let result = self
                .inner
                .client
                .send(method.clone(), &url, &token, body, timeout, capacity)
                .await;
            match result {
                Err(e) if e.status() == Some(401) && !refreshed => {
                    refreshed = true;
                    self.renew(generation, e).await?;
                }
                Ok(response) => {
                    let mut s = self.state();
                    if s.generation == generation {
                        s.taken = true;
                    }
                    return Ok(response);
                }
                other => return other,
            }
        }
    }

    /// Waits for the next message after `after`, for about a minute. `Ok(None)` is a quiet end of the wait. A token the
    /// service refuses is replaced once and the wait goes on; a session the service no longer has is
    /// [`Error::SessionLost`]. `max_capacity` is how many Actions runners the machine would take now (the service
    /// offers no more jobs than that).
    pub async fn poll(&self, after: i64, max_capacity: usize) -> Result<Option<Message>, Error> {
        let url = |session_id: &str, queue_url: &str| {
            let mut url = format!(
                "{queue_url}?sessionId={}&api-version={API_VERSION}",
                encode(session_id)
            );
            if after > 0 {
                url.push_str(&format!("&lastMessageId={after}"));
            }
            url
        };
        let timeout = Some(self.inner.client.poll_timeout());
        let response = self
            .call(Method::GET, url, None, timeout, Some(max_capacity))
            .await
            .map_err(lost)?;
        if response.status.as_u16() == 202 || response.body.is_empty() {
            return Ok(None);
        }
        let raw: RawMessage = decode("message", &response)?;
        Ok(Some(raw.into_message()))
    }

    /// Tells the service the message was handled, so it is not sent again.
    pub async fn acknowledge(&self, message_id: i64) -> Result<(), Error> {
        let url = |session_id: &str, queue_url: &str| {
            format!(
                "{queue_url}/{message_id}?sessionId={}&api-version={API_VERSION}",
                encode(session_id)
            )
        };
        self.call(Method::DELETE, url, None, None, None)
            .await
            .map_err(lost)?;
        Ok(())
    }

    /// Acquires jobs by their request IDs and returns the ones this scale set got; the others went to another
    /// machine first (or are gone).
    pub async fn acquire_jobs(&self, request_ids: &[i64]) -> Result<Vec<i64>, Error> {
        if request_ids.is_empty() {
            return Ok(vec![]);
        }
        let set = self.inner.scale_set_id;
        let body = Value::from(request_ids.to_vec());
        // The address as it is at each try: a refresh after a refused token may name the service anew.
        let url = |_: &str, _: &str| {
            format!(
                "{}/_apis/runtime/runnerscalesets/{set}/acquirejobs?api-version={API_VERSION}",
                self.service_url()
            )
        };
        let response = self.call(Method::POST, url, Some(&body), None, None).await?;
        let acquired: Acquired = decode("acquired jobs", &response)?;
        // Only what was asked for counts, and once: the service has no business handing out other IDs, and a job
        // named twice is still one job.
        let mut got: Vec<i64> = vec![];
        for id in acquired.value {
            if request_ids.contains(&id) && !got.contains(&id) {
                got.push(id);
            }
        }
        Ok(got)
    }

    /// Ends the session on the service, so the next one of this machine opens without waiting for this one to
    /// expire.
    pub async fn close(&self) -> Result<(), Error> {
        let session_id = self.state().session_id.clone();
        self.inner
            .client
            .delete_session(self.inner.scale_set_id, &session_id)
            .await
    }
}
