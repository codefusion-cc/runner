//! `<state>/github-cache.json`: the repositories each installation listed (`GET /installation/repositories`) at the
//! last read, so that a Runner started while GitHub's rate limit is used up still knows which repositories it serves.
//! Without it such a Runner knows none and serves nothing until the limit resets.
//!
//! The file holds, per installation, what [`crate::names::ServePolicy::serves`] and the scale set client need of each
//! repository (its name, page, private or not, archived, disabled) and when the list was read; no token, no secret and
//! nothing of a workflow file. It is written as [`cf_secret::replace_private`] writes (0600, a whole file or the old
//! one), after a read of a list, when the list changed or [`KEEP_AGAIN`] after it was last written. It is read back
//! only through [`cf_secret::read_private`] (this user's own, no looser than 0600, at most [`MAX_BYTES`]); anything
//! else in its place is logged and ignored, and the Runner starts as it would with no file.
//!
//! A kept list is used for one thing alone: an installation whose list GitHub refused for its rate limit, with no
//! list of this run to stand on. It goes through the same rules as a list read from GitHub, and its repositories count
//! as unread: only the scale sets GitHub still has under this host's name are served for them (`Service::standing`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use cf_ghapp::Repo;
use serde::{Deserialize, Serialize};

/// The file's name in the state folder.
pub const FILE: &str = "github-cache.json";

/// The version of the file this Runner writes and reads. Another is ignored.
pub const VERSION: u32 = 1;

/// The oldest a kept list is used. GitHub's primary limit resets every hour: a list read before the limit was used
/// up is at most an hour old when it resets, and 90 minutes covers one reset missed by a Runner that started just
/// before it. Older than that, the host serves as it would with no list rather than on what could be stale twice over.
pub const KEPT_FOR: Duration = Duration::from_secs(90 * 60);

/// How long a list read again unchanged goes without being written: the file's time is at most this much older than
/// the last read, which only makes a list count older than it is.
pub const KEEP_AGAIN: Duration = Duration::from_secs(10 * 60);

/// Where GitHub shows a repository's page.
const WEB: &str = "https://github.com";

/// The largest file read back: some thousand repositories take a fraction of it.
pub const MAX_BYTES: u64 = 4 << 20;

/// What the file holds.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CacheFile {
    /// [`VERSION`].
    pub version: u32,
    /// The REST API root the lists were read from: an installation's number is GitHub's, and means another
    /// installation at another GitHub.
    pub api: String,
    /// Each installation's list, by its number.
    pub installations: BTreeMap<i64, KeptList>,
}

/// One installation's list of repositories.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeptList {
    /// When it was read, in seconds since 1970 by this host's clock.
    pub read_at: i64,
    /// The repositories, as GitHub listed them.
    pub repositories: Vec<KeptRepo>,
}

/// One repository of a kept list: what the rules and the scale set client read of it, and nothing else.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct KeptRepo {
    /// `owner/name`.
    pub full_name: String,
    /// Its page, the scale set client's scope.
    pub html_url: String,
    /// Whether GitHub said it was private.
    pub private: bool,
    /// Whether it was archived.
    pub archived: bool,
    /// Whether it was disabled.
    pub disabled: bool,
}

impl KeptRepo {
    fn of(repo: &Repo) -> KeptRepo {
        KeptRepo {
            full_name: repo.full_name.clone(),
            html_url: repo.html_url.clone(),
            private: repo.private,
            archived: repo.archived,
            disabled: repo.disabled,
        }
    }

    /// The repository as a read from GitHub gives it, when it is one: a plain `owner/name` whose page is that name's
    /// on github.com, which the scale set client takes as its scope. A list read from another GitHub is not used.
    fn repo(&self) -> Option<Repo> {
        if !cf_trusted::is_repository(&self.full_name) || self.html_url != format!("{WEB}/{}", self.full_name)
        {
            return None;
        }
        Some(Repo {
            // A saved name can restore a listener, but cannot establish which private cache it may use.
            id: 0,
            default_branch: None,
            full_name: self.full_name.clone(),
            pushed_at: None,
            html_url: self.html_url.clone(),
            private: self.private,
            archived: self.archived,
            disabled: self.disabled,
        })
    }
}

/// The file's bytes.
pub fn to_bytes(file: &CacheFile) -> Vec<u8> {
    serde_json::to_vec(file).unwrap_or_default()
}

/// What `bytes` hold for the lists read from `api`, or why they are not used: not the file's JSON, another
/// [`VERSION`], another GitHub. What the error says is the parser's position, never the file's text.
pub fn parse(bytes: &[u8], api: &str) -> Result<CacheFile, String> {
    let file: CacheFile = serde_json::from_slice(bytes).map_err(|error| {
        format!(
            "not the file's JSON (line {}, column {})",
            error.line(),
            error.column()
        )
    })?;
    if file.version != VERSION {
        return Err(format!("version {}, not {VERSION}", file.version));
    }
    if file.api != api {
        return Err("lists of another GitHub".into());
    }
    Ok(file)
}

/// The list `file` keeps for `installation` and when it was read, when it may be used at `now`: read no later than
/// `now` (a clock that went back makes no list newer than it is) and at most [`KEPT_FOR`] before. Every repository
/// must be one ([`KeptRepo::repo`]), or none is used. `Err(None)`: no list is kept for it; `Err(Some(why))`: one is,
/// and is not used.
pub fn usable(
    file: &CacheFile,
    installation: i64,
    now: SystemTime,
) -> Result<(Vec<Repo>, SystemTime), Option<String>> {
    let list = file.installations.get(&installation).ok_or(None)?;
    // One before 1970 is 1970, far older than any list used.
    let read_at = crate::time_of(list.read_at);
    let at = crate::service::iso(list.read_at);
    match now.duration_since(read_at) {
        Err(_) => return Err(Some(format!("the list kept from {at} is from the future"))),
        Ok(age) if age > KEPT_FOR => {
            return Err(Some(format!(
                "the list kept from {at} is older than {} minutes",
                KEPT_FOR.as_secs() / 60
            )));
        }
        Ok(_) => {}
    }
    let repos: Option<Vec<Repo>> = list.repositories.iter().map(KeptRepo::repo).collect();
    let repos = repos.ok_or_else(|| {
        Some(format!(
            "the list kept from {at} names something that is no repository"
        ))
    })?;
    Ok((repos, read_at))
}

/// The list `file` keeps for `installation` and when it was read, when it is older than [`KEPT_FOR`] at `now`: no
/// longer used to start anything, it still names the repositories whose sets close unless GitHub confirms them.
/// With `future_too`, a list dated after `now` counts as too old as well: once sets were served from it, a clock that
/// moved never makes their bound unknown.
pub fn too_old(
    file: &CacheFile,
    installation: i64,
    now: SystemTime,
    future_too: bool,
) -> Option<(Vec<Repo>, SystemTime)> {
    let read_at = crate::time_of(file.installations.get(&installation)?.read_at);
    let past = now
        .duration_since(read_at)
        .map_or(future_too, |age| age > KEPT_FOR);
    past.then(|| usable(file, installation, read_at).ok()).flatten()
}

/// The kept lists of a Runner: the file as it was read at the start and changed by each read since.
#[derive(Debug)]
pub struct Kept {
    path: Option<PathBuf>,
    file: Mutex<CacheFile>,
}

impl Kept {
    /// The lists kept at `path` for `api`; none to keep any (a test, `check`). A file that cannot be used is logged
    /// and counts as none: it is written again after the next read.
    pub fn open(path: Option<PathBuf>, api: &str) -> Kept {
        let empty = CacheFile {
            version: VERSION,
            api: api.to_string(),
            installations: BTreeMap::new(),
        };
        let file = match path
            .as_deref()
            .map(|path| cf_secret::read_private(path, MAX_BYTES))
        {
            None | Some(Ok(None)) => empty,
            Some(Ok(Some(bytes))) => parse(&bytes, api).unwrap_or_else(|why| {
                tracing::warn!(%why, "the repositories kept from GitHub are not used");
                empty
            }),
            Some(Err(error)) => {
                tracing::warn!(%error, "the repositories kept from GitHub are not used");
                empty
            }
        };
        Kept {
            path,
            file: Mutex::new(file),
        }
    }

    /// [`usable`] on the lists kept now.
    pub fn list(
        &self,
        installation: i64,
        now: SystemTime,
    ) -> Result<(Vec<Repo>, SystemTime), Option<String>> {
        usable(&self.file.lock().expect("kept"), installation, now)
    }

    /// [`too_old`] on the lists kept now.
    pub fn too_old(
        &self,
        installation: i64,
        now: SystemTime,
        future_too: bool,
    ) -> Option<(Vec<Repo>, SystemTime)> {
        too_old(&self.file.lock().expect("kept"), installation, now, future_too)
    }

    /// Keeps the list `repos` that `installation` gave at `now`, and forgets those of installations not in
    /// `installations`. Written when that changed what the file says, or [`KEEP_AGAIN`] after the list was last
    /// written; a write that fails is logged, and the list is kept in memory all the same.
    pub fn keep(&self, installation: i64, repos: &[Repo], now: SystemTime, installations: &BTreeSet<i64>) {
        let read_at = crate::secs(now);
        let repositories: Vec<KeptRepo> = repos.iter().map(KeptRepo::of).collect();
        let mut file = self.file.lock().expect("kept");
        let gone = file.installations.len();
        file.installations
            .retain(|id, _| *id == installation || installations.contains(id));
        let same = file.installations.get(&installation).is_some_and(|kept| {
            kept.repositories == repositories
                && kept.read_at <= read_at
                && read_at.saturating_sub(kept.read_at) < KEEP_AGAIN.as_secs() as i64
        });
        if same && gone == file.installations.len() {
            return;
        }
        if !same {
            file.installations.insert(
                installation,
                KeptList {
                    read_at,
                    repositories,
                },
            );
        }
        let Some(path) = &self.path else {
            return;
        };
        if let Err(error) = cf_secret::replace_private(path, &to_bytes(&file)) {
            tracing::warn!(%error, path = %path.display(), "the repositories read from GitHub could not be kept");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    const API: &str = "https://api.github.com";

    fn at(seconds: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000 + seconds)
    }

    fn repo(name: &str, private: bool) -> Repo {
        Repo {
            id: 0,
            default_branch: None,
            full_name: name.into(),
            pushed_at: None,
            html_url: format!("https://github.com/{name}"),
            private,
            archived: false,
            disabled: false,
        }
    }

    fn written(dir: &std::path::Path) -> Option<Vec<u8>> {
        std::fs::read(dir.join(FILE)).ok()
    }

    #[test]
    fn a_list_is_used_from_its_read_until_ninety_minutes_after_and_not_from_the_future() {
        let dir = tempfile::tempdir().expect("dir");
        let kept = Kept::open(Some(dir.path().join(FILE)), API);
        kept.keep(1, &[repo("org/app", true)], at(0), &BTreeSet::from([1]));
        assert_eq!(kept.list(1, at(0)).map(|(r, t)| (r.len(), t)), Ok((1, at(0))));
        assert!(kept.list(1, at(89 * 60)).is_ok(), "89 minutes");
        assert!(kept.list(1, at(90 * 60)).is_ok(), "90 minutes");
        let old = kept
            .list(1, at(90 * 60 + 1))
            .expect_err("90 minutes and a second");
        assert!(
            old.as_deref()
                .is_some_and(|why| why.contains("older than 90 minutes")),
            "{old:?}"
        );
        let ahead = kept
            .list(1, at(0) - Duration::from_secs(1))
            .expect_err("from the future");
        assert!(
            ahead.as_deref().is_some_and(|why| why.contains("future")),
            "{ahead:?}"
        );
        assert_eq!(kept.list(2, at(0)), Err(None), "another installation");
        assert_eq!(
            kept.too_old(1, at(90 * 60), false),
            None,
            "90 minutes is not too old"
        );
        assert_eq!(
            kept.too_old(1, at(90 * 60 + 1), false).map(|(r, t)| (r.len(), t)),
            Some((1, at(0))),
            "too old, still named"
        );
        assert_eq!(
            kept.too_old(1, at(0) - Duration::from_secs(1), false),
            None,
            "from the future"
        );
        assert_eq!(
            kept.too_old(1, at(0) - Duration::from_secs(1), true)
                .map(|(r, t)| (r.len(), t)),
            Some((1, at(0))),
            "from the future, once sets were served from it"
        );
        assert_eq!(kept.too_old(1, at(60 * 60), true), None, "an hour old, even so");
        assert_eq!(kept.too_old(2, at(100 * 60), true), None, "another installation");

        // Read back by the Runner that starts next, and only by one reading the same GitHub.
        let again = Kept::open(Some(dir.path().join(FILE)), API);
        assert_eq!(
            again.list(1, at(60)).map(|(r, _)| r),
            Ok(vec![repo("org/app", true)])
        );
        let other = Kept::open(Some(dir.path().join(FILE)), "https://ghe.example.com/api/v3");
        assert_eq!(other.list(1, at(60)), Err(None));
    }

    #[test]
    fn an_unchanged_list_is_written_again_only_after_a_while_and_a_changed_one_at_once() {
        let dir = tempfile::tempdir().expect("dir");
        let kept = Kept::open(Some(dir.path().join(FILE)), API);
        let all = BTreeSet::from([1, 2]);
        kept.keep(1, &[repo("org/app", true)], at(0), &all);
        let first = written(dir.path()).expect("written");
        std::fs::remove_file(dir.path().join(FILE)).expect("gone");
        kept.keep(1, &[repo("org/app", true)], at(KEEP_AGAIN.as_secs() - 1), &all);
        assert_eq!(written(dir.path()), None, "nothing changed: no write");
        kept.keep(1, &[repo("org/app", true)], at(KEEP_AGAIN.as_secs()), &all);
        assert!(
            written(dir.path()).is_some_and(|bytes| bytes != first),
            "its time, again"
        );
        std::fs::remove_file(dir.path().join(FILE)).expect("gone");
        kept.keep(1, &[repo("org/app", false)], at(KEEP_AGAIN.as_secs() + 1), &all);
        assert!(written(dir.path()).is_some(), "made public: written at once");
        kept.keep(2, &[repo("org/two", true)], at(KEEP_AGAIN.as_secs() + 2), &all);
        std::fs::remove_file(dir.path().join(FILE)).expect("gone");
        kept.keep(
            1,
            &[repo("org/app", false)],
            at(KEEP_AGAIN.as_secs() + 3),
            &BTreeSet::from([1]),
        );
        let file = parse(
            &written(dir.path()).expect("an installation gone is written"),
            API,
        )
        .expect("file");
        assert_eq!(file.installations.keys().copied().collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn a_file_that_cannot_be_trusted_or_read_is_ignored() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(FILE);
        let good = CacheFile {
            version: VERSION,
            api: API.into(),
            installations: BTreeMap::from([(
                1,
                KeptList {
                    read_at: 1_800_000_000,
                    repositories: vec![KeptRepo::of(&repo("org/app", true))],
                },
            )]),
        };
        let usable_with = |bytes: &[u8], mode: u32| {
            cf_secret::replace_private(&path, bytes).expect("write");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).expect("chmod");
            Kept::open(Some(path.clone()), API).list(1, at(60)).is_ok()
        };
        assert!(usable_with(&to_bytes(&good), 0o600), "the file as written");
        assert!(!usable_with(&to_bytes(&good), 0o644), "others may read it");
        assert!(!usable_with(&to_bytes(&good), 0o620), "others may change it");
        assert!(!usable_with(b"{\"version\":1,", 0o600), "cut short");
        assert!(!usable_with(b"\xff\x00garbage", 0o600), "garbage");
        let mut other = good.clone();
        other.version = 2;
        assert!(!usable_with(&to_bytes(&other), 0o600), "another version");
        let mut big = good.clone();
        big.installations.get_mut(&1).expect("one").repositories =
            vec![KeptRepo::of(&repo("org/app", true)); (MAX_BYTES / 100) as usize];
        assert!(to_bytes(&big).len() as u64 > MAX_BYTES);
        assert!(!usable_with(&to_bytes(&big), 0o600), "over the bound");
        let mut unknown = serde_json::to_value(&good).expect("json");
        unknown["token"] = "ghs_x".into();
        assert!(
            !usable_with(unknown.to_string().as_bytes(), 0o600),
            "a field it never writes"
        );
        for (name, page) in [
            ("org/../x", "https://github.com/org/../x"),
            ("org", "https://github.com/org"),
            ("org/app", "https://evil.example/org/other"),
            ("org/app", "http://github.com/org/app"),
            ("org/app", "https://github.com.evil.example/org/app"),
            ("org/app", "https://github.com/org/app?x"),
            ("org/a b", "https://github.com/org/a b"),
        ] {
            let mut bad = good.clone();
            bad.installations.get_mut(&1).expect("one").repositories[0] = KeptRepo {
                full_name: name.into(),
                html_url: page.into(),
                ..KeptRepo::default()
            };
            assert!(!usable_with(&to_bytes(&bad), 0o600), "{name} at {page}");
        }
    }

    #[test]
    fn a_write_that_fails_or_a_crash_before_the_rename_leaves_the_old_file_readable() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().expect("dir");
        let path = dir.path().join(FILE);
        let kept = Kept::open(Some(path.clone()), API);
        kept.keep(1, &[repo("org/app", true)], at(0), &BTreeSet::from([1]));
        let before = written(dir.path()).expect("written");
        // A crash between the temporary file and the rename leaves one beside the file, which nothing reads.
        std::fs::write(dir.path().join(format!(".{FILE}.1.0.partial")), b"{\"half").expect("left over");
        assert!(Kept::open(Some(path.clone()), API).list(1, at(60)).is_ok());
        // A folder that takes no write: logged, the old file stays, the list is kept in memory.
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o500)).expect("read-only");
        kept.keep(
            1,
            &[repo("org/app", true), repo("org/new", true)],
            at(1),
            &BTreeSet::from([1]),
        );
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).expect("writable");
        assert_eq!(written(dir.path()), Some(before));
        assert_eq!(kept.list(1, at(2)).map(|(r, _)| r.len()), Ok(2));
    }

    fn kept_repo() -> impl Strategy<Value = KeptRepo> {
        (
            "[a-z0-9_.-]{1,12}/[A-Za-z0-9_.-]{1,20}",
            any::<bool>(),
            any::<bool>(),
            any::<bool>(),
        )
            .prop_map(|(name, private, archived, disabled)| KeptRepo {
                html_url: format!("https://github.com/{name}"),
                full_name: name,
                private,
                archived,
                disabled,
            })
    }

    proptest! {
        #[test]
        fn what_is_written_reads_back_the_same(
            lists in prop::collection::btree_map(any::<i64>(), (any::<i64>(), prop::collection::vec(kept_repo(), 0..8)), 0..4)
        ) {
            let file = CacheFile {
                version: VERSION,
                api: API.into(),
                installations: lists
                    .into_iter()
                    .map(|(id, (read_at, repositories))| (id, KeptList { read_at, repositories }))
                    .collect(),
            };
            prop_assert_eq!(parse(&to_bytes(&file), API), Ok(file));
        }

        #[test]
        fn garbage_never_panics(bytes in prop::collection::vec(any::<u8>(), 0..512), installation in any::<i64>(), now in any::<u32>()) {
            if let Ok(file) = parse(&bytes, API) {
                let _ = usable(&file, installation, SystemTime::UNIX_EPOCH + Duration::from_secs(u64::from(now)));
            }
        }

        #[test]
        fn any_moment_in_a_file_is_judged_without_panic(read_at in any::<i64>(), now in any::<u64>()) {
            let file = CacheFile {
                version: VERSION,
                api: API.into(),
                installations: BTreeMap::from([(1, KeptList { read_at, repositories: vec![] })]),
            };
            let now = SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(now >> 1)).unwrap_or(SystemTime::UNIX_EPOCH);
            let _ = usable(&file, 1, now);
        }
    }
}
