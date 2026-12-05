//! `scripts/settings-mac.sh`, `scripts/macos-rollout-mac.sh` (which sets its settings with it) and
//! `scripts/docker-rollout-mac.sh` swap the Runner's settings file and read its log until the Runner started again on
//! it. The log lines are the Runner's own; each minute the script waits, the fake
//! `sleep` adds the next one. The Runner's "new settings" line says "then the Runner starts again on them", which is
//! not the Runner starting; and a line that never comes must not end the script before it says what happened.
#![cfg(target_os = "macos")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const NEW_SETTINGS: &str = "2026-12-02T21:59:00Z INFO  cf_daemon::service new settings; no new job until the machines that stand are gone, then the Runner starts again on them";
const DRAINING: &str =
    "2026-12-02T21:59:00Z INFO  cf_daemon::machines the host is closed: a new job waits why=\"draining\"";
const STARTS: &str = "2026-12-02T22:03:31Z INFO  codefusion_runner::service the Runner starts version=\"0.1.0+912a6ed9bf6e\" machine=mini-vm";
const MACOS_RUNS: &str = "2026-12-02T22:03:40Z INFO  cf_daemon::service macOS jobs run here: cf-macos-gpu is offered image=macos-2026.12.02-25G83-5 (macOS 26.6.2)";
const MACOS_ASKS: &str = "2026-12-02T22:04:02Z WARN  cf_daemon::service macOS jobs do not run here: cf-macos-gpu is not offered why=the macOS store /Volumes/External/codefusion-runner/macos does not answer within 30s";
const UNUSABLE: &str = "2026-12-02T21:59:30Z WARN  cf_daemon::service the settings file changed and no Runner could start on it; this one goes on as it is why=bad";
const GAVE_UP: &str = "2026-12-02T22:55:00Z WARN  cf_daemon::service new settings were not taken up; the Runner goes on with the ones it has until the file changes again waited=55m";

const BEFORE: &str = r#"{"machine":"mini-vm","image":"image-2026.11.01-1"}"#;
const OTHER_WRITES: &str = "other writes ";

/// A Mac with a Runner installed: its launchd file, settings file, state folder and log, and a `PATH` whose `sleep`
/// adds the next of `events` to the log (one per call; an empty one adds nothing, and one that starts with
/// [`OTHER_WRITES`] writes the rest into the settings file, as a person, the App key's take-out or a Runner older than
/// the console's own file taking the console's settings does) and
/// whose `curl` writes empty files. Its `check` refuses a file whose `disk_stop_gb` is above 25, and first puts
/// `other-writes` in the state folder, when there is one, over the settings file.
struct Mac {
    _root: tempfile::TempDir,
    home: PathBuf,
    config: PathBuf,
    log: PathBuf,
    bin: PathBuf,
    store: PathBuf,
    bundle: PathBuf,
}

fn executable(path: &Path, body: &str) {
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn mac(events: &[&str]) -> Mac {
    mac_with(events, serde_json::json!({}), false)
}

/// [`mac`], with `more` settings in the file and, when `older_plutil`, a `plutil` that prints its errors on standard
/// output, as macOS's before 27 does.
fn mac_with(events: &[&str], more: serde_json::Value, older_plutil: bool) -> Mac {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let state = root.path().join("state");
    let bin = root.path().join("bin");
    let store = root.path().join("store");
    let bundle = root.path().join("bundle");
    for dir in [
        home.join("Library/LaunchAgents"),
        state.join("bin"),
        state.join("logs"),
        bin.clone(),
        store.clone(),
        bundle.clone(),
    ] {
        fs::create_dir_all(dir).unwrap();
    }
    let config = root.path().join("config.json");
    let mut settings: serde_json::Value = serde_json::from_str(BEFORE).unwrap();
    settings["state_dir"] = state.to_str().unwrap().into();
    for (key, value) in more.as_object().unwrap() {
        settings[key] = value.clone();
    }
    fs::write(&config, settings.to_string()).unwrap();
    let runner = state.join("bin/codefusion-runner");
    let arguments: String = [
        runner.to_str().unwrap(),
        "daemon",
        "--config",
        config.to_str().unwrap(),
    ]
    .iter()
    .map(|argument| format!("<string>{argument}</string>"))
    .collect();
    fs::write(
        home.join("Library/LaunchAgents/cc.codefusion.vm-runner.plist"),
        format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict><key>ProgramArguments</key><array>{arguments}</array></dict></plist>\n"
        ),
    )
    .unwrap();
    executable(
        &runner,
        &format!(
            "#!/bin/bash\ncase $1 in\n  version) echo 'codefusion-runner 0.1.0+test';;\n  help) echo '  macos-image install <folder>'; exit 1;;\n  check) [ ! -f \"$(dirname \"$0\")/../other-writes\" ] || mv \"$(dirname \"$0\")/../other-writes\" {config:?}; stop=$(/usr/bin/plutil -extract disk_stop_gb raw -o - \"$3\" 2>/dev/null) || exit 0; [ \"$stop\" -le 25 ] || {{ echo 'disk_stop_gb: above disk_hold_gb'; exit 1; }};;\n  *) exit 0;;\nesac\n",
            config = config.to_str().unwrap(),
        ),
    );
    let log = state.join("logs/runner.log");
    fs::write(&log, "2026-12-02T21:15:31Z INFO  codefusion_runner::service the Runner starts version=\"old\" machine=mini-vm\n").unwrap();
    let events_file = root.path().join("events");
    fs::write(&events_file, events.join("\n") + "\n").unwrap();
    executable(
        &bin.join("sleep"),
        &format!(
            "#!/bin/bash\nevents={events:?}\nline=$(head -1 \"$events\")\ntail -n +2 \"$events\" > \"$events.rest\" && mv \"$events.rest\" \"$events\"\ncase $line in\n  '') ;;\n  '{OTHER_WRITES}'*) printf '%s' \"${{line#{OTHER_WRITES}}}\" > {config:?};;\n  *) printf '%s\\n' \"$line\" >> {log:?};;\nesac\n",
            events = events_file.to_str().unwrap(),
            log = log.to_str().unwrap(),
            config = config.to_str().unwrap(),
        ),
    );
    executable(
        &bin.join("curl"),
        "#!/bin/bash\nwhile [ $# -gt 0 ]; do [ \"$1\" = -o ] && : > \"$2\"; shift; done\n",
    );
    if older_plutil {
        executable(
            &bin.join("plutil"),
            "#!/bin/bash\nexec /usr/bin/plutil \"$@\" 2>&1\n",
        );
    }
    fs::write(bundle.join("manifest.json"), "{}").unwrap();
    Mac {
        _root: root,
        home,
        config,
        log,
        bin,
        store,
        bundle,
    }
}

impl Mac {
    fn run(&self, script: &str, args: &[&str]) -> Output {
        let script = format!("{}/../scripts/{script}", env!("CARGO_MANIFEST_DIR"));
        Command::new("bash")
            .arg(script)
            .args(args)
            .env("HOME", &self.home)
            .env("MACOS_STORE", &self.store)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.bin.display()),
            )
            .output()
            .expect("bash runs")
    }

    fn macos(&self) -> Output {
        self.run(
            "macos-rollout-mac.sh",
            &[self.bundle.to_str().unwrap(), "macos-2026.12.02-25G83-5", "4"],
        )
    }

    fn settings(&self, pairs: &[&str]) -> Output {
        self.run("settings-mac.sh", pairs)
    }

    fn docker(&self) -> Output {
        self.run("docker-rollout-mac.sh", &["image-2026.12.02-1"])
    }

    fn settings_now(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(&self.config).unwrap()).unwrap()
    }

    /// The console's own settings file, in the state folder.
    fn console_file(&self) -> PathBuf {
        self.log
            .parent()
            .unwrap()
            .parent()
            .unwrap()
            .join("console-settings.json")
    }

    fn backup(&self, name: &str) -> bool {
        self.config.with_file_name(format!("config.json.{name}")).exists()
    }
}

fn said(output: &Output) -> String {
    format!(
        "status {:?}\nstdout:\n{}\nstderr:\n{}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// The last line the script printed.
fn last(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .last()
        .unwrap_or_default()
        .to_string()
}

#[test]
fn macos_waits_past_the_new_settings_line_for_the_runner_to_start() {
    let mac = mac(&[NEW_SETTINGS, DRAINING, "", STARTS, MACOS_RUNS]);
    let output = mac.macos();
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert_eq!(
        last(&output),
        "done: the Runner started again and offers cf-macos-gpu with macos-2026.12.02-25G83-5 (4 CPUs)",
        "{}",
        said(&output)
    );
    assert_eq!(mac.settings_now()["macos"]["image"], "macos-2026.12.02-25G83-5");
    assert!(
        !mac.backup("before-settings"),
        "the old file is dropped once the Runner runs on the new one"
    );
}

#[test]
fn macos_keeps_the_old_file_while_the_runner_has_not_started() {
    // Only "new settings" and then the Runner gives up: the old file must still be there to go back to.
    let mut events = vec![NEW_SETTINGS];
    events.extend(std::iter::repeat_n("", 5));
    events.push(GAVE_UP);
    let mac = mac(&events);
    let output = mac.macos();
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    let gave_up = last(&output);
    assert!(
        gave_up.starts_with("waiting gave up: ") && gave_up.contains("new settings were not taken up"),
        "{}",
        said(&output)
    );
    assert!(mac.backup("before-settings"), "{}", said(&output));
}

#[test]
fn macos_puts_the_file_back_when_no_runner_could_start_on_it() {
    let mac = mac(&[NEW_SETTINGS, UNUSABLE]);
    let output = mac.macos();
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    let line = last(&output);
    assert!(
        line.starts_with("not changed: the Runner would not start on the new file: ")
            && line.ends_with("why=bad; the file went back"),
        "{}",
        said(&output)
    );
    assert!(mac.settings_now().get("macos").is_none(), "the old file is back");
}

#[test]
fn macos_says_where_to_allow_the_store_when_it_does_not_answer() {
    let mac = mac(&[NEW_SETTINGS, STARTS, "", MACOS_ASKS]);
    let output = mac.macos();
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(
        out.contains("the Runner started again, but offers no macOS jobs"),
        "{}",
        said(&output)
    );
    assert_eq!(
        last(&output),
        "allow codefusion-runner at the Mac's screen (System Settings, Privacy & Security, Files and Folders)"
    );
}

#[test]
fn docker_waits_past_the_new_settings_line_for_the_runner_to_start() {
    let mac = mac(&[NEW_SETTINGS, DRAINING, "", STARTS]);
    let output = mac.docker();
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert!(
        last(&output).starts_with("done: the Runner started again on image image-2026.12.02-1"),
        "{}",
        said(&output)
    );
    // Three minutes: the "new settings" line alone is not a start.
    let log = fs::read_to_string(&mac.log).unwrap();
    assert!(
        log.contains("the Runner starts version=\"0.1.0+912a6ed9bf6e\""),
        "it waited for the start: {log}"
    );
    assert!(!mac.backup("before-docker"));
}

#[test]
fn docker_keeps_the_old_file_while_the_runner_has_not_started() {
    let mac = mac(&[NEW_SETTINGS, "", "", GAVE_UP]);
    let output = mac.docker();
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    let gave_up = last(&output);
    assert!(
        gave_up.starts_with("waiting gave up: ") && gave_up.contains("new settings were not taken up"),
        "{}",
        said(&output)
    );
    assert!(mac.backup("before-docker"), "{}", said(&output));
}

#[test]
fn docker_puts_the_file_back_when_no_runner_could_start_on_it() {
    let mac = mac(&[NEW_SETTINGS, UNUSABLE]);
    let output = mac.docker();
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert!(
        last(&output).starts_with("not changed: the Runner would not start on the new file, which went back"),
        "{}",
        said(&output)
    );
    assert_eq!(
        mac.settings_now()["image"],
        "image-2026.11.01-1",
        "the old file is back"
    );
}

#[test]
fn docker_reads_no_repos_from_an_older_plutil_that_says_why_on_standard_output() {
    let mac = mac_with(&[NEW_SETTINGS, STARTS], serde_json::json!({}), true);
    let output = mac.docker();
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert_eq!(
        last(&output),
        r#"done: the Runner started again on image image-2026.12.02-1, docker_repos ["codefusion-cc/bigusson-presta","codefusion-cc/runner-first-job"], repos every private one"#,
        "{}",
        said(&output)
    );
    assert!(
        mac.settings_now().get("repos").is_none(),
        "no `repos` serves every private repository and stays so: {}",
        said(&output)
    );
}

#[test]
fn docker_adds_its_repositories_to_a_list_that_narrows_the_served_ones() {
    let mac = mac_with(
        &[NEW_SETTINGS, STARTS],
        serde_json::json!({"repos": ["codefusion-cc/heimforge", "codefusion-cc/runner-first-job"]}),
        false,
    );
    let output = mac.docker();
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert!(
        last(&output).ends_with(
            r#"repos ["codefusion-cc/heimforge","codefusion-cc/runner-first-job","codefusion-cc/bigusson-presta"]"#
        ),
        "{}",
        said(&output)
    );
    assert_eq!(
        mac.settings_now()["repos"],
        serde_json::json!([
            "codefusion-cc/heimforge",
            "codefusion-cc/runner-first-job",
            "codefusion-cc/bigusson-presta"
        ]),
        "{}",
        said(&output)
    );
}

#[test]
fn settings_sets_and_removes_keys_and_waits_for_the_runner_to_start() {
    let mac = mac_with(
        &[NEW_SETTINGS, DRAINING, "", STARTS],
        serde_json::json!({"disk_hold_gb": 25, "docker_max_jobs": 2}),
        false,
    );
    let output = mac.settings(&[
        "disk_stop_gb=10",
        "job_disk_gb=24",
        "docker_max_jobs=",
        r#"labels=["cf-macos","cf-ops"]"#,
    ]);
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert_eq!(
        last(&output),
        r#"done: the Runner started again on disk_stop_gb=10 job_disk_gb=24 docker_max_jobs= labels=["cf-macos","cf-ops"]"#
    );
    let settings = mac.settings_now();
    assert_eq!(settings["disk_stop_gb"], 10);
    assert_eq!(settings["job_disk_gb"], 24);
    assert_eq!(settings["disk_hold_gb"], 25, "what is not named stays");
    assert!(
        settings.get("docker_max_jobs").is_none(),
        "an empty value removes the key"
    );
    assert_eq!(settings["labels"], serde_json::json!(["cf-macos", "cf-ops"]));
    assert!(!mac.backup("before-settings") && !mac.backup("next"));
}

#[test]
fn settings_the_runner_refuses_change_nothing() {
    // Only the new file is one the Runner refuses: the live one has no disk_stop_gb.
    let mac = mac(&[NEW_SETTINGS, STARTS]);
    let before = fs::read(&mac.config).unwrap();
    let output = mac.settings(&["disk_stop_gb=30"]);
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    let out = String::from_utf8_lossy(&output.stdout);
    assert!(
        out.contains("not changed: the Runner refused the new settings:"),
        "{}",
        said(&output)
    );
    assert_eq!(last(&output), "disk_stop_gb: above disk_hold_gb");
    assert_eq!(fs::read(&mac.config).unwrap(), before);
    assert!(!mac.backup("next"));
}

#[test]
fn settings_refuses_what_is_no_setting_before_it_reads_anything() {
    for pairs in [
        &[][..],
        &["disk_stop_gb"][..],
        &["=10"][..],
        &["Disk=1"][..],
        &["job disk=1"][..],
        &["macos..cpus=1"][..],
        &["a;b=1"][..],
        &["job_disk_gb=24", "x"][..],
    ] {
        let mac = mac(&[]);
        let before = fs::read(&mac.config).unwrap();
        let output = mac.settings(pairs);
        assert_eq!(output.status.code(), Some(1), "{pairs:?}: {}", said(&output));
        let out = String::from_utf8_lossy(&output.stdout);
        assert!(
            out.starts_with("no settings") || out.starts_with("not a setting"),
            "{pairs:?} is refused before the Runner is asked anything: {}",
            said(&output)
        );
        assert_eq!(fs::read(&mac.config).unwrap(), before, "{pairs:?}");
    }
}

#[test]
fn settings_refuses_a_value_that_is_no_json() {
    let mac = mac(&[]);
    let before = fs::read(&mac.config).unwrap();
    let output = mac.settings(&["job_disk_gb=24", "labels=[cf-macos"]);
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert!(
        last(&output).starts_with("not changed: cannot set labels=[cf-macos: "),
        "{}",
        said(&output)
    );
    assert_eq!(fs::read(&mac.config).unwrap(), before);
    assert!(!mac.backup("next"));
}

#[test]
fn settings_that_remove_macos_wait_only_for_the_start() {
    // Without macOS settings the Runner says nothing about macOS jobs: removing them must not wait for that line.
    let mac = mac_with(
        &[NEW_SETTINGS, STARTS],
        serde_json::json!({"macos": {"image": "macos-1", "cpus": 4}}),
        false,
    );
    let output = mac.settings(&["macos="]);
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert_eq!(last(&output), "done: the Runner started again on macos=");
    assert!(mac.settings_now().get("macos").is_none());
    assert!(!mac.backup("before-settings"));
}

#[test]
fn settings_into_macos_wait_for_the_runner_to_say_it_offers_macos_jobs() {
    let mac = mac_with(
        &[NEW_SETTINGS, STARTS, "", MACOS_RUNS],
        serde_json::json!({"macos": {"image": "macos-2026.12.02-25G83-5", "cpus": 4}}),
        false,
    );
    let output = mac.settings(&["macos.cpus=8"]);
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert_eq!(
        last(&output),
        "done: the Runner started again and offers cf-macos-gpu with macos-2026.12.02-25G83-5 (8 CPUs)"
    );
    assert_eq!(mac.settings_now()["macos"]["cpus"], 8);
}

#[test]
fn settings_into_a_key_that_is_not_there_change_nothing() {
    let mac = mac(&[NEW_SETTINGS, STARTS]);
    let before = fs::read(&mac.config).unwrap();
    let output = mac.settings(&["macos.cpus=8"]);
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert!(
        last(&output).starts_with("not changed: cannot set macos.cpus=8: "),
        "{}",
        said(&output)
    );
    assert_eq!(fs::read(&mac.config).unwrap(), before);
    assert!(!mac.backup("next"));
}

#[test]
fn settings_the_file_already_holds_change_nothing_and_end_at_once() {
    // The same settings again change nothing the Runner reads; waiting for it would put the file back and blame the
    // Runner. plutil writes keys in no set order, so the second run's file would differ in bytes.
    let mac = mac(&[NEW_SETTINGS, STARTS]);
    let first = mac.settings(&["disk_stop_gb=10"]);
    assert_eq!(
        last(&first),
        "done: the Runner started again on disk_stop_gb=10",
        "{}",
        said(&first)
    );
    let before = fs::read(&mac.config).unwrap();
    let log = fs::read(&mac.log).unwrap();
    let again = mac.settings(&["disk_stop_gb=10"]);
    assert_eq!(again.status.code(), Some(0), "{}", said(&again));
    assert_eq!(last(&again), "unchanged: the file already holds disk_stop_gb=10");
    assert_eq!(fs::read(&mac.config).unwrap(), before);
    assert!(!mac.backup("next") && !mac.backup("before-settings"));
    assert_eq!(fs::read(&mac.log).unwrap(), log, "no wait began");
}

#[test]
fn settings_never_put_back_over_a_file_that_changed_since() {
    let newer = r#"{"machine":"mini-vm","image":"image-2026.11.01-1","max_jobs":1}"#;
    let mac = mac(&[&format!("{OTHER_WRITES}{newer}"), UNUSABLE]);
    let output = mac.settings(&["disk_stop_gb=10"]);
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    let line = last(&output);
    assert!(
        line.starts_with("the Runner would not start on the new file: ")
            && line.contains(
                "the file changed again since the swap (a person, the App key's take-out or an older Runner?), so it stays"
            ),
        "{}",
        said(&output)
    );
    assert_eq!(
        fs::read_to_string(&mac.config).unwrap(),
        newer,
        "the newer file stays"
    );
    assert!(mac.backup("before-settings"), "the one before is kept");
}

#[test]
fn settings_never_swap_over_a_file_that_changed_while_they_ran() {
    let newer = r#"{"machine":"mini-vm","image":"image-2026.11.01-1","max_jobs":1}"#;
    let mac = mac(&[NEW_SETTINGS, STARTS]);
    fs::write(
        mac.log.parent().unwrap().parent().unwrap().join("other-writes"),
        newer,
    )
    .unwrap();
    let output = mac.settings(&["disk_stop_gb=10"]);
    assert_eq!(output.status.code(), Some(1), "{}", said(&output));
    assert_eq!(
        last(&output),
        "not changed: the file changed while this ran (a person, the App key's take-out or an older Runner?); run it again"
    );
    assert_eq!(fs::read_to_string(&mac.config).unwrap(), newer);
    assert!(!mac.backup("next") && !mac.backup("before-settings"));
}

/// The console's own settings win over the file's: each key given that they hold is said, with the console's value and
/// the new file's, and the console's file is never written. A key the console does not hold is not named.
#[test]
fn settings_say_each_key_given_that_the_consoles_own_settings_hold() {
    let host = mac_with(&[NEW_SETTINGS, STARTS], serde_json::json!({"max_jobs": 3}), false);
    let console = host.console_file();
    let held = r#"{"max_jobs": 2, "idle_minutes": 20}"#;
    fs::write(&console, held).unwrap();
    let output = host.settings(&["max_jobs=4", "disk_stop_gb=10"]);
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout
        .lines()
        .filter(|line| line.contains("the console set"))
        .collect();
    assert_eq!(
        lines,
        ["max_jobs: the console set 2; the host's 4 applies once the console clears it"],
        "{}",
        said(&output)
    );
    assert_eq!(
        last(&output),
        "done: the Runner started again on max_jobs=4 disk_stop_gb=10"
    );
    assert_eq!(
        fs::read_to_string(&console).unwrap(),
        held,
        "the console's file is never written"
    );
    assert_eq!(
        host.settings_now()["max_jobs"],
        4,
        "the file takes it all the same"
    );

    // A console file no Runner can read is said, never a reason to stop.
    for unread in [
        "{\"max_jobs\": 2",
        "",
        "{\"max_jobs\": 2}\n{\"max_jobs\": 3}",
        "[1]",
        "null",
    ] {
        let broken = mac(&[NEW_SETTINGS, STARTS]);
        fs::write(broken.console_file(), unread).unwrap();
        let output = broken.settings(&["disk_stop_gb=10"]);
        assert_eq!(output.status.code(), Some(0), "{unread:?}: {}", said(&output));
        assert!(
            String::from_utf8_lossy(&output.stdout).contains(
                "the console's settings are no JSON object; the Runner keeps them aside when it starts"
            ),
            "{unread:?}: {}",
            said(&output)
        );
    }

    // Without a console file nothing is said of it.
    let bare = mac(&[NEW_SETTINGS, STARTS]);
    let output = bare.settings(&["max_jobs=4"]);
    assert_eq!(output.status.code(), Some(0), "{}", said(&output));
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("console"),
        "{}",
        said(&output)
    );
}
