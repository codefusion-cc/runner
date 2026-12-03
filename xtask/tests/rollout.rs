//! `scripts/macos-rollout-mac.sh` and `scripts/docker-rollout-mac.sh` swap the Runner's settings file and read its log
//! until the Runner started again on it. The log lines are the Runner's own; each minute the script waits, the fake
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

/// A Mac with a Runner installed: its launchd file, settings file, state folder and log, and a `PATH` whose `sleep`
/// adds the next of `events` to the log (one per call; an empty one adds nothing) and whose `curl` writes empty files.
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
        "#!/bin/bash\ncase $1 in\n  version) echo 'codefusion-runner 0.1.0+test';;\n  help) echo '  macos-image install <folder>'; exit 1;;\n  check) [ ! -f \"$(dirname \"$0\")/../refuse\" ] || { echo 'disk_stop_gb: above disk_hold_gb'; exit 1; };;\n  *) exit 0;;\nesac\n",
    );
    let log = state.join("logs/runner.log");
    fs::write(&log, "2026-12-02T21:15:31Z INFO  codefusion_runner::service the Runner starts version=\"old\" machine=mini-vm\n").unwrap();
    let events_file = root.path().join("events");
    fs::write(&events_file, events.join("\n") + "\n").unwrap();
    executable(
        &bin.join("sleep"),
        &format!(
            "#!/bin/bash\nevents={events:?}\nline=$(head -1 \"$events\")\ntail -n +2 \"$events\" > \"$events.rest\" && mv \"$events.rest\" \"$events\"\n[ -z \"$line\" ] || printf '%s\\n' \"$line\" >> {log:?}\n",
            events = events_file.to_str().unwrap(),
            log = log.to_str().unwrap(),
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

    /// The Runner's `check` refuses every file from now on.
    fn refuse(&self) {
        fs::write(self.log.parent().unwrap().parent().unwrap().join("refuse"), "").unwrap();
    }

    fn docker(&self) -> Output {
        self.run("docker-rollout-mac.sh", &["image-2026.12.02-1"])
    }

    fn settings_now(&self) -> serde_json::Value {
        serde_json::from_slice(&fs::read(&self.config).unwrap()).unwrap()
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
    assert!(
        last(&output).starts_with("not changed: the Runner would not start on the new file, which went back"),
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
    let mac = mac(&[NEW_SETTINGS, STARTS]);
    mac.refuse();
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
        last(&output).starts_with("not changed: labels=[cf-macos is no JSON value"),
        "{}",
        said(&output)
    );
    assert_eq!(fs::read(&mac.config).unwrap(), before);
    assert!(!mac.backup("next"));
}
