//! The Runner's updates of itself, which the console asks for with `update` (the head of the branch) or `update-to`
//! (one commit of it).
//!
//! The service decides when ([`crate::Service`]): it builds while jobs run, holds new jobs until no machine
//! stands, then installs and ends, and the service manager starts the new program. How a build and an install go
//! on this host is a [`SelfUpdate`]'s. What is under way is written down ([`Pending`] in [`UPDATE_FILE`]) before the program is
//! replaced, so the program that starts next knows what it is: the new one counts its starts and goes back to the
//! one before when it does not stay up ([`at_start`]); the one before, started again, tells the console the update
//! failed.

use std::collections::BTreeMap;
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
    /// ([`is_commit`] says which names are taken), never one older than the running program. Answers the program
    /// built and ready to install, or the running version when that is what it would build, in which case nothing
    /// was built.
    fn build(&self, commit: Option<&str>) -> Result<Built, String>;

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

/// A program ready to install, as [`SelfUpdate::build`] answers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    /// The version it says it is.
    pub version: String,
    /// What it shares with the vm-hosts and records of another build, as it said; `None` when it did not say (a
    /// build from before [`Contract`]) or said it so that it could not be read.
    pub contract: Option<Contract>,
}

impl Built {
    /// The running program, which shares everything with itself.
    pub fn running(version: &str) -> Built {
        Built {
            version: version.to_string(),
            contract: Some(Contract::OURS),
        }
    }

    /// Whether the program could take over this build's vm-hosts and records, and this build its: both numbers
    /// said, and each equal to this build's. What is not known is never taken for the same.
    pub fn shares_contract(&self) -> bool {
        self.contract == Some(Contract::OURS)
    }
}

/// What a build shares with the vm-hosts and records of another build, by number: the vm-host's contract
/// ([`cf_vmhost::VMHOST_CONTRACT`]) and the record's rules ([`crate::RULES`]). `codefusion-runner version
/// --contract` says it after the version's line ([`Contract::said`]); a build from before answers that with its
/// usage and a failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Contract {
    /// [`cf_vmhost::VMHOST_CONTRACT`].
    pub vm_host: u32,
    /// [`crate::RULES`].
    pub records: u32,
}

impl Contract {
    /// This build's.
    pub const OURS: Contract = Contract {
        vm_host: cf_vmhost::VMHOST_CONTRACT,
        records: crate::records::RULES,
    };

    /// The option of `version` that adds the contract to what it prints.
    pub const OPTION: &'static str = "--contract";

    const VM_HOST: &'static str = "vm-host contract ";
    const RECORDS: &'static str = "record rules ";

    /// The lines `version --contract` prints after the version's.
    pub fn said(self) -> String {
        format!(
            "{}{}\n{}{}",
            Contract::VM_HOST,
            self.vm_host,
            Contract::RECORDS,
            self.records
        )
    }

    /// The contract in what `version --contract` printed, or `None` unless each number is there exactly once, as
    /// [`Contract::said`] writes it, and no other line is there but empty ones. The first line is the version's and
    /// is not read here. A line not known is refused rather than passed over: a number a later build adds to the
    /// contract then reads as "not the same" here, and nobody has to remember to raise one of these two with it.
    pub fn read(printed: &str) -> Option<Contract> {
        let (mut vm_host, mut records) = (None, None);
        for line in printed.lines().skip(1) {
            let (slot, number) = if let Some(number) = line.strip_prefix(Contract::VM_HOST) {
                (&mut vm_host, number)
            } else if let Some(number) = line.strip_prefix(Contract::RECORDS) {
                (&mut records, number)
            } else if line.is_empty() {
                continue;
            } else {
                return None;
            };
            let parsed = number.parse::<u32>().ok()?;
            if slot.is_some() || number != parsed.to_string() {
                return None;
            }
            *slot = Some(parsed);
        }
        Some(Contract {
            vm_host: vm_host?,
            records: records?,
        })
    }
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

/// The Runner's settings: the host's file, which it reads when it starts, and the console's changes on top of it,
/// kept in a file of their own in the state folder.
pub trait SettingsFile: Send + Sync {
    /// What the files say now, against what the Runner runs with. Reads them; quick, but not async.
    fn look(&self) -> SettingsLook;

    /// Takes `change` into the console's file when a Runner could start on the host's file with the console's changes
    /// on top, and says how it applies; else changes nothing and says why. Quick, but not async.
    fn change(&self, change: &SettingsChange) -> Result<Changed, String>;

    /// The budget refused settings [`SettingsFile::change`] said apply at once: from now on the files say other
    /// settings than the Runner runs with, so it starts again on them.
    fn not_taken_live(&self) {}

    /// Where each setting the console can set comes from, for the report. Nothing by default.
    fn said(&self) -> SettingsSaid {
        SettingsSaid::default()
    }
}

/// How a change the settings took applies.
#[derive(Clone, Debug, PartialEq)]
pub enum Changed {
    /// The Runner runs with these settings already.
    Unchanged,
    /// At once: these are the budget's numbers from now on. Machines that run keep what they were granted.
    Live(Box<cf_budget::Settings>),
    /// When the Runner starts again: a setting that only a start takes up changed.
    AtStart,
}

/// Where the settings the console can set come from, by their names at the console.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsSaid {
    /// `console`, `host` (the host's settings file) or `default`, for each setting.
    pub sources: BTreeMap<String, String>,
    /// What the host's file says of each setting the console sets, `null` for the default.
    pub host_values: BTreeMap<String, serde_json::Value>,
    /// Why the console's settings are not applied, when they are kept aside.
    pub not_applied: Option<String>,
}

/// A setting the console's `settings` command changes: its name there, its key in the settings files, whether a
/// running Runner takes it up at once, and how the command's value is read into the file's.
pub struct Setting {
    /// The name in the console's command and in the report.
    pub console: &'static str,
    /// The key in the host's settings file and in the console's.
    pub file: &'static str,
    /// Taken up at once: a number of the budget. Otherwise the Runner starts again on it.
    pub live: bool,
    /// The file's units in one of the console's: 60 for the longest job, hours at the console and minutes in the file.
    scale: f64,
    read: fn(&serde_json::Value) -> Result<serde_json::Value, String>,
}

/// Minutes in an hour: the longest job is hours at the console and minutes in the files.
const HOUR: f64 = 60.0;

impl Setting {
    /// A value of the settings files as the console says it: the longest job in hours, not the file's minutes.
    pub fn as_console(&self, value: &serde_json::Value) -> serde_json::Value {
        match value.as_f64() {
            Some(number) if self.scale != 1.0 => (number / self.scale).into(),
            _ => value.clone(),
        }
    }
}

/// Every setting the console can set. A new one is a line here and, when it is a new kind of value, a reader.
pub const SETTINGS: &[Setting] = &[
    Setting {
        console: "maxJobs",
        file: "max_jobs",
        live: true,
        scale: 1.0,
        read: |v| whole(v, "jobs at once: a whole number"),
    },
    Setting {
        console: "idleMinutes",
        file: "idle_minutes",
        live: true,
        scale: 1.0,
        read: |v| whole(v, "idle minutes: a whole number"),
    },
    Setting {
        console: "minFreeMemoryPercent",
        file: "min_free_memory_percent",
        live: true,
        scale: 1.0,
        read: |v| whole(v, "the memory kept free: a whole number"),
    },
    Setting {
        console: "maxJobHours",
        file: "deadline_minutes",
        live: false,
        scale: HOUR,
        read: |v| scaled(v, HOUR, "the longest job: hours in whole minutes").map(Into::into),
    },
    Setting {
        console: "labels",
        file: "labels",
        live: false,
        scale: 1.0,
        read: |v| names(v, "labels: a list of host labels"),
    },
    Setting {
        console: "onlyLabels",
        file: "only_labels",
        live: false,
        scale: 1.0,
        read: |v| names(v, "only labels: a list of host labels"),
    },
    Setting {
        console: "repos",
        file: "repos",
        live: false,
        scale: 1.0,
        read: repositories,
    },
    Setting {
        console: "ciMemoryGb",
        file: "ci_memory_gb",
        live: true,
        scale: 1.0,
        read: gb,
    },
    Setting {
        console: "ciCpus",
        file: "ci_cpus",
        live: true,
        scale: 1.0,
        read: |v| whole(v, "CPUs for CI: a whole number"),
    },
    Setting {
        console: "vcpus",
        file: "vcpus",
        live: true,
        scale: 1.0,
        read: vcpus,
    },
    Setting {
        console: "cpuOvercommitPercent",
        file: "cpu_overcommit_percent",
        live: true,
        scale: 1.0,
        read: |v| whole(v, "CPU overcommit: a whole percent"),
    },
];

/// The setting the console calls `name`.
pub fn setting(name: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|setting| setting.console == name)
}

/// What the console's `settings` command changes: by each setting's key in the settings files, its new value, or
/// `None` to put it back to the host's. A setting left out stays as it is. Whether a value is one a Runner starts on
/// is the files' to say ([`SettingsFile::change`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SettingsChange(BTreeMap<&'static str, Option<serde_json::Value>>);

impl SettingsChange {
    /// The change the console's command asks for, or why it is none: an object of the console's names, each a value
    /// or `null`. The cf-runners manager's settings that mean nothing here are refused by name, and so is any other.
    pub fn from_args(args: Option<&serde_json::Value>) -> Result<SettingsChange, String> {
        let Some(serde_json::Value::Object(args)) = args else {
            return Err("the command names no settings".into());
        };
        if args.is_empty() {
            return Err("the command changes no setting".into());
        }
        let mut change = SettingsChange::default();
        for (key, value) in args {
            let Some(setting) = setting(key) else {
                return Err(match key.as_str() {
                    "jobMemoryGb" => {
                        "memory per job: each job gets the memory its label names, cf-2g to cf-8g".into()
                    }
                    "jobCpus" => "CPUs per job: each job gets the CPUs of its machine's size".into(),
                    "maxLoadPerCpu" => {
                        "load per CPU: the Runner starts jobs by the memory and CPUs they get, not by load"
                            .into()
                    }
                    other => format!("`{}` is no setting of the Runner", key_said(other)),
                });
            };
            let value = if value.is_null() {
                None
            } else {
                Some((setting.read)(value)?)
            };
            change.0.insert(setting.file, value);
        }
        Ok(change)
    }

    /// A change of these settings, by their keys in the files; for tests and for callers that know the keys.
    pub fn of(values: impl IntoIterator<Item = (&'static str, Option<serde_json::Value>)>) -> SettingsChange {
        SettingsChange(values.into_iter().collect())
    }

    /// The settings it changes, by their keys in the files, with their new values or `None` for the host's.
    pub fn values(&self) -> impl Iterator<Item = (&'static str, Option<&serde_json::Value>)> {
        self.0.iter().map(|(key, value)| (*key, value.as_ref()))
    }

    /// The new value of the setting with this key in the files: `None` when the change leaves it, `Some(None)` when
    /// it puts it back to the host's.
    pub fn get(&self, file: &str) -> Option<Option<&serde_json::Value>> {
        self.0.get(file).map(Option::as_ref)
    }
}

/// A key of the console's arguments that is not known here, cut to fit in what the Runner says of it.
fn key_said(key: &str) -> String {
    plain(key).chars().take(40).collect()
}

/// Text from the console or the files as the Runner says it back: control characters as spaces, so a log line or a
/// terminal shows it as text.
pub fn plain(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

/// The most names one list setting carries; the settings file checks each name.
const NAMES_MAX: usize = 100;

/// The most sizes `vcpus` names; the settings file checks each label.
const SIZES_MAX: usize = 8;

/// A list of names of a setting; else `wrong`. Whether each name is one the Runner takes is the settings file's to say.
fn names(value: &serde_json::Value, wrong: &str) -> Result<serde_json::Value, String> {
    let list = value
        .as_array()
        .filter(|list| list.len() <= NAMES_MAX)
        .ok_or_else(|| wrong.to_string())?;
    if list
        .iter()
        .all(|name| name.as_str().is_some_and(|name| name.len() <= 200))
    {
        Ok(value.clone())
    } else {
        Err(wrong.into())
    }
}

/// The repositories a host serves: a list of names, never an empty one, which in the settings file serves every
/// private repository the App can see. The console says "the host's own" with `null`; an empty list sent to mean
/// "none" would open the host to all of them.
fn repositories(value: &serde_json::Value) -> Result<serde_json::Value, String> {
    if value.as_array().is_some_and(Vec::is_empty) {
        return Err(
            "repositories: an empty list would serve every private repository; send null for the host's own"
                .into(),
        );
    }
    names(value, "repositories: a list of owner/name")
}

/// A whole number of a setting; else `wrong`.
fn whole(value: &serde_json::Value, wrong: &str) -> Result<serde_json::Value, String> {
    scaled(value, 1.0, wrong).map(Into::into)
}

/// A number of a setting times `scale`, which must come out whole (within what a float of the console's carries);
/// else `wrong`.
fn scaled(value: &serde_json::Value, scale: f64, wrong: &str) -> Result<u32, String> {
    value
        .as_f64()
        .map(|number| number * scale)
        .filter(|number| {
            (0.0..=f64::from(u32::MAX)).contains(number) && (number - number.round()).abs() < 1e-6
        })
        .map(|number| number.round() as u32)
        .ok_or_else(|| wrong.to_string())
}

/// Memory in GB, as the file takes it: a number, which the file bounds.
fn gb(value: &serde_json::Value) -> Result<serde_json::Value, String> {
    value
        .as_f64()
        .filter(|gb| gb.is_finite() && *gb >= 0.0)
        .map(|_| value.clone())
        .ok_or_else(|| "memory for CI: a number of GB".to_string())
}

/// The vCPUs of sizes by their labels: an object of whole numbers. Whether each label is a size is the file's to say.
fn vcpus(value: &serde_json::Value) -> Result<serde_json::Value, String> {
    let wrong = "vCPUs per size: an object of size labels and whole numbers";
    let sizes = value
        .as_object()
        .filter(|sizes| sizes.len() <= SIZES_MAX)
        .ok_or_else(|| wrong.to_string())?;
    sizes
        .iter()
        .map(|(label, vcpus)| {
            if label.len() > 40 {
                return Err(wrong.to_string());
            }
            Ok((label.clone(), whole(vcpus, wrong)?))
        })
        .collect::<Result<serde_json::Map<_, _>, _>>()
        .map(serde_json::Value::Object)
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

    /// The report says the host's longest job in the console's hours; every other value as the file has it.
    #[test]
    fn a_files_value_is_said_in_the_consoles_unit() {
        let hours = setting("maxJobHours").expect("a setting");
        assert_eq!(hours.as_console(&serde_json::json!(90)), serde_json::json!(1.5));
        assert_eq!(hours.as_console(&serde_json::json!(360)), serde_json::json!(6.0));
        let jobs = setting("maxJobs").expect("a setting");
        assert_eq!(jobs.as_console(&serde_json::json!(90)), serde_json::json!(90));
        let vcpus = setting("vcpus").expect("a setting");
        assert_eq!(
            vcpus.as_console(&serde_json::json!({"cf-4g": 3})),
            serde_json::json!({"cf-4g": 3})
        );
    }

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

    /// What `version --contract` prints is read back as this build's contract, and a build that shares it is the
    /// only one taken for compatible.
    #[test]
    fn the_contract_said_is_read_back_and_only_the_same_numbers_share_it() {
        let printed = format!(
            "codefusion-runner 0.1.0+0123456789ab\n{}\n",
            Contract::OURS.said()
        );
        assert_eq!(Contract::read(&printed), Some(Contract::OURS));
        let built = |contract| Built {
            version: "0.1.0+0123456789ab".into(),
            contract,
        };
        assert!(built(Contract::read(&printed)).shares_contract());
        assert!(Built::running("0.1.0+0123456789ab").shares_contract());
        let other_vm_host = Contract {
            vm_host: Contract::OURS.vm_host + 1,
            ..Contract::OURS
        };
        let other_records = Contract {
            records: Contract::OURS.records + 1,
            ..Contract::OURS
        };
        for contract in [None, Some(other_vm_host), Some(other_records)] {
            assert!(!built(contract).shares_contract(), "{contract:?}");
        }
    }

    /// What a build before the contract prints, and texts that are close to the contract but not it, are read as
    /// no contract.
    #[test]
    fn an_older_build_or_a_contract_said_otherwise_is_no_contract() {
        let ours = Contract::OURS;
        let (v, r) = (ours.vm_host, ours.records);
        for printed in [
            "codefusion-runner 0.1.0+0123456789ab".to_string(),
            String::new(),
            format!("codefusion-runner 0.1.0+0123456789ab\nvm-host contract {v}"),
            format!("codefusion-runner 0.1.0+0123456789ab\nrecord rules {r}"),
            format!("vm-host contract {v}\nrecord rules {r}"),
            format!("x\nvm-host contract {v}\nrecord rules {r}\nvm-host contract {v}"),
            format!("x\nvm-host contract +{v}\nrecord rules {r}"),
            format!("x\nvm-host contract 0{v}\nrecord rules {r}"),
            format!("x\nvm-host contract {v}\nrecord rules 0{r}"),
            format!("x\nvm-host contract {v}\r\r\nrecord rules {r}"),
            format!("x\nvm-host contract {v} \nrecord rules {r}"),
            format!("x\nvm-host contract\nrecord rules {r}"),
            format!("x\nvm-host contract 4294967296\nrecord rules {r}"),
            format!("x\nvm-host  contract {v}\nrecord rules {r}"),
            // A line this build does not know, as a third number a later build adds, is not the same contract.
            format!("x\nvm-host contract {v}\nrecord rules {r}\nguest contract 1"),
            format!("x\nvm-host contract {v}\nnotice: something\nrecord rules {r}"),
        ] {
            assert_eq!(Contract::read(&printed), None, "{printed:?}");
        }
        // The usage an older build answers `version --contract` with reaches no parse: it fails.
    }

    proptest! {
        /// Whatever a program prints, reading it never panics, and it shares the contract only when both numbers
        /// are there once each and equal to this build's.
        #[test]
        fn any_output_is_read_without_a_panic_and_shares_only_on_both_numbers(
            bytes in proptest::collection::vec(any::<u8>(), 0..400),
            vm_host in proptest::option::of(0u32..4),
            records in proptest::option::of(0u32..4),
            junk in "\\PC{0,30}",
        ) {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            let read = Contract::read(&text);
            if let Some(contract) = read {
                let vm_host_said = format!("vm-host contract {}", contract.vm_host);
                let records_said = format!("record rules {}", contract.records);
                prop_assert!(text.contains(&vm_host_said), "{}", text);
                prop_assert!(text.contains(&records_said), "{}", text);
            }
            let mut printed = format!("codefusion-runner 0.1.0+0123456789ab\n{junk}\n");
            if let Some(n) = vm_host {
                printed.push_str(&format!("vm-host contract {n}\n"));
            }
            if let Some(n) = records {
                printed.push_str(&format!("record rules {n}\n"));
            }
            let built = Built { version: String::new(), contract: Contract::read(&printed) };
            let junk_says = junk.starts_with("vm-host contract ") || junk.starts_with("record rules ");
            if !junk.is_empty() && !junk_says {
                // A line it does not know: never the same contract.
                prop_assert_eq!(built.contract, None);
            } else if junk.is_empty() {
                prop_assert_eq!(
                    built.shares_contract(),
                    vm_host == Some(Contract::OURS.vm_host) && records == Some(Contract::OURS.records)
                );
            } else if built.shares_contract() {
                prop_assert_eq!(built.contract, Some(Contract::OURS));
            }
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
