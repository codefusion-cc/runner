//! GitHub's rate limits as a look at the repositories meets them. A read GitHub refuses for its rate limit holds back
//! every other call of the same installation until the limit resets, plus a spread at random, and the next look comes
//! then rather than only at the next discovery: hosts that share an installation would otherwise spend the limit
//! again together, or wait a whole discovery interval after it reset. Pure: the service reads its clock and its
//! randomness and passes them in.

use std::collections::BTreeMap;
use std::time::{Duration, SystemTime};

/// The soonest a held-back installation is asked again: a reset GitHub names as now or past, or a second away, still
/// waits this long, so a host GitHub keeps refusing does not ask in a loop.
pub const RETRY_FLOOR: Duration = Duration::from_secs(10);

/// The latest. GitHub counts its primary limit by the hour, so a reset further away than that is not believed (a
/// clock gone wrong); the next look asks again. Well under the day a repository that cannot be read keeps its queued
/// label sets ([`crate::queued`]), so nothing is forgotten for a limit.
pub const RETRY_CEILING: Duration = Duration::from_secs(60 * 60);

/// How far past the reset a host's next call is spread at random: hosts with one installation and one reset ask
/// over half a minute, not in one second, and the limit they meet is a whole hour's.
pub const RETRY_SPREAD: Duration = Duration::from_secs(30);

/// When a host GitHub refused for its rate limit at `now` asks again: after `asked`, the wait GitHub named
/// (`Retry-After`, or until `x-ratelimit-reset`), or `every` when it named none, held between [`RETRY_FLOOR`] and
/// [`RETRY_CEILING`], plus `unit` (from 0 to 1, random) of [`RETRY_SPREAD`].
pub fn retry_at(now: SystemTime, asked: Option<Duration>, every: Duration, unit: f64) -> SystemTime {
    let wait = asked.unwrap_or(every).clamp(RETRY_FLOOR, RETRY_CEILING);
    let unit = if unit.is_finite() {
        unit.clamp(0.0, 1.0)
    } else {
        0.0
    };
    now + wait + RETRY_SPREAD.mul_f64(unit)
}

/// Calls held back until a rate limit resets: those of one installation (`Some(id)`), or the listing of the App's
/// installations (`None`).
#[derive(Debug, Default)]
pub(crate) struct Limits(BTreeMap<Option<i64>, Limit>);

/// One rate limit met.
#[derive(Debug, Clone)]
pub(crate) struct Limit {
    /// When calls are made again.
    pub(crate) until: SystemTime,
    /// GitHub's refusal, which every call held back says.
    pub(crate) error: cf_ghapp::Error,
    /// When it came, by this host's clock: with the refusal's `Date`, how far GitHub's clock is from this host's.
    pub(crate) at: SystemTime,
}

impl Limits {
    /// Forgets the limits that reset by `now`.
    pub(crate) fn expire(&mut self, now: SystemTime) {
        self.0.retain(|_, limit| limit.until > now);
    }

    /// The limit that holds the calls of `of` back at `now`, if one does.
    pub(crate) fn holding(&self, of: Option<i64>, now: SystemTime) -> Option<&Limit> {
        self.0.get(&of).filter(|limit| limit.until > now)
    }

    /// Holds the calls of `of` back when `error` is a rate limit, until [`retry_at`], or later when a limit already
    /// holds them so. Says until when, when that is new: not for an error that is no rate limit, nor for one that
    /// would end a limit sooner.
    pub(crate) fn note(
        &mut self,
        of: Option<i64>,
        error: &cf_ghapp::Error,
        now: SystemTime,
        every: Duration,
        unit: f64,
    ) -> Option<SystemTime> {
        if !error.is_rate_limited() {
            return None;
        }
        let until = retry_at(now, error.retry_after(), every, unit);
        if self.holding(of, now).is_some_and(|limit| limit.until >= until) {
            return None;
        }
        let error = error.clone();
        self.0.insert(
            of,
            Limit {
                until,
                error,
                at: now,
            },
        );
        Some(until)
    }

    /// When the soonest limit resets: when the next look comes.
    pub(crate) fn next(&self) -> Option<SystemTime> {
        self.0.values().map(|limit| limit.until).min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cf_ghapp::{Error, StatusError};

    const EVERY: Duration = Duration::from_secs(300);

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    fn refused(status: u16, body: &str, retry_after: Option<u64>) -> Error {
        Error::Status(StatusError {
            method: "GET".into(),
            path: "/repos/org/app/contents/.github/workflows".into(),
            status,
            body: body.into(),
            retry_after: retry_after.map(Duration::from_secs),
            server_time: None,
            rate: None,
        })
    }

    #[test]
    fn the_wait_is_held_between_the_floor_and_the_ceiling_and_spread_after_it() {
        let now = at(0);
        for (asked, unit, after) in [
            (Some(1), 0.0, 10),
            (Some(0), 0.0, 10),
            (Some(59), 0.0, 59),
            (Some(61), 0.0, 61),
            (Some(30 * 60), 0.0, 30 * 60),
            (Some(10 * 60 * 60), 0.0, 60 * 60),
            (None, 0.0, 300),
            (Some(61), 1.0, 91),
            (Some(61), 0.5, 76),
            (Some(61), -3.0, 61),
            (Some(61), 7.0, 91),
            (Some(61), f64::NAN, 61),
        ] {
            assert_eq!(
                retry_at(now, asked.map(Duration::from_secs), EVERY, unit),
                at(after),
                "{asked:?} {unit}"
            );
        }
    }

    #[test]
    fn two_hosts_with_one_reset_ask_again_at_different_moments_within_the_spread() {
        let a = retry_at(at(0), Some(Duration::from_secs(61)), EVERY, 0.2);
        let b = retry_at(at(0), Some(Duration::from_secs(61)), EVERY, 0.7);
        assert_ne!(a, b);
        for t in [a, b] {
            assert!(t >= at(61) && t <= at(61 + 30), "{t:?}");
        }
    }

    #[test]
    fn only_a_rate_limit_holds_calls_back() {
        let mut limits = Limits::default();
        let permission = refused(403, "Resource not accessible by integration", None);
        assert_eq!(limits.note(Some(1), &permission, at(0), EVERY, 0.0), None);
        assert_eq!(
            limits.note(Some(1), &refused(500, "boom", None), at(0), EVERY, 0.0),
            None
        );
        assert_eq!(
            limits.note(Some(1), &refused(404, "Not Found", None), at(0), EVERY, 0.0),
            None
        );
        assert_eq!(limits.next(), None);

        let primary = refused(403, "API rate limit exceeded for installation ID 1.", Some(61));
        assert_eq!(limits.note(Some(1), &primary, at(0), EVERY, 0.0), Some(at(61)));
        assert_eq!(limits.next(), Some(at(61)));
        assert!(limits.holding(Some(1), at(60)).is_some());
        assert!(limits.holding(Some(2), at(60)).is_none(), "another installation");
        assert!(limits.holding(None, at(60)).is_none());
        assert!(limits.holding(Some(1), at(61)).is_none(), "reset");

        // A secondary limit: Retry-After on a 403 whose body does not say so. A 429.
        let secondary = refused(403, "You have exceeded a secondary rate limit", Some(120));
        assert_eq!(limits.note(Some(2), &secondary, at(0), EVERY, 0.0), Some(at(120)));
        assert_eq!(
            limits.note(None, &refused(429, "slow down", Some(5)), at(0), EVERY, 0.0),
            Some(at(10))
        );
        assert_eq!(limits.next(), Some(at(10)), "the floor");

        // A later limit of the same installation moves it later; an earlier one, or the same again, does not move it
        // back and is not new.
        assert_eq!(limits.note(Some(1), &primary, at(30), EVERY, 0.0), Some(at(91)));
        assert_eq!(limits.holding(Some(1), at(0)).map(|l| l.until), Some(at(91)));
        assert_eq!(
            limits.note(Some(1), &refused(429, "x", Some(1)), at(30), EVERY, 0.0),
            None
        );
        assert_eq!(limits.note(Some(1), &primary, at(0), EVERY, 0.0), None);
        assert_eq!(limits.holding(Some(1), at(0)).map(|l| l.until), Some(at(91)));

        limits.expire(at(91));
        assert!(limits.holding(Some(1), at(0)).is_none(), "expired");
        assert!(limits.holding(Some(2), at(0)).is_some());
        assert!(limits.holding(None, at(0)).is_none());
    }
}
