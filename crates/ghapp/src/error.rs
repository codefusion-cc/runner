use std::fmt;
use std::time::Duration;

/// A response GitHub answered with a status the call did not expect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusError {
    /// `GET`, `POST` and so on.
    pub method: String,
    /// The request path (never the query: it may carry a cursor, never a secret, but is of no use here).
    pub path: String,
    /// The HTTP status.
    pub status: u16,
    /// The start of the body, at most 512 bytes, to say why.
    pub body: String,
    /// What the `Retry-After` header asked for, if it did.
    pub retry_after: Option<Duration>,
    /// GitHub's clock when it answered, from the `Date` header, in seconds since the epoch.
    pub server_time: Option<i64>,
    /// What the answer said of the rate limit the call counts against, when it said it. Boxed: every call's error
    /// carries this type, and it stays small.
    pub rate: Option<Box<RateBudget>>,
}

/// What GitHub said of a rate limit in one answer (`x-ratelimit-remaining`, `x-ratelimit-limit`, `x-ratelimit-reset`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateBudget {
    /// The calls left until the reset.
    pub remaining: u64,
    /// The calls the limit allows until the reset; none when the answer did not say.
    pub limit: Option<u64>,
    /// When the limit resets, in seconds since 1970 by GitHub's clock.
    pub reset: i64,
}

impl StatusError {
    /// Whether GitHub refused for its rate limits, not for a permission: a 429, or a 403 that asks for a wait or
    /// says so. A primary limit's 403 asks for none.
    pub fn is_rate_limited(&self) -> bool {
        self.status == 429
            || (self.status == 403 && (self.retry_after.is_some() || self.body.contains("rate limit")))
    }

    /// Whether the refusal carries GitHub's documented rate-limit signature, and nothing that says otherwise: a 403
    /// or a 429 whose message names a rate limit ("API rate limit exceeded", "You have exceeded a secondary rate
    /// limit"), with no call left (`x-ratelimit-remaining: 0`) or a wait asked for (`Retry-After`), and no word of a
    /// refused access ("Resource not accessible", suspended, not installed). Stricter than
    /// [`StatusError::is_rate_limited`], which takes a 403 on the call that used the last unit for a limit whatever
    /// its message: for decisions where a refusal of access read as a limit would serve what GitHub refused.
    pub fn is_rate_limit_signature(&self) -> bool {
        let body = self.body.to_ascii_lowercase();
        let refused = ["not accessible", "suspended", "not installed"]
            .iter()
            .any(|words| body.contains(words));
        let used_up =
            self.rate.as_ref().is_some_and(|rate| rate.remaining == 0) || self.retry_after.is_some();
        matches!(self.status, 403 | 429) && body.contains("rate limit") && used_up && !refused
    }

    /// Whether GitHub refused for a permission the App lacks or something it does not show: a 403 or a 404 that is
    /// no rate limit.
    pub fn is_refused_access(&self) -> bool {
        matches!(self.status, 403 | 404) && !self.is_rate_limited()
    }
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}: {} {}", self.method, self.path, self.status, self.body)
    }
}

/// What a call to GitHub can meet.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// GitHub answered with an unexpected status.
    #[error("{0}")]
    Status(StatusError),
    /// The request did not complete: no connection, a timeout, a body that ended early.
    #[error("network: {0}")]
    Transport(String),
    /// GitHub answered with a body that is not what the call needs.
    #[error("{what}: {why}")]
    Decode {
        /// The call.
        what: String,
        /// What was wrong.
        why: String,
    },
    /// The App's key could not be used to sign.
    #[error("GitHub App key: {0}")]
    Key(String),
    /// The call was given up for safety: an address a token may not go to (not HTTPS, or a host the service has no
    /// business naming), or an answer too long to read.
    #[error("refused: {0}")]
    Refused(String),
    /// This host could not keep what it read: a file that could not be written, a disk with no room.
    #[error("{0}")]
    Local(String),
}

impl Error {
    /// A body that is not the JSON a call needs: [`Error::Decode`] that says what kind of fault and where, and none
    /// of the body's text. serde's own message quotes the value it met, and an answer may hold a token.
    pub fn not_the_json(what: &str, error: &serde_json::Error) -> Error {
        use serde_json::error::Category;
        let kind = match error.classify() {
            Category::Io => "could not be read",
            Category::Syntax => "is not JSON",
            Category::Data => "is not what the call needs",
            Category::Eof => "ends early",
        };
        Error::Decode {
            what: what.into(),
            why: format!(
                "the answer {kind} (line {}, column {})",
                error.line(),
                error.column()
            ),
        }
    }

    /// The HTTP status, when GitHub answered with one.
    pub fn status(&self) -> Option<u16> {
        match self {
            Error::Status(s) => Some(s.status),
            _ => None,
        }
    }

    /// What `Retry-After` asked for, when it did.
    pub fn retry_after(&self) -> Option<Duration> {
        match self {
            Error::Status(s) => s.retry_after,
            _ => None,
        }
    }

    /// GitHub's clock when it answered (its `Date`), in seconds since 1970, when it answered with a status that had one.
    pub fn server_time(&self) -> Option<i64> {
        match self {
            Error::Status(s) => s.server_time,
            _ => None,
        }
    }

    /// Whether GitHub refused the call for its rate limits ([`StatusError::is_rate_limited`]).
    pub fn is_rate_limited(&self) -> bool {
        matches!(self, Error::Status(s) if s.is_rate_limited())
    }

    /// Whether GitHub's refusal carries its rate-limit signature ([`StatusError::is_rate_limit_signature`]).
    pub fn is_rate_limit_signature(&self) -> bool {
        matches!(self, Error::Status(s) if s.is_rate_limit_signature())
    }

    /// Whether trying the same call again later can work: network trouble, rate limits and server errors do; a
    /// refusal (401, 403, 404, 409) and a malformed body do not by themselves.
    pub fn is_transient(&self) -> bool {
        match self {
            Error::Transport(_) => true,
            Error::Status(s) => {
                s.status == 429 || s.status >= 500 || (s.status == 403 && s.retry_after.is_some())
            }
            Error::Decode { .. } | Error::Key(_) | Error::Refused(_) | Error::Local(_) => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refusal(status: u16, body: &str, remaining: Option<u64>, retry_after: Option<u64>) -> StatusError {
        StatusError {
            method: "GET".into(),
            path: "/installation/repositories".into(),
            status,
            body: body.into(),
            retry_after: retry_after.map(Duration::from_secs),
            server_time: None,
            rate: remaining.map(|remaining| {
                Box::new(RateBudget {
                    remaining,
                    limit: Some(5000),
                    reset: 1_800_000_000,
                })
            }),
        }
    }

    #[test]
    fn only_githubs_rate_limit_signature_is_one_and_never_a_refused_access() {
        let primary = r#"{"message":"API rate limit exceeded for installation ID 1."}"#;
        let secondary = r#"{"message":"You have exceeded a secondary rate limit. Please wait."}"#;
        let access = r#"{"message":"Resource not accessible by integration"}"#;
        for (case, error, signature) in [
            ("primary 403", refusal(403, primary, Some(0), Some(61)), true),
            ("primary 429", refusal(429, primary, Some(0), None), true),
            ("secondary", refusal(403, secondary, None, Some(60)), true),
            (
                "access on the last unit",
                refusal(403, access, Some(0), Some(61)),
                false,
            ),
            ("access", refusal(403, access, Some(12), None), false),
            (
                "suspended",
                refusal(
                    403,
                    "This installation has been suspended; rate limit",
                    Some(0),
                    None,
                ),
                false,
            ),
            ("message alone", refusal(403, primary, Some(3), None), false),
            (
                "used up, no message",
                refusal(403, "Forbidden", Some(0), Some(61)),
                false,
            ),
            ("404", refusal(404, primary, Some(0), Some(61)), false),
            ("500", refusal(500, primary, Some(0), Some(61)), false),
        ] {
            assert_eq!(error.is_rate_limit_signature(), signature, "{case}");
        }
        // The looser rule takes the access refusal on the last unit for a limit, as #119's callers read it.
        assert!(refusal(403, access, Some(0), Some(61)).is_rate_limited());
    }
}
