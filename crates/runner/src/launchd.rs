//! The Runner's launchd entry: an agent of the person's own session.
//!
//! An agent and not a daemon of the system: it is installed and removed without a password and writes nothing
//! outside the person's home, the Mac's GitHub App key and the jobs' disks stay that person's files, and both
//! Macs have a session whenever they are on (the cf-runners manager is an agent for the same reasons). The price
//! is that no job runs between a start of the Mac and the log-in; a Mac without a person logs in by itself.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::manager::ServiceManager;

/// The agent's name. The cf-runners manager's is `cc.codefusion.runners`; the two never share one.
pub const LABEL: &str = "cc.codefusion.vm-runner";

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// The agent's property list.
///
/// `ProcessType` is `Interactive`: launchd throttles the CPU and the disk of a job that names no type, and of
/// every process it starts, and a vm-host that is throttled boots no machine in time (one under the background
/// policy got no CPU for 150 seconds). `KeepAlive` starts the Runner again when it ends, whatever the reason; the
/// machines that stand are found again by the one that starts. `ThrottleInterval` keeps a Runner that cannot
/// start (no image, no key) to two tries and two log lines a minute; one that ran longer starts again at once.
/// `ExitTimeOut` gives it the time to close its sessions at GitHub before launchd ends it for good. No process of the
/// agent may dump core, soft limit and hard: a dump would put the secrets the Runner holds on disk.
pub fn plist(program: &Path, config: &Path, state_dir: &Path, log: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
		<string>{program}</string>
		<string>daemon</string>
		<string>--config</string>
		<string>{config}</string>
	</array>
	<key>WorkingDirectory</key>
	<string>{state}</string>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
	<key>ThrottleInterval</key>
	<integer>30</integer>
	<key>ExitTimeOut</key>
	<integer>60</integer>
	<key>ProcessType</key>
	<string>Interactive</string>
	<key>SoftResourceLimits</key>
	<dict>
		<key>Core</key>
		<integer>0</integer>
	</dict>
	<key>HardResourceLimits</key>
	<dict>
		<key>Core</key>
		<integer>0</integer>
	</dict>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#,
        program = escape(&program.to_string_lossy()),
        config = escape(&config.to_string_lossy()),
        state = escape(&state_dir.to_string_lossy()),
        log = escape(&log.to_string_lossy()),
    )
}

/// How long the Runner waits between two looks at what launchd has.
pub const AGENT_PAUSE: Duration = Duration::from_millis(200);

/// How often [`Agent::stop`] looks whether launchd let go of the agent: with [`AGENT_PAUSE`] between two looks,
/// ten seconds more than the property list's `ExitTimeOut`.
const STOP_TRIES: u32 = 350;

/// Runs `launchctl` with these arguments and says what it printed, as an error when it failed.
pub type Launchctl<'a> = &'a dyn Fn(&[&str]) -> Result<String, String>;

/// The real `launchctl`.
pub fn launchctl(args: &[&str]) -> Result<String, String> {
    let output = std::process::Command::new("/bin/launchctl")
        .args(args)
        .output()
        .map_err(|error| format!("launchctl: {error}"))?;
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    if output.status.success() {
        Ok(text)
    } else {
        Err(format!("launchctl {}: {}", args.join(" "), text.trim()))
    }
}

/// The agent of one person on this Mac.
pub struct Agent<'a> {
    /// The person's home.
    pub home: &'a Path,
    /// The person's number, which names the session's domain.
    pub uid: u32,
    /// `launchctl`.
    pub run: Launchctl<'a>,
    /// How long to wait between two tries while launchd still unloads the agent of before.
    pub pause: Duration,
}

impl ServiceManager for Agent<'_> {
    fn name(&self) -> String {
        format!("the launchd agent {LABEL}")
    }

    /// Where the property list is.
    fn path(&self) -> PathBuf {
        self.home
            .join("Library/LaunchAgents")
            .join(format!("{LABEL}.plist"))
    }

    fn definition(
        &self,
        program: &Path,
        config: &Path,
        state_dir: &Path,
        log: &Path,
    ) -> Result<String, String> {
        Ok(plist(program, config, state_dir, log))
    }

    fn look(&self) -> String {
        format!("launchctl print {}", self.target())
    }

    /// Ends the agent if launchd has it and waits until launchd has let go of it. The Runner is sent a SIGTERM
    /// and has the property list's `ExitTimeOut` to end, so the wait is longer than that. What `bootout` says
    /// decides nothing: it can call a Runner that is still ending a failure. Whether launchd still has the agent
    /// does.
    fn stop(&self) -> Result<(), String> {
        if !self.loaded() {
            return Ok(());
        }
        let said = (self.run)(&["bootout", &self.target()]).err();
        for _ in 0..STOP_TRIES {
            if !self.loaded() {
                return Ok(());
            }
            std::thread::sleep(self.pause);
        }
        Err(match said {
            Some(said) => format!("launchd did not let go of the agent ({said})"),
            None => "launchd did not let go of the agent".into(),
        })
    }

    /// Writes the property list and has launchd start the agent, in place of one that ran before.
    fn start(&self, plist: &str) -> Result<(), String> {
        self.stop()?;
        let path = self.path();
        let folder = path.parent().ok_or("the agent's folder has no parent")?;
        std::fs::create_dir_all(folder).map_err(|error| format!("{}: {error}", folder.display()))?;
        std::fs::write(&path, plist).map_err(|error| format!("{}: {error}", path.display()))?;
        let path = path.to_string_lossy().into_owned();
        // launchd may still be busy with the agent it just let go of: the first tries can fail.
        let mut last = String::new();
        for _ in 0..10 {
            match (self.run)(&["bootstrap", &self.domain(), &path]) {
                Ok(_) => return Ok(()),
                Err(error) => last = error,
            }
            std::thread::sleep(self.pause);
        }
        Err(last)
    }

    /// Ends the agent and removes its property list. Nothing there is nothing to do.
    fn remove(&self) -> Result<(), String> {
        self.stop()?;
        match std::fs::remove_file(self.path()) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(format!("{}: {error}", self.path().display())),
        }
    }
}

impl Agent<'_> {
    fn domain(&self) -> String {
        format!("gui/{}", self.uid)
    }

    fn target(&self) -> String {
        format!("{}/{LABEL}", self.domain())
    }

    /// Whether launchd has the agent.
    pub fn loaded(&self) -> bool {
        (self.run)(&["print", &self.target()]).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    #[test]
    fn the_property_list_runs_the_daemon_unthrottled_and_keeps_it_alive() {
        let text = plist(
            Path::new("/Users/someone/Library/Application Support/CodeFusion Runner/bin/codefusion-runner"),
            Path::new("/Users/someone/.config/codefusion-runner/config.json"),
            Path::new("/Users/someone/Library/Application Support/CodeFusion Runner"),
            Path::new("/Users/someone/Library/Application Support/CodeFusion Runner/logs/launchd.log"),
        );
        let after = |key: &str| {
            let at = text
                .find(&format!("<key>{key}</key>"))
                .unwrap_or_else(|| panic!("no {key}"));
            text[at..].lines().nth(1).expect("a value").trim().to_string()
        };
        assert_eq!(after("Label"), "<string>cc.codefusion.vm-runner</string>");
        assert_eq!(after("ProcessType"), "<string>Interactive</string>");
        assert_eq!(after("KeepAlive"), "<true/>");
        assert_eq!(after("RunAtLoad"), "<true/>");
        assert_eq!(after("ExitTimeOut"), "<integer>60</integer>");
        // A Runner held up after a signal ends itself before launchd would: the log says why.
        assert!(crate::service::END_WAIT < Duration::from_secs(60));
        assert_eq!(
            after("StandardErrorPath"),
            "<string>/Users/someone/Library/Application Support/CodeFusion Runner/logs/launchd.log</string>"
        );
        let arguments: Vec<&str> = text
            .split("<array>")
            .nth(1)
            .and_then(|rest| rest.split("</array>").next())
            .expect("arguments")
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(
            arguments,
            [
                "<string>/Users/someone/Library/Application Support/CodeFusion Runner/bin/codefusion-runner</string>",
                "<string>daemon</string>",
                "<string>--config</string>",
                "<string>/Users/someone/.config/codefusion-runner/config.json</string>",
            ]
        );
        // Nothing that lowers the priority of the Runner or of the vm-hosts it starts.
        for key in ["Nice", "LowPriorityIO", "LowPriorityBackgroundIO", "Background"] {
            assert!(!text.contains(key), "{key}");
        }
    }

    #[test]
    fn no_process_of_the_runner_may_dump_core() {
        let folder = tempfile::tempdir().expect("folder");
        let path = folder.path().join("agent.plist");
        std::fs::write(
            &path,
            plist(
                Path::new("/p"),
                Path::new("/c"),
                Path::new("/s"),
                Path::new("/s/l"),
            ),
        )
        .expect("list");
        // As launchd reads it: the soft limit and the hard one, so that no process of the agent can raise it.
        for limits in ["SoftResourceLimits", "HardResourceLimits"] {
            let read = std::process::Command::new("/usr/bin/plutil")
                .args(["-extract", &format!("{limits}.Core"), "raw", "-o", "-"])
                .arg(&path)
                .output()
                .expect("plutil");
            assert_eq!(
                (
                    read.status.success(),
                    String::from_utf8_lossy(&read.stdout).trim()
                ),
                (true, "0"),
                "{limits}: {}",
                String::from_utf8_lossy(&read.stderr)
            );
        }
    }

    #[test]
    fn a_path_with_markup_in_it_stays_one_string() {
        let text = plist(
            Path::new("/a&b/<c>"),
            Path::new("/config"),
            Path::new("/state"),
            Path::new("/state/logs/launchd.log"),
        );
        assert!(text.contains("<string>/a&amp;b/&lt;c&gt;</string>"), "{text}");
    }

    /// A launchd that has the agent or not, and writes down what it was asked.
    struct Fake {
        loaded: RefCell<bool>,
        calls: RefCell<Vec<String>>,
        /// How many `bootstrap` calls fail first.
        busy: RefCell<u32>,
        /// How many `print` calls still find the agent after a `bootout`.
        lingers: RefCell<u32>,
        /// What `bootout` answers when it does not wait for the Runner to end, or cannot end the agent at all.
        bootout_says: RefCell<Option<(&'static str, bool)>>,
    }

    impl Fake {
        fn new(loaded: bool) -> Fake {
            Fake {
                loaded: RefCell::new(loaded),
                calls: RefCell::default(),
                busy: RefCell::new(0),
                lingers: RefCell::new(0),
                bootout_says: RefCell::default(),
            }
        }

        fn run(&self, args: &[&str]) -> Result<String, String> {
            self.calls.borrow_mut().push(args.join(" "));
            match args[0] {
                "print" => {
                    if *self.loaded.borrow() {
                        return Ok("state = running".into());
                    }
                    let mut lingers = self.lingers.borrow_mut();
                    if *lingers > 0 {
                        *lingers -= 1;
                        return Ok("state = exiting".into());
                    }
                    Err("Could not find service".into())
                }
                "bootout" => match *self.bootout_says.borrow() {
                    Some((words, ends)) => {
                        *self.loaded.borrow_mut() = !ends;
                        Err(words.into())
                    }
                    None => {
                        *self.loaded.borrow_mut() = false;
                        Ok(String::new())
                    }
                },
                "bootstrap" => {
                    let mut busy = self.busy.borrow_mut();
                    if *busy > 0 {
                        *busy -= 1;
                        return Err("Bootstrap failed: 5: Input/output error".into());
                    }
                    *self.loaded.borrow_mut() = true;
                    Ok(String::new())
                }
                other => Err(format!("unexpected {other}")),
            }
        }
    }

    fn agent<'a>(home: &'a Path, run: Launchctl<'a>) -> Agent<'a> {
        Agent {
            home,
            uid: 501,
            run,
            pause: Duration::ZERO,
        }
    }

    #[test]
    fn a_first_start_writes_the_list_and_loads_it_into_the_persons_session() {
        let home = tempfile::tempdir().expect("home");
        let fake = Fake::new(false);
        let run = |args: &[&str]| fake.run(args);
        let agent = agent(home.path(), &run);
        agent.start("<plist/>").expect("started");
        let path = home
            .path()
            .join("Library/LaunchAgents/cc.codefusion.vm-runner.plist");
        assert_eq!(std::fs::read_to_string(&path).expect("list"), "<plist/>");
        assert_eq!(
            *fake.calls.borrow(),
            [
                "print gui/501/cc.codefusion.vm-runner".to_string(),
                format!("bootstrap gui/501 {}", path.display()),
            ]
        );
    }

    #[test]
    fn a_start_over_a_running_agent_ends_it_first_and_waits_for_launchd() {
        let home = tempfile::tempdir().expect("home");
        let fake = Fake::new(true);
        *fake.lingers.borrow_mut() = 2;
        *fake.busy.borrow_mut() = 3;
        let run = |args: &[&str]| fake.run(args);
        agent(home.path(), &run).start("<plist/>").expect("started");
        let calls = fake.calls.borrow();
        assert_eq!(calls[0], "print gui/501/cc.codefusion.vm-runner");
        assert_eq!(calls[1], "bootout gui/501/cc.codefusion.vm-runner");
        assert_eq!(calls.iter().filter(|call| call.starts_with("print")).count(), 4);
        assert_eq!(
            calls.iter().filter(|call| call.starts_with("bootstrap")).count(),
            4
        );
        assert!(*fake.loaded.borrow());
    }

    #[test]
    fn a_bootout_that_does_not_wait_for_the_runner_to_end_is_waited_for() {
        let home = tempfile::tempdir().expect("home");
        let fake = Fake::new(true);
        // launchd sent the SIGTERM and says so as a failure; the Runner closes its sessions meanwhile.
        *fake.bootout_says.borrow_mut() = Some(("Boot-out failed: 36: Operation now in progress", true));
        *fake.lingers.borrow_mut() = 5;
        let run = |args: &[&str]| fake.run(args);
        agent(home.path(), &run).stop().expect("stopped");
        assert_eq!(*fake.lingers.borrow(), 0, "it was waited for");
    }

    #[test]
    fn a_runner_that_takes_all_the_time_launchd_gives_it_to_end_is_waited_for() {
        let home = tempfile::tempdir().expect("home");
        let fake = Fake::new(true);
        // A look every 200 ms for the 60 seconds of the property list's `ExitTimeOut`.
        *fake.lingers.borrow_mut() = 60 * 5;
        let run = |args: &[&str]| fake.run(args);
        agent(home.path(), &run).stop().expect("stopped");
    }

    #[test]
    fn an_agent_launchd_will_not_end_is_an_error_with_launchds_words() {
        let home = tempfile::tempdir().expect("home");
        let fake = Fake::new(true);
        *fake.bootout_says.borrow_mut() = Some(("Boot-out failed: 1: Operation not permitted", false));
        let run = |args: &[&str]| fake.run(args);
        let error = agent(home.path(), &run).stop().expect_err("refused");
        assert_eq!(
            error,
            "launchd did not let go of the agent (Boot-out failed: 1: Operation not permitted)"
        );
        assert_eq!(
            fake.calls
                .borrow()
                .iter()
                .filter(|call| call.starts_with("bootout"))
                .count(),
            1
        );
    }

    #[test]
    fn a_launchd_that_never_takes_the_agent_is_an_error_with_its_words() {
        let home = tempfile::tempdir().expect("home");
        let fake = Fake::new(false);
        *fake.busy.borrow_mut() = 100;
        let run = |args: &[&str]| fake.run(args);
        let error = agent(home.path(), &run).start("<plist/>").expect_err("refused");
        assert_eq!(error, "Bootstrap failed: 5: Input/output error");
        assert_eq!(
            fake.calls
                .borrow()
                .iter()
                .filter(|call| call.starts_with("bootstrap"))
                .count(),
            10
        );
    }

    #[test]
    fn removing_ends_the_agent_and_its_list_and_nothing_there_is_no_error() {
        let home = tempfile::tempdir().expect("home");
        let fake = Fake::new(false);
        let run = |args: &[&str]| fake.run(args);
        let agent = agent(home.path(), &run);
        agent.remove().expect("nothing to remove");
        assert_eq!(*fake.calls.borrow(), ["print gui/501/cc.codefusion.vm-runner"]);
        agent.start("<plist/>").expect("started");
        agent.remove().expect("removed");
        assert!(!agent.path().exists());
        assert!(!*fake.loaded.borrow());
        // Only this agent is ever named: the cf-runners manager's is never touched.
        assert!(
            fake.calls
                .borrow()
                .iter()
                .all(|call| !call.contains("cc.codefusion.runners"))
        );
    }
}
