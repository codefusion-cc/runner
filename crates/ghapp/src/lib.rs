//! The GitHub App client: the repositories it may serve, their workflow files and variables, their queues, and
//! Actions runners for one job.
//!
//! Its tokens come from a [`TokenSource`]: the CodeFusion Console, which holds the Runners App's key
//! (`cf_console_client::ConsoleTokens`). A host that still holds the key signs for its own ([`KeyTokens`]) until the
//! console's scale set calls answered it, and then deletes the key. The key is read by [`AppCredentials::load`],
//! lives in an [`AppKey`] whose `Debug` shows nothing, and appears in no error. Nothing here panics on what GitHub or
//! the network does: every call returns a [`Result`].

mod calls;
mod client;
mod clock;
mod credentials;
mod error;
mod http;
mod jwt;
mod key;
mod release;
mod rest;
mod source;

pub use calls::{CallCount, Counts, Credential, GithubCalls, Group};
pub use client::{
    API, DEFAULT_RUNNER_GROUP, GitHubApp, Installation, JOBS_PAGE, MAX_RUN_SETS, PlainJit, RUNS_LISTED, Repo,
    WAITING_RUNS, Waiting, WaitingJob, WorkflowRun,
};
pub use clock::{Clock, SystemClock};
pub use credentials::{AppCredentials, AppKey, KeyError};
pub use error::{Error, RateBudget, StatusError};
pub use http::{
    Http, MAX_BODY_BYTES, Response, RetryPolicy, is_safe_address, is_safe_address_text, rate_budget,
    same_origin,
};
pub use key::KeyTokens;
pub use release::{
    Asset, Author, Compared, Downloaded, Release, Releases, Sink, is_whole_commit, sleep_unless,
};
pub use source::{Monotonic, Pending, SystemMonotonic, TokenSource};
