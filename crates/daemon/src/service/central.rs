//! Shared hosts can take already registered Actions runners from the console. Only discovery
//! changes the source of jobs, between polls, so a host never offers its room both ways.
use super::*;
use cf_console_client::{QueueOffer, QueuePoll, QueueRoom, QueueScope};
use cf_scaleset::{JitConfig, RunnerRef};

/// Positive ids are GitHub's. Zero is reserved for Actions runners chasing held jobs.
/// The record keeps this id across a daemon restart.
const CENTRAL: i64 = -1;
const FAIL_AFTER: Duration = Duration::from_secs(120);
const RECOVER_AFTER: Duration = Duration::from_secs(300);
const PROBE_EVERY: Duration = Duration::from_secs(15);

#[derive(Default)]
pub(super) struct Queue {
    requested: bool,
    active: bool,
    fallback: bool,
    failing_since: Option<SystemTime>,
    healthy_since: Option<SystemTime>,
    next: Option<SystemTime>,
    declined: Vec<String>,
}

impl Queue {
    fn wanted(&self) -> bool {
        self.requested && !self.fallback
    }

    fn failure(&mut self, now: SystemTime, wait: Duration) {
        self.healthy_since = None;
        self.next = Some(now + wait.max(Duration::from_secs(5)));
        self.failing_since.get_or_insert(now);
        self.check_timeout(now);
    }

    fn check_timeout(&mut self, now: SystemTime) {
        if self
            .failing_since
            .is_some_and(|began| now.duration_since(began).unwrap_or_default() >= FAIL_AFTER)
        {
            self.fallback = true;
        }
    }

    fn success(&mut self, now: SystemTime, wait: Duration) {
        self.failing_since = None;
        self.declined.clear();
        let wait = if self.fallback {
            let since = *self.healthy_since.get_or_insert(now);
            if now.duration_since(since).unwrap_or_default() >= RECOVER_AFTER {
                self.fallback = false;
                self.healthy_since = None;
            }
            wait.max(PROBE_EVERY)
        } else {
            wait
        };
        self.next = Some(now + wait);
    }
}

impl<H: Host + Send + 'static, V: Vms + 'static> Service<H, V> {
    fn queue(&self) -> std::sync::MutexGuard<'_, Queue> {
        self.shared.central.lock().expect("console queue")
    }

    pub(super) fn request_queue(&self, on: bool) {
        let mut queue = self.queue();
        if queue.requested != on && self.shared.config.policy.trusted.is_none() {
            *queue = Queue {
                requested: on,
                active: queue.active,
                ..Queue::default()
            };
            self.shared.rediscover.notify_one();
        }
    }

    pub(super) fn through_console(&self) -> bool {
        self.queue().active
    }

    pub(super) async fn select_queue(&self) {
        let on = {
            let mut queue = self.queue();
            if queue.wanted() == queue.active {
                return;
            }
            queue.active = queue.wanted();
            queue.active
        };
        tracing::info!(central = on, "changed the source of jobs");
        *self.shared.main.lock().expect("main") = None;
        self.shared.queued.lock().expect("queued").clear();
        if on {
            self.end_sessions().await;
            self.held_jobs(&QueuedNow::default()).await;
        } else {
            self.retire_unused_queue();
        }
    }

    /// Retire through the normal idle-only path. A revoke arriving during boot is seen
    /// again on the next poll. A running job always keeps its machine.
    fn retire_queue(&self, name: &str) {
        if let Some(r) = self.shared.roster.get(name)
            && r.scale_set_id == CENTRAL
            && r.waits()
        {
            Hosts::retire(&*self.shared.machines, &r.repo, CENTRAL, 1, &[r.name]);
        }
    }

    /// On a rollback the queue no longer sends revocations. Sweep again as machines finish booting.
    pub(super) fn retire_unused_queue(&self) {
        if self.through_console() {
            return;
        }
        for r in self.shared.roster.by_set(CENTRAL) {
            self.retire_queue(&r);
        }
    }

    pub(super) async fn poll_console(&self) {
        let Ok(_one) = self.shared.polling.try_lock() else {
            return;
        };
        let shared = &self.shared;
        let now = shared.clock.now();
        let (active, declined) = {
            let mut q = self.queue();
            // A long Retry-After delays the next probe, never the move back to scale sets.
            q.check_timeout(now);
            if q.active != q.wanted() {
                shared.rediscover.notify_one();
                return;
            }
            if !q.requested || q.next.is_some_and(|next| next > now) {
                return;
            }
            (q.active, q.declined.clone())
        };
        let Some(console) = &shared.console else { return };
        let snapshot = shared.machines.snapshot();
        let holding: Vec<_> = snapshot
            .machines
            .iter()
            .filter(|m| m.scale_set_id == CENTRAL)
            .map(|m| m.runner.clone())
            .collect();
        let mut poll = QueuePoll {
            holding,
            declined,
            ..QueuePoll::default()
        };
        if active
            && snapshot.open
            && poll.holding.len() < MAX_RUNNERS
            && let Some(read) = shared.main.lock().expect("main").as_ref()
        {
            self.offer_room(&mut poll, &snapshot, read);
        }
        let has_room = !poll.room.is_empty() || !poll.scope.deploy_sizes.is_empty();
        if !has_room && active && poll.declined.is_empty() && poll.holding.is_empty() {
            return;
        }
        poll.wait_s = if has_room { 20 } else { 0 };
        let answer = console.client.queue_next(&shared.config.machine, &poll).await;
        let now = shared.clock.now();
        let answer = match answer {
            Ok(answer) => answer,
            Err(error) => {
                let wait = error.retry_after().unwrap_or_default();
                tracing::warn!(%error, "the console queue did not answer");
                self.queue().failure(now, wait);
                if self.queue().wanted() != active {
                    shared.rediscover.notify_one();
                }
                return;
            }
        };
        for name in answer.revoke {
            if poll.holding.contains(&name) {
                self.retire_queue(&name);
            }
        }
        let mut wait = Duration::from_secs(answer.poll_after_s);
        if !has_room {
            wait = wait.max(Duration::from_secs(5));
        }
        self.queue().success(now, wait);
        if self.queue().wanted() != active {
            shared.rediscover.notify_one();
        }
        if let Some(offer) = answer.offer {
            if poll.holding.contains(&offer.runner) {
                return;
            }
            let name = offer.runner.clone();
            if !has_room || !self.queue().wanted() || !self.start_offer(offer, &poll).await {
                let mut queue = self.queue();
                queue.declined.push(name);
                queue.next = Some(queue.next.unwrap_or(now).max(now + Duration::from_secs(1)));
            }
        }
    }

    fn offer_room(&self, poll: &mut QueuePoll, snapshot: &Snapshot, read: &Read) {
        let policy = &self.shared.config.policy;
        let mut scope = QueueScope {
            only_labels: policy.only_labels.clone(),
            ..QueueScope::default()
        };
        for (repo, installation) in &read.repos {
            if read.unread.contains(&repo.full_name) || read.kept.contains_key(installation) {
                continue;
            }
            scope.repos.push(repo.full_name.clone());
            if policy.serves_docker(repo) {
                scope.docker_repos.push(repo.full_name.clone());
            }
            if policy.deploy_sets && repo.private {
                scope.deploy_repos.push(repo.full_name.clone());
            }
        }
        if scope.repos.is_empty() || self.job_disks_refused().is_some() {
            return;
        }
        poll.docker = !scope.docker_repos.is_empty()
            && self.docker_refused().is_none()
            && self.shared.machines.capped_room(Capped::Docker) > 0;
        poll.host_labels.clone_from(&policy.host_labels);
        if !scope.deploy_repos.is_empty() {
            scope.deploy_sizes = Size::DEPLOY
                .into_iter()
                .filter(|s| snapshot.room(*s).fits())
                .map(|s| s.machine().label().to_string())
                .collect();
        }
        poll.scope = scope;
        poll.room = snapshot
            .rooms
            .iter()
            .filter_map(|r| {
                let free = r.free?.min(64);
                (free > 0 && r.fits()).then(|| QueueRoom {
                    size: r.size.label().into(),
                    free,
                })
            })
            .collect();
    }

    async fn start_offer(&self, o: QueueOffer, poll: &QueuePoll) -> bool {
        let shared = &self.shared;
        let machines = &*shared.machines;
        let Some(set) = LabelSet::served(&o.labels) else {
            return false;
        };
        let read = shared.main.lock().expect("main").clone();
        let Some((repo, _)) = read.as_ref().and_then(|r| {
            r.repos
                .iter()
                .find(|(r, _)| r.full_name.eq_ignore_ascii_case(&o.repo))
        }) else {
            return false;
        };
        if !poll.scope.repos.contains(&repo.full_name)
            || !shared.config.policy.serves(repo)
            || shared.roster.get(&o.runner).is_some()
            || machines.knows(&o.runner)
            || (set.docker() && !poll.docker)
        {
            return false;
        }
        let Ok(size) = self.size_here(repo, &set, &machines.settings()) else {
            return false;
        };
        let offered = if size.is_deploy() {
            poll.scope.deploy_sizes.contains(&o.size)
        } else {
            poll.room.iter().any(|r| r.size == o.size)
        };
        if !offered || size.machine().label() != o.size {
            return false;
        }
        let first = first::goes_first(&shared.config.policy.first_labels, set.labels());
        let Some(ticket) = self.own_slot(size, Capped::of(&set), first) else {
            return false;
        };
        let cache = CacheTerms::new(
            shared
                .cache_repos
                .lock()
                .expect("cache repos")
                .get(&repo.full_name)
                .cloned(),
        );
        let at = Start {
            machine: &shared.config.machine,
            repo: &repo.full_name,
            scale_set_id: CENTRAL,
            size,
            cache: Some(&cache),
        };
        let jit = JitConfig {
            runner: RunnerRef {
                id: o.runner_id,
                name: o.runner.clone(),
            },
            encoded: o.encoded,
        };
        machines.registering(&o.runner, &repo.full_name, CENTRAL);
        if let Err(error) = crate::scaler::start_registered(
            machines,
            &shared.roster,
            &*shared.clock,
            at,
            ticket,
            o.runner,
            jit,
        )
        .await
        {
            machines.release(ticket);
            tracing::warn!(%error, "could not start the console's Actions runner");
            return false;
        }
        true
    }
}
