//! How many REST calls this process made of GitHub, per credential and per group of endpoints, since it started:
//! about ten hosts spend one installation's limit together, and the console needs to see which spends it on what.
//! Each try [`crate::Http`] sends for a REST call is counted where it is answered, so a call tried again counts each
//! time it reached GitHub.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use crate::error::Error;
use crate::http::Response;

/// Whose credential a call carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Credential {
    /// An installation's token, of the installation with this ID.
    Installation(i64),
    /// The App's own signed token (its JWT).
    App,
    /// No token: a public repository's release, a question about a public repository.
    None,
}

impl Credential {
    /// The word the console reads: `installation`, `app` or `none`.
    pub fn as_str(self) -> &'static str {
        match self {
            Credential::Installation(_) => "installation",
            Credential::App => "app",
            Credential::None => "none",
        }
    }

    /// The installation's ID, for [`Credential::Installation`].
    pub fn id(self) -> Option<i64> {
        match self {
            Credential::Installation(id) => Some(id),
            Credential::App | Credential::None => None,
        }
    }
}

/// The group of endpoints a call is in, named by the call site. A new group is a new variant here, its word in
/// [`Group::as_str`], and its place in [`Group::ALL`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
    /// The installation's repository list.
    Repositories,
    /// A repository's workflow files: the folder's listing and each file.
    Workflows,
    /// A repository's and its organization's Actions variables.
    Variables,
    /// A repository's queued and running runs and their jobs.
    Queue,
    /// Actions runner registrations and GitHub's REST view of an Actions runner.
    Runners,
    /// Installation tokens, and which installation covers what they are for.
    Tokens,
    /// A public repository's releases, branches and compares, read for an update.
    Releases,
    /// A question about a repository asked with no token.
    Visibility,
    /// Anything not named above.
    Other,
}

/// How many groups there are.
const GROUPS: usize = Group::ALL.len();

impl Group {
    /// Every group, in the order the report names them.
    pub const ALL: [Group; 9] = [
        Group::Repositories,
        Group::Workflows,
        Group::Variables,
        Group::Queue,
        Group::Runners,
        Group::Tokens,
        Group::Releases,
        Group::Visibility,
        Group::Other,
    ];

    /// The word the console reads.
    pub fn as_str(self) -> &'static str {
        match self {
            Group::Repositories => "repositories",
            Group::Workflows => "workflows",
            Group::Variables => "variables",
            Group::Queue => "queue",
            Group::Runners => "runners",
            Group::Tokens => "tokens",
            Group::Releases => "releases",
            Group::Visibility => "visibility",
            Group::Other => "other",
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// Whose credential a REST call carries and which group it is in: what [`crate::Http`] counts each of its tries under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Call {
    /// Whose credential.
    pub credential: Credential,
    /// Which group.
    pub group: Group,
}

impl Call {
    /// A call of `credential` in `group`.
    pub fn new(credential: Credential, group: Group) -> Call {
        Call { credential, group }
    }
}

/// The totals of one credential and group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counts {
    /// Answers GitHub counts against the limit: any but a 304 and a refusal for the rate limit, errors and 404s
    /// included.
    pub counted: u64,
    /// 304 answers, which GitHub does not count.
    pub not_modified: u64,
    /// Answers refused for the rate limit ([`crate::StatusError::is_rate_limited`]).
    pub refused: u64,
}

/// One line of [`GithubCalls::counts`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CallCount {
    /// Whose credential.
    pub credential: Credential,
    /// Which group.
    pub group: Group,
    /// The totals.
    pub counts: Counts,
}

/// The three totals of one group, counted without a lock.
#[derive(Default)]
struct Row([AtomicU64; 3]);

const COUNTED: usize = 0;
const NOT_MODIFIED: usize = 1;
const REFUSED: usize = 2;

type Rows = [Row; GROUPS];

#[derive(Default)]
struct Totals {
    app: Rows,
    none: Rows,
    /// Each installation's, made the first time one of its calls is answered: a read lock after that.
    installations: RwLock<BTreeMap<i64, Arc<Rows>>>,
}

/// The REST calls counted since `since`. Cheap to clone: clones count together. Totals only ever grow.
#[derive(Clone)]
pub struct GithubCalls {
    since: i64,
    totals: Arc<Totals>,
}

impl std::fmt::Debug for GithubCalls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GithubCalls")
            .field("since", &self.since)
            .finish_non_exhaustive()
    }
}

impl Default for GithubCalls {
    fn default() -> Self {
        GithubCalls::new()
    }
}

impl GithubCalls {
    /// Counts of their own, from now on.
    pub fn new() -> GithubCalls {
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| i64::try_from(since.as_secs()).unwrap_or(i64::MAX));
        GithubCalls {
            since,
            totals: Arc::default(),
        }
    }

    /// The counts of this process, which every [`crate::Http::new`] counts into: from the first time they are asked
    /// for, as the Runner starts.
    pub fn process() -> GithubCalls {
        static PROCESS: OnceLock<GithubCalls> = OnceLock::new();
        PROCESS.get_or_init(GithubCalls::new).clone()
    }

    /// When the counts began, in seconds since 1970 by this host's clock.
    pub fn since(&self) -> i64 {
        self.since
    }

    /// Counts one try of `call` by its answer. A try with no answer at all (no connection, a timeout, a body that
    /// ended early, an address it was not sent to, an answer too long to read) counts in none of the totals.
    pub(crate) fn heard(&self, call: Call, answer: &Result<Response, Error>) {
        let which = match answer {
            Ok(_) => COUNTED,
            Err(Error::Status(s)) if s.status == 304 => NOT_MODIFIED,
            Err(Error::Status(s)) if s.is_rate_limited() => REFUSED,
            Err(Error::Status(_)) => COUNTED,
            Err(_) => return,
        };
        let add = |rows: &Rows| rows[call.group.index()].0[which].fetch_add(1, Ordering::Relaxed);
        match call.credential {
            Credential::App => add(&self.totals.app),
            Credential::None => add(&self.totals.none),
            Credential::Installation(id) => {
                let known = self
                    .totals
                    .installations
                    .read()
                    .expect("installations")
                    .get(&id)
                    .cloned();
                let rows = match known {
                    Some(rows) => rows,
                    None => self
                        .totals
                        .installations
                        .write()
                        .expect("installations")
                        .entry(id)
                        .or_default()
                        .clone(),
                };
                add(&rows)
            }
        };
    }

    /// Every credential and group with a call counted, in a stable order: installations by ID, then the App, then
    /// no token, each by [`Group::ALL`]. One whose totals are all 0 is left out.
    pub fn counts(&self) -> Vec<CallCount> {
        let read = |rows: &Rows, group: Group| {
            let row = &rows[group.index()].0;
            Counts {
                counted: row[COUNTED].load(Ordering::Relaxed),
                not_modified: row[NOT_MODIFIED].load(Ordering::Relaxed),
                refused: row[REFUSED].load(Ordering::Relaxed),
            }
        };
        let installations: Vec<(Credential, Arc<Rows>)> = self
            .totals
            .installations
            .read()
            .expect("installations")
            .iter()
            .map(|(&id, rows)| (Credential::Installation(id), rows.clone()))
            .collect();
        let others = [
            (Credential::App, &self.totals.app),
            (Credential::None, &self.totals.none),
        ];
        installations
            .iter()
            .map(|(credential, rows)| (*credential, &**rows))
            .chain(others)
            .flat_map(|(credential, rows)| {
                Group::ALL.into_iter().map(move |group| CallCount {
                    credential,
                    group,
                    counts: read(rows, group),
                })
            })
            .filter(|line| line.counts != Counts::default())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_group_is_in_all_at_its_own_place_with_a_word_of_its_own() {
        let mut words = std::collections::BTreeSet::new();
        for (place, group) in Group::ALL.into_iter().enumerate() {
            assert_eq!(group.index(), place, "{group:?}");
            let word = group.as_str();
            assert!(word.bytes().all(|b| b.is_ascii_lowercase()), "{word}");
            assert!(words.insert(word), "{word} twice");
        }
    }
}
