//! One poll for one already registered Actions runner. A lost answer must not replay old room.
use cf_secret::Secret;
use serde::{Deserialize, Serialize};

use crate::client::{body_of, read};
use crate::{Client, Error, MAX_RUNNERS, is_repo_name, is_runner_of};

/// Repository access and the narrower capabilities of this machine.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueScope {
    pub repos: Vec<String>,
    pub docker_repos: Vec<String>,
    pub deploy_repos: Vec<String>,
    pub deploy_sizes: Vec<String>,
    pub only_labels: Vec<String>,
}

/// The number that could start now if all were of this size.
#[derive(Debug, Serialize)]
pub struct QueueRoom {
    pub size: String,
    pub free: u32,
}

/// Current capacity and the offers still held or declined since the last answer.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QueuePoll {
    pub room: Vec<QueueRoom>,
    pub docker: bool,
    pub host_labels: Vec<String>,
    pub scope: QueueScope,
    pub holding: Vec<String>,
    pub declined: Vec<String>,
    pub wait_s: u8,
}

/// The console has registered this Actions runner. Its credential goes only to the job machine.
#[derive(Debug)]
pub struct QueueOffer {
    pub runner: String,
    pub runner_id: i64,
    pub repo: String,
    pub labels: Vec<String>,
    pub size: String,
    pub encoded: Secret<String>,
}

/// The reply also names idle Actions runners to retire and a minimum wait.
#[derive(Debug)]
pub struct QueueAnswer {
    pub offer: Option<QueueOffer>,
    pub revoke: Vec<String>,
    pub poll_after_s: u64,
}

impl Client {
    /// Sends one authenticated poll. A foreign name or malformed reply invalidates the entire answer.
    pub async fn queue_next(&self, machine: &str, poll: &QueuePoll) -> Result<QueueAnswer, Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Wire {
            offers: Vec<Offer>,
            revoke: Vec<String>,
            poll_after_s: u64,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Offer {
            runner: String,
            runner_id: i64,
            repo: String,
            labels: Vec<String>,
            size: String,
            encoded_jit_config: String,
        }
        let ours =
            |names: &[String]| names.len() <= MAX_RUNNERS && names.iter().all(|n| is_runner_of(machine, n));
        if !ours(&poll.holding) || !ours(&poll.declined) || poll.wait_s > 25 {
            return Err(Error::Protocol("invalid queue poll".into()));
        }
        let response = self
            .post_with(&self.http().without_retries(), "queue/next", body_of(poll)?)
            .await?;
        let mut wire: Wire = read("the queue's answer", &response)?;
        let invalid = || Error::Protocol("invalid queue answer".into());
        if wire.offers.len() > 1 || !ours(&wire.revoke) || wire.poll_after_s > 3600 {
            return Err(invalid());
        }
        let offer = if let Some(o) = wire.offers.pop() {
            if !is_runner_of(machine, &o.runner)
                || !is_repo_name(&o.repo)
                || o.runner_id <= 0
                || wire.revoke.contains(&o.runner)
                || o.encoded_jit_config.is_empty()
                || o.encoded_jit_config.len() > 64 * 1024
            {
                return Err(invalid());
            }
            Some(QueueOffer {
                runner: o.runner,
                runner_id: o.runner_id,
                repo: o.repo,
                labels: o.labels,
                size: o.size,
                encoded: Secret::new(o.encoded_jit_config),
            })
        } else {
            None
        };
        Ok(QueueAnswer {
            offer,
            revoke: wire.revoke,
            poll_after_s: wire.poll_after_s,
        })
    }
}
