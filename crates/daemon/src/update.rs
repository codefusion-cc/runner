//! The Runner's updates of itself, which the console asks for with `update` (the head of the branch) or `update-to`
//! (one commit of it).
//!
//! The service decides when ([`crate::Service`]): it builds while jobs run, holds new jobs until no machine
//! stands, then installs and ends, and the service manager starts the new program. How a build and an install go
//! on this host is a [`SelfUpdate`]'s. What is under way is written down ([`Pending`] in [`UPDATE_FILE`]) before the program is
//! replaced, so the program that starts next knows what it is: the new one counts its starts and goes back to the
//! one before when it does not stay up ([`at_start`]); the one before, started again, tells the console the update
//! failed.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// The file in the state folder with the update under way.
pub const UPDATE_FILE: &str = "update.json";

/// How often a new program may start without staying up before the one before is put back.
pub const MAX_STARTS: u32 = 3;

/// How long a new program must run before its update counts as done. A program that cannot start ends 30 s after it
/// began and is started again (launchd's `ThrottleInterval`, the Runner's own wait under systemd), so one that fails
/// at once uses its starts within two minutes.
pub const STAYS_UP: Duration = Duration::from_secs(60);

/// How the Runner updates itself on this host. Both calls take long and block: they run on a thread of their own.
pub trait SelfUpdate: Send + Sync {
    /// Where updates come from, for the console: the checkout and the branch.
    fn source(&self) -> String;

    /// Fetches the source and builds the head of its branch, or `commit` when one is named: a commit of the branch
    /// ([`is_commit`] says which names are taken), never one older than the running program. Answers the version of
    /// the program built and ready to install, or the running version when that is what it would build, in which
    /// case nothing was built.
    fn build(&self, commit: Option<&str>) -> Result<String, String>;

    /// Puts the program built last in place of the running one, keeping the running one to go back to, with
    /// `pending` written down first. Refused while a machine has a record.
    fn install(&self, pending: &Pending) -> Result<(), String>;

    /// Where the updates come from: a checkout by default.
    fn updates_from(&self) -> UpdateFrom {
        UpdateFrom::Checkout
    }

    /// Ends what a build or a download under way started, as the Runner ends: the console sends its command again
    /// to the Runner that starts next. Nothing by default.
    fn end(&self) {}
}

/// Where a Runner's updates come from, which decides the commands it takes and what the console sees meanwhile.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateFrom {
    /// A checkout it builds: the head of main (`update`) or a commit of it (`update-to`).
    Checkout,
    /// The Runner's releases: only a commit the console names (`update-to`), whose release it checks.
    Releases,
}

impl UpdateFrom {
    /// Whether [`SelfUpdate::build`] takes the head of the branch (`update`).
    pub fn takes_head(self) -> bool {
        self == UpdateFrom::Checkout
    }

    /// What the console shows while [`SelfUpdate::build`] runs.
    pub fn first_step(self) -> &'static str {
        match self {
            UpdateFrom::Checkout => "building",
            UpdateFrom::Releases => "fetching its release",
        }
    }
}

/// What the console hears of a plain `update` on a host whose updates come as releases.
pub const NO_HEAD: &str = "this Runner was installed from a release: it updates to a commit the console names (update-to), never to the \
     head of main";

/// How many characters a commit's name has: at least what git shortens one to, at most all of it.
pub const COMMIT_CHARS: std::ops::RangeInclusive<usize> = 7..=40;

/// Whether `name` names a commit as git writes one: [`COMMIT_CHARS`] lowercase hex characters. A commit the console
/// asks for reaches git only so, never as an option, a branch or anything git would look up.
pub fn is_commit(name: &str) -> bool {
    COMMIT_CHARS.contains(&name.len()) && name.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The commit the console's `update-to` asks for, or why it asks for none: an object whose one key, `commit`, is a
/// commit's name ([`is_commit`]).
pub fn commit_from_args(args: Option<&serde_json::Value>) -> Result<String, String> {
    let Some(serde_json::Value::Object(args)) = args else {
        return Err("the command names no commit".into());
    };
    if let Some(other) = args.keys().find(|key| *key != "commit") {
        return Err(format!("`{}` is no argument of update-to", key_said(other)));
    }
    match args.get("commit") {
        None => Err("the command names no commit".into()),
        Some(serde_json::Value::String(commit)) if is_commit(commit) => Ok(commit.clone()),
        Some(_) => Err("the commit is no commit's name: 7 to 40 lowercase hex characters".into()),
    }
}

/// The Runner's settings file, which it reads when it starts: new settings take effect when it starts again.
pub trait SettingsFile: Send + Sync {
    /// What the file says now, against what the Runner started with. Reads the file; quick, but not async.
    fn look(&self) -> SettingsLook;

    /// Writes `change` into the file, when a Runner could start on what it makes of it, and says whether that
    /// changed the file; else changes nothing and says why. Quick, but not async.
    fn change(&self, change: &SettingsChange) -> Result<bool, String>;
}

/// What the console's `settings` command changes in the settings file. Each field is `None` when the command leaves
/// it as it is, and `Some(None)` when it puts it back to the default. Whether a value is one a Runner starts on is
/// the file's to say ([`SettingsFile::change`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsChange {
    /// The most jobs at once (`maxJobs`).
    pub max_jobs: Option<Option<u32>>,
    /// Minutes without the person before a workstation takes jobs (`idleMinutes`).
    pub idle_minutes: Option<Option<u32>>,
    /// The memory the host keeps for itself, in percent (`minFreeMemoryPercent`).
    pub min_free_memory_percent: Option<Option<u32>>,
    /// The longest a job may run, in minutes (`maxJobHours`, in hours).
    pub deadline_minutes: Option<Option<u64>>,
    /// The host labels the host has (`labels`); `Some(None)` for its system's.
    pub labels: Option<Option<Vec<String>>>,
    /// The host labels it is kept for (`onlyLabels`); `Some(None)` for none.
    pub only_labels: Option<Option<Vec<String>>>,
    /// The `owner/name` repositories it serves (`repos`); `Some(None)` for every private one the App sees.
    pub repos: Option<Option<Vec<String>>>,
}

impl SettingsChange {
    /// The change the console's command asks for, or why it is none: an object of the console's keys, each a
    /// number or `null`. The cf-runners manager's settings that mean nothing here are refused by name.
    pub fn from_args(args: Option<&serde_json::Value>) -> Result<SettingsChange, String> {
        let Some(serde_json::Value::Object(args)) = args else {
            return Err("the command names no settings".into());
        };
        if args.is_empty() {
            return Err("the command changes no setting".into());
        }
        let mut change = SettingsChange::default();
        for (key, value) in args {
            match key.as_str() {
                "maxJobs" => change.max_jobs = Some(whole(value, "jobs at once: a whole number")?),
                "idleMinutes" => change.idle_minutes = Some(whole(value, "idle minutes: a whole number")?),
                "minFreeMemoryPercent" => {
                    change.min_free_memory_percent =
                        Some(whole(value, "the memory kept free: a whole number")?);
                }
                "maxJobHours" => {
                    change.deadline_minutes =
                        Some(scaled(value, 60.0, "the longest job: hours in whole minutes")?.map(u64::from));
                }
                "labels" => change.labels = Some(names(value, "labels: a list of host labels")?),
                "onlyLabels" => {
                    change.only_labels = Some(names(value, "only labels: a list of host labels")?);
                }
                "repos" => change.repos = Some(names(value, "repositories: a list of owner/name")?),
                "jobMemoryGb" => {
                    return Err(
                        "memory per job: each job gets the memory its label names, cf-2g to cf-8g".into(),
                    );
                }
                "jobCpus" => {
                    return Err("CPUs per job: each job gets the CPUs of its machine's size".into());
                }
                "maxLoadPerCpu" => {
                    return Err(
                        "load per CPU: the Runner starts jobs by the memory and CPUs they get, not by load"
                            .into(),
                    );
                }
                other => return Err(format!("`{}` is no setting of the Runner", key_said(other))),
            }
        }
        Ok(change)
    }
}

/// A key of the console's arguments that is not known here, cut to fit in what the Runner says of it.
fn key_said(key: &str) -> String {
    key.chars().take(40).collect()
}

/// The most names one list setting carries; the settings file checks each name.
const NAMES_MAX: usize = 100;

/// A list of names of a setting, or `None` for `null`; else `wrong`. Whether each name is one the Runner takes is the
/// settings file's to say.
fn names(value: &serde_json::Value, wrong: &str) -> Result<Option<Vec<String>>, String> {
    if value.is_null() {
        return Ok(None);
    }
    let list = value
        .as_array()
        .filter(|list| list.len() <= NAMES_MAX)
        .ok_or_else(|| wrong.to_string())?;
    list.iter()
        .map(|name| {
            name.as_str()
                .filter(|name| name.len() <= 200)
                .map(str::to_string)
                .ok_or_else(|| wrong.to_string())
        })
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

/// A whole number of a setting, or `None` for `null`; else `wrong`.
fn whole(value: &serde_json::Value, wrong: &str) -> Result<Option<u32>, String> {
    scaled(value, 1.0, wrong)
}

/// A number of a setting times `scale`, which must come out whole (within what a float of the console's carries),
/// or `None` for `null`; else `wrong`.
fn scaled(value: &serde_json::Value, scale: f64, wrong: &str) -> Result<Option<u32>, String> {
    if value.is_null() {
        return Ok(None);
    }
    value
        .as_f64()
        .map(|number| number * scale)
        .filter(|number| {
            (0.0..=f64::from(u32::MAX)).contains(number) && (number - number.round()).abs() < 1e-6
        })
        .map(|number| Some(number.round() as u32))
        .ok_or_else(|| wrong.to_string())
}

/// What a settings file says now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SettingsLook {
    /// What the Runner started with.
    Same,
    /// Other settings, which a Runner could start on. `id` names this version of the file.
    Changed {
        /// This version of the file.
        id: String,
    },
    /// Other settings no Runner could start on, and why.
    Unusable {
        /// What a Runner starting on them would say.
        why: String,
    },
}

/// An update whose program was put in place and has not yet stayed up.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    /// The console's command, which the result names.
    pub id: String,
    /// The version that ran before.
    pub from: String,
    /// The version put in place.
    pub to: String,
    /// How often `to` started without staying up.
    #[serde(default)]
    pub starts: u32,
    /// Why the update ended without the program before back in place, for the Runner that starts next to say.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<String>,
}

/// A limit as a person says it: whole minutes, or seconds below one.
pub fn spoken(limit: Duration) -> String {
    match limit.as_secs() {
        1 => "1 second".into(),
        60..120 => "1 minute".into(),
        secs @ 120.. => format!("{} minutes", secs / 60),
        secs => format!("{secs} seconds"),
    }
}

/// What a program that starts does about an update under way.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AtStart {
    /// None is under way.
    Nothing,
    /// This is the new program: it runs with this written down first, and says the update is done once it stayed
    /// up for [`STAYS_UP`].
    Trying(Pending),
    /// This is the new program and it did not stay up [`MAX_STARTS`] times: the one before goes back in place and
    /// this one ends.
    GoBack(Pending),
    /// The update is over and did not take: what the console is told of its command.
    Failed {
        /// The command.
        id: String,
        /// What happened.
        message: String,
    },
}

/// What the program of version `running` does at its start, with `pending` as found.
pub fn at_start(pending: Option<Pending>, running: &str) -> AtStart {
    let Some(mut pending) = pending else {
        return AtStart::Nothing;
    };
    if let Some(message) = pending.failed {
        return AtStart::Failed {
            id: pending.id,
            message,
        };
    }
    if pending.to == running {
        pending.starts = pending.starts.saturating_add(1);
        return if pending.starts > MAX_STARTS {
            AtStart::GoBack(pending)
        } else {
            AtStart::Trying(pending)
        };
    }
    let message = if pending.from == running {
        format!(
            "{} did not stay up and was taken back: {running} runs again (logs/{} says why)",
            pending.to,
            <crate::This as crate::Platform>::SERVICE_LOG
        )
    } else {
        format!(
            "the update to {} was overtaken: {running} was installed meanwhile",
            pending.to
        )
    };
    AtStart::Failed {
        id: pending.id,
        message,
    }
}

/// How many starts [`start_new_program`] makes in all of a program that stays "Text file busy", and the first
/// pause.
const BUSY_STARTS: u32 = 6;
const BUSY_PAUSE: Duration = Duration::from_millis(10);

/// Starts `command`, whose program this process may have written a moment before: a new program, downloaded or
/// copied beside the one installed, and tried before it goes in. Linux refuses a program while any process holds it
/// open for writing ("Text file busy"); a process another thread of the service started while the file was open is
/// a copy of this one that holds it until its own `exec`, which is soon. Such a start is made again, after a pause
/// that doubles from 10 ms, at most [`BUSY_STARTS`] times in all (0.31 s of pauses); any other error is answered at
/// once.
pub fn start_new_program(command: &mut std::process::Command) -> std::io::Result<std::process::Child> {
    again_while_busy(|| command.spawn(), std::thread::sleep)
}

/// `start` made again while it is "Text file busy", with `pause` between: [`start_new_program`] with its starts and
/// its pauses seen.
fn again_while_busy<T>(
    mut start: impl FnMut() -> std::io::Result<T>,
    mut pause: impl FnMut(Duration),
) -> std::io::Result<T> {
    let mut wait = BUSY_PAUSE;
    let mut tries = 1;
    loop {
        match start() {
            Err(error) if error.raw_os_error() == Some(libc::ETXTBSY) && tries < BUSY_STARTS => {
                pause(wait);
                wait *= 2;
                tries += 1;
            }
            started => return started,
        }
    }
}

/// [`UPDATE_FILE`] of a state folder, for this user alone.
#[derive(Clone, Debug)]
pub struct UpdateFile(PathBuf);

impl UpdateFile {
    /// The file in `state_dir`.
    pub fn in_state(state_dir: &Path) -> UpdateFile {
        UpdateFile(state_dir.join(UPDATE_FILE))
    }

    /// The update under way, if any. A file that cannot be read as one is an error.
    pub fn read(&self) -> Result<Option<Pending>, String> {
        match std::fs::read(&self.0) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map(Some)
                .map_err(|error| format!("{}: {error}", self.0.display())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(format!("{}: {error}", self.0.display())),
        }
    }

    /// Writes `pending` in one step.
    pub fn write(&self, pending: &Pending) -> Result<(), String> {
        let bytes = serde_json::to_vec(pending).map_err(|error| error.to_string())?;
        cf_secret::replace_private(&self.0, &bytes).map_err(|error| format!("{}: {error}", self.0.display()))
    }

    /// Removes it; one that is not there is no error.
    pub fn remove(&self) -> Result<(), String> {
        match std::fs::remove_file(&self.0) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("{}: {error}", self.0.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// A new program written by this process, as a download or a copy is, and started at once while other threads
    /// start processes (the service starts vm-hosts while an update is fetched): it starts. Without the starts made
    /// again, Linux refuses some of them with "Text file busy". Linux only: macOS never refuses them.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_written_here_a_moment_ago_starts_while_other_threads_start_processes() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir().expect("a folder");
        let _others = cf_test_program::Spawners::start(3);
        for round in 0..200 {
            let path = folder.path().join(format!("program-{round}"));
            std::fs::write(&path, "#!/bin/sh\nexit 7\n").expect("written");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).expect("runnable");
            let started =
                start_new_program(std::process::Command::new(&path).stdin(std::process::Stdio::null()));
            assert!(
                !cf_test_program::text_busy(&started),
                "round {round}: Text file busy"
            );
            let status = started.expect("it starts").wait().expect("it ends");
            assert_eq!(status.code(), Some(7), "round {round}");
        }
    }

    /// The pauses between the starts of a program that stays busy: 10 ms, doubled each time, 0.31 s in all.
    fn busy_pauses() -> Vec<Duration> {
        [10, 20, 40, 80, 160].map(Duration::from_millis).to_vec()
    }

    /// A start that is busy some times is made again after each, and one busy every time gives up after the last.
    #[test]
    fn a_busy_start_is_made_again_with_pauses_that_double_and_at_most_six_times() {
        let busy = || std::io::Error::from_raw_os_error(libc::ETXTBSY);
        for busy_times in 0..=BUSY_STARTS {
            let (mut starts, mut pauses) = (0, Vec::new());
            let started = again_while_busy(
                || {
                    starts += 1;
                    if starts <= busy_times {
                        Err(busy())
                    } else {
                        Ok(starts)
                    }
                },
                |pause| pauses.push(pause),
            );
            if busy_times < BUSY_STARTS {
                assert_eq!(started.ok(), Some(busy_times + 1), "busy {busy_times} times");
            } else {
                assert_eq!(
                    started.expect_err("busy every time").raw_os_error(),
                    Some(libc::ETXTBSY)
                );
            }
            assert_eq!(
                starts,
                (busy_times + 1).min(BUSY_STARTS),
                "busy {busy_times} times"
            );
            assert_eq!(pauses, busy_pauses()[..pauses.len()], "busy {busy_times} times");
            assert_eq!(pauses.len() as u32, starts - 1, "busy {busy_times} times");
        }
    }

    /// A program that cannot start for another reason is answered at once, not tried again.
    #[test]
    fn a_program_that_is_missing_or_not_runnable_is_an_error_at_once() {
        let folder = tempfile::tempdir().expect("a folder");
        let text = folder.path().join("text");
        std::fs::write(&text, "#!/bin/sh\n").expect("written");
        for (path, kind) in [
            (folder.path().join("missing"), std::io::ErrorKind::NotFound),
            (text, std::io::ErrorKind::PermissionDenied),
        ] {
            let (mut starts, mut pauses) = (0, Vec::new());
            let mut command = std::process::Command::new(&path);
            let started = again_while_busy(
                || {
                    starts += 1;
                    command.spawn()
                },
                |pause| pauses.push(pause),
            );
            assert_eq!(
                started.expect_err("not started").kind(),
                kind,
                "{}",
                path.display()
            );
            assert_eq!((starts, pauses), (1, Vec::new()), "{}", path.display());
        }
    }

    /// The race made sure: the program is held open for writing (here by this process itself) until the first pause,
    /// and the same command, its output piped, starts once it is closed. Held open for good, it is refused after the
    /// last start. Linux only: macOS starts a program held open for writing.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_program_held_open_for_writing_starts_once_it_is_closed() {
        use std::os::unix::fs::PermissionsExt as _;
        let folder = tempfile::tempdir().expect("a folder");
        let path = folder.path().join("program");
        let mut held = Some(std::fs::File::create(&path).expect("created"));
        std::io::Write::write_all(
            held.as_mut().expect("held"),
            b"#!/bin/sh\necho said >&2\nexit 7\n",
        )
        .expect("written");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).expect("runnable");
        let mut command = std::process::Command::new(&path);
        command
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        let mut starts = 0;
        let started = again_while_busy(
            || {
                starts += 1;
                command.spawn()
            },
            |pause| {
                // A process another test thread started may hold it a moment longer: the pauses wait that out.
                held = None;
                std::thread::sleep(pause);
            },
        );
        let output = started
            .expect("it starts once closed")
            .wait_with_output()
            .expect("it ends");
        assert!(starts >= 2, "the first start was refused: {starts}");
        assert_eq!(output.status.code(), Some(7));
        assert_eq!(output.stderr, b"said\n");

        let _held = std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .expect("open");
        let (mut starts, mut pauses) = (0, Vec::new());
        let refused = again_while_busy(
            || {
                starts += 1;
                std::process::Command::new(&path).spawn()
            },
            |pause| pauses.push(pause),
        );
        assert!(cf_test_program::text_busy(&refused), "{refused:?}");
        assert_eq!((starts, pauses), (BUSY_STARTS, busy_pauses()));
        assert!(cf_test_program::text_busy(&start_new_program(
            &mut std::process::Command::new(&path)
        )));
    }

    fn pending(from: &str, to: &str, starts: u32) -> Pending {
        Pending {
            id: "cmd".into(),
            from: from.into(),
            to: to.into(),
            starts,
            failed: None,
        }
    }

    #[test]
    fn limits_are_said_as_a_person_says_them() {
        for (secs, said) in [
            (0, "0 seconds"),
            (1, "1 second"),
            (59, "59 seconds"),
            (60, "1 minute"),
            (119, "1 minute"),
            (120, "2 minutes"),
            (50 * 60, "50 minutes"),
        ] {
            assert_eq!(spoken(Duration::from_secs(secs)), said);
        }
    }

    #[test]
    fn a_file_written_is_read_back_and_one_removed_twice_is_no_error() {
        let folder = tempfile::tempdir().expect("folder");
        let file = UpdateFile::in_state(folder.path());
        assert_eq!(file.read(), Ok(None));
        let written = pending("0.1.0+a", "0.1.0+b", 2);
        file.write(&written).expect("written");
        assert_eq!(file.read(), Ok(Some(written)));
        file.remove().expect("removed");
        file.remove().expect("removed again");
        assert_eq!(file.read(), Ok(None));
        std::fs::write(folder.path().join(UPDATE_FILE), "[]").expect("file");
        assert!(file.read().is_err());
        // Written before the field was there.
        std::fs::write(
            folder.path().join(UPDATE_FILE),
            r#"{"id":"c","from":"a","to":"b"}"#,
        )
        .expect("file");
        assert_eq!(
            file.read(),
            Ok(Some(Pending {
                id: "c".into(),
                from: "a".into(),
                to: "b".into(),
                starts: 0,
                failed: None,
            }))
        );
    }

    #[test]
    fn update_to_takes_a_commit_and_nothing_else() {
        use serde_json::json;
        let commit = |args: serde_json::Value| commit_from_args(Some(&args));
        assert_eq!(commit(json!({"commit": "5c0ffee"})), Ok("5c0ffee".into()));
        let full = "5c0ffee0a1b25c0ffee0a1b25c0ffee0a1b2abcd";
        assert_eq!(commit(json!({ "commit": full })), Ok(full.into()));
        let no_commit = Err("the command names no commit".to_string());
        let not_a_name = Err("the commit is no commit's name: 7 to 40 lowercase hex characters".to_string());
        assert_eq!(commit_from_args(None), no_commit);
        for args in [json!(null), json!("5c0ffee"), json!(["5c0ffee"]), json!({})] {
            assert_eq!(commit(args.clone()), no_commit, "{args}");
        }
        for value in [
            json!(null),
            json!(5),
            json!(["5c0ffee"]),
            json!({"sha": "5c0ffee"}),
            json!("5c0ffe"),
            json!(format!("{full}a")),
            json!("5C0FFEE"),
            json!("5c0ffeg"),
            json!("--upload-pack=x"),
            json!("main"),
            json!("5c0ffee~1"),
            json!("5c0ffee^{tree}"),
            json!(" 5c0ffee"),
            json!("5c0ffee\n"),
            json!("５c0ffee"),
            json!(""),
        ] {
            assert_eq!(commit(json!({ "commit": value })), not_a_name, "{value}");
        }
        assert_eq!(
            commit(json!({"commit": "5c0ffee", "branch": "pr"})),
            Err("`branch` is no argument of update-to".into())
        );
        let said = commit(json!({"commit": "5c0ffee", "x".repeat(1000): 1})).expect_err("refused");
        assert_eq!(said, format!("`{}` is no argument of update-to", "x".repeat(40)));
    }

    proptest! {
        /// A commit's name is taken as it is, whatever its length within the bounds.
        #[test]
        fn every_lowercase_hex_name_of_7_to_40_characters_is_taken(name in "[0-9a-f]{7,40}") {
            prop_assert_eq!(commit_from_args(Some(&serde_json::json!({"commit": name.clone()}))), Ok(name));
        }

        /// Text is taken only when it is 7 to 40 of the sixteen lowercase hex characters, and never beside another
        /// key.
        #[test]
        fn any_other_text_or_key_is_refused(name in "\\PC{0,48}|[0-9a-fA-F]{0,48}|[0-9a-f]{0,48}", key in "\\PC{1,12}") {
            let hex = name.chars().all(|c| "0123456789abcdef".contains(c));
            let taken = commit_from_args(Some(&serde_json::json!({"commit": name.clone()})));
            prop_assert_eq!(taken.is_ok(), hex && (7..=40).contains(&name.chars().count()), "{:?}", taken);
            prop_assume!(key != "commit");
            let mut args = serde_json::Map::new();
            args.insert("commit".into(), serde_json::json!("5c0ffee"));
            args.insert(key, serde_json::json!(name));
            prop_assert!(commit_from_args(Some(&serde_json::Value::Object(args))).is_err());
        }
    }

    proptest! {
        /// The new program runs exactly `MAX_STARTS` times, then goes back; whatever else runs ends the update
        /// with the command's id.
        #[test]
        fn the_new_program_starts_at_most_max_starts_times(
            from in "0\\.1\\.0\\+[0-9a-f]{12}",
            to in "0\\.1\\.0\\+[0-9a-f]{12}",
            other in "0\\.1\\.0\\+[0-9a-f]{12}",
            starts in 0u32..10,
        ) {
            prop_assume!(from != to && other != to && other != from);
            let mut tries = 0;
            let mut found = Some(pending(&from, &to, starts));
            let went_back = loop {
                match at_start(found.take(), &to) {
                    AtStart::Trying(next) => {
                        prop_assert_eq!(next.starts, starts.max(tries) + 1);
                        tries = next.starts;
                        found = Some(next);
                    }
                    AtStart::GoBack(last) => break last,
                    other => prop_assert!(false, "{other:?}"),
                }
            };
            prop_assert_eq!(went_back.starts, MAX_STARTS.max(starts) + 1);
            prop_assert!(tries <= MAX_STARTS);
            match at_start(Some(went_back.clone()), &from) {
                AtStart::Failed { id, message } => {
                    prop_assert_eq!(id, "cmd");
                    prop_assert!(message.contains("taken back"), "{message}");
                }
                other => prop_assert!(false, "{other:?}"),
            }
            match at_start(Some(went_back), &other) {
                AtStart::Failed { id, message } => {
                    prop_assert_eq!(id, "cmd");
                    prop_assert!(message.contains("overtaken"), "{message}");
                }
                other => prop_assert!(false, "{other:?}"),
            }
            prop_assert_eq!(at_start(None, &to), AtStart::Nothing);
        }
    }
}
