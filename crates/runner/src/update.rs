//! How the Runner updates itself on a host that built it: from the git checkout it was built from, with the toolchain
//! it was built with (`build.rs` writes both into the program). The console's `update` and `update-to` reach it
//! through [`cf_daemon::Service`], which decides when to build and when to install; this module does the two, and the
//! guard at the start of `daemon` that counts the starts of a new program and puts the one before back.

use std::ffi::OsString;
use std::io::{BufRead as _, BufReader, Read as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cf_daemon::update::{
    AtStart, Built, Contract, Pending, SelfUpdate, UpdateFile, at_start, is_commit, spoken,
};

use crate::commands::VERSION;

/// The branch updates come from.
const BRANCH: &str = "main";
/// How long a build may take before it is ended: the guest and the release build take some ten minutes on a Mac
/// that runs jobs beside it.
const BUILD_LIMIT: Duration = Duration::from_secs(45 * 60);
/// How long one git call may take.
const GIT_LIMIT: Duration = Duration::from_secs(120);
/// How many objects whose names start as a commit `update-to` names are looked at: more is a name too short.
const MAX_NAMESAKES: usize = 16;
/// The name the kept program has beside the installed one.
const PREVIOUS: &str = "prev";
/// The name the program built and checked has beside the installed one until it is installed.
const NEXT: &str = "next";

/// The commit part of a version: `0.1.0+446125c0a1b2` → `446125c0a1b2`.
pub(crate) fn commit_of(version: &str) -> Option<&str> {
    version.split_once('+').map(|(_, commit)| commit)
}

/// The twelve characters of the commit `running` (a version) names, or why an update cannot go from it.
pub(crate) fn running_commit(running: &str) -> Result<&str, String> {
    commit_of(running)
        .filter(|running| running.len() == 12 && running.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or_else(|| format!("{running} names no commit it was built at; update it by hand"))
}

/// The update of a Runner built from a checkout on this host.
pub struct CheckoutUpdate {
    /// The checkout the running program was built from.
    pub checkout: PathBuf,
    /// The toolchain's `cargo` (rustup's, which takes the toolchain `rust-toolchain.toml` names).
    pub cargo: PathBuf,
    /// The build's whole environment: nothing of the daemon's own reaches it.
    pub env: Vec<(String, OsString)>,
    /// Where the build writes what it says.
    pub log: PathBuf,
    /// Where the program built waits, and how it is put in place.
    pub installer: Installer,
    /// The running version.
    pub running: String,
    /// How long a build may take.
    pub build_limit: Duration,
    /// `<origin> main`, for the console.
    source: String,
    /// The process group of the build that runs, which [`CheckoutUpdate::end_build`] ends.
    building: Mutex<Option<libc::pid_t>>,
    /// The checkout the config names as the Runner's own (`build_folder`): only that one is fetched, checked out
    /// and built.
    build_folder: Option<PathBuf>,
}

impl CheckoutUpdate {
    /// The update of the running program, from where `build.rs` says it was built. `None` when that is not a git
    /// checkout on this host, such as for a release built elsewhere.
    pub fn of_this_program(
        state_dir: &Path,
        installed: &Path,
        records: &Path,
        build_folder: Option<&Path>,
        fit: fn(&Path) -> Result<(), String>,
    ) -> Option<CheckoutUpdate> {
        let checkout = PathBuf::from(option_env!("CF_SOURCE").filter(|s| !s.is_empty())?);
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        let or_home = |built: Option<&str>, below: &str| {
            built
                .filter(|path| !path.is_empty())
                .map_or_else(|| home.join(below), PathBuf::from)
        };
        let cargo_home = or_home(option_env!("CF_CARGO_HOME"), ".cargo");
        let rustup_home = or_home(option_env!("CF_RUSTUP_HOME"), ".rustup");
        let mut env = vec![
            ("HOME".to_string(), home.clone().into_os_string()),
            ("PATH".to_string(), build_path(&cargo_home)),
            ("CARGO_HOME".to_string(), cargo_home.clone().into_os_string()),
            ("RUSTUP_HOME".to_string(), rustup_home.into_os_string()),
            // A host that runs jobs builds with fewer cores than it has.
            (
                "CARGO_BUILD_JOBS".to_string(),
                option_env!("CF_BUILD_JOBS")
                    .filter(|jobs| !jobs.is_empty())
                    .unwrap_or("4")
                    .into(),
            ),
        ];
        for name in ["USER", "TMPDIR"] {
            if let Some(value) = std::env::var_os(name) {
                env.push((name.to_string(), value));
            }
        }
        CheckoutUpdate {
            checkout,
            cargo: cargo_home.join("bin").join("cargo"),
            env,
            log: state_dir.join("logs").join("update.log"),
            installer: Installer {
                installed: installed.to_path_buf(),
                records: records.to_path_buf(),
                state_dir: state_dir.to_path_buf(),
                fit,
            },
            running: VERSION.into(),
            build_limit: BUILD_LIMIT,
            source: String::new(),
            building: Mutex::new(None),
            build_folder: build_folder.map(Path::to_path_buf),
        }
        .checked()
    }

    /// The update from `self.checkout`, once it is known to be a git checkout; `None` when it is none.
    fn checked(self) -> Option<CheckoutUpdate> {
        if !self.checkout.join(".git").exists() {
            return None;
        }
        let origin = git(&self.checkout, &["remote", "get-url", "origin"])
            .ok()
            .map(|url| redact_url(&url));
        Some(CheckoutUpdate {
            source: format!(
                "{} {BRANCH}",
                origin.unwrap_or_else(|| self.checkout.display().to_string())
            ),
            ..self
        })
    }

    /// The program a build makes.
    fn built(&self) -> PathBuf {
        self.checkout.join("target/release/codefusion-runner")
    }

    fn git(&self, args: &[&str]) -> Result<String, String> {
        git(&self.checkout, args)
    }

    /// Whether the checkout is the Runner's own, which an update may move: the config names it as the build folder
    /// (`build_folder`), this program was built in it, nothing in it is changed, and it stays at a commit, not on
    /// a branch someone works on. A person's checkout is never fetched, checked out or built in.
    fn own(&self) -> Result<(), String> {
        let folder = self.checkout.display();
        let not = "nothing was fetched or built; update by hand";
        let Some(named) = &self.build_folder else {
            return Err(format!(
                "the config names no build folder (`build_folder`), so {folder} is not the Runner's own; {not}"
            ));
        };
        let real = |path: &Path| std::fs::canonicalize(path).ok();
        let named_real = real(named);
        #[cfg(target_os = "macos")]
        if let Some(external) = named_real.as_ref().filter(|real| real.starts_with("/Volumes")) {
            return Err(format!(
                "the build folder {} is on an external volume ({}), which a launchd agent may not open; {not}",
                named.display(),
                external.display()
            ));
        }
        if named_real.is_none() || named_real != real(&self.checkout) {
            return Err(format!(
                "this Runner was built in {folder}, not in its build folder {}; {not}",
                named.display()
            ));
        }
        // What is checked out is the source of a build: changes of its own would go in unseen, and so would a new
        // file cargo finds by itself (a `build.rs`, a `src/bin/`, a `.cargo/config.toml`).
        let changed = self.git(&["status", "--porcelain"])?;
        if !changed.is_empty() {
            return Err(format!("{folder} has changes of its own; {not}"));
        }
        let head = self.git(&["rev-parse", "--abbrev-ref", "HEAD"])?;
        if head != "HEAD" {
            return Err(format!(
                "{folder} is on the branch {head}, which someone may work on: the Runner's build folder stays at a \
                 commit; {not}"
            ));
        }
        Ok(())
    }

    /// The full name of the one commit whose name starts with `prefix`, looked up among the objects alone: a branch
    /// or tag named so, which git would take first for a short name, never stands for it. `None` when no commit is
    /// named so; refused when several are.
    fn commit_named(&self, prefix: &str) -> Result<Option<String>, String> {
        let objects = self.git(&["rev-parse", &format!("--disambiguate={prefix}")])?;
        let objects: Vec<&str> = objects.lines().collect();
        let several = || format!("{prefix} is short for more than one commit here: send more of it");
        if objects.len() > MAX_NAMESAKES {
            return Err(several());
        }
        let mut commits = objects.into_iter().filter(|object| {
            self.git(&["cat-file", "-t", object])
                .is_ok_and(|kind| kind == "commit")
        });
        match (commits.next(), commits.next()) {
            (None, _) => Ok(None),
            (Some(one), None) => Ok(Some(one.to_string())),
            (Some(_), Some(_)) => Err(several()),
        }
    }

    /// The full name of `commit` once it names one commit of the branch's history as fetched, up to `head`; a
    /// commit of another branch or of a pull request is refused, and so is a name of no commit or of several.
    fn on_main(&self, commit: &str, head: &str) -> Result<String, String> {
        let not = "nothing was built";
        let full = self
            .commit_named(commit)
            .map_err(|why| format!("{why}; {not}"))?
            .ok_or_else(|| format!("{commit} is no commit of {BRANCH} this checkout knows; {not}"))?;
        if !self.is_ancestor(&full, head) {
            return Err(format!(
                "{commit} is not on {BRANCH} (at {}); {not}",
                &head[..12.min(head.len())]
            ));
        }
        Ok(full)
    }

    /// Whether `ancestor` is in the history of `of`, itself included; a git that fails says no.
    fn is_ancestor(&self, ancestor: &str, of: &str) -> bool {
        self.git(&["merge-base", "--is-ancestor", ancestor, of]).is_ok()
    }

    /// Ends the build that runs, with what it started. A Runner that ends does not wait for it: its process
    /// group is its own, so it would go on after the Runner, and the Runner's runtime waits for the thread that
    /// waits for it.
    pub fn end_build(&self) {
        if let Some(group) = *self.building.lock().expect("building") {
            // SAFETY: a signal to the process group the build leads (`process_group(0)`); no memory is shared.
            unsafe {
                libc::killpg(group, libc::SIGKILL);
            }
        }
    }

    /// Runs the build, its output into the log, for at most the build's limit.
    fn cargo_build(&self) -> Result<(), String> {
        if let Some(folder) = self.log.parent() {
            std::fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        }
        let log =
            std::fs::File::create(&self.log).map_err(|error| format!("{}: {error}", self.log.display()))?;
        let err = log
            .try_clone()
            .map_err(|error| format!("{}: {error}", self.log.display()))?;
        // Held until the group is written down: an end that comes while the build starts waits for it, and finds it.
        let mut building = self.building.lock().expect("building");
        // Behind the jobs: they run on the same cores.
        let mut child = Command::new("/usr/bin/nice")
            .args(["-n", "10"])
            .arg(&self.cargo)
            .args(["xtask", "build"])
            .current_dir(&self.checkout)
            .env_clear()
            .envs(self.env.iter().map(|(name, value)| (name, value)))
            .stdin(Stdio::null())
            .stdout(log)
            .stderr(err)
            .process_group(0)
            .spawn()
            .map_err(|error| format!("{}: {error}", self.cargo.display()))?;
        *building = libc::pid_t::try_from(child.id()).ok();
        drop(building);
        let status = wait_at_most(&mut child, self.build_limit);
        *self.building.lock().expect("building") = None;
        let status = status.map_err(|error| format!("the build: {error}"))?;
        match status {
            Some(status) if status.success() => Ok(()),
            Some(status) => Err(format!(
                "the build failed ({status}): {}",
                last_error(&self.log).unwrap_or_else(|| format!("{} says why", self.log.display()))
            )),
            None => Err(format!(
                "the build took longer than {} and was ended",
                spoken(self.build_limit)
            )),
        }
    }
}

impl SelfUpdate for CheckoutUpdate {
    fn source(&self) -> String {
        self.source.clone()
    }

    fn build(&self, commit: Option<&str>) -> Result<Built, String> {
        let running = running_commit(&self.running)?;
        if let Some(name) = commit.filter(|name| !is_commit(name)) {
            return Err(format!(
                "`{}` is no commit's name; nothing was fetched or built",
                cut(name, 40)
            ));
        }
        self.own()?;
        // The branch by its whole name: git fetches a tag before a branch of the same short name.
        self.git(&["fetch", "-q", "origin", &format!("refs/heads/{BRANCH}")])?;
        let head = self.git(&["rev-parse", "--verify", "-q", "FETCH_HEAD^{commit}"])?;
        let target = match commit {
            Some(commit) => self.on_main(commit, &head)?,
            None => head,
        };
        let short = &target[..12.min(target.len())];
        if short == running {
            return Ok(Built::running(&self.running));
        }
        // Main moves on; a Runner that is not on it is not taken back to what main says, nor to a commit before it.
        // The running commit is looked up as the one asked for is: a branch or tag named like it does not stand for it.
        let running_full = self.commit_named(running).ok().flatten();
        if !running_full
            .as_deref()
            .is_some_and(|running| self.is_ancestor(running, &target))
        {
            return Err(match (commit, running_full) {
                (None, _) => {
                    format!("{BRANCH} at {short} does not have {running}, which runs; update it by hand")
                }
                (Some(_), Some(full)) if self.is_ancestor(&target, &full) => format!(
                    "{short} is not newer than {running}, which runs: a Runner is not taken back; nothing was built"
                ),
                (Some(_), _) => format!(
                    "{short} does not have {running}, which runs and is not on {BRANCH}; update it by hand; nothing \
                     was built"
                ),
            });
        }
        // Peeled, the name is the commit's alone: `git checkout` takes a branch named as a whole commit before it.
        self.git(&["checkout", "-q", "--detach", &format!("{target}^{{commit}}")])?;
        self.cargo_build()?;
        self.installer.offer(&self.built(), short, "the program built")
    }

    fn install(&self, pending: &Pending) -> Result<(), String> {
        self.installer.install(pending)
    }

    fn end(&self) {
        self.end_build();
    }
}

/// Where a new program waits until it is put in place, and how it is: the same for a program built here and one
/// taken from a release.
pub struct Installer {
    /// The installed program, which the service manager runs.
    pub installed: PathBuf,
    /// The folder of the machines' records: an install is refused while one is there.
    pub records: PathBuf,
    /// The state folder, where [`UpdateFile`] is.
    pub state_dir: PathBuf,
    /// Whether a program can start machines on this host.
    pub fit: fn(&Path) -> Result<(), String>,
}

impl Installer {
    /// The program kept beside the installed one.
    pub fn previous(&self) -> PathBuf {
        self.installed.with_extension(PREVIOUS)
    }

    /// The program checked, put beside the installed one until it is installed: what it came from (a checkout that
    /// is the person's too, a download) may change while the machines end, and that does not go in.
    pub fn next(&self) -> PathBuf {
        self.installed.with_extension(NEXT)
    }

    /// Offers `program` (`what` names it) for the install once it says it is of the commit `short` and `fit` passes
    /// a copy of it: the copy is the one installed. Answers the version it says, with its contract
    /// (`version --contract`); a program from before the contract fails that, and is asked its version alone.
    pub fn offer(&self, program: &Path, short: &str, what: &str) -> Result<Built, String> {
        self.offer_within(program, short, what, GIT_LIMIT)
    }

    /// [`Installer::offer`], each question to the program for at most `limit`.
    fn offer_within(
        &self,
        program: &Path,
        short: &str,
        what: &str,
        limit: Duration,
    ) -> Result<Built, String> {
        let asked = |args: &[&str]| run_within(Command::new(program).args(args), limit);
        let refused = |failed: Failed| format!("{what} does not run on this host: {}", failed.said());
        // A build before the contract fails `version --contract` with its usage, at once. Any program that fails it
        // is asked `version` alone and has no contract, so its update waits for the machines as it always did; only
        // one that did not end is not asked again, which would double the wait.
        let (printed, contract) = match asked(&["version", Contract::OPTION]) {
            Ok(printed) => {
                let contract = Contract::read(&printed);
                (printed, contract)
            }
            Err(Failed::Said(_)) => (asked(&["version"]).map_err(refused)?, None),
            Err(failed @ Failed::NotEnded(_)) => return Err(refused(failed)),
        };
        let first = printed.lines().next().unwrap_or_default().trim();
        let version = first
            .strip_prefix("codefusion-runner ")
            .unwrap_or_default()
            .to_string();
        if commit_of(&version) != Some(short) {
            return Err(format!(
                "{what} says it is `{}`, not of {short}",
                cut(printed.trim(), 100)
            ));
        }
        copy_whole(program, &self.next())?;
        (self.fit)(&self.next())?;
        Ok(Built { version, contract })
    }

    /// Puts the program offered last in place of the running one, keeping the running one to go back to, with
    /// `pending` written down first. Refused while a machine has a record.
    pub fn install(&self, pending: &Pending) -> Result<(), String> {
        let records = standing(&self.records);
        if records > 0 {
            return Err(format!(
                "{records} {} a record; nothing was installed",
                if records == 1 {
                    "machine has"
                } else {
                    "machines have"
                }
            ));
        }
        // The one that runs, to go back to.
        copy_whole(&self.installed, &self.previous())?;
        let file = UpdateFile::in_state(&self.state_dir);
        file.write(pending)?;
        if let Err(error) = place(&self.next(), &self.installed, self.fit) {
            let _ = file.remove();
            return Err(error);
        }
        let _ = std::fs::remove_file(self.next());
        Ok(())
    }
}

/// What the program does about an update under way before anything else at its start, in the state folder of the
/// installed program it runs as. `Err` ends it: the program before is back in place, and the service manager starts
/// that.
/// `Ok` is what the service says to the console once it runs.
pub fn guard(state_dir: &Path, installed: &Path, running: &str) -> Result<Started, String> {
    let file = UpdateFile::in_state(state_dir);
    let pending = match file.read() {
        Ok(pending) => pending,
        Err(error) => {
            // Nothing can be told of it: it goes, and the program runs.
            eprintln!("codefusion-runner: the update under way cannot be read, and is dropped: {error}");
            let _ = file.remove();
            None
        }
    };
    Ok(match at_start(pending, running) {
        AtStart::Nothing => Started::Nothing,
        AtStart::Trying(pending) => {
            file.write(&pending)?;
            Started::Trying(pending)
        }
        AtStart::GoBack(pending) => {
            let previous = installed.with_extension(PREVIOUS);
            let back = if previous.exists() {
                std::fs::rename(&previous, installed)
                    .map_err(|error| format!("{} could not be put back: {error}", previous.display()))
            } else {
                Err(format!("there is no {} to go back to", previous.display()))
            };
            if let Err(why) = back {
                // Trying again at every start, which the service manager makes every 30 seconds, would not change that: the
                // update ends here, and the program, started as it is, tells the console once it runs.
                let message = format!("{} did not stay up, and {why}", pending.to);
                file.write(&Pending {
                    failed: Some(message.clone()),
                    ..pending
                })?;
                return Err(message);
            }
            file.write(&pending)?;
            return Err(format!(
                "{} did not stay up {} times; {} is back in place and starts next",
                pending.to, pending.starts, pending.from
            ));
        }
        AtStart::Failed { id, message } => {
            file.remove()?;
            Started::Failed { id, message }
        }
    })
}

/// The program `running` ended as it was asked to, by a signal or a restart, before it stayed up: that start was no
/// failure, and does not count against it.
pub fn ended_in_order(state_dir: &Path, running: &str) -> Result<(), String> {
    let file = UpdateFile::in_state(state_dir);
    match file.read()? {
        Some(mut pending) if pending.to == running && pending.starts > 0 => {
            pending.starts -= 1;
            file.write(&pending)
        }
        _ => Ok(()),
    }
}

/// What [`guard`] found, for the service once it runs.
#[derive(Debug, PartialEq, Eq)]
pub enum Started {
    /// No update was under way.
    Nothing,
    /// This is the new program: done once it stayed up.
    Trying(Pending),
    /// The update that was under way did not take.
    Failed {
        /// The console's command.
        id: String,
        /// What happened.
        message: String,
    },
}

/// The build's `PATH`: the toolchain, then the system's own tools (git, curl, tar, codesign).
fn build_path(cargo_home: &Path) -> OsString {
    let mut path = cargo_home.join("bin").into_os_string();
    path.push(":/usr/bin:/bin:/usr/sbin:/sbin");
    path
}

/// A remote's address without what may stand before an `@` of its host (a user or a token).
fn redact_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let host_ends = rest.find('/').unwrap_or(rest.len());
    match rest[..host_ends].rfind('@') {
        Some(at) => format!("{scheme}://{}", &rest[at + 1..]),
        None => url.to_string(),
    }
}

/// At most `chars` characters of `text`.
pub(crate) fn cut(text: &str, chars: usize) -> String {
    text.chars().take(chars).collect()
}

/// The last line of the log that says `error`, cut to fit a result.
fn last_error(log: &Path) -> Option<String> {
    let file = std::fs::File::open(log).ok()?;
    BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter(|line| line.trim_start().starts_with("error"))
        .last()
        .map(|line| cut(line.trim(), 300))
}

/// Runs git in `checkout`, for at most [`GIT_LIMIT`]: its standard output, or what it said went wrong.
fn git(checkout: &Path, args: &[&str]) -> Result<String, String> {
    let mut command = Command::new("/usr/bin/git");
    command
        .arg("-C")
        .arg(checkout)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0");
    run_at_most(&mut command, GIT_LIMIT).map_err(|error| format!("git {}: {error}", args.join(" ")))
}

/// Runs `command` for at most `limit`: its standard output when it succeeds, else what it said went wrong. Its
/// program may be one written a moment before (a new program asked its version): see
/// [`cf_daemon::update::start_new_program`].
pub(crate) fn run_at_most(command: &mut Command, limit: Duration) -> Result<String, String> {
    run_within(command, limit).map_err(Failed::said)
}

/// How a command run by [`run_within`] failed.
enum Failed {
    /// It ended by itself, unsuccessfully, saying this (or its exit status when it said nothing).
    Said(String),
    /// It did not start, or ran out of time and was ended.
    NotEnded(String),
}

impl Failed {
    fn said(self) -> String {
        match self {
            Failed::Said(said) | Failed::NotEnded(said) => said,
        }
    }
}

/// [`run_at_most`], telling a command that ended unsuccessfully from one that did not end by itself.
fn run_within(command: &mut Command, limit: Duration) -> Result<String, Failed> {
    let mut child = cf_daemon::update::start_new_program(
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0),
    )
    .map_err(|error| Failed::NotEnded(error.to_string()))?;
    // Read while it runs: a child that writes more than a pipe holds would wait for its reader.
    let drain = |pipe: Option<Box<dyn std::io::Read + Send>>| {
        std::thread::spawn(move || {
            let mut text = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut text);
            }
            String::from_utf8_lossy(&text).into_owned()
        })
    };
    let stdout = drain(
        child
            .stdout
            .take()
            .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
    );
    let stderr = drain(
        child
            .stderr
            .take()
            .map(|p| Box::new(p) as Box<dyn std::io::Read + Send>),
    );
    let status = wait_at_most(&mut child, limit).map_err(|error| Failed::NotEnded(error.to_string()))?;
    let (stdout, stderr) = (
        stdout.join().unwrap_or_default(),
        stderr.join().unwrap_or_default(),
    );
    match status {
        Some(status) if status.success() => Ok(stdout.trim().to_string()),
        Some(status) if stderr.trim().is_empty() => Err(Failed::Said(status.to_string())),
        Some(_) => Err(Failed::Said(cut(stderr.trim(), 300))),
        None => Err(Failed::NotEnded(format!(
            "took longer than {} and was ended",
            spoken(limit)
        ))),
    }
}

/// Waits for `child`, which leads a process group of its own, for at most `limit`; past it, ends the whole group
/// and answers `None`.
fn wait_at_most(child: &mut Child, limit: Duration) -> std::io::Result<Option<ExitStatus>> {
    let began = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(Some(status));
        }
        if began.elapsed() >= limit {
            let group = libc::pid_t::try_from(child.id()).unwrap_or(libc::pid_t::MAX);
            // SAFETY: a signal to the process group the child leads (`process_group(0)`); no memory is shared.
            unsafe {
                libc::killpg(group, libc::SIGKILL);
            }
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// How many records are in `records`. Counted from the files, so that a look from beside a Runner that runs
/// changes nothing; a record nobody can read counts, since its machine may stand.
pub fn standing(records: &Path) -> usize {
    std::fs::read_dir(records)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|e| e == "json"))
        .count()
}

/// Copies `from` to `to` in one step.
fn copy_whole(from: &Path, to: &Path) -> Result<(), String> {
    copy_checked(from, to, |_| Ok(()))
}

/// Puts a copy of `program` at `at` in one step, once `fit` passes the copy: it can start machines on this host.
pub fn place(program: &Path, at: &Path, fit: fn(&Path) -> Result<(), String>) -> Result<(), String> {
    let folder = at.parent().ok_or("the program's folder has no parent")?;
    std::fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
    copy_checked(program, at, fit)
}

/// Copies `from` beside `to`, and puts the copy in its place once `check` passes it.
fn copy_checked(from: &Path, to: &Path, check: fn(&Path) -> Result<(), String>) -> Result<(), String> {
    // Each copy beside its own target: `codefusion-runner.prev.new` is not `codefusion-runner.new`.
    let mut name = to.file_name().ok_or("a copy needs a file name")?.to_os_string();
    name.push(".new");
    let fresh = to.with_file_name(name);
    if let Err(error) = std::fs::copy(from, &fresh) {
        // Half a copy (a disk with no room) is not left behind.
        let _ = std::fs::remove_file(&fresh);
        return Err(format!("{}: {error}", fresh.display()));
    }
    if let Err(error) = check(&fresh) {
        let _ = std::fs::remove_file(&fresh);
        return Err(error);
    }
    std::fs::rename(&fresh, to).map_err(|error| format!("{}: {error}", to.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signed(_: &Path) -> Result<(), String> {
        Ok(())
    }

    fn unsigned(program: &Path) -> Result<(), String> {
        Err(format!("{} is not signed", program.display()))
    }

    /// An installer in `dir`, and a program there that runs `script` (a shell script's body).
    fn offering(dir: &Path, script: &str) -> (Installer, PathBuf) {
        use std::os::unix::fs::PermissionsExt as _;
        let program = dir.join("new");
        std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).expect("program");
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o700)).expect("mode");
        let installer = Installer {
            installed: dir.join("codefusion-runner"),
            records: dir.join("run"),
            state_dir: dir.to_path_buf(),
            fit: signed,
        };
        (installer, program)
    }

    const SHORT: &str = "0123456789ab";

    /// A program of this build says its contract; one of a build before answers `version --contract` with its
    /// usage and a failure, and is still offered, with no contract; one that says other numbers shares nothing.
    #[test]
    fn a_program_is_offered_with_the_contract_it_says_and_none_when_it_says_none() {
        let ours = Contract::OURS;
        let cases = [
            (
                format!(
                    "[ \"$2\" = --contract ] && printf 'codefusion-runner 0.1.0+{SHORT}\\n{}\\n' && exit 0\necho \
                     codefusion-runner 0.1.0+{SHORT}",
                    ours.said().replace('\n', "\\n")
                ),
                Some(ours),
            ),
            (
                format!(
                    "[ $# -gt 1 ] && {{ echo 'codefusion-runner: usage: codefusion-runner' >&2; exit 1; }}\necho \
                     codefusion-runner 0.1.0+{SHORT}"
                ),
                None,
            ),
            // A program that fails `version --contract` some other way but says its version: asked again, no
            // contract, so its update waits for the machines as before the contract.
            (
                format!(
                    "[ $# -gt 1 ] && {{ echo 'something else went wrong' >&2; exit 2; }}\necho codefusion-runner \
                     0.1.0+{SHORT}"
                ),
                None,
            ),
            // The same build on a host where it warns before anything else it says.
            (
                format!(
                    "echo 'codefusion-runner: core dumps could not be turned off: Operation not permitted' >&2\n[ $# \
                     -gt 1 ] && {{ echo 'codefusion-runner: usage: codefusion-runner' >&2; exit 1; }}\necho \
                     codefusion-runner 0.1.0+{SHORT}"
                ),
                None,
            ),
            (
                format!(
                    "printf 'codefusion-runner 0.1.0+{SHORT}\\nvm-host contract {}\\nrecord rules {}\\n'",
                    ours.vm_host + 1,
                    ours.records
                ),
                Some(Contract {
                    vm_host: ours.vm_host + 1,
                    ..ours
                }),
            ),
        ];
        for (script, contract) in cases {
            let dir = tempfile::tempdir().expect("dir");
            let (installer, program) = offering(dir.path(), &script);
            let built = installer.offer(&program, SHORT, "the program").expect(&script);
            assert_eq!(built.version, format!("0.1.0+{SHORT}"), "{script}");
            assert_eq!(built.contract, contract, "{script}");
            assert_eq!(built.shares_contract(), contract == Some(ours), "{script}");
            assert!(installer.next().exists(), "{script}");
        }
    }

    /// A program that fails `version --contract` and then `version` is not offered, and says why with what the
    /// second said.
    #[test]
    fn a_program_that_fails_its_version_either_way_is_not_offered() {
        for script in [
            "[ $# -gt 1 ] && { echo first >&2; exit 3; }\necho broken >&2; exit 3",
            "[ $# -gt 1 ] && { echo 'codefusion-runner: usage: codefusion-runner' >&2; exit 1; }\necho broken >&2; \
             exit 3",
        ] {
            let dir = tempfile::tempdir().expect("dir");
            let (installer, program) = offering(dir.path(), script);
            let said = installer
                .offer(&program, SHORT, "the program")
                .expect_err("refused");
            assert_eq!(said, "the program does not run on this host: broken", "{script}");
            assert!(!installer.next().exists());
        }
    }

    /// A program that does not answer `version --contract` in time is not asked again: a build before the contract
    /// answers it at once with its usage, and a second wait would double the first.
    #[test]
    fn a_program_that_does_not_answer_in_time_is_asked_once() {
        let dir = tempfile::tempdir().expect("dir");
        let asked = dir.path().join("asked");
        let (installer, program) = offering(
            dir.path(),
            &format!("echo \"$*\" >> '{}'\nexec sleep 5", asked.display()),
        );
        let said = installer
            .offer_within(&program, SHORT, "the program", Duration::from_secs(1))
            .expect_err("refused");
        assert_eq!(
            said,
            "the program does not run on this host: took longer than 1 second and was ended"
        );
        assert_eq!(
            std::fs::read_to_string(&asked).expect("asked"),
            "version --contract\n"
        );
        assert!(!installer.next().exists());
    }

    fn run(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("/usr/bin/git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
            .output()
            .expect("git runs");
        assert!(
            output.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout).trim().to_string()
    }

    /// A remote with main at two commits, a checkout of it at the first, a toolchain whose `cargo` is `build`
    /// (a shell script run in the checkout), and a state folder with a program installed.
    struct Bench {
        _folder: tempfile::TempDir,
        root: PathBuf,
        first: String,
        second: String,
        update: CheckoutUpdate,
    }

    /// A build that makes a program which says the commit it was built at, as `cargo xtask build` does.
    const BUILDS: &str = r#"echo built >> "$MARKS/builds"
mkdir -p target/release
printf '#!/bin/sh\necho "codefusion-runner 0.1.0+%s"\n' "$(/usr/bin/git rev-parse --short=12 HEAD)" > target/release/codefusion-runner
chmod +x target/release/codefusion-runner"#;

    fn bench(build: &str) -> Bench {
        let folder = tempfile::tempdir().expect("folder");
        let root = folder.path().canonicalize().expect("folder");
        let (origin, checkout) = (root.join("origin"), root.join("checkout"));
        std::fs::create_dir_all(&origin).expect("folder");
        // SHA-1 whatever git's default: a test names objects by their hashes.
        run(&origin, &["init", "-q", "--object-format=sha1", "-b", "main"]);
        std::fs::write(origin.join("Cargo.toml"), "one").expect("file");
        run(&origin, &["add", "."]);
        run(&origin, &["commit", "-q", "-m", "one"]);
        let first = run(&origin, &["rev-parse", "HEAD"]);
        run(
            &root,
            &["clone", "-q", origin.to_str().expect("path"), "checkout"],
        );
        std::fs::write(origin.join("Cargo.toml"), "two").expect("file");
        run(&origin, &["commit", "-q", "-am", "two"]);
        let second = run(&origin, &["rev-parse", "HEAD"]);
        std::fs::write(checkout.join(".git/info/exclude"), "target/\n").expect("file");
        // A build folder stays at a commit.
        run(&checkout, &["checkout", "-q", "--detach"]);

        let cargo_home = root.join("cargo");
        std::fs::create_dir_all(cargo_home.join("bin")).expect("folder");
        let cargo = cf_test_program::program(
            cargo_home.join("bin/cargo"),
            &format!("#!/bin/sh\nset -e\n{build}\n"),
        );
        let state = root.join("state");
        std::fs::create_dir_all(state.join("bin")).expect("folder");
        std::fs::create_dir_all(root.join("marks")).expect("folder");
        let installed = state.join("bin/codefusion-runner");
        std::fs::write(&installed, "the one that runs").expect("program");
        let update = CheckoutUpdate {
            checkout: checkout.clone(),
            cargo,
            env: vec![
                ("PATH".into(), build_path(&cargo_home)),
                ("MARKS".into(), root.join("marks").into_os_string()),
            ],
            log: state.join("logs/update.log"),
            installer: Installer {
                installed,
                records: state.join("run"),
                state_dir: state,
                fit: signed,
            },
            running: format!("0.1.0+{}", &first[..12]),
            build_limit: Duration::from_secs(60),
            source: String::new(),
            building: Mutex::new(None),
            build_folder: Some(checkout.clone()),
        }
        .checked()
        .expect("a checkout");
        Bench {
            _folder: folder,
            root,
            first,
            second,
            update,
        }
    }

    impl Bench {
        fn builds(&self) -> usize {
            std::fs::read_to_string(self.root.join("marks/builds"))
                .map(|text| text.lines().count())
                .unwrap_or(0)
        }

        fn head(&self) -> String {
            run(&self.update.checkout, &["rev-parse", "HEAD"])
        }

        fn pending(&self) -> Pending {
            Pending {
                id: "cmd-1".into(),
                from: self.update.running.clone(),
                to: format!("0.1.0+{}", &self.second[..12]),
                starts: 0,
                failed: None,
            }
        }

        /// Main on the remote moves on by a commit, which the checkout has not fetched; answers it.
        fn main_moves_on(&self) -> String {
            let origin = self.root.join("origin");
            std::fs::write(origin.join("Cargo.toml"), "three").expect("file");
            run(&origin, &["commit", "-q", "-am", "three"]);
            run(&origin, &["rev-parse", "HEAD"])
        }

        /// A commit on a branch of the remote beside main, as a pull request has, fetched into the checkout;
        /// answers it.
        fn pull_request(&self) -> String {
            let origin = self.root.join("origin");
            run(&origin, &["checkout", "-q", "-b", "pr"]);
            std::fs::write(origin.join("Cargo.toml"), "someone's").expect("file");
            run(&origin, &["commit", "-q", "-am", "pr"]);
            let commit = run(&origin, &["rev-parse", "HEAD"]);
            run(&origin, &["checkout", "-q", "main"]);
            run(&self.update.checkout, &["fetch", "-q", "origin", "pr"]);
            commit
        }

        /// Writes an object of `kind` into the checkout; answers its name.
        fn object(&self, kind: &str, content: &str) -> String {
            let mut git = Command::new("/usr/bin/git")
                .arg("-C")
                .arg(&self.update.checkout)
                .args(["hash-object", "-t", kind, "-w", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("git runs");
            std::io::Write::write_all(&mut git.stdin.take().expect("stdin"), content.as_bytes())
                .expect("written");
            let output = git.wait_with_output().expect("git ends");
            assert!(output.status.success(), "git hash-object {kind}");
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }

        /// A commit of nothing, on no branch, named by `n`: the same object, and so the same name, on every host.
        fn root_commit(&self, n: u32) -> String {
            self.object(
                "commit",
                &format!(
                    "tree 4b825dc642cb6eb9a060e54bf8d69288fbee4904\nauthor t <t@example.invalid> 1700000000 +0000\n\
                     committer t <t@example.invalid> 1700000000 +0000\n\ntwin {n}\n"
                ),
            )
        }

        /// The version a program built at `commit` says.
        fn version_of(commit: &str) -> String {
            format!("0.1.0+{}", &commit[..12])
        }
    }

    #[test]
    fn main_ahead_is_fetched_checked_out_and_built_and_its_version_answered() {
        let bench = bench(BUILDS);
        assert_eq!(
            bench.update.source(),
            format!("{} main", bench.root.join("origin").display())
        );
        assert_eq!(
            bench.update.build(None).map(|built| built.version),
            Ok(Bench::version_of(&bench.second))
        );
        assert_eq!(bench.head(), bench.second);
        assert_eq!(bench.builds(), 1);
    }

    #[test]
    fn main_at_the_running_commit_builds_nothing() {
        let mut bench = bench(BUILDS);
        bench.update.running = format!("0.1.0+{}", &bench.second[..12]);
        assert_eq!(
            bench.update.build(None).map(|built| built.version),
            Ok(bench.update.running.clone())
        );
        assert_eq!(bench.builds(), 0);
        assert_eq!(bench.head(), bench.first, "nothing is checked out");
    }

    /// What a refused update leaves: nothing fetched, nothing checked out, nothing built.
    fn untouched(bench: &Bench, said: &str) {
        assert!(
            said.ends_with("nothing was fetched or built; update by hand"),
            "{said}"
        );
        assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()));
        let fetched = Command::new("/usr/bin/git")
            .arg("-C")
            .arg(&bench.update.checkout)
            .args(["cat-file", "-e", &bench.second])
            .status()
            .expect("git runs");
        assert!(!fetched.success(), "main's new commit was fetched");
    }

    #[test]
    fn a_checkout_with_changes_of_its_own_is_not_touched() {
        let refused = |bench: &Bench| {
            format!(
                "{} has changes of its own; nothing was fetched or built; update by hand",
                bench.update.checkout.display()
            )
        };
        let bench = bench(BUILDS);
        std::fs::write(bench.update.checkout.join("Cargo.toml"), "mine").expect("file");
        let said = bench.update.build(None).expect_err("refused");
        assert_eq!(said, refused(&bench));
        untouched(&bench, &said);
        assert_eq!(
            std::fs::read_to_string(bench.update.checkout.join("Cargo.toml")).expect("file"),
            "mine"
        );

        // A new file cargo would build by itself, though git does not know it.
        let bench = self::bench(BUILDS);
        std::fs::write(bench.update.checkout.join("build.rs"), "fn main() {}").expect("file");
        let said = bench.update.build(None).expect_err("refused");
        assert_eq!(said, refused(&bench));
        untouched(&bench, &said);
    }

    #[test]
    fn a_checkout_on_a_branch_is_someones_and_not_touched() {
        let bench = bench(BUILDS);
        for branch in ["main", "feat/mine"] {
            run(&bench.update.checkout, &["checkout", "-q", "-B", branch]);
            let said = bench.update.build(None).expect_err(branch);
            assert_eq!(
                said,
                format!(
                    "{} is on the branch {branch}, which someone may work on: the Runner's build folder stays at a \
                     commit; nothing was fetched or built; update by hand",
                    bench.update.checkout.display()
                )
            );
            untouched(&bench, &said);
        }
    }

    #[test]
    fn a_checkout_the_config_does_not_name_as_the_build_folder_is_not_touched() {
        let mut bench = bench(BUILDS);
        bench.update.build_folder = None;
        let said = bench.update.build(None).expect_err("no folder named");
        assert_eq!(
            said,
            format!(
                "the config names no build folder (`build_folder`), so {} is not the Runner's own; nothing was \
                 fetched or built; update by hand",
                bench.update.checkout.display()
            )
        );
        untouched(&bench, &said);

        // A folder named that is another, or none at all.
        for named in [bench.root.join("origin"), bench.root.join("gone")] {
            bench.update.build_folder = Some(named.clone());
            let said = bench.update.build(None).expect_err("another folder");
            assert_eq!(
                said,
                format!(
                    "this Runner was built in {}, not in its build folder {}; nothing was fetched or built; update \
                     by hand",
                    bench.update.checkout.display(),
                    named.display()
                )
            );
            untouched(&bench, &said);
        }

        // A folder on an external volume, however it is reached, is one a launchd agent may not open.
        #[cfg(target_os = "macos")]
        {
            let external = bench.root.join("external");
            std::os::unix::fs::symlink("/Volumes", &external).expect("link");
            bench.update.build_folder = Some(external.clone());
            let said = bench.update.build(None).expect_err("external");
            assert_eq!(
                said,
                format!(
                    "the build folder {} is on an external volume (/Volumes), which a launchd agent may not open; \
                 nothing was fetched or built; update by hand",
                    external.display()
                )
            );
            untouched(&bench, &said);
        }

        // The same folder by another way to it is the same.
        bench.update.build_folder = Some(bench.root.join("checkout/../checkout"));
        assert!(bench.update.build(None).is_ok());
    }

    #[test]
    fn a_runner_that_main_does_not_have_is_not_taken_back() {
        let mut bench = bench(BUILDS);
        let side = &bench.update.checkout;
        run(side, &["checkout", "-q", "-b", "side"]);
        std::fs::write(side.join("other"), "x").expect("file");
        run(side, &["add", "other"]);
        run(side, &["commit", "-q", "-m", "side"]);
        run(side, &["checkout", "-q", "--detach"]);
        let running = run(side, &["rev-parse", "--short=12", "HEAD"]);
        bench.update.running = format!("0.1.0+{running}");
        let said = bench.update.build(None).expect_err("refused");
        assert_eq!(
            said,
            format!(
                "main at {} does not have {running}, which runs; update it by hand",
                &bench.second[..12]
            )
        );
        assert_eq!(bench.builds(), 0);
        // A commit of main newer than where the side branch left it is not called older than the running one.
        let said = bench.update.build(Some(&bench.second)).expect_err("refused");
        assert_eq!(
            said,
            format!(
                "{} does not have {running}, which runs and is not on main; update it by hand; nothing was built",
                &bench.second[..12]
            )
        );
        assert_eq!(bench.builds(), 0);
    }

    #[test]
    fn a_commit_on_main_behind_its_head_is_built_and_installed_and_not_the_head() {
        let bench = bench(BUILDS);
        bench.main_moves_on();
        assert_eq!(
            bench.update.build(Some(&bench.second)).map(|built| built.version),
            Ok(Bench::version_of(&bench.second))
        );
        assert_eq!(bench.head(), bench.second);
        assert_eq!(bench.builds(), 1);
        bench.update.install(&bench.pending()).expect("installed");
        let says =
            run_at_most(&mut Command::new(&bench.update.installer.installed), GIT_LIMIT).expect("it runs");
        assert_eq!(
            says,
            format!("codefusion-runner {}", Bench::version_of(&bench.second))
        );
    }

    #[test]
    fn a_commit_in_full_or_in_twelve_characters_is_built() {
        for asked in [40, 12] {
            let bench = bench(BUILDS);
            bench.main_moves_on();
            assert_eq!(
                bench
                    .update
                    .build(Some(&bench.second[..asked]))
                    .map(|built| built.version),
                Ok(Bench::version_of(&bench.second)),
                "{asked} characters"
            );
            assert_eq!(bench.head(), bench.second, "{asked} characters");
        }
    }

    #[test]
    fn a_commit_main_does_not_have_is_refused_and_nothing_is_built() {
        let bench = bench(BUILDS);
        let pr = bench.pull_request();
        let said = bench.update.build(Some(&pr)).expect_err("refused");
        assert_eq!(
            said,
            format!(
                "{pr} is not on main (at {}); nothing was built",
                &bench.second[..12]
            )
        );
        assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()));
    }

    #[test]
    fn a_commit_older_than_the_running_one_is_refused_and_nothing_is_built() {
        let mut bench = bench(BUILDS);
        bench.main_moves_on();
        bench.update.running = Bench::version_of(&bench.second);
        let said = bench.update.build(Some(&bench.first[..7])).expect_err("refused");
        assert_eq!(
            said,
            format!(
                "{} is not newer than {}, which runs: a Runner is not taken back; nothing was built",
                &bench.first[..12],
                &bench.second[..12]
            )
        );
        assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()));
    }

    #[test]
    fn the_running_commit_asked_for_builds_nothing() {
        let bench = bench(BUILDS);
        bench.main_moves_on();
        assert_eq!(
            bench
                .update
                .build(Some(&bench.first[..7]))
                .map(|built| built.version),
            Ok(bench.update.running.clone())
        );
        assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()));
    }

    #[test]
    fn a_commit_the_checkout_does_not_know_is_refused_and_nothing_is_built() {
        let bench = bench(BUILDS);
        let said = bench.update.build(Some("0000000")).expect_err("refused");
        assert_eq!(
            said,
            "0000000 is no commit of main this checkout knows; nothing was built"
        );
        assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()));
    }

    #[test]
    fn a_commit_too_short_to_name_one_is_refused_and_nothing_is_built() {
        let bench = bench(BUILDS);
        // Two commits whose names share their first seven characters, as two commits of a large history may.
        let twins = [bench.root_commit(5518), bench.root_commit(15091)];
        assert_eq!(
            (&twins[0][..7], &twins[1][..7]),
            ("7c61a9f", "7c61a9f"),
            "{twins:?}"
        );
        let said = bench.update.build(Some("7c61a9f")).expect_err("refused");
        assert_eq!(
            said,
            "7c61a9f is short for more than one commit here: send more of it; nothing was built"
        );
        assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()));
        // Long enough, it names one, which is not on main.
        let said = bench.update.build(Some(&twins[0][..8])).expect_err("refused");
        assert!(said.contains("is not on main"), "{said}");
    }

    #[test]
    fn a_name_a_commit_shares_with_a_file_names_the_commit() {
        let bench = bench(BUILDS);
        let commit = bench.root_commit(56017);
        let file = bench.object("blob", "blob 12288\n");
        assert_eq!((&commit[..7], &file[..7]), ("fca5cee", "fca5cee"));
        let said = bench.update.build(Some("fca5cee")).expect_err("refused");
        assert_eq!(
            said,
            format!(
                "fca5cee is not on main (at {}); nothing was built",
                &bench.second[..12]
            )
        );
    }

    #[test]
    fn a_branch_or_tag_named_like_a_commit_is_not_taken_for_one() {
        let bench = bench(BUILDS);
        bench.main_moves_on();
        run(&bench.update.checkout, &["fetch", "-q", "origin", "main"]);
        // Git takes a branch or tag before a commit of the same short name.
        run(&bench.update.checkout, &["tag", "cafe123", &bench.second]);
        let said = bench.update.build(Some("cafe123")).expect_err("refused");
        assert_eq!(
            said,
            "cafe123 is no commit of main this checkout knows; nothing was built"
        );
        assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()));
        // Named like the commit asked for, they do not hide it.
        let tree = run(
            &bench.update.checkout,
            &["rev-parse", &format!("{}^{{tree}}", bench.second)],
        );
        run(&bench.update.checkout, &["tag", &bench.second[..7], &tree]);
        run(
            &bench.update.checkout,
            &["branch", &bench.second[..8], &bench.first],
        );
        for asked in [7, 8] {
            assert_eq!(
                bench
                    .update
                    .build(Some(&bench.second[..asked]))
                    .map(|built| built.version),
                Ok(Bench::version_of(&bench.second)),
                "{asked} characters"
            );
        }
        assert_eq!(bench.head(), bench.second);
    }

    #[test]
    fn a_tag_named_main_on_the_remote_is_not_taken_for_main() {
        let bench = bench(BUILDS);
        // Someone who may push a tag but not to main: git fetches a tag before a branch of the same name.
        let pr = bench.pull_request();
        run(&bench.root.join("origin"), &["tag", "main", &pr]);
        let said = bench.update.build(Some(&pr)).expect_err("refused");
        assert_eq!(
            said,
            format!(
                "{pr} is not on main (at {}); nothing was built",
                &bench.second[..12]
            )
        );
        assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()));
        assert_eq!(
            bench.update.build(None).map(|built| built.version),
            Ok(Bench::version_of(&bench.second))
        );
        assert_eq!(bench.head(), bench.second);
    }

    #[test]
    fn a_branch_or_tag_named_like_the_running_commit_does_not_stand_for_it() {
        let mut bench = bench(BUILDS);
        bench.main_moves_on();
        bench.update.running = Bench::version_of(&bench.second);
        let checkout = bench.update.checkout.clone();
        run(&checkout, &["tag", &bench.second[..12], &bench.first]);
        let said = bench.update.build(Some(&bench.first[..7])).expect_err("refused");
        assert_eq!(
            said,
            format!(
                "{} is not newer than {}, which runs: a Runner is not taken back; nothing was built",
                &bench.first[..12],
                &bench.second[..12]
            )
        );
        assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()));

        // A Runner main does not have, with a branch named like it at a commit of main.
        bench.update.running = "0.1.0+0123456789ab".into();
        run(&checkout, &["branch", "0123456789ab", &bench.first]);
        let said = bench.update.build(None).expect_err("refused");
        assert!(
            said.ends_with("does not have 0123456789ab, which runs; update it by hand"),
            "{said}"
        );
        let said = bench.update.build(Some(&bench.second)).expect_err("refused");
        assert!(
            said.contains("does not have 0123456789ab, which runs and is not on main"),
            "{said}"
        );
        assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()));
    }

    #[test]
    fn a_branch_named_as_the_whole_commit_is_not_checked_out_for_it() {
        let bench = bench(BUILDS);
        bench.main_moves_on();
        run(&bench.update.checkout, &["fetch", "-q", "origin", "main"]);
        // `git checkout` takes a branch of that name before the commit, though git warns no such branch should be.
        run(&bench.update.checkout, &["branch", &bench.second, &bench.first]);
        assert_eq!(
            bench.update.build(Some(&bench.second)).map(|built| built.version),
            Ok(Bench::version_of(&bench.second))
        );
        assert_eq!((bench.builds(), bench.head()), (1, bench.second.clone()));
    }

    #[test]
    fn a_name_that_is_no_commit_reaches_no_git() {
        let long = "a".repeat(41);
        for name in [
            "--upload-pack=touch x",
            "main",
            "HEAD",
            "FETCH_HEAD",
            "abcdef",
            "ABCDEF0",
            "abcdef0~1",
            "abcdef0 ",
            "",
            &long,
        ] {
            let bench = bench(BUILDS);
            let said = bench.update.build(Some(name)).expect_err(name);
            assert!(
                said.ends_with("is no commit's name; nothing was fetched or built"),
                "{name}: {said}"
            );
            assert_eq!((bench.builds(), bench.head()), (0, bench.first.clone()), "{name}");
            let fetched = Command::new("/usr/bin/git")
                .arg("-C")
                .arg(&bench.update.checkout)
                .args(["cat-file", "-e", &bench.second])
                .status()
                .expect("git runs");
            assert!(!fetched.success(), "{name}: main's new commit was fetched");
        }
    }

    #[test]
    fn a_runner_that_names_no_commit_is_not_updated() {
        for running in ["0.1.0+unknown", "0.1.0", "0.1.0+446125c0a1b2-dirty", "0.1.0+"] {
            let mut bench = bench(BUILDS);
            bench.update.running = running.into();
            let said = bench.update.build(None).expect_err(running);
            assert!(said.contains("names no commit"), "{running}: {said}");
            assert_eq!(bench.builds(), 0);
        }
    }

    #[test]
    fn a_build_that_fails_says_its_last_error() {
        let bench = bench(
            "echo '   Compiling cf-daemon'\necho 'error[E0425]: cannot find value `x`' >&2\necho 'error: could not compile' >&2\nexit 101",
        );
        let said = bench.update.build(None).expect_err("failed");
        assert!(said.starts_with("the build failed (exit status: 101)"), "{said}");
        assert!(said.ends_with(": error: could not compile"), "{said}");
        let log = std::fs::read_to_string(&bench.update.log).expect("the log");
        assert!(log.contains("error[E0425]") && log.contains("Compiling"), "{log}");
    }

    #[test]
    fn a_build_past_its_limit_is_ended_with_what_it_started() {
        let mut bench = bench("sleep 30 &\necho $! > \"$MARKS/child\"\nwait");
        // Long enough for the niced build to write its child down on a busy host.
        bench.update.build_limit = Duration::from_secs(3);
        let began = Instant::now();
        let said = bench.update.build(None).expect_err("ended");
        assert!(began.elapsed() < Duration::from_secs(12), "{:?}", began.elapsed());
        assert_eq!(said, "the build took longer than 3 seconds and was ended");
        let child: libc::pid_t = std::fs::read_to_string(bench.root.join("marks/child"))
            .expect("the child")
            .trim()
            .parse()
            .expect("a pid");
        // Killed, it may still be there a moment, until the process that took it over collects it.
        let began = Instant::now();
        // SAFETY: signal 0 only asks whether the process is there.
        while unsafe { libc::kill(child, 0) } == 0 {
            assert!(
                began.elapsed() < Duration::from_secs(5),
                "the build's own children end with it"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_build_is_ended_with_what_it_started_when_the_runner_ends() {
        let bench = bench("sleep 30 &\necho $! > \"$MARKS/child\"\nwait");
        let marks = bench.root.join("marks/child");
        let began = Instant::now();
        std::thread::scope(|scope| {
            let build = scope.spawn(|| bench.update.build(None));
            while !std::fs::read_to_string(&marks).is_ok_and(|pid| pid.ends_with('\n')) {
                assert!(began.elapsed() < Duration::from_secs(10), "the build started");
                std::thread::sleep(Duration::from_millis(20));
            }
            bench.update.end_build();
            let said = build.join().expect("the build").expect_err("ended");
            assert!(said.starts_with("the build failed"), "{said}");
        });
        assert!(began.elapsed() < Duration::from_secs(20), "{:?}", began.elapsed());
        bench.update.end_build();
    }

    #[test]
    fn a_program_that_says_another_commit_or_is_not_signed_is_not_offered() {
        let bench = bench(
            "mkdir -p target/release\nprintf '#!/bin/sh\\necho codefusion-runner 0.1.0+aaaaaaaaaaaa-dirty\\n' > target/release/codefusion-runner\nchmod +x target/release/codefusion-runner",
        );
        let said = bench.update.build(None).expect_err("refused");
        assert!(said.contains("0.1.0+aaaaaaaaaaaa-dirty"), "{said}");

        let mut bench = self::bench(BUILDS);
        bench.update.installer.fit = unsigned;
        let said = bench.update.build(None).expect_err("refused");
        assert!(said.ends_with("is not signed"), "{said}");
    }

    #[test]
    fn an_install_keeps_the_running_program_writes_the_update_down_and_places_the_new_one() {
        let bench = bench(BUILDS);
        bench.update.build(None).expect("built");
        bench.update.install(&bench.pending()).expect("installed");
        let read = |path: &Path| std::fs::read_to_string(path).expect("a file");
        assert_eq!(read(&bench.update.installer.previous()), "the one that runs");
        assert_eq!(
            read(&bench.update.installer.installed),
            read(&bench.update.built())
        );
        assert_eq!(
            UpdateFile::in_state(&bench.update.installer.state_dir).read(),
            Ok(Some(bench.pending()))
        );
        let left: Vec<_> = std::fs::read_dir(bench.update.installer.installed.parent().expect("bin"))
            .expect("bin")
            .flatten()
            .map(|entry| entry.file_name().into_string().expect("a name"))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        assert_eq!(left, ["codefusion-runner", "codefusion-runner.prev"]);
    }

    /// The checkout is the person's too: a build of theirs while the update waits for machines does not go in.
    #[test]
    fn an_install_places_the_program_the_build_checked_not_what_the_checkout_has_since() {
        let bench = bench(BUILDS);
        bench.update.build(None).expect("built");
        let checked = std::fs::read_to_string(bench.update.built()).expect("the program");
        std::fs::write(bench.update.built(), "a build of another branch").expect("program");
        bench.update.install(&bench.pending()).expect("installed");
        assert_eq!(
            std::fs::read_to_string(&bench.update.installer.installed).expect("program"),
            checked
        );
    }

    #[test]
    fn an_install_is_refused_while_a_machine_has_a_record_and_changes_nothing() {
        let bench = bench(BUILDS);
        bench.update.build(None).expect("built");
        std::fs::create_dir_all(&bench.update.installer.records).expect("folder");
        std::fs::write(bench.update.installer.records.join("job.json"), "{}").expect("record");
        assert_eq!(
            bench.update.install(&bench.pending()),
            Err("1 machine has a record; nothing was installed".into())
        );
        assert_eq!(
            std::fs::read_to_string(&bench.update.installer.installed).expect("program"),
            "the one that runs"
        );
        assert!(!bench.update.installer.previous().exists());
        assert_eq!(
            UpdateFile::in_state(&bench.update.installer.state_dir).read(),
            Ok(None)
        );
    }

    #[test]
    fn an_install_whose_program_cannot_be_placed_leaves_no_update_written_down() {
        let mut bench = bench(BUILDS);
        bench.update.build(None).expect("built");
        bench.update.installer.fit = unsigned;
        assert!(bench.update.install(&bench.pending()).is_err());
        assert_eq!(
            std::fs::read_to_string(&bench.update.installer.installed).expect("program"),
            "the one that runs"
        );
        assert_eq!(
            UpdateFile::in_state(&bench.update.installer.state_dir).read(),
            Ok(None)
        );
    }

    /// The starts of an installed program, as the service manager makes them: the new one counts its starts, goes back after
    /// the last, and the one before says it failed.
    #[test]
    fn a_new_program_that_does_not_stay_up_puts_the_one_before_back_which_says_so() {
        let folder = tempfile::tempdir().expect("folder");
        let state = folder.path();
        let installed = state.join("bin/codefusion-runner");
        std::fs::create_dir_all(installed.parent().expect("bin")).expect("folder");
        std::fs::write(&installed, "new").expect("program");
        std::fs::write(installed.with_extension(PREVIOUS), "old").expect("program");
        let pending = Pending {
            id: "cmd-1".into(),
            from: "0.1.0+aaaaaaaaaaaa".into(),
            to: "0.1.0+bbbbbbbbbbbb".into(),
            starts: 0,
            failed: None,
        };
        let file = UpdateFile::in_state(state);
        assert_eq!(guard(state, &installed, &pending.to), Ok(Started::Nothing));
        file.write(&pending).expect("written");
        for starts in 1..=cf_daemon::update::MAX_STARTS {
            let started = guard(state, &installed, &pending.to);
            let trying = Pending {
                starts,
                ..pending.clone()
            };
            assert_eq!(started, Ok(Started::Trying(trying.clone())));
            assert_eq!(file.read(), Ok(Some(trying)), "each start is counted on disk");
        }
        let said = guard(state, &installed, &pending.to).expect_err("goes back");
        assert!(said.contains("is back in place"), "{said}");
        assert_eq!(std::fs::read_to_string(&installed).expect("program"), "old");
        assert!(!installed.with_extension(PREVIOUS).exists());
        assert_eq!(
            guard(state, &installed, &pending.from),
            Ok(Started::Failed {
                id: "cmd-1".into(),
                message: format!(
                    "0.1.0+bbbbbbbbbbbb did not stay up and was taken back: 0.1.0+aaaaaaaaaaaa runs again \
                     (logs/{} says why)",
                    <cf_daemon::This as cf_daemon::Platform>::SERVICE_LOG
                ),
            })
        );
        assert_eq!(file.read(), Ok(None), "said once");
        assert_eq!(guard(state, &installed, &pending.from), Ok(Started::Nothing));
    }

    #[test]
    fn a_new_program_with_nothing_to_go_back_to_stops_counting_and_says_so() {
        let folder = tempfile::tempdir().expect("folder");
        let installed = folder.path().join("bin/codefusion-runner");
        let file = UpdateFile::in_state(folder.path());
        file.write(&Pending {
            id: "cmd-1".into(),
            from: "0.1.0+aaaaaaaaaaaa".into(),
            to: "0.1.0+bbbbbbbbbbbb".into(),
            starts: cf_daemon::update::MAX_STARTS,
            failed: None,
        })
        .expect("written");
        let said = guard(folder.path(), &installed, "0.1.0+bbbbbbbbbbbb").expect_err("no way back");
        assert!(
            said.starts_with("0.1.0+bbbbbbbbbbbb did not stay up, and there is no ")
                && said.ends_with(" to go back to"),
            "{said}"
        );
        // The program is started as it is, says so once, and counts no more.
        assert_eq!(
            guard(folder.path(), &installed, "0.1.0+bbbbbbbbbbbb"),
            Ok(Started::Failed {
                id: "cmd-1".into(),
                message: said
            })
        );
        assert_eq!(file.read(), Ok(None));
        assert_eq!(
            guard(folder.path(), &installed, "0.1.0+bbbbbbbbbbbb"),
            Ok(Started::Nothing)
        );
    }

    #[test]
    fn a_program_before_that_cannot_be_put_back_ends_the_update_says_so_and_is_not_tried_at_every_start() {
        let folder = tempfile::tempdir().expect("folder");
        let installed = folder.path().join("bin/codefusion-runner");
        std::fs::create_dir_all(&installed).expect("a folder where the program would be");
        std::fs::write(installed.join("x"), "").expect("a file in it");
        std::fs::write(installed.with_extension(PREVIOUS), "old").expect("program");
        let file = UpdateFile::in_state(folder.path());
        file.write(&Pending {
            id: "cmd-1".into(),
            from: "0.1.0+aaaaaaaaaaaa".into(),
            to: "0.1.0+bbbbbbbbbbbb".into(),
            starts: cf_daemon::update::MAX_STARTS,
            failed: None,
        })
        .expect("written");
        let said = guard(folder.path(), &installed, "0.1.0+bbbbbbbbbbbb").expect_err("no way back");
        assert!(
            said.starts_with("0.1.0+bbbbbbbbbbbb did not stay up, and "),
            "{said}"
        );
        assert!(said.contains("could not be put back"), "{said}");
        assert_eq!(
            guard(folder.path(), &installed, "0.1.0+bbbbbbbbbbbb"),
            Ok(Started::Failed {
                id: "cmd-1".into(),
                message: said
            }),
            "the update ends, and the console hears why"
        );
        assert_eq!(
            guard(folder.path(), &installed, "0.1.0+bbbbbbbbbbbb"),
            Ok(Started::Nothing)
        );
    }

    /// A signal or a restart in the new program's first minute (a reboot, an install by hand) is no failed start.
    #[test]
    fn a_new_program_that_ends_in_order_before_it_stayed_up_does_not_count_that_start() {
        let folder = tempfile::tempdir().expect("folder");
        let state = folder.path();
        let pending = Pending {
            id: "cmd-1".into(),
            from: "0.1.0+aaaaaaaaaaaa".into(),
            to: "0.1.0+bbbbbbbbbbbb".into(),
            starts: 2,
            failed: None,
        };
        let file = UpdateFile::in_state(state);
        assert_eq!(ended_in_order(state, &pending.to), Ok(()), "no update under way");
        assert_eq!(file.read(), Ok(None));
        file.write(&pending).expect("written");
        ended_in_order(state, &pending.from).expect("another program");
        assert_eq!(
            file.read(),
            Ok(Some(pending.clone())),
            "the one before counts nothing"
        );
        ended_in_order(state, &pending.to).expect("uncounted");
        let once = Pending {
            starts: 1,
            ..pending.clone()
        };
        assert_eq!(file.read(), Ok(Some(once)));
        ended_in_order(state, &pending.to).expect("uncounted");
        ended_in_order(state, &pending.to).expect("nothing below none");
        assert_eq!(file.read(), Ok(Some(Pending { starts: 0, ..pending })));
    }

    #[test]
    fn an_update_file_nobody_can_read_is_dropped_and_the_program_runs() {
        let folder = tempfile::tempdir().expect("folder");
        let installed = folder.path().join("bin/codefusion-runner");
        std::fs::write(folder.path().join(cf_daemon::update::UPDATE_FILE), "{half").expect("file");
        assert_eq!(
            guard(folder.path(), &installed, "0.1.0+bbbbbbbbbbbb"),
            Ok(Started::Nothing)
        );
        assert!(!folder.path().join(cf_daemon::update::UPDATE_FILE).exists());
    }

    #[test]
    fn a_remote_is_named_without_who_reaches_it() {
        for (url, said) in [
            (
                "https://x-access-token:ghs_abc@github.com/o/r.git",
                "https://github.com/o/r.git",
            ),
            ("https://user@github.com/o/r", "https://github.com/o/r"),
            ("https://github.com/o/r", "https://github.com/o/r"),
            ("https://github.com/o/r@v1", "https://github.com/o/r@v1"),
            ("git@github.com:o/r.git", "git@github.com:o/r.git"),
            ("/Volumes/x/origin", "/Volumes/x/origin"),
            ("", ""),
        ] {
            assert_eq!(redact_url(url), said, "{url}");
        }
    }
}
