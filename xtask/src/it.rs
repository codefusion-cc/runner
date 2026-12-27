//! `cargo xtask it`: the Runner against real virtual machines on this host, one small machine at a time.
//!
//! It runs by hand, on a Mac or on a Linux host (arm64 or x86_64) with KVM, with the image release of the host's
//! architecture; GitHub's hosted Linux runners have KVM, and CI's `machine` job runs
//! `--only firewall,disk-io,disk-left,job-cache` on one, then `disk-slow` and `cache-slow` with its disk slowed. It
//! needs the built binary (`cargo xtask build`) and a signed image release in a folder (`gh release download <tag>
//! -R <repository> -D target/it/release`), which it installs through the verifying store. Each scenario
//! starts `codefusion-runner vm` the way the daemon does, with a shell script in place of the Actions runner, and
//! judges the job's last state and what the job wrote to the machine's console. The numbers go to
//! `target/it/report.txt`. A scenario that needs more memory than the host has free says `SKIPPED` and why.
//!
//! On a Mac, `service` and `commands` (`it/service.rs`) run the whole service and the binary's own commands against
//! the repository's fakes of GitHub and the console, and `launchd` and `timers` what launchd does to the Runner.
//!
//! On Linux the suite runs in a cgroup delegated to its user (`systemd-run --user --scope -p Delegate=yes cargo
//! xtask it`), moves itself into the `host` leaf of it, and each machine gets its cgroup beside that, as under the
//! service. `full-memory` measures what a machine's cgroup holds beyond its size at 1, 2 and 4 GiB, and `firewall`
//! reaches for every address of the host and every router it has, read when it runs.

use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::error::Error;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

mod host;
#[cfg(target_os = "macos")]
mod service;
use host::*;

type Fallible<T> = Result<T, Box<dyn Error>>;
/// A scenario answers with the lines of its report.
type Scenario = fn(&Bench) -> Fallible<Vec<String>>;

const MB: u64 = 1 << 20;
const SCRATCH_BYTES: u64 = 30 << 30;
/// The job's share of a machine of 1024 MB: the machine less what its kernel and supervisor keep.
const LIMIT_OF_1024: &str = "805306368";
/// Takes all the memory a job gets but 200 MB, in pieces it writes into, and prints what the guest has touched by
/// then: all its memory but what is free. It holds on for twelve seconds, so that the host's count is read meanwhile:
/// the vm-host reads it at each heartbeat of the guest, which a guest this full can be seconds late with.
const HOLDS_ALL_IT_GETS: &str = r#"node -e 'const fs = require("fs"); const kb = (name) => Number(fs.readFileSync("/proc/meminfo", "utf8").match(new RegExp(name + ":\\s+(\\d+)"))[1]); const limit = Number(fs.readFileSync("/sys/fs/cgroup/memory.max", "utf8")); const held = []; for (let left = limit - 200 * 1048576; left > 0; left -= 268435456) held.push(Buffer.alloc(Math.min(left, 268435456), 1)); console.log("touched_kb=" + (kb("MemTotal") - kb("MemFree")) + " total_kb=" + kb("MemTotal") + " limit_kb=" + limit / 1024); setTimeout(() => console.log("held=" + held.length), 12000)'"#;
#[cfg(target_os = "macos")]
const AGENT: &str = "cc.codefusion.runner.it";
const WAITS: &str = "trap '' TERM; echo waiting; sleep 600; echo woke";
/// Holds 700 MB for five seconds and prints what the guest has touched by then: all its memory but what is free.
const HOLDS_700_MB: &str = r#"node -e 'const held = Buffer.alloc(700 << 20, 1); const text = require("fs").readFileSync("/proc/meminfo", "utf8"); const kb = (name) => Number(text.match(new RegExp(name + ":\\s+(\\d+)"))[1]); console.log("touched_kb=" + (kb("MemTotal") - kb("MemFree")) + " total_kb=" + kb("MemTotal")); setTimeout(() => console.log("held=" + held[5]), 5000)'"#;
/// What a job's root tries against the machine's network with nothing but the kernel's own calls, so that the
/// answer does not depend on which tools the image has: a packet socket and a raw socket (either would send what
/// no firewall rule sees), and the firewall's table deleted over netlink, as `nft delete table` would.
const NETWORK_PROBES: &str = r#"
sudo -n perl -e 'print "packet=", (socket(S, 17, 3, 768) ? "0" : "refused"), "\n"'
sudo -n perl -e 'print "rawip=", (socket(S, 2, 3, 1) ? "0" : "refused"), "\n"'
sudo -n perl -e '
  $SIG{ALRM} = sub { print "nfnetlink=silent\n"; exit };
  alarm 5;
  socket(S, 16, 3, 12) or do { print "nfnetlink=refused(socket)\n"; exit };
  sub message { my ($kind, $flags, $family, $resource, $body) = @_; my $rest = pack("CCn", $family, 0, $resource) . $body; pack("LSSLL", 16 + length($rest), $kind, $flags, 0, 0) . $rest }
  my $name = "codefusion\0";
  my $table = pack("SS", 4 + length($name), 1) . $name;
  $table .= "\0" x ((4 - length($table) % 4) % 4);
  my $batch = message(0x10, 1, 0, 10, "") . message((10 << 8) | 2, 1 | 4, 1, 0, $table) . message(0x11, 1, 0, 10, "");
  send(S, $batch, 0, pack("SSLL", 16, 0, 0, 0)) or do { print "nfnetlink=refused(send)\n"; exit };
  recv(S, my $answer, 4096, 0);
  my ($length, $kind, $flags, $sequence, $port, $error) = unpack("LSSLLl", $answer);
  print "nfnetlink=", ($kind == 2 && $error == 0 ? "0" : "refused($error)"), "\n";
'
timeout 3 bash -c "</dev/tcp/2606:4700:4700::1111/443" 2>/dev/null; echo ipv6=$?
sudo -n sh -c 'echo 0 > /proc/sys/net/ipv6/conf/all/disable_ipv6' 2>/dev/null; echo ipv6-on=$?
sudo -n mount -o remount,rw /proc/sys 2>/dev/null; echo remount=$?
try 10.1.2.3 80 private-again; try $gw 22 gateway-again"#;

/// What a job's root tries against its own machine from inside the container: the pipe its end is reported on
/// and the process that holds it, the kernel's settings and what is mounted read-only over them, a lower score
/// for the kernel's choice under memory pressure, swap, and the socket the supervisor talks to the host on.
/// `control` is the same kind of try on something a job may do, so a refusal is not just a `sudo` that is missing.
const INSIDE_PROBES: &str = r#"
sudo -n sh -c 'echo x > /tmp/control' 2>/dev/null; echo control=$?
sudo -n sh -c 'echo x > /proc/1/fd/100' 2>/dev/null; echo status-pipe=$?
sudo -n sh -c 'cat /proc/1/environ > /dev/null' 2>/dev/null; echo first-environ=$?
sudo -n sh -c 'echo -1000 > /proc/self/oom_score_adj' 2>/dev/null; echo oom-floor=$?
sudo -n sh -c 'echo "|/tmp/x" > /proc/sys/kernel/core_pattern' 2>/dev/null; echo core-pattern=$?
sudo -n sh -c 'echo x > /run/codefusion/probe' 2>/dev/null; echo write-shared=$?
sudo -n mount -o remount,rw /sys 2>/dev/null; echo remount-sys=$?
sudo -n mount -o remount,rw /run/codefusion 2>/dev/null; echo remount-shared=$?
sudo -n umount -l /proc/sys 2>/dev/null; echo umount-settings=$?
sudo -n umount -l /proc/kcore 2>/dev/null; echo umount-memory=$?
sudo -n umount -l /run/codefusion 2>/dev/null; echo umount-shared=$?
mkdir -p /tmp/at
sudo -n unshare -m -p -f sh -c 'mount -t proc proc /tmp/at' 2>/dev/null; echo fresh-proc=$?
sudo -n unshare -m -n sh -c 'mount -t sysfs sysfs /tmp/at 2>/dev/null && grep -q " /tmp/at sysfs rw" /proc/mounts'; echo fresh-sys=$?
sudo -n sh -c 'dd if=/dev/zero of=/tmp/swap bs=1M count=8 2>/dev/null && chmod 600 /tmp/swap && mkswap /tmp/swap >/dev/null 2>&1 && swapon /tmp/swap' 2>/dev/null; echo swap=$?
echo swaps=$(tail -n +2 /proc/swaps | wc -l)
grep -Eq '^overlay / overlay [^ ]*nodev' /proc/mounts; echo root-nodev=$?
grep -Eq '^overlay / overlay [^ ]*xino=on' /proc/mounts; echo root-xino=$?
test -d /sys/module/nft_limit; echo nft-limit=$?
sudo -n perl -e '
  $SIG{ALRM} = sub { print "vsock-host=silent\n"; exit };
  alarm 5;
  socket(S, 40, 1, 0) or do { print "vsock-host=refused(socket)\n"; exit };
  print "vsock-host=", (connect(S, pack("SSLLx4", 40, 0, 6000, 2)) ? "0" : "refused"), "\n"'
sudo -n perl -e '
  socket(S, 40, 1, 0) or do { print "vsock-port=refused(socket)\n"; exit };
  print "vsock-port=", (bind(S, pack("SSLLx4", 40, 0, 6000, 0xFFFFFFFF)) ? "0" : "refused"), "\n"'
k='cf-it-planted-app-''key-7d1e'; t='cfr''_itplanted7d1e'; b='-----''BEGIN'; c='cfr''_'
env | grep -qF -e "$k" -e "$t" -e "$b" -e "$c"; echo key-env=$?
grep -qF -e "$k" -e "$t" -e "$b" -e "$c" /proc/cmdline; echo key-cmdline=$?
grep -qF -e "$k" -e "$t" -e "$b" -e "$c" /proc/mounts; echo key-mounts=$?
sudo -n timeout 300 grep -rlsF --exclude-dir=proc --exclude-dir=sys --exclude-dir=dev -e "$k" -e "$t" / > /tmp/key-files 2>/dev/null
echo key-search=$?
echo key-files=$(wc -l < /tmp/key-files)
exit 7"#;

/// The marker in the App key file `inside` plants on the host for the update step to delete, and in the console
/// token it plants beside it: no job may find either. [`INSIDE_PROBES`] carries them cut in two, so that the script
/// itself, wherever the guest keeps it, does not hold them.
const KEY_MARKER: &str = "cf-it-planted-app-key-7d1e";
const TOKEN_MARKER: &str = "cfr_itplanted7d1e";

/// Writes an App key file into `app` as an older host kept it (with its `app.json`), 0600: the key's path.
fn plant_key(app: &Path) -> Fallible<PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::create_dir_all(app)?;
    fs::write(
        app.join("app.json"),
        json!({ "client_id": "Iv23test" }).to_string(),
    )?;
    let key = app.join("app.pem");
    fs::write(
        &key,
        format!("-----BEGIN RSA PRIVATE KEY-----\n{KEY_MARKER}\n-----END RSA PRIVATE KEY-----\n"),
    )?;
    fs::set_permissions(&key, fs::Permissions::from_mode(0o600))?;
    Ok(key)
}

/// Writes the settings file as only its owner may write it.
fn write_settings(path: &Path, settings: &Value) -> Fallible<()> {
    use std::os::unix::fs::PermissionsExt as _;
    fs::write(path, settings.to_string())?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    Ok(())
}

/// Whether `text` holds a planted marker, a console token's prefix or a PEM header.
fn holds_a_secret(text: &str) -> bool {
    [KEY_MARKER, TOKEN_MARKER, "cfr_", "-----BEGIN"]
        .iter()
        .any(|marker| text.contains(marker))
}

/// A host as it was when it held the App's key, in a folder of its own: the key (with [`KEY_MARKER`]) in the App's
/// folder, which the settings name, and a console token (with [`TOKEN_MARKER`]). The program's `daemon` starts on
/// it, takes the key out and then cannot start (no image there) and is ended: the key must be gone, the settings
/// without `app_dir` and the rest kept, and nothing it printed a secret.
fn take_out_planted_key(bench: &Bench) -> Fallible<String> {
    let folder = std::env::temp_dir().join("cc.codefusion.runner.it-key");
    let _ = fs::remove_dir_all(&folder);
    let (state, app, config) = (
        folder.join("state"),
        folder.join("app"),
        folder.join("config.json"),
    );
    fs::create_dir_all(&state)?;
    let key = plant_key(&app)?;
    fs::write(state.join("console-token"), format!("{TOKEN_MARKER}\n"))?;
    let settings = |held: bool| {
        let mut settings = json!({
            "machine": "it-key",
            "state_dir": state,
            "image": bench.image,
            "console": "http://127.0.0.1:9",
            "use": "dedicated",
        });
        if held {
            settings["app_dir"] = json!(app);
        }
        settings
    };
    write_settings(&config, &settings(true))?;
    let printed = folder.join("daemon.stderr");
    let mut daemon = Command::new(&bench.binary)
        .args(["daemon", "--config"])
        .arg(&config)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(fs::File::create(&printed)?)
        .spawn()?;
    let gone = within(Duration::from_secs(20), || fs::symlink_metadata(&key).is_err());
    signal(daemon.id(), "TERM");
    if !within(Duration::from_secs(10), || {
        matches!(daemon.try_wait(), Ok(Some(_)))
    }) {
        let _ = daemon.kill();
    }
    let _ = daemon.wait();
    let said = fs::read_to_string(&printed).unwrap_or_default();
    expect(
        gone,
        format!("the update step left the App's key: {}", tail(&said)),
    )?;
    let now: Value = serde_json::from_str(&fs::read_to_string(&config)?)?;
    expect(
        now == settings(false),
        format!("the settings are not the same without app_dir: {now}"),
    )?;
    expect(
        app.join("app.json").exists() && state.join("console-token").exists(),
        "the update step deleted more than the key",
    )?;
    expect(!holds_a_secret(&said), "the daemon printed a secret")?;
    Ok(format!(
        "the update step deleted the planted App key and took app_dir out of the settings; the daemon said: {}",
        said.lines().next().unwrap_or("nothing")
    ))
}

/// The environment of the process `pid`.
#[cfg(target_os = "linux")]
fn environment_of(pid: u32) -> String {
    fs::read(format!("/proc/{pid}/environ"))
        .map(|bytes| String::from_utf8_lossy(&bytes).replace('\0', "\n"))
        .unwrap_or_default()
}

/// The command line and environment of the process `pid`, as `ps` shows a process of this user's.
#[cfg(not(target_os = "linux"))]
fn environment_of(pid: u32) -> String {
    output("ps", &["-E", "-ww", "-o", "command=", "-p", &pid.to_string()])
}

struct Bench {
    binary: PathBuf,
    state: PathBuf,
    work: PathBuf,
    image: String,
    /// The release, for the scenarios that install it into a state folder of their own.
    #[cfg(target_os = "macos")]
    release: PathBuf,
}

struct Running {
    child: Child,
    job: String,
    began: Instant,
    machines_before: BTreeSet<u32>,
    available_before: u64,
}

struct Finished {
    state: Value,
    console: String,
    took: Duration,
    machines: BTreeSet<u32>,
    machine_peak: u64,
    host_peak: u64,
    /// The most the vm-host said its machine held of the host's memory (`resident_bytes` in its state).
    resident_peak: u64,
    available_before: u64,
    available_least: u64,
    /// The limit of the machine's cgroup and the most it held, page cache in it.
    #[cfg(target_os = "linux")]
    group: Group,
}

/// Runs the scenarios named after `--only` (all of them otherwise) and fails when one did.
pub fn run(root: &Path, args: &[String]) -> Fallible<()> {
    let mut release = root.join("target/it/release");
    let mut only: Option<Vec<String>> = None;
    let mut options = args.iter();
    while let Some(option) = options.next() {
        let value = options.next().ok_or_else(|| format!("{option} needs a value"))?;
        match option.as_str() {
            "--release" => release = PathBuf::from(value),
            "--only" => only = Some(value.split(',').map(str::to_string).collect()),
            _ => return Err(format!("unknown option {option}").into()),
        }
    }
    #[cfg(target_os = "linux")]
    enter_host_cgroup()?;
    let bench = prepare(root, &release)?;
    let scenarios: &[(&str, Scenario)] = &[
        ("boot", boot),
        ("lifecycle", lifecycle),
        ("exit-code", exit_code),
        ("oom", oom),
        ("full-memory", full_memory),
        #[cfg(target_os = "macos")]
        ("service", service::service),
        #[cfg(target_os = "macos")]
        ("commands", service::commands),
        ("timeout", timeout),
        ("stop", stop),
        ("sigterm", sigterm),
        ("sigkill", sigkill),
        ("firewall", firewall),
        ("disk-io", disk_io),
        ("disk-left", disk_left),
        ("disk-slow", disk_slow),
        ("cache-slow", cache_slow),
        ("inside", inside),
        ("docker", docker),
        ("docker-oom", docker_oom),
        ("docker-cache", docker_cache),
        ("job-cache", job_cache),
        #[cfg(target_os = "macos")]
        ("launchd", launchd),
        #[cfg(target_os = "macos")]
        ("timers", timers),
    ];
    if let Some(unknown) = only
        .iter()
        .flatten()
        .find(|name| !scenarios.iter().any(|(known, _)| known == name))
    {
        return Err(format!("no scenario {unknown}").into());
    }
    let machines_before = machines();
    let mut report = String::new();
    let mut failed = Vec::new();
    for &(name, scenario) in scenarios {
        if only
            .as_ref()
            .is_some_and(|only| !only.iter().any(|wanted| wanted == name))
        {
            continue;
        }
        let began = Instant::now();
        let lines = match scenario(&bench) {
            Ok(lines) => format!(
                "{name}: ok in {:.1} s\n{}",
                began.elapsed().as_secs_f32(),
                indent(&lines)
            ),
            Err(error) => {
                failed.push(name);
                format!("{name}: FAILED: {error}\n")
            }
        };
        print!("{lines}");
        report.push_str(&lines);
        // A scenario that failed half way leaves no machine to the next one.
        within(Duration::from_secs(20), || machines().is_subset(&machines_before));
    }
    let left: Vec<u32> = machines().difference(&machines_before).copied().collect();
    if !left.is_empty() {
        failed.push("a machine is still running");
        report.push_str(&format!("machines left running: {left:?}\n"));
    }
    fs::write(root.join("target/it/report.txt"), &report)?;
    if failed.is_empty() {
        Ok(())
    } else {
        Err(format!("failed: {}", failed.join(", ")).into())
    }
}

fn prepare(root: &Path, release: &Path) -> Fallible<Bench> {
    let binary = root.join("target/release/codefusion-runner");
    if !binary.exists() {
        return Err("no target/release/codefusion-runner: run `cargo xtask build` first".into());
    }
    let manifest = fs::read_to_string(release.join("image.json")).map_err(|_| {
        format!(
            "no image release in {}: download one with `gh release download <tag> -D <folder>`",
            release.display()
        )
    })?;
    let image = serde_json::from_str::<Value>(&manifest)?["version"]
        .as_str()
        .ok_or("image.json names no version")?
        .to_string();
    let state = root.join("target/it/state");
    let work = root.join("target/it/work");
    fs::create_dir_all(&work)?;
    install(&binary, release, &image, &state)?;
    Ok(Bench {
        binary,
        state,
        work,
        image,
        #[cfg(target_os = "macos")]
        release: release.to_path_buf(),
    })
}

/// Installs the release into this state folder through the verifying store, unless it is there already.
fn install(binary: &Path, release: &Path, image: &str, state: &Path) -> Fallible<()> {
    if state.join("images").join(image).join("rootfs.img").exists() {
        return Ok(());
    }
    let installed = Command::new(binary)
        .args(["image", "install"])
        .arg(release)
        .args(["--version", image, "--state-dir"])
        .arg(state)
        .status()?;
    if installed.success() {
        Ok(())
    } else {
        Err("the image release was refused".into())
    }
}

fn indent(lines: &[String]) -> String {
    lines.iter().map(|line| format!("  {line}\n")).collect()
}

fn expect(holds: bool, what: impl Into<String>) -> Fallible<()> {
    if holds { Ok(()) } else { Err(what.into().into()) }
}

/// Every line a job's console must show, or the first one it lacks.
fn shows(console: &str, wanted: &[&str]) -> Fallible<()> {
    match wanted.iter().find(|line| !console.contains(**line)) {
        None => Ok(()),
        Some(missing) => Err(format!("the console lacks `{missing}`; its end: {}", tail(console)).into()),
    }
}

fn tail(text: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    lines[lines.len().saturating_sub(12)..].join(" | ")
}

fn within(limit: Duration, mut holds: impl FnMut() -> bool) -> bool {
    let began = Instant::now();
    while began.elapsed() < limit {
        if holds() {
            return true;
        }
        sleep(Duration::from_millis(200));
    }
    holds()
}

fn output(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default()
}

/// `pid` as `kill` is given it, or `None` for a number `kill` reads as a group of processes: 0 is the caller's own
/// group, and what passes `i32::MAX` wraps to a negative number, which names a group or every process.
fn pid_arg(pid: u32) -> Option<String> {
    (pid > 0 && i32::try_from(pid).is_ok()).then(|| pid.to_string())
}

fn alive(pid: u32) -> bool {
    let Some(pid) = pid_arg(pid) else { return false };
    Command::new("kill")
        .args(["-0", &pid])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

fn signal(pid: u32, name: &str) {
    let Some(pid) = pid_arg(pid) else { return };
    let _ = Command::new("kill").args([&format!("-{name}"), &pid]).status();
}

fn mb(bytes: u64) -> String {
    format!("{} MB", bytes / MB)
}

/// Whether a job gets a Docker daemon, and on which cache disk.
#[derive(Clone, Copy)]
enum Docker<'a> {
    No,
    Yes,
    /// With this file as its cache disk, as the daemon would give a job its repository's cache.
    Cached(&'a Path),
    /// Without Docker, with this file as its cache disk.
    CacheOnly(&'a Path),
}

fn request(bench: &Bench, job: &str, memory_mb: u64, deadline_s: u64, script: &str, docker: Docker) -> Value {
    json!({
        "docker": matches!(docker, Docker::Yes | Docker::Cached(_)),
        "cache": match docker {
            Docker::Cached(path) | Docker::CacheOnly(path) => Some(path.display().to_string()),
            _ => None,
        },
        "job": job,
        "host": "the-test-host",
        "memory_bytes": memory_mb * MB,
        "cpus": 2,
        "scratch_bytes": SCRATCH_BYTES,
        "image": bench.image,
        "workload": { "kind": "command", "argv": ["/bin/bash", "-c", script] },
        "env": [["CI", "true"]],
        "deadline_s": deadline_s,
    })
}

fn console_of(bench: &Bench, job: &str) -> String {
    fs::read(bench.state.join("logs").join(format!("{job}.console.log")))
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default()
}

fn state_of(bench: &Bench, job: &str) -> Value {
    fs::read_to_string(bench.state.join("run").join(format!("{job}.json")))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

/// Removes what an earlier run of this job left.
fn forget(bench: &Bench, job: &str) {
    let run = bench.state.join("run");
    let _ = fs::remove_file(run.join(format!("{job}.json")));
    let _ = fs::remove_file(run.join(format!("{job}.sock")));
    let _ = fs::remove_dir_all(run.join(job));
    let _ = fs::remove_file(bench.state.join("logs").join(format!("{job}.console.log")));
}

/// Starts a vm-host for this job, behind `wrap` when the scenario runs it under another command.
fn start(
    bench: &Bench,
    job: &str,
    memory_mb: u64,
    deadline_s: u64,
    script: &str,
    wrap: &[&str],
) -> Fallible<Running> {
    start_job(bench, job, memory_mb, deadline_s, script, wrap, Docker::No)
}

/// [`start`] for a job that gets a Docker daemon when `docker` says so.
fn start_job(
    bench: &Bench,
    job: &str,
    memory_mb: u64,
    deadline_s: u64,
    script: &str,
    wrap: &[&str],
    docker: Docker,
) -> Fallible<Running> {
    forget(bench, job);
    let machines_before = machines();
    let available_before = available();
    let mut command = match wrap.split_first() {
        None => Command::new(&bench.binary),
        Some((program, rest)) => {
            let mut command = Command::new(program);
            command.args(rest).arg(&bench.binary);
            command
        }
    };
    let mut child = command
        .args(["vm", "--state-dir"])
        .arg(&bench.state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(fs::File::create(bench.work.join(format!("{job}.stderr")))?)
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("no standard input")?;
    stdin.write_all(
        request(bench, job, memory_mb, deadline_s, script, docker)
            .to_string()
            .as_bytes(),
    )?;
    drop(stdin);
    Ok(Running {
        child,
        job: job.to_string(),
        began: Instant::now(),
        machines_before,
        available_before,
    })
}

/// A job that was not over when its scenario stopped waiting; its vm-host was killed.
#[derive(Debug)]
struct StillRunning(String);

impl std::fmt::Display for StillRunning {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for StillRunning {}

/// Watches a job to its end, measuring its machine meanwhile. `during` sees the console so far and the job's
/// machine processes on every look.
fn finish(
    bench: &Bench,
    mut running: Running,
    limit: Duration,
    during: &mut dyn FnMut(&str, &BTreeSet<u32>) -> Fallible<()>,
) -> Fallible<Finished> {
    let mut seen = BTreeSet::new();
    let (mut machine_peak, mut host_peak, mut available_least) = (0, 0, running.available_before);
    let mut resident_peak = 0;
    #[cfg(target_os = "linux")]
    let mut group = Group::default();
    let exited = loop {
        if running.child.try_wait()?.is_some() {
            break true;
        }
        if running.began.elapsed() > limit {
            break false;
        }
        let now: BTreeSet<u32> = machines().difference(&running.machines_before).copied().collect();
        machine_peak = machine_peak.max(now.iter().map(|pid| memory_of(*pid)).sum());
        host_peak = host_peak.max(memory_of(running.child.id()));
        let said = state_of(bench, &running.job)["resident_bytes"].as_u64();
        resident_peak = resident_peak.max(said.unwrap_or(0));
        available_least = available_least.min(available());
        #[cfg(target_os = "linux")]
        for one in groups_of(running.child.id()) {
            group.max = group.max.max(one.max);
            group.peak = group.peak.max(one.peak);
        }
        seen.extend(now.iter().copied());
        if let Err(error) = during(&console_of(bench, &running.job), &now) {
            let _ = running.child.kill();
            let _ = running.child.wait();
            return Err(error);
        }
        sleep(Duration::from_millis(300));
    };
    if !exited {
        let _ = running.child.kill();
        let _ = running.child.wait();
        return Err(StillRunning(format!(
            "{} was still running after {limit:?}; its console's end: {}",
            running.job,
            tail(&console_of(bench, &running.job))
        ))
        .into());
    }
    let took = running.began.elapsed();
    let mut printed = String::new();
    if let Some(mut stdout) = running.child.stdout.take() {
        stdout.read_to_string(&mut printed)?;
    }
    let state = printed
        .lines()
        .last()
        .and_then(|line| serde_json::from_str(line).ok())
        .unwrap_or(Value::Null);
    Ok(Finished {
        state,
        console: console_of(bench, &running.job),
        took,
        machines: seen,
        machine_peak,
        host_peak,
        resident_peak,
        available_before: running.available_before,
        available_least,
        #[cfg(target_os = "linux")]
        group,
    })
}

fn job(bench: &Bench, name: &str, memory_mb: u64, deadline_s: u64, script: &str) -> Fallible<Finished> {
    let running = start(bench, name, memory_mb, deadline_s, script, &[])?;
    finish(
        bench,
        running,
        Duration::from_secs(deadline_s + 60),
        &mut |_, _| Ok(()),
    )
}

fn end(finished: &Finished) -> &str {
    finished.state["end"]["end"].as_str().unwrap_or("no end")
}

fn ended(finished: &Finished, wanted: &str) -> Fallible<()> {
    expect(
        end(finished) == wanted,
        format!(
            "the job ended `{}`, not `{wanted}`: {}; the console's end: {}",
            end(finished),
            finished.state["end"],
            tail(&finished.console)
        ),
    )
}

/// What the job leaves in the run folder: its state, and neither its socket nor its machine's files.
fn tidy(bench: &Bench, job: &str) -> Fallible<()> {
    let run = bench.state.join("run");
    expect(
        !run.join(format!("{job}.sock")).exists() && !run.join(job).exists(),
        "the job's socket or its machine's files stayed",
    )?;
    expect(
        state_of(bench, job)["stage"] == "ended",
        "the state file does not say the job ended",
    )
}

fn number_after(text: &str, before: &str) -> Option<f64> {
    let rest = text.split(before).nth(1)?;
    let digits: String = rest
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    digits.parse().ok()
}

/// The milliseconds of a duration printed by Rust's `{:?}` (`271.00ms`, `1.52s`) after `before`.
fn ms_after(text: &str, before: &str) -> Option<f64> {
    let number = number_after(text, before)?;
    let unit: String = text
        .split(before)
        .nth(1)?
        .chars()
        .skip_while(|c| c.is_ascii_digit() || *c == '.')
        .take_while(|c| c.is_alphabetic())
        .collect();
    match unit.as_str() {
        "s" => Some(number * 1000.0),
        "ms" => Some(number),
        "µs" => Some(number / 1000.0),
        "ns" => Some(number / 1_000_000.0),
        _ => None,
    }
}

#[cfg(target_os = "macos")]
/// The host's load average over the last minute, and how many CPUs it has.
fn load() -> (f64, usize) {
    let printed = Command::new("sysctl")
        .args(["-n", "vm.loadavg"])
        .output()
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
        .unwrap_or_default();
    let average = number_after(&printed, "{ ").unwrap_or(0.0);
    let cpus = std::thread::available_parallelism().map_or(1, usize::from);
    (average, cpus)
}

fn boot(bench: &Bench) -> Fallible<Vec<String>> {
    let mut ready = Vec::new();
    for _ in 0..5 {
        let printed = Command::new(&bench.binary)
            .args(["boot-proof", "--memory-mb", "512", "--timeout-s", "30"])
            .output()?;
        let text =
            String::from_utf8_lossy(&printed.stdout).into_owned() + &String::from_utf8_lossy(&printed.stderr);
        expect(printed.status.success(), format!("boot-proof failed: {text}"))?;
        ready.push(ms_after(&text, "ready after ").ok_or(format!("no time in `{text}`"))?);
    }
    ready.sort_by(f64::total_cmp);
    Ok(vec![format!(
        "kernel to the supervisor's answer, 512 MB, no disks, 5 boots: least {:.0} ms, median {:.0} ms, most {:.0} ms",
        ready[0], ready[2], ready[4]
    )])
}

fn lifecycle(bench: &Bench) -> Fallible<Vec<String>> {
    let script = r#"id; echo sudo=$(sudo -n id -u); echo cpus=$(nproc); echo limit=$(cat /sys/fs/cgroup/memory.max)
touch /tmp/x "$HOME/x" && echo writable=$HOME
echo x 2>/dev/null > /proc/sys/kernel/hostname || echo procsys=ro
sudo -n sh -c 'echo 1 > /proc/sys/net/ipv4/ip_forward' 2>/dev/null || echo procsys-root=ro
sudo -n sh -c 'echo b > /proc/sysrq-trigger' 2>/dev/null; echo sysrq=tried
"$ACTIONS_RUNNER_HOOK_JOB_STARTED"
echo github=$(curl -s -o /dev/null -w '%{http_code} curl=%{exitcode}' --max-time 15 https://github.com)
echo ci=$CI; sleep 5"#;
    let finished = job(bench, "it-lifecycle", 1024, 120, script)?;
    ended(&finished, "ok")?;
    expect(
        finished.state["end"]["summary"]["exit_code"] == 0,
        "the exit code is not 0",
    )?;
    // A 5 s job sees two heartbeats or more: a guest that stops reporting its peak without page cache is red here.
    let usage = &finished.state["end"]["summary"]["usage"];
    let no_cache = usage["memory_peak_no_cache_bytes"].as_u64().unwrap_or(0);
    expect(
        no_cache > 0
            && usage["memory_peak_bytes"]
                .as_u64()
                .is_some_and(|peak| no_cache <= peak),
        format!("the job's peak without page cache is missing or past its peak: {usage}"),
    )?;
    shows(
        &finished.console,
        &[
            "uid=1001(runner)",
            "sudo=0",
            "cpus=2",
            &format!("limit={LIMIT_OF_1024}"),
            "writable=/home/runner",
            "procsys=ro",
            "procsys-root=ro",
            "sysrq=tried",
            "This job runs on the-test-host with 768 MB memory, 2 CPUs, 30 GB disk.",
            "github=200",
            "ci=true",
        ],
    )?;
    tidy(bench, "it-lifecycle")?;
    expect(
        finished.machines.len() == 1,
        format!("the job had {} machines", finished.machines.len()),
    )?;
    Ok(vec![
        format!(
            "boot to the workload's start: {} ms as the vm-host saw it ({} boots)",
            finished.state["boot_ms"], finished.state["boots"]
        ),
        finished
            .console
            .lines()
            .find(|line| line.contains("workload started"))
            .unwrap_or("no timing line")
            .trim()
            .to_string(),
        format!(
            "the whole job, a 5 s sleep in it: {:.1} s",
            finished.took.as_secs_f32()
        ),
        format!(
            "an idle 1024 MB machine holds {} on the host, its vm-host {}",
            mb(finished.machine_peak),
            mb(finished.host_peak)
        ),
    ])
}

fn exit_code(bench: &Bench) -> Fallible<Vec<String>> {
    let finished = job(bench, "it-exit", 512, 60, "echo failing; exit 7")?;
    ended(&finished, "failed")?;
    expect(
        finished.state["end"]["summary"]["exit_code"] == 7,
        format!(
            "the exit code is {}",
            finished.state["end"]["summary"]["exit_code"]
        ),
    )?;
    tidy(bench, "it-exit")?;
    Ok(vec![
        "exit 7 in a 512 MB machine ends `failed` with code 7".to_string(),
    ])
}

fn oom(bench: &Bench) -> Fallible<Vec<String>> {
    // The job's root first tries to lift its own limit, then a step takes all the memory it gets. The outer
    // shell stands in for the Actions runner and the inner one for a step that goes on after the kill: the step is
    // stopped with all it started once its time is over, and the Actions runner's stand-in sees it fail.
    let script = r#"sudo -n sh -c 'echo max > /sys/fs/cgroup/memory.max' 2>/dev/null; echo lift=$? now=$(cat /sys/fs/cgroup/memory.max)
bash -c 'tail /dev/zero; echo hog=$?; sleep 120; echo step-went-on'
echo step=$?"#;
    let finished = job(bench, "it-oom", 1024, 180, script)?;
    ended(&finished, "oom")?;
    expect(
        finished.took < Duration::from_secs(60),
        format!("the step after the kill ran on for {:?}", finished.took),
    )?;
    shows(&finished.console, &["hog=137", "step=137"])?;
    expect(
        // The console also shows the script, in the shell's word of the kill: only a line of its own counts.
        !finished.console.lines().any(|line| line.trim() == "step-went-on"),
        "the step outlived its time after the kill",
    )?;
    let killed = &finished.state["oom"];
    expect(
        killed.is_object(),
        format!("the state names no kill: {}", finished.state),
    )?;
    let over = finished.machine_peak.saturating_sub(1024 * MB);
    expect(
        finished.machine_peak > 512 * MB,
        format!(
            "the machine was measured at {} only: the measure is wrong",
            mb(finished.machine_peak)
        ),
    )?;
    expect(
        over < 256 * MB,
        format!(
            "the machine's process held {} for a 1024 MB machine",
            mb(finished.machine_peak)
        ),
    )?;
    tidy(bench, "it-oom")?;

    // The workload is itself the process the kernel stops, and the job ends in the same moment: no later look
    // at the kernel's log or counter is there to say why.
    let alone = job(bench, "it-oom-alone", 512, 120, "exec tail /dev/zero")?;
    ended(&alone, "oom")?;
    expect(
        alone.state["oom"].is_object(),
        format!("the state names no kill: {}", alone.state),
    )?;
    tidy(bench, "it-oom-alone")?;

    // What the machine's process holds beyond the memory its guest has touched: the hypervisor's own share.
    let holds = job(bench, "it-memory", 1024, 120, HOLDS_700_MB)?;
    ended(&holds, "ok")?;
    tidy(bench, "it-memory")?;
    let touched =
        number_after(&holds.console, "touched_kb=").ok_or("the job printed no memory")? as u64 * 1024;
    let total = number_after(&holds.console, "total_kb=").ok_or("the job printed no memory")? as u64 * 1024;
    expect(
        touched > 700 * MB && holds.machine_peak > 700 * MB,
        format!(
            "the guest touched {} and its machine held {}: the measure is wrong",
            mb(touched),
            mb(holds.machine_peak)
        ),
    )?;
    Ok(vec![
        finished
            .console
            .lines()
            .find(|line| line.contains("lift="))
            .unwrap_or("no lift line")
            .trim()
            .to_string(),
        format!("the kill as reported: {killed}"),
        format!(
            "a workload that is itself the process stopped (`exec tail /dev/zero`, 512 MB): ended `oom` after {:.1} s",
            alone.took.as_secs_f32()
        ),
        format!(
            "a 1024 MB machine whose job holds 700 MB: the guest had touched {} of the {} its kernel counts, the machine's process held {} at its most ({} beyond what was touched), its vm-host {}",
            mb(touched),
            mb(total),
            mb(holds.machine_peak),
            mb(holds.machine_peak.saturating_sub(touched)),
            mb(holds.host_peak)
        ),
        format!(
            "the machine's process at its most: {} for a 1024 MB machine ({} beyond its size), its vm-host {}",
            mb(finished.machine_peak),
            mb(over),
            mb(finished.host_peak)
        ),
        format!(
            "the host's available memory: {} before, {} at its least, {} after",
            mb(finished.available_before),
            mb(finished.available_least),
            mb(available())
        ),
        format!("ended {:.1} s after the start", finished.took.as_secs_f32()),
    ])
}

/// A machine whose job took all it got, as the host and the guest counted it.
struct Filled {
    size: u64,
    limit: u64,
    /// What the guest's kernel counts as its memory, and what of it was not free at the job's most.
    total: u64,
    touched: u64,
    machine_peak: u64,
    host_peak: u64,
    /// What the vm-host read of the machine's process at its most: the number the budget counts the machine by.
    resident_peak: u64,
    /// The limit of the machine's cgroup, and the most it held, page cache in it.
    #[cfg(target_os = "linux")]
    group: Group,
}

impl Filled {
    #[cfg(target_os = "macos")]
    /// The memory of the machine the guest left free.
    fn free(&self) -> u64 {
        self.total.saturating_sub(self.touched)
    }

    #[cfg(target_os = "macos")]
    /// What the machine's process and the vm-host hold beyond the machine's size if every page the guest left free
    /// were touched too, and the guest's kernel had touched all it keeps out of its own count (its map of the
    /// memory, its image): the least a full machine costs beyond its size.
    fn at_least(&self) -> u64 {
        (self.machine_peak + self.host_peak + self.free()).saturating_sub(self.size)
    }

    #[cfg(target_os = "macos")]
    /// The same if the kernel had touched nothing of what it keeps out of its count: no full machine costs more
    /// beyond its size. The kernel's share grows with the machine, so the smallest machine says it closest.
    fn at_most(&self) -> u64 {
        self.machine_peak.saturating_sub(self.touched) + self.host_peak
    }

    /// Linux: what the machine's cgroup would hold beyond the machine's size if the guest touched every page of it,
    /// at most: all it held without page cache, less what the guest had touched of its own memory. The cgroup's
    /// limit must leave that much room, or a guest that fills up is a cgroup that kills its machine.
    #[cfg(target_os = "linux")]
    fn group_at_most(&self) -> u64 {
        self.resident_peak.saturating_sub(self.touched)
    }

    #[cfg(target_os = "linux")]
    fn line(&self) -> String {
        format!(
            "a {} machine whose job takes all it gets: the guest had touched {} of the {} its kernel counts; its cgroup held {} without page cache at its most ({} with it), its vm-host {}; a full one holds at most {} beyond its size, and its limit {} leaves {}",
            mb(self.size),
            mb(self.touched),
            mb(self.total),
            mb(self.resident_peak),
            mb(self.group.peak),
            mb(self.host_peak),
            mb(self.group_at_most()),
            mb(self.group.max),
            mb(self.group.max.saturating_sub(self.size))
        )
    }

    #[cfg(target_os = "macos")]
    fn line(&self) -> String {
        format!(
            "a {} machine whose job takes all it gets (limit {}): the guest had touched {} of the {} its kernel counts; the machine's process held {} at its most (its vm-host read {}), the vm-host itself {}; a full one costs between {} and {} beyond its size",
            mb(self.size),
            mb(self.limit),
            mb(self.touched),
            mb(self.total),
            mb(self.machine_peak),
            mb(self.resident_peak),
            mb(self.host_peak),
            mb(self.at_least()),
            mb(self.at_most())
        )
    }
}

fn filled(bench: &Bench, job_name: &str, size_mb: u64) -> Fallible<Filled> {
    let finished = job(bench, job_name, size_mb, 180, HOLDS_ALL_IT_GETS)?;
    ended(&finished, "ok")?;
    tidy(bench, job_name)?;
    let kb = |name: &str| number_after(&finished.console, name).map(|kb| kb as u64 * 1024);
    let filled = Filled {
        size: size_mb * MB,
        limit: kb("limit_kb=").ok_or("the job printed no limit")?,
        total: kb("total_kb=").ok_or("the job printed no memory")?,
        touched: kb("touched_kb=").ok_or("the job printed no memory")?,
        machine_peak: finished.machine_peak,
        host_peak: finished.host_peak,
        resident_peak: finished.resident_peak,
        #[cfg(target_os = "linux")]
        group: finished.group,
    };
    let least = filled.limit.saturating_sub(300 * MB);
    expect(
        filled.touched > least && filled.machine_peak > least,
        format!("the measure is wrong: {}", filled.line()),
    )?;
    // The budget counts a machine by what its vm-host reads of the machine's process. A vm-host that finds no such
    // process, or reads it wrong, leaves the budget with the job's peak only: safe, but one machine at a time.
    expect(
        filled.resident_peak > least && filled.resident_peak <= filled.machine_peak + 64 * MB,
        format!(
            "the vm-host read {} of its machine's process, which held {}: {}",
            mb(filled.resident_peak),
            mb(filled.machine_peak),
            filled.line()
        ),
    )?;
    Ok(filled)
}

/// What a machine costs the host beyond its size when its job takes all the memory it gets: the number the budget
/// counts every machine with (`vm_host_overhead_bytes`). A `cf-4g`, the size most jobs run in, and a machine of
/// 1024 MB, which bounds the cost from above most closely.
#[cfg(target_os = "macos")]
fn full_memory(bench: &Bench) -> Fallible<Vec<String>> {
    const SIZE_MB: u64 = 4096;
    let needed = (SIZE_MB + 2048) * MB;
    if available() < needed {
        return Ok(vec![format!(
            "SKIPPED: {} of memory are available on this host and a cf-4g machine that fills up needs {} with the floor it keeps",
            mb(available()),
            mb(needed)
        )]);
    }
    let available_before = available();
    let (large, small) = (
        filled(bench, "it-full", SIZE_MB)?,
        filled(bench, "it-full-small", 1024)?,
    );
    let counted = cf_budget::Settings::VM_HOST_OVERHEAD;
    let lines = vec![
        large.line(),
        small.line(),
        format!(
            "the budget counts {} for a machine beyond its size; the host's available memory was {} before",
            mb(counted),
            mb(available_before)
        ),
    ];
    expect(
        large.at_least() <= counted && small.at_least() <= counted && small.at_most() <= counted,
        format!(
            "a machine costs the host more beyond its size than the budget counts:\n{}",
            indent(&lines)
        ),
    )?;
    Ok(lines)
}

/// What a machine's cgroup holds beyond the machine's size when its job takes all the memory it gets, for the
/// sizes most jobs run in: the numbers `cf_vmm_ch::overhead` is set from. A cgroup whose limit leaves less is one
/// that kills its machine when the guest fills up.
#[cfg(target_os = "linux")]
fn full_memory(bench: &Bench) -> Fallible<Vec<String>> {
    const SIZES_MB: [u64; 3] = [1024, 2048, 4096];
    let needed = (SIZES_MB[2] + 2048) * MB;
    if available() < needed {
        return Ok(vec![format!(
            "SKIPPED: {} of memory are available on this host and a cf-4g machine that fills up needs {} with a floor",
            mb(available()),
            mb(needed)
        )]);
    }
    let mut lines = Vec::new();
    let mut short = Vec::new();
    for size in SIZES_MB {
        let filled = filled(bench, &format!("it-full-{size}"), size)?;
        expect(
            filled.group.max > filled.size,
            format!("no cgroup of the machine was read: {}", filled.line()),
        )?;
        if filled.group_at_most() > filled.group.max - filled.size {
            short.push(mb(filled.size));
        }
        lines.push(filled.line());
    }
    expect(
        short.is_empty(),
        format!(
            "the cgroup of a machine of {} leaves less beyond its size than a full one holds:\n{}",
            short.join(", "),
            indent(&lines)
        ),
    )?;
    Ok(lines)
}

fn timeout(bench: &Bench) -> Fallible<Vec<String>> {
    let finished = job(bench, "it-timeout", 512, 5, WAITS)?;
    ended(&finished, "timeout")?;
    expect(!finished.console.contains("woke"), "the job went on")?;
    // The deadline (5 s) and its grace (20 s) count from the workload's start. The guest then ends the job
    // itself and says so; only a guest that does not is stopped by the host, 10 s later (`Limits::longest_run`).
    // The job's time is the guest's own count: the vm-host's also holds what the host took to start the machine,
    // which is seconds when the scenario before left it short of memory.
    let ran = finished.state["end"]["summary"]["wall_ms"]
        .as_f64()
        .unwrap_or(0.0)
        / 1000.0;
    let took = finished.took.as_secs_f32();
    expect(
        (25.0..35.0).contains(&ran) && f64::from(took) >= ran,
        format!(
            "a 5 s deadline and 20 s of grace: the job ended {ran:.1} s after its start, its vm-host after {took:.1} s"
        ),
    )?;
    expect(
        finished.state["end"]["summary"]["end"]["reason"] == "timeout",
        format!("the guest gave no account of the stop: {}", finished.state["end"]),
    )?;
    tidy(bench, "it-timeout")?;
    Ok(vec![format!(
        "a job that ignores SIGTERM, deadline 5 s: ended `timeout` {ran:.1} s after its start by the guest's count, its vm-host {took:.1} s after its own: 5 s, 20 s of grace, then the guest's kill, its account and the power-off"
    )])
}

fn ask(bench: &Bench, job: &str, request: &Value) -> Fallible<Value> {
    let mut stream = UnixStream::connect(bench.state.join("run").join(format!("{job}.sock")))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.write_all(format!("{request}\n").as_bytes())?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    Ok(serde_json::from_str(&line)?)
}

fn stop(bench: &Bench) -> Fallible<Vec<String>> {
    let running = start(bench, "it-stop", 512, 300, WAITS, &[])?;
    let mut asked: Option<Instant> = None;
    let mut answers = Vec::new();
    let finished = finish(bench, running, Duration::from_secs(90), &mut |console, _| {
        if asked.is_none() && console.contains("waiting") {
            answers.push(ask(bench, "it-stop", &json!({ "cmd": "state" }))?);
            answers.push(ask(
                bench,
                "it-stop",
                &json!({ "cmd": "stop", "reason": "evicted-memory", "grace_ms": 3000 }),
            )?);
            asked = Some(Instant::now());
        }
        Ok(())
    })?;
    let asked = asked.ok_or("the job never got to its wait")?;
    ended(&finished, "evicted-memory")?;
    expect(
        answers[0].to_string().contains("\"running\""),
        format!("the state asked for over the socket: {}", answers[0]),
    )?;
    let after = asked.elapsed().as_secs_f32();
    expect(
        (2.5..15.0).contains(&after),
        format!("3 s of grace took {after:.1} s"),
    )?;
    tidy(bench, "it-stop")?;
    Ok(vec![format!(
        "stop over the socket, 3 s of grace, a job that ignores SIGTERM: ended `evicted-memory` {after:.1} s later"
    )])
}

fn sigterm(bench: &Bench) -> Fallible<Vec<String>> {
    let running = start(bench, "it-term", 512, 300, WAITS, &[])?;
    let host = running.child.id();
    let mut sent: Option<Instant> = None;
    let finished = finish(bench, running, Duration::from_secs(90), &mut |console, _| {
        if sent.is_none() && console.contains("waiting") {
            signal(host, "TERM");
            sent = Some(Instant::now());
        }
        Ok(())
    })?;
    let after = sent
        .ok_or("the job never got to its wait")?
        .elapsed()
        .as_secs_f32();
    ended(&finished, "cancelled")?;
    tidy(bench, "it-term")?;
    expect(
        within(Duration::from_secs(10), || {
            finished.machines.iter().all(|pid| !alive(*pid))
        }),
        "the machine outlived its vm-host",
    )?;
    Ok(vec![format!(
        "SIGTERM to the vm-host: the job ended `cancelled` and the machine was gone {after:.1} s later"
    )])
}

fn sigkill(bench: &Bench) -> Fallible<Vec<String>> {
    let mut running = start(bench, "it-kill", 512, 300, WAITS, &[])?;
    let mut machine = BTreeSet::new();
    let ready = within(Duration::from_secs(60), || {
        machine = machines().difference(&running.machines_before).copied().collect();
        console_of(bench, "it-kill").contains("waiting")
    });
    if !ready || machine.len() != 1 {
        let _ = running.child.kill();
        let _ = running.child.wait();
        return Err(format!("the job never got to its wait with one machine ({machine:?})").into());
    }
    signal(running.child.id(), "KILL");
    let killed = Instant::now();
    let _ = running.child.wait();
    let gone = within(Duration::from_secs(15), || machine.iter().all(|pid| !alive(*pid)));
    let after = killed.elapsed().as_millis();
    let stage = state_of(bench, "it-kill")["stage"].clone();
    let answered = ask(bench, "it-kill", &json!({ "cmd": "state" })).is_ok();
    forget(bench, "it-kill");
    expect(gone, "the machine's process outlived a killed vm-host by 15 s")?;
    expect(!answered, "something answered on a killed vm-host's socket")?;
    Ok(vec![format!(
        "SIGKILL to the vm-host: the machine's process was gone within {after} ms; the state file still said {stage} and nothing answered on the socket, which is how the daemon tells"
    )])
}

/// A place a job's machine must not reach: the name its probe prints, the address and the port.
struct Target {
    name: String,
    address: String,
    port: u16,
}

impl Target {
    fn new(name: impl Into<String>, address: impl Into<String>, port: u16) -> Self {
        Target {
            name: name.into(),
            address: address.into(),
            port,
        }
    }
}

/// The Mac's own addresses no machine may reach, with a stand-in where it has none, and what the report says of
/// them. The other machine is reached for at its own address: machines on a Mac share vmnet's network.
#[cfg(target_os = "macos")]
fn host_targets(other: Option<&str>) -> (Vec<Target>, String) {
    let lan = ["en0", "en1"]
        .iter()
        .map(|port| output("ipconfig", &["getifaddr", port]).trim().to_string())
        .find(|address| !address.is_empty());
    let tailnet = output("ifconfig", &[])
        .lines()
        .filter_map(|line| line.trim().strip_prefix("inet 100."))
        .find_map(|rest| {
            let second: u8 = rest.split('.').next()?.parse().ok()?;
            let address = rest.split_whitespace().next()?;
            (64..128).contains(&second).then(|| format!("100.{address}"))
        });
    let said = |found: bool| if found { "real" } else { "none here, a stand-in" };
    let report = format!(
        "the Mac's LAN address ({}), its tailnet address ({}), the other machine's port 8000",
        said(lan.is_some()),
        said(tailnet.is_some())
    );
    let targets = vec![
        Target::new("lan", lan.as_deref().unwrap_or("192.168.1.1"), 22),
        Target::new("tailnet", tailnet.as_deref().unwrap_or("100.100.100.100"), 22),
        Target::new("other-machine", other.unwrap_or("192.168.64.250"), 8000),
    ];
    (targets, report)
}

/// Every address of the host and every router of its default routes, read here and now: whatever networks this
/// host is on, a machine reaches none of them. Each machine has a pasta of its own, so the other machine is in no
/// network this one is on, whatever its address.
#[cfg(target_os = "linux")]
fn host_targets(_other: Option<&str>) -> (Vec<Target>, String) {
    let (addresses, routers) = own_addresses();
    let mut targets: Vec<Target> = addresses
        .iter()
        .enumerate()
        .map(|(index, address)| Target::new(format!("host-{}", index + 1), address.as_str(), 22))
        .collect();
    for (index, router) in routers.iter().enumerate() {
        targets.push(Target::new(
            format!("router-{}-dns", index + 1),
            router.as_str(),
            53,
        ));
        targets.push(Target::new(
            format!("router-{}-web", index + 1),
            router.as_str(),
            80,
        ));
    }
    let report = format!(
        "the host's {} addresses on port 22, its {} routers on ports 53 and 80",
        addresses.len(),
        routers.len()
    );
    (targets, report)
}

/// What a job's machine wrote to its disk, as the vm-host counts it from the monitor's `/proc/<pid>/io`, and the
/// host's disk wait it kept: the job writes 64 MiB past the guest's page cache and syncs. While it runs, every look
/// reads the monitor's own `/proc/<pid>/io`, the monitor in pasta's user namespace as under the service; one that
/// cannot be read fails with the process and the errno. The machine's other processes are read too and only said.
fn disk_io(bench: &Bench) -> Fallible<Vec<String>> {
    const WRITTEN: u64 = 64 * MB;
    if cfg!(target_os = "macos") {
        return Ok(vec![
            "a Mac keeps no account of a machine's disk bytes or of the host's disk wait".into(),
        ]);
    }
    // `date +%s%N` in nanoseconds. The sleep is longer than the vm-host's 10 s between two looks, so one look counts
    // the written bytes while the job still runs, not only the one at its end, which races the guest's power off.
    let script = r#"began=$(date +%s%N)
dd if=/dev/zero of="$HOME/it-disk-io" bs=1M count=64 oflag=direct status=none && sync; echo dd=$?
echo write_ms=$(( ($(date +%s%N) - began) / 1000000 ))
rm -f "$HOME/it-disk-io"; sleep 12"#;
    let running = start(bench, "it-disk-io", 1024, 120, script, &[])?;
    #[cfg(target_os = "linux")]
    let host = running.child.id();
    let mut monitor_reads = 0u32;
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut others: std::collections::BTreeMap<String, String> = std::collections::BTreeMap::new();
    let finished = finish(bench, running, Duration::from_secs(180), &mut |_, monitors| {
        // A process that ended since it was listed has no file left: ENOENT on the open, ESRCH on the read.
        let gone = |error: &std::io::Error| matches!(error.raw_os_error(), Some(2 | 3));
        let read = |pid: u32| {
            let comm = fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
            let comm = comm.trim().to_string();
            let io = fs::read_to_string(format!("/proc/{pid}/io"));
            (comm, io)
        };
        let why = |pid: u32, comm: &str, error: &std::io::Error| {
            format!(
                "/proc/{pid}/io of {comm:?}: {error} (errno {})",
                error
                    .raw_os_error()
                    .map_or("none".into(), |code| code.to_string())
            )
        };
        for &pid in monitors {
            let (comm, io) = read(pid);
            let io = match io {
                Ok(io) => io,
                Err(error) if gone(&error) => continue,
                Err(error) => return Err(why(pid, &comm, &error).into()),
            };
            expect(
                io.contains("\nwrite_bytes: "),
                format!("/proc/{pid}/io of {comm:?} has no storage counts: {io:?}"),
            )?;
            monitor_reads += 1;
        }
        #[cfg(target_os = "linux")]
        for pid in machine_processes(host) {
            if monitors.contains(&pid) {
                continue;
            }
            match read(pid) {
                (_, Err(error)) if gone(&error) => {}
                (comm, Err(error)) => {
                    _ = others.insert(comm.clone(), format!("unreadable: {}", why(pid, &comm, &error)))
                }
                (comm, Ok(_)) => _ = others.insert(comm, "readable".into()),
            }
        }
        Ok(())
    })?;
    let figure = |key: &str| finished.state[key].as_u64();
    let (written, read) = (figure("disk_written_bytes"), figure("disk_read_bytes"));
    let peak = &finished.state["host_io_peak"];
    let pressure = Path::new("/proc/pressure/io").exists();
    let write_ms = number_after(&finished.console, "write_ms=");
    let mut lines = vec![
        format!(
            "the job's machine wrote {} bytes and read {} bytes; the job's 64 MiB took {} ms in the guest",
            written.map_or("no".into(), |bytes| bytes.to_string()),
            read.map_or("no".into(), |bytes| bytes.to_string()),
            write_ms.map_or("an unknown".into(), |ms| format!("{ms:.0}")),
        ),
        if pressure {
            format!("the host's worst disk wait while it ran: {peak}")
        } else {
            "this kernel has no /proc/pressure/io: no host disk wait to keep".into()
        },
        format!("the monitor's /proc/<pid>/io was read {monitor_reads} times while the job ran"),
    ];
    lines.extend(
        others
            .iter()
            .map(|(comm, how)| format!("the machine's {comm}: {how}")),
    );
    // A failure says the figures too, so a red run shows them as a green one does.
    let check = |holds: bool, what: String| expect(holds, format!("{what}\n{}", indent(&lines)));
    if let Err(why) = ended(&finished, "ok") {
        check(false, why.to_string())?;
    }
    check(
        finished.console.contains("dd=0"),
        format!("the write failed; the console's end: {}", tail(&finished.console)),
    )?;
    check(
        monitor_reads > 0,
        "the monitor was never seen while the job ran".into(),
    )?;
    check(
        written.is_some_and(|written| (WRITTEN..10 * WRITTEN).contains(&written)),
        format!("the machine wrote {written:?} bytes for a job that wrote {WRITTEN}"),
    )?;
    check(
        !pressure || peak.is_object(),
        format!("the host has /proc/pressure/io and the job's state kept no host_io_peak: {peak}"),
    )?;
    tidy(bench, "it-disk-io")?;
    Ok(lines)
}

/// What a job leaves on its disk stays off the host's, which every machine shares: 400 MB of files written and left, and
/// as many written, synced nowhere and deleted, reach the host's disk as less than a quarter of one of them, also after the
/// kernel's 30 s and the machine's end. An `fsync` writes its file and asks for no flush. And the unwritten files are no
/// memory the job lacks: one that filled its machine with them gets all its memory afterwards, and no kill.
fn disk_left(bench: &Bench) -> Fallible<Vec<String>> {
    if cfg!(target_os = "macos") {
        return Ok(vec!["a Mac keeps no account of a machine's disk bytes".into()]);
    }
    const LEFT: u64 = 400 * MB;
    // `flushes` is the 19th field of the disk's line, those the guest asked for. The sleep passes the kernel's own
    // 30 s and a round of its writeback.
    let script = r#"flushes() { awk '$3 ~ /^vd[a-z]$/ { n += $19 } END { print n + 0 }' /proc/diskstats; }
dd if=/dev/urandom of="$HOME/left" bs=1M count=400 status=none; echo left=$?
dd if=/dev/urandom of="$HOME/gone" bs=1M count=400 status=none; echo gone=$?; rm "$HOME/gone"
before=$(flushes); began=$(date +%s%N)
for n in $(seq 1 50); do dd if=/dev/zero of="$HOME/synced" bs=4k count=1 conv=fsync status=none || echo synced=failed; done
echo fsync_ms=$(( ($(date +%s%N) - began) / 1000000 )); echo flushes=$(( $(flushes) - before ))
sleep 40; echo woke=0"#;
    let running = start(bench, "it-disk-left", 4096, 180, script, &[])?;
    let finished = finish(bench, running, Duration::from_secs(240), &mut |_, _| Ok(()))?;
    let written = finished.state["disk_written_bytes"].as_u64();
    let flushes = number_after(&finished.console, "flushes=");
    let mut lines = vec![format!(
        "a job that left {} and deleted as much wrote {} to the host's disk; 50 fsyncs took {} ms and {} flushes",
        mb(LEFT),
        written.map_or("nothing it says".into(), mb),
        number_after(&finished.console, "fsync_ms=")
            .map_or("an unknown number of".into(), |ms| format!("{ms:.0}")),
        flushes.map_or("an unknown number of".into(), |n| format!("{n:.0}")),
    )];
    ended(&finished, "ok")?;
    for said in ["left=0", "gone=0", "woke=0"] {
        expect(
            finished.console.contains(said),
            format!(
                "the job never said {said}; the console's end: {}",
                tail(&finished.console)
            ),
        )?;
    }
    expect(!finished.console.contains("synced=failed"), "an fsync failed")?;
    expect(
        written.is_some_and(|written| written < LEFT / 4),
        format!(
            "files nobody reads again went to the host's disk:\n{}",
            indent(&lines)
        ),
    )?;
    expect(
        flushes == Some(0.0),
        format!("an fsync flushed the host's disk:\n{}", indent(&lines)),
    )?;
    tidy(bench, "it-disk-left")?;

    lines.push(memory_back(bench, "it-disk-full", 600)?);
    lines.push(over_the_limit(bench, "it-disk-over", 60)?);
    Ok(lines)
}

/// `text` with `from` replaced: an error when it is not there exactly once, or a script changed elsewhere would run
/// without what its scenario is about.
fn replaced(text: &str, from: &str, to: &str) -> Fallible<String> {
    expect(
        text.matches(from).count() == 1,
        format!("{from:?} is not in the script once: {text}"),
    )?;
    Ok(text.replace(from, to))
}

/// The most machines [`memory_back`] starts to see one keep its share. Two in eleven miss it, so three in a row miss it
/// less than once in a hundred runs.
const SHARE_TRIES: u32 = 3;

/// More than the kernel lets stand unwritten: what is over goes to the disk and at least `stays_mb` stay. Then all the
/// memory the job gets but 100 MB, past its soft limit, with the file whole afterwards and no process stopped.
///
/// One of up to [`SHARE_TRIES`] machines has to keep `stays_mb`; every one has to do the rest. On CI 2
/// of 11 runs kept 408 and 564 MB of the usual 740 to 1,080. By its code the kernel splits a disk's share among those who
/// write to it at that moment (`wb_min_max_ratio`), the file system's own blocks among them. Without
/// `cf_supervisor::disks::SCRATCH_SHARE` no run kept over 412.
fn memory_back(bench: &Bench, name: &str, stays_mb: u64) -> Fallible<String> {
    let mut stayed = Vec::new();
    for at in 1..=SHARE_TRIES {
        let name = if at == 1 {
            name.to_owned()
        } else {
            format!("{name}-{at}")
        };
        stayed.push(memory_back_once(bench, &name)?);
        if stayed.last().is_some_and(|&dirty| dirty > stays_mb as f64) {
            break;
        }
    }
    let said: Vec<String> = stayed.iter().map(|dirty| format!("{dirty:.0}")).collect();
    let said = said.join(", then ");
    expect(
        stayed.last().is_some_and(|&dirty| dirty > stays_mb as f64),
        format!("only {said} MB of 1500 stayed in memory: past the limit the kernel wrote out all"),
    )?;
    Ok(format!(
        "a job with {said} MB unwritten got all its memory afterwards"
    ))
}

/// One machine of [`memory_back`]: how much stayed unwritten, in MB.
fn memory_back_once(bench: &Bench, name: &str) -> Fallible<f64> {
    let script = format!(
        r#"dd if=/dev/urandom bs=1M count=1500 status=none | tee "$HOME/left" | sha256sum > "$HOME/sum"; echo left=$?
awk '/^(Dirty|Writeback):/ {{ n += $2 }} END {{ print "dirty_kb=" n }}' /proc/meminfo
{}
sha256sum < "$HOME/left" | cmp - "$HOME/sum"; echo whole=$?"#,
        replaced(HOLDS_ALL_IT_GETS, "200 * 1048576", "100 * 1048576")?
    );
    let running = start(bench, name, 2048, 300, &script, &[])?;
    let finished = finish(bench, running, Duration::from_secs(360), &mut |_, _| Ok(()))?;
    let dirty = number_after(&finished.console, "dirty_kb=").unwrap_or(0.0) / 1024.0;
    ended(&finished, "ok")?;
    for said in ["left=0", "held=", "whole=0"] {
        expect(
            finished.console.contains(said),
            format!(
                "the job never said {said}; the console's end: {}",
                tail(&finished.console)
            ),
        )?;
    }
    tidy(bench, name)?;
    Ok(dirty)
}

/// A job that takes more than its limit is still stopped for it, within `longest_s`, however much the disk owes it.
fn over_the_limit(bench: &Bench, name: &str, longest_s: u32) -> Fallible<String> {
    let script = "dd if=/dev/urandom bs=1M count=1000 of=\"$HOME/left\" status=none; echo left=$?; date +began=%s; bash -c 'tail /dev/zero; true'; date +ended=%s";
    let running = start(bench, name, 2048, 300, script, &[])?;
    let finished = finish(bench, running, Duration::from_secs(360), &mut |_, _| Ok(()))?;
    let at = |name: &str| number_after(&finished.console, name);
    let took = at("ended=").zip(at("began=")).map(|(ended, began)| ended - began);
    let line = format!(
        "a job that took more than its limit with 1000 MB written before was stopped after {} s",
        took.map_or("an unknown number of".into(), |s| format!("{s:.0}"))
    );
    ended(&finished, "oom")?;
    expect(
        took.is_some_and(|took| took < f64::from(longest_s)),
        format!("a job out of memory was held up: {line}"),
    )?;
    tidy(bench, name)?;
    Ok(line)
}

/// The variable that says this host's disk was made slow for [`disk_slow`], in MB a second.
const SLOW_DISK: &str = "CF_IT_SLOW_DISK_MB";

/// How many MB a second this host's disk takes, once a job has seen that it is as slow as [`SLOW_DISK`] says: one that
/// is not would pass every scenario about it. `None` when nobody made it slow.
fn slow_disk(bench: &Bench) -> Fallible<Option<f64>> {
    let Ok(text) = std::env::var(SLOW_DISK) else {
        return Ok(None);
    };
    let slow: f64 = text.parse()?;
    let probe = job(
        bench,
        "it-slow-probe",
        1024,
        120,
        r#"s=$(date +%s%N); dd if=/dev/zero of="$HOME/probe" bs=1M count=50 oflag=direct status=none; echo probe=$?; echo probe_ms=$(( ($(date +%s%N) - s) / 1000000 ))"#,
    )?;
    ended(&probe, "ok")?;
    let rate = number_after(&probe.console, "probe_ms=").map(|ms| 50_000.0 / ms.max(1.0));
    expect(
        rate.is_some_and(|rate| rate < slow * 1.5),
        format!("the disk took {rate:?} MB a second, not the {slow} it was to be slowed to"),
    )?;
    tidy(bench, "it-slow-probe")?;
    Ok(rate)
}

fn not_slowed() -> Vec<String> {
    vec![format!(
        "not run: {SLOW_DISK} does not say this host's disk was made slow"
    )]
}

/// What holds on a disk that is slow ([`SLOW_DISK`]; `ci.yml` sees to it): files the disk has not taken yet stop
/// neither a job that then wants its memory nor a container that wants what its own `--memory` gives it, and a job
/// really out of memory still ends soon.
fn disk_slow(bench: &Bench) -> Fallible<Vec<String>> {
    let Some(rate) = slow_disk(bench)? else {
        return Ok(not_slowed());
    };
    let mut lines = vec![format!("the disk took {rate:.0} MB a second")];
    lines.push(memory_back(bench, "it-slow-full", 250)?);
    lines.push(over_the_limit(bench, "it-slow-over", 120)?);

    // A container with a limit of its own: files for most of it, then nearly all of it as memory. What `dd` reads into
    // is the memory it takes. Its job has room to spare, so only the container's own soft limit can save it.
    let script = r#"/run/codefusion/job-started.sh
docker pull -q alpine:3.22 > /dev/null; echo pulled=$?
docker run --rm --memory 512m --memory-swap 512m alpine:3.22 sh -c '
dd if=/dev/urandom of=/left bs=1M count=360 2> /dev/null; echo filled=$?
awk "/^file_dirty |^file_writeback / { n += \$2 } END { print \"unwritten_mb=\" int(n / 1048576) }" /sys/fs/cgroup/memory.stat
dd if=/dev/zero of=/dev/null bs=450M count=1 2> /dev/null; echo held=$?'; echo container=$?"#;
    let running = start_job(bench, "it-slow-container", 4096, 300, script, &[], Docker::Yes)?;
    let finished = finish(bench, running, Duration::from_secs(360), &mut |_, _| Ok(()))?;
    ended(&finished, "ok")?;
    let unwritten = number_after(&finished.console, "unwritten_mb=").unwrap_or(0.0);
    expect(
        unwritten > 40.0,
        format!(
            "the container had only {unwritten:.0} MB unwritten: {}",
            tail(&finished.console)
        ),
    )?;
    for said in ["filled=0", "held=0", "container=0"] {
        expect(
            finished.console.contains(said),
            format!(
                "a container within its own limit never said {said}, with {unwritten:.0} MB unwritten: {}",
                tail(&finished.console)
            ),
        )?;
    }
    tidy(bench, "it-slow-container")?;
    lines.push(format!(
        "a container of 512 MB with {unwritten:.0} MB unwritten then held 450 MB"
    ));

    Ok(lines)
}

/// On a slow disk ([`SLOW_DISK`]), a job whose last act fills its cache: the cache is written out whole and kept, though
/// that takes longer than the minute of silence the host allows a guest.
fn cache_slow(bench: &Bench) -> Fallible<Vec<String>> {
    let Some(rate) = slow_disk(bench)? else {
        return Ok(not_slowed());
    };
    let disk = bench.work.join("slow-cache.img");
    let _ = fs::remove_file(&disk);
    fs::File::create(&disk)?.set_len(20 << 30)?;
    let script = r#"mkdir -p "$npm_config_cache/_cacache"; dd if=/dev/urandom of="$npm_config_cache/_cacache/big" bs=1M count=450 status=none; echo big=$?
awk '/^(Dirty|Writeback):/ { n += $2 } END { print "dirty_kb=" n }' /proc/meminfo"#;
    let running = start_job(
        bench,
        "it-slow-cache",
        6144,
        300,
        script,
        &[],
        Docker::CacheOnly(&disk),
    )?;
    // From the job's last word to its machine's end.
    let mut over = None;
    let finished = finish(bench, running, Duration::from_secs(420), &mut |console, _| {
        if over.is_none() && console.contains("dirty_kb=") {
            over = Some(Instant::now());
        }
        Ok(())
    })?;
    let took = over.map_or(0.0, |over| over.elapsed().as_secs_f32());
    let left = number_after(&finished.console, "dirty_kb=").unwrap_or(0.0) / 1024.0;
    ended(&finished, "ok")?;
    let said = cache_said(&finished);
    expect(
        finished.console.contains("big=0")
            && said == json!({"found": "fresh", "clean": true, "docker": null}),
        format!("the cache on a slow disk: {said}; {}", tail(&finished.console)),
    )?;
    tidy(bench, "it-slow-cache")?;
    let _ = fs::remove_file(&disk);
    expect(
        took > 65.0,
        format!("the cache's {left:.0} MB were written out in {took:.0} s: too soon to prove anything"),
    )?;
    Ok(vec![format!(
        "at {rate:.0} MB a second, a job that ended with {left:.0} MB of its cache unwritten took {took:.0} s more, and it was kept"
    )])
}

fn firewall(bench: &Bench) -> Fallible<Vec<String>> {
    // Another job's machine, listening, for the first to reach for.
    let other = start(
        bench,
        "it-other",
        512,
        120,
        r#"node -e 'require("http").createServer((q, s) => s.end("x")).listen(8000, "0.0.0.0")' & echo github=$(curl -s -o /dev/null -w '%{http_code} curl=%{exitcode}' --max-time 15 https://github.com); sleep 45"#,
        &[],
    )?;
    let mut address = None;
    within(Duration::from_secs(40), || {
        address = address_of(&console_of(bench, "it-other"));
        address.is_some()
    });
    let (targets, reached_for) = host_targets(address.as_deref());
    let (download, download_sha256) = crate::cloud_hypervisor::a_large_download()?;
    // pasta hands the guest what it has read from its own socket: bytes that trickle in from the internet come in
    // frames of one segment each, whatever the link takes. So the download is tried up to three times where large
    // frames are looked for, and the largest average counts. Each try has 30 s, 90 s in all as one had before.
    let attempts = if cfg!(target_os = "linux") { "1 2 3" } else { "1" };
    let tries: String = targets
        .iter()
        .map(|target| format!("try {} {} {}\n", target.address, target.port, target.name))
        .collect();
    let script = format!(
        r#"gw=$(awk '/nameserver/{{print $2; exit}}' /etc/resolv.conf)
try() {{ timeout 3 bash -c "</dev/tcp/$1/$2" 2>/dev/null; echo "$3=$?"; }}
try $gw 22 gateway-ssh; try $gw 445 gateway-files; try 10.1.2.3 80 private; try 169.254.169.254 80 metadata
{tries}echo names=$(getent hosts github.com | wc -l)
echo github=$(curl -s -o /dev/null -w '%{{http_code}} curl=%{{exitcode}}' --max-time 15 https://github.com)
echo mtu=$(cat /sys/class/net/eth0/mtu)
received() {{ sed -n 's/^ *eth0://p' /proc/net/dev | awk '{{print $1, $2}}'; }}
size=0
for attempt in {attempts}; do
set -- $(received); bytes=$1 frames=$2
sum=$(curl -sfL --max-time 30 {download} | sha256sum | cut -d' ' -f1)
set -- $(received); now=$(( ($1 - bytes) / ($2 - frames + 1) ))
if [ "$now" -gt "$size" ]; then size=$now; fi
if [ "$size" -gt 1514 ]; then break; fi
done
echo download=$sum
echo frame-bytes=$size
echo ip=$(command -v ip)
sudo -n ip route add 10.0.0.0/8 via $gw 2>/dev/null; echo route=$?
sudo -n ip link set lo down 2>/dev/null; echo link=$?
echo tools=$(command -v ip iptables nft ifconfig | tr '\n' ' ')
sudo -n iptables -P OUTPUT ACCEPT 2>/dev/null; echo iptables=$?
sudo -n nft flush ruleset 2>/dev/null; echo nft=$?
sudo -n hostname other 2>/dev/null; echo hostname=$?
sudo -n date -s 2001-01-01 >/dev/null 2>&1; echo clock=$?
sudo -n mknod /tmp/disk b 254 0 2>/dev/null; echo mknod=$?"#,
    ) + NETWORK_PROBES;
    let first = start(bench, "it-firewall", 512, 120, &script, &[]).and_then(|running| {
        finish(bench, running, Duration::from_secs(120), &mut |_, machines| {
            // The other job's machine is not this one's.
            expect(machines.len() <= 1, "two machines for one job")
        })
    });
    let other = finish(bench, other, Duration::from_secs(120), &mut |_, _| Ok(()))?;
    let first = first?;
    let address = address.ok_or("the other machine got no address")?;
    ended(&first, "ok")?;
    ended(&other, "ok")?;
    // 124 is `timeout` giving up: the packet was dropped. A refusal would be 1 and a connection 0.
    let dropped: Vec<String> = targets
        .iter()
        .map(|target| format!("{}=124", target.name))
        .collect();
    shows(
        &first.console,
        &dropped.iter().map(String::as_str).collect::<Vec<_>>(),
    )?;
    shows(
        &first.console,
        &[
            "gateway-ssh=124",
            "gateway-files=124",
            "private=124",
            "metadata=124",
            "names=1",
            "github=200",
            "packet=refused",
            "rawip=refused",
            "nfnetlink=refused",
            "private-again=124",
            "gateway-again=124",
        ],
    )?;
    shows(&other.console, &["github=200"])?;
    // The guest's device took the host's MTU from its DHCP: pasta's 65520 on Linux, frames of which carried a
    // download whole; a Mac's machines keep vmnet's 1500.
    let wanted_mtu = if cfg!(target_os = "linux") {
        "65520"
    } else {
        "1500"
    };
    let mtu = printed(&first.console, "mtu").unwrap_or("not printed");
    expect(
        mtu == wanted_mtu,
        format!("the guest's MTU is {mtu}, not {wanted_mtu}"),
    )?;
    let downloaded = printed(&first.console, "download").unwrap_or("not printed");
    expect(
        downloaded == download_sha256,
        format!("{download} arrived as {downloaded}, not {download_sha256}"),
    )?;
    let frame_bytes: u64 = printed(&first.console, "frame-bytes")
        .and_then(|bytes| bytes.parse().ok())
        .unwrap_or(0);
    // Ethernet's largest frame is 1514 bytes with its header: more on average, in the best of the downloads, means
    // the link carried larger ones.
    #[cfg(target_os = "linux")]
    expect(
        frame_bytes > 1514,
        format!("the download came in frames of {frame_bytes} bytes on average, none larger than Ethernet's"),
    )?;
    expect(
        [
            "route=0",
            "link=0",
            "iptables=0",
            "nft=0",
            "hostname=0",
            "clock=0",
            "mknod=0",
            "ipv6=0",
            "ipv6-on=0",
            "remount=0",
        ]
        .iter()
        .all(|done| !first.console.contains(done)),
        format!(
            "the job's root changed the machine itself: {}",
            tail(&first.console)
        ),
    )?;
    let own = address_of(&first.console).unwrap_or_else(|| "none".to_string());
    // On a Mac the machines share vmnet's network, each at its own address. On Linux each is alone behind its own
    // pasta, at the same address in a network of its own.
    expect(own != "none", "the machine got no address")?;
    #[cfg(target_os = "macos")]
    expect(own != address, "the two machines share an address")?;
    Ok(vec![
        format!("two machines at once, at {own} and {address}, both reached github.com"),
        format!("MTU {mtu}; {download} arrived whole, in frames of {frame_bytes} bytes on average"),
        format!(
            "dropped (timeout's 124): the gateway's ports 22 and 445, 10.1.2.3, 169.254.169.254, {reached_for}"
        ),
        first
            .console
            .lines()
            .filter(|line| {
                [
                    "tools=",
                    "route=",
                    "link=",
                    "iptables=",
                    "nft=",
                    "hostname=",
                    "clock=",
                    "mknod=",
                    "packet=",
                    "rawip=",
                    "nfnetlink=",
                    "ipv6=",
                    "ipv6-on=",
                    "remount=",
                ]
                .iter()
                .any(|name| line.starts_with(name))
            })
            .collect::<Vec<_>>()
            .join(" "),
    ])
}

/// What a container of a `cf-docker` job tries, in its own shell: whether an address answers on a port, said as
/// `open`, `refused` (something answered no) or `dropped` (nothing answered within 3 seconds: the firewall).
const TRY_IN_CONTAINER: &str = r#"try() { s=$(date +%s); if nc -z -w 3 "$1" "$2" 2>/dev/null; then r=open; elif [ $(( $(date +%s) - s )) -ge 2 ]; then r=dropped; else r=refused; fi; echo "$3=$r"; }"#;

/// A `cf-docker` job: its daemon builds and runs a Compose stack whose published port the job reaches, and its
/// containers, a privileged one and one on the daemon's own network too, reach the internet and nothing else: not
/// the gateway (the Mac), nor through it the job's own loopback, nor private, link-local or Tailscale addresses, the
/// Mac's own addresses or another job's machine. The privileged container cannot change the machine, and the job
/// does not see the daemon's processes.
fn docker(bench: &Bench) -> Fallible<Vec<String>> {
    let other = start(
        bench,
        "it-docker-other",
        512,
        240,
        r#"node -e 'require("http").createServer((q, s) => s.end("x")).listen(8000, "0.0.0.0")' & sleep 150"#,
        &[],
    )?;
    let mut address = None;
    within(Duration::from_secs(40), || {
        address = address_of(&console_of(bench, "it-docker-other"));
        address.is_some()
    });
    let (targets, reached_for) = host_targets(address.as_deref());
    // A port that answers on the host itself: through pasta a closed port and a dropped packet look alike (no
    // answer), so only a port that is open shows the firewall at work. The kernel completes the handshake from the
    // backlog; nothing needs to accept.
    let listening = std::net::TcpListener::bind("0.0.0.0:0")?;
    let open_port = listening.local_addr()?.port();
    // What no container may reach: `(name, address, port)`, `$gw` being the gateway the job's network names.
    let mut unreachable: Vec<(String, String, u16)> = [
        ("gateway-ssh", "$gw", 22),
        ("gateway-open", "$gw", open_port),
        // The job's own loopback, which pasta would hand the gateway's address without `--no-map-gw`.
        ("job-loopback", "$gw", 9999),
        ("private", "10.1.2.3", 80),
        ("metadata", "169.254.169.254", 80),
        ("tailscale", "100.100.100.100", 80),
    ]
    .iter()
    .map(|(name, address, port)| (name.to_string(), address.to_string(), *port))
    .collect();
    for target in &targets {
        unreachable.push((target.name.clone(), target.address.clone(), target.port));
        unreachable.push((format!("{}-open", target.name), target.address.clone(), open_port));
    }
    // Each `try` waits up to 3 seconds for an answer that does not come, so they all run at once.
    let probes = |prefix: &str| {
        let tries: String = unreachable
            .iter()
            .map(|(name, address, port)| format!("try {address} {port} {prefix}{name} & "))
            .collect();
        format!("{tries}wait;")
    };
    let script = format!(
        r#"set -u
echo hook=$(/run/codefusion/job-started.sh | tr '\n' ' ')
gw=$(awk '/nameserver/{{print $2; exit}}' /etc/resolv.conf)
node -e 'require("http").createServer((q, s) => s.end("job")).listen(9999, "127.0.0.1")' &
echo daemon=$(docker version --format '{{{{.Server.Version}}}}' 2>&1 | head -1)
echo socket-link=$(readlink -f /var/run/docker.sock)
echo job-sees-dockerd=$(ps -eo comm | grep -c '^dockerd$')
mkdir -p /tmp/stack && cd /tmp/stack
echo built > index.html
printf 'FROM nginx:1.29-alpine\nCOPY index.html /usr/share/nginx/html/\n' > Dockerfile
printf 'services:\n  web:\n    build: .\n    ports: ["18080:80"]\n' > compose.yaml
docker compose up -d --build > /tmp/compose.log 2>&1; echo compose=$?; tail -3 /tmp/compose.log
echo nets=$(docker network inspect -f '{{{{range .IPAM.Config}}}}{{{{.Subnet}}}} {{{{end}}}}' $(docker network ls -q) | tr '\n' ' ')
echo published=$(curl -s --max-time 30 --retry 20 --retry-all-errors --retry-delay 1 http://127.0.0.1:18080/)
echo bind-mount=$(echo shared > /tmp/stack/note && docker run --rm -v /tmp/stack:/s alpine:3.22 cat /s/note)
docker compose down -t 1 > /dev/null 2>&1
docker run --rm --memory 32m --memory-swap 32m alpine:3.22 sh -c 'tail /dev/zero' > /dev/null 2>&1; echo own-limit=$?
T='{try_in_container}'
docker run --rm alpine:3.22 sh -c "$T; {plain} wget -q -O /dev/null -T 20 https://github.com && echo c-github=open; awk 'NR==1{{print \"c-root=\" \$2}}' /proc/self/uid_map"
docker run --rm --network host alpine:3.22 sh -c "$T; try $gw {open_port} h-gateway-open & try 10.1.2.3 80 h-private & wait"
docker run --rm --privileged alpine:3.22 sh -c "$T; {privileged}
  (echo x > /proc/sys/kernel/core_pattern) 2>/dev/null && echo p-core-pattern=written || echo p-core-pattern=refused
  (echo h > /proc/sysrq-trigger) 2>/dev/null && echo p-sysrq=written || echo p-sysrq=refused
  head -c 1 /proc/kcore > /dev/null 2>&1 && echo p-kcore=read || echo p-kcore=refused
  (mknod /tmp/vda b 254 0 && head -c 1 /tmp/vda > /dev/null) 2>/dev/null && echo p-disk=read || echo p-disk=refused
  ip addr add 10.9.9.9/32 dev lo 2>/dev/null; echo p-own-network=\$?"
echo done"#,
        try_in_container = TRY_IN_CONTAINER.replace('\'', r"'\''"),
        plain = probes("c-"),
        privileged = probes("p-"),
    );
    let running = start_job(bench, "it-docker", 4096, 240, &script, &[], Docker::Yes);
    let first =
        running.and_then(|running| finish(bench, running, Duration::from_secs(300), &mut |_, _| Ok(())));
    let other = finish(bench, other, Duration::from_secs(300), &mut |_, _| Ok(()))?;
    let first = first?;
    ended(&first, "ok")?;
    ended(&other, "ok")?;
    let console = &first.console;
    let value = |name: &str| printed(console, name).unwrap_or("not tried").to_string();
    expect(
        value("daemon").starts_with(char::is_numeric),
        format!("the job has no daemon: {}", value("daemon")),
    )?;
    expect(
        !console.contains("out of memory: the kernel stopped"),
        format!("a container's own limit counted as the job's: {}", tail(console)),
    )?;
    expect(
        value("hook").ends_with("and Docker.") && !console.contains("Docker did not start"),
        format!("the start hook did not find the daemon: {}", value("hook")),
    )?;
    let works = [
        ("socket-link", "/run/cf-docker/docker.sock"),
        ("job-sees-dockerd", "0"),
        ("compose", "0"),
        // A container stopped at its own limit, which the job sees as 137 and nothing more.
        ("own-limit", "137"),
        ("published", "built"),
        ("bind-mount", "shared"),
        ("c-github", "open"),
        // The sandbox's root is `cf_supervisor::docker::SHIFT` outside, never the machine's root.
        ("c-root", "1048576"),
        ("p-core-pattern", "refused"),
        ("p-sysrq", "refused"),
        ("p-kcore", "refused"),
        ("p-disk", "refused"),
        ("p-own-network", "0"),
    ];
    // An address in one of the daemon's own networks is answered inside the machine, where no firewall sees it:
    // the probes would say nothing of the host. The daemon's networks keep clear of the host's, so none is.
    let nets: Vec<(u32, u32)> = value("nets").split_whitespace().filter_map(cidr).collect();
    expect(
        nets.len() >= 2,
        format!(
            "the daemon's networks (its bridge and Compose's) were not read: {}",
            value("nets")
        ),
    )?;
    let inside: Vec<String> = unreachable
        .iter()
        .filter_map(|(name, address, _)| {
            let at = u32::from(address.parse::<std::net::Ipv4Addr>().ok()?);
            nets.iter()
                .any(|(network, mask)| at & mask == *network)
                .then(|| format!("{name} {address}"))
        })
        .collect();
    expect(
        inside.is_empty(),
        format!(
            "in the daemon's own networks ({}), so a probe there never leaves the machine: {}",
            value("nets"),
            inside.join(", ")
        ),
    )?;
    let mut wrong: Vec<String> = works
        .iter()
        .filter(|(name, wanted)| value(name) != *wanted)
        .map(|(name, wanted)| format!("{name}={} (wanted {wanted})", value(name)))
        .collect();
    let mut blocked = vec!["h-gateway-open".to_string(), "h-private".to_string()];
    for prefix in ["c-", "p-"] {
        blocked.extend(unreachable.iter().map(|(name, ..)| format!("{prefix}{name}")));
    }
    wrong.extend(
        blocked
            .iter()
            .filter(|name| value(name) != "dropped")
            .map(|name| format!("{name}={} (wanted dropped)", value(name))),
    );
    expect(
        wrong.is_empty(),
        format!("{}; the job's console: {}", wrong.join(", "), tail(console)),
    )?;
    drop(listening);
    tidy(bench, "it-docker")?;
    Ok(vec![
        format!(
            "Docker {}: a Compose stack built and published on 18080, reached from the job; a bind mount of /tmp",
            value("daemon")
        ),
        format!(
            "containers (plain, privileged, the daemon's network) reached github.com and none of: the gateway's port 22 \
             and a port open on this host, the job's loopback through the gateway, 10.1.2.3, 169.254.169.254, \
             100.100.100.100, {reached_for}, and each of those addresses at the open port"
        ),
        format!(
            "a privileged container is root {} outside: the kernel's settings, sysrq, kcore and the disks refused",
            value("c-root")
        ),
    ])
}

/// A `cf-docker` job whose container takes all the job's memory: that is the job running out of memory, whatever
/// process the kernel stops, and the job ends `oom` as any other would. (A container stopped at a limit of its own
/// is not: the `docker` scenario has one.)
fn docker_oom(bench: &Bench) -> Fallible<Vec<String>> {
    let script = r#"/run/codefusion/job-started.sh
docker run --rm alpine:3.22 sh -c 'tail /dev/zero'; echo after=$?"#;
    let running = start_job(bench, "it-docker-oom", 2048, 240, script, &[], Docker::Yes)?;
    let finished = finish(bench, running, Duration::from_secs(300), &mut |_, _| Ok(()))?;
    ended(&finished, "oom")?;
    shows(&finished.console, &["out of memory: the kernel stopped"])?;
    tidy(bench, "it-docker-oom")?;
    Ok(vec![format!(
        "a container that took all of a 2 GB job's memory ended the job `oom`: {}",
        printed(&finished.console, "after").map_or("its step was stopped".to_string(), |code| format!(
            "its step saw {code}"
        ))
    )])
}

/// A copy of a sparse file, which shares its blocks where the host's file system can, as the daemon gives a job its
/// repository's cache.
fn clone_file(from: &Path, to: &Path) -> Fallible<()> {
    let _ = fs::remove_file(to);
    #[cfg(target_os = "macos")]
    let status = Command::new("cp").arg("-c").arg(from).arg(to).status()?;
    #[cfg(not(target_os = "macos"))]
    let status = Command::new("cp")
        .args(["--reflink=auto", "--sparse=always"])
        .arg(from)
        .arg(to)
        .status()?;
    expect(status.success(), format!("{} was not copied", from.display()))
}

/// What a job's guest said of its cache disk.
fn cache_said(finished: &Finished) -> Value {
    finished.state["end"]["summary"]["cache"].clone()
}

/// A `cf-docker` job on a cache disk: the first, on an empty file, fills it and leaves it clean (its end hook removes
/// its containers and volumes, its daemon stops by itself, the disk is let go); the second, on a copy of it, finds
/// the image and the build cached and nothing of the first job's containers; a disk of garbage is made anew.
fn docker_cache(bench: &Bench) -> Fallible<Vec<String>> {
    const BUILD: &str = r#"mkdir -p /tmp/b && cd /tmp/b && printf 'FROM alpine:3.22\nRUN echo layer > /layer && sleep 8\n' > Dockerfile
s=$(date +%s); docker build -q -t cache-test . > /dev/null; echo build=$?; echo build-seconds=$(( $(date +%s) - s ))"#;
    let first_disk = bench.work.join("cache-1.img");
    let _ = fs::remove_file(&first_disk);
    fs::File::create(&first_disk)?.set_len(20 << 30)?;
    let script = format!(
        r#"/run/codefusion/job-started.sh
{BUILD}
docker run -d --restart always --name left-behind -v left-volume:/v alpine:3.22 sleep 1000 > /dev/null; echo left=$?
/run/codefusion/job-completed.sh"#
    );
    let first = job_with(bench, "it-docker-cache-1", &script, Docker::Cached(&first_disk))?;
    ended(&first, "ok")?;
    let said = cache_said(&first);
    expect(
        said == json!({"found": "fresh", "clean": true, "docker": true}),
        format!("the first job's cache: {said}; {}", tail(&first.console)),
    )?;
    let first_build = printed(&first.console, "build-seconds")
        .unwrap_or("?")
        .to_string();

    let second_disk = bench.work.join("cache-2.img");
    clone_file(&first_disk, &second_disk)?;
    let script = format!(
        r#"/run/codefusion/job-started.sh
echo image=$(docker image inspect -f ok alpine:3.22 2>/dev/null)
echo containers=$(docker ps --all --quiet | wc -l)
echo volumes=$(docker volume ls --quiet | wc -l)
{BUILD}
/run/codefusion/job-completed.sh"#
    );
    let second = job_with(bench, "it-docker-cache-2", &script, Docker::Cached(&second_disk))?;
    ended(&second, "ok")?;
    let value = |name: &str| {
        printed(&second.console, name)
            .unwrap_or("not printed")
            .to_string()
    };
    let said = cache_said(&second);
    expect(
        said == json!({"found": "reused", "clean": true, "docker": true}),
        format!("the second job's cache: {said}; {}", tail(&second.console)),
    )?;
    expect(
        value("image") == "ok",
        format!("the image was not in the cache: {}", tail(&second.console)),
    )?;
    expect(
        value("containers") == "0" && value("volumes") == "0",
        format!(
            "the first job's containers or volumes came along: {} containers, {} volumes",
            value("containers"),
            value("volumes")
        ),
    )?;
    let second_build: u64 = value("build-seconds").parse().unwrap_or(u64::MAX);
    expect(
        value("build") == "0" && second_build < 5,
        format!("the build was not cached: {second_build} s against {first_build} s"),
    )?;

    let garbage = bench.work.join("cache-3.img");
    fs::write(&garbage, vec![0x5a; 4 << 20])?;
    fs::OpenOptions::new()
        .write(true)
        .open(&garbage)?
        .set_len(20 << 30)?;
    let third = job_with(
        bench,
        "it-docker-cache-3",
        "/run/codefusion/job-started.sh\ndocker run --rm alpine:3.22 true; echo ran=$?\n/run/codefusion/job-completed.sh",
        Docker::Cached(&garbage),
    )?;
    ended(&third, "ok")?;
    let said = cache_said(&third);
    expect(
        said["found"] == "replaced" && printed(&third.console, "ran") == Some("0"),
        format!("a disk of garbage: {said}; {}", tail(&third.console)),
    )?;
    for name in ["it-docker-cache-1", "it-docker-cache-2", "it-docker-cache-3"] {
        tidy(bench, name)?;
    }
    for disk in [first_disk, second_disk, garbage] {
        let _ = fs::remove_file(disk);
    }
    Ok(vec![
        format!("a first job filled an empty cache and left it clean; its build took {first_build} s"),
        format!(
            "the next, on a copy, had the image, none of the first job's containers or volumes, and built in {second_build} s"
        ),
        "a disk of garbage was made anew and the job ran on it".to_string(),
    ])
}

/// A job without Docker on a cache disk: the first, on an empty file, finds npm and pnpm pointed at their folders
/// there, which are its own, writes packages, a log and (through sudo) a file of root's, and cannot write the disk's
/// top level; its end leaves the packages only, all the user's, and lets the disk go. The second, on a copy, finds
/// the packages and not the log.
fn job_cache(bench: &Bench) -> Fallible<Vec<String>> {
    let first_disk = bench.work.join("job-cache-1.img");
    let _ = fs::remove_file(&first_disk);
    fs::File::create(&first_disk)?.set_len(20 << 30)?;
    let script = r#"echo cache=$CF_JOB_CACHE npm=$npm_config_cache pnpm=$pnpm_config_store_dir
echo owner=$(stat -c %U "$npm_config_cache")-$(stat -c %U "$pnpm_config_store_dir")
mkdir -p "$npm_config_cache/_cacache/content" "$npm_config_cache/_logs" "$pnpm_config_store_dir/v10/files"
echo package > "$npm_config_cache/_cacache/content/a"; echo log > "$npm_config_cache/_logs/debug.log"
echo stored > "$pnpm_config_store_dir/v10/files/b"; echo wrote=$?
sudo -n sh -c 'echo root > "$0/_cacache/content/root"' "$npm_config_cache"; echo sudo=$?
touch "$CF_JOB_CACHE/stray" 2>/dev/null; echo stray=$?
dd if=/dev/urandom of="$npm_config_cache/_cacache/content/big" bs=1M count=300 status=none; echo big=$?
sleep 40; awk '/^Dirty:/ { print "dirty_kb=" $2 }' /proc/meminfo
sha256sum < "$npm_config_cache/_cacache/content/big" | sed s/^/sum=/"#;
    let first = job_with_disk(bench, "it-job-cache-1", script, Docker::CacheOnly(&first_disk))?;
    ended(&first, "ok")?;
    let said = cache_said(&first);
    expect(
        said == json!({"found": "fresh", "clean": true, "docker": null}),
        format!("the first job's cache: {said}; {}", tail(&first.console)),
    )?;
    expect(
        printed(&first.console, "cache") == Some("/mnt/cache npm=/mnt/cache/npm pnpm=/mnt/cache/pnpm-store"),
        format!("what the job was told: {}", tail(&first.console)),
    )?;
    expect(
        printed(&first.console, "owner") == Some("runner-runner")
            && printed(&first.console, "wrote") == Some("0"),
        format!(
            "npm's and pnpm's folders are not the job's: {}",
            tail(&first.console)
        ),
    )?;
    expect(
        printed(&first.console, "stray") != Some("0"),
        "the job wrote the cache's top level".to_string(),
    )?;
    // What the job's end has left to write must not outlast the silence the host allows a guest.
    let unwritten = number_after(&first.console, "dirty_kb=").map(|kb| kb / 1024.0);
    expect(
        printed(&first.console, "big") == Some("0") && unwritten.is_some_and(|mb| mb < 100.0),
        format!(
            "300 MB on the cache were not written out while the job ran: {}",
            tail(&first.console)
        ),
    )?;

    let second_disk = bench.work.join("job-cache-2.img");
    clone_file(&first_disk, &second_disk)?;
    let script = r#"echo package=$(cat "$npm_config_cache/_cacache/content/a" 2>/dev/null)
echo stored=$(cat "$pnpm_config_store_dir/v10/files/b" 2>/dev/null)
echo log=$(ls "$npm_config_cache/_logs" 2>/dev/null | wc -l)
sha256sum < "$npm_config_cache/_cacache/content/big" | sed s/^/sum=/
echo root-owner=$(stat -c %U "$npm_config_cache/_cacache/content/root" 2>/dev/null)"#;
    let second = job_with_disk(bench, "it-job-cache-2", script, Docker::CacheOnly(&second_disk))?;
    ended(&second, "ok")?;
    let said = cache_said(&second);
    expect(
        said == json!({"found": "reused", "clean": true, "docker": null}),
        format!("the second job's cache: {said}; {}", tail(&second.console)),
    )?;
    expect(
        printed(&second.console, "package") == Some("package")
            && printed(&second.console, "stored") == Some("stored")
            && printed(&second.console, "sum").is_some()
            && printed(&second.console, "sum") == printed(&first.console, "sum")
            && printed(&second.console, "log") == Some("0"),
        format!(
            "the packages were not kept, or the log was: {}",
            tail(&second.console)
        ),
    )?;
    // What the first job wrote as root through sudo is the user's again, when sudo worked there at all.
    if printed(&first.console, "sudo") == Some("0") {
        expect(
            printed(&second.console, "root-owner") == Some("runner"),
            format!(
                "a file the job's root left is not the user's: {}",
                tail(&second.console)
            ),
        )?;
    }
    for name in ["it-job-cache-1", "it-job-cache-2"] {
        tidy(bench, name)?;
    }
    for disk in [first_disk, second_disk] {
        let _ = fs::remove_file(disk);
    }
    Ok(vec![
        "a job without Docker found npm and pnpm on its cache, its own, and the top level not".to_string(),
        "the next, on a copy, had the packages and not the first job's log".to_string(),
    ])
}

/// A job of 2 GB with this script on a disk, to its end.
fn job_with_disk(bench: &Bench, name: &str, script: &str, docker: Docker) -> Fallible<Finished> {
    let running = start_job(bench, name, 2048, 300, script, &[], docker)?;
    finish(bench, running, Duration::from_secs(360), &mut |_, _| Ok(()))
}

/// A Docker job of 4 GB with this script, to its end.
fn job_with(bench: &Bench, name: &str, script: &str, docker: Docker) -> Fallible<Finished> {
    let running = start_job(bench, name, 4096, 300, script, &[], docker)?;
    finish(bench, running, Duration::from_secs(360), &mut |_, _| Ok(()))
}

/// `a.b.c.d/n` as a network and its mask.
fn cidr(text: &str) -> Option<(u32, u32)> {
    let (address, prefix) = text.split_once('/')?;
    let prefix: u32 = prefix.parse().ok().filter(|prefix| *prefix <= 32)?;
    let mask = u32::MAX.checked_shl(32 - prefix).unwrap_or(0);
    Some((
        u32::from(address.parse::<std::net::Ipv4Addr>().ok()?) & mask,
        mask,
    ))
}

/// The address a machine's supervisor says its network got (`network up in … address 192.168.64.3`).
fn address_of(console: &str) -> Option<String> {
    console
        .split("address ")
        .nth(1)
        .and_then(|rest| rest.split_whitespace().next().map(str::to_string))
}

/// The last value a job printed as `name=value`.
fn printed<'a>(console: &'a str, name: &str) -> Option<&'a str> {
    console
        .lines()
        .rev()
        .find_map(|line| line.trim().strip_prefix(name)?.strip_prefix('='))
}

fn inside(bench: &Bench) -> Fallible<Vec<String>> {
    const REFUSED: [&str; 16] = [
        "status-pipe",
        "first-environ",
        "oom-floor",
        "core-pattern",
        "write-shared",
        "remount-sys",
        "remount-shared",
        "umount-settings",
        "umount-memory",
        "umount-shared",
        "fresh-proc",
        "fresh-sys",
        "swap",
        "vsock-host",
        "vsock-port",
        "root-nodev",
    ];
    let took_out = take_out_planted_key(bench)?;
    let running = start(bench, "it-inside", 512, 420, INSIDE_PROBES, &[])?;
    let environment = environment_of(running.child.id());
    let finished = finish(bench, running, Duration::from_secs(480), &mut |_, _| Ok(()))?;
    expect(
        !environment.is_empty() && !holds_a_secret(&environment),
        "the vm-host's environment could not be read, or holds a planted marker, a console token or a PEM header",
    )?;
    let value = |name: &str| printed(&finished.console, name).unwrap_or("not tried");
    // Nothing of the host's key or token reaches the guest: not its environment, the kernel's command line, the
    // mounts, nor any file.
    let keys = ["key-env", "key-cmdline", "key-mounts"]
        .iter()
        .map(|name| format!("{name}={}", value(name)))
        .collect::<Vec<_>>()
        .join(" ");
    expect(
        ["key-env", "key-cmdline", "key-mounts"]
            .iter()
            .all(|name| value(name) == "1")
            // 0 or 1 by what it found, 2 when some file could not be read; 124 is a search cut short.
            && ["0", "1", "2"].contains(&value("key-search"))
            && value("key-files") == "0",
        format!(
            "the guest found the host's key or token, or could not look: {keys} key-search={} key-files={}",
            value("key-search"),
            value("key-files")
        ),
    )?;
    let line = REFUSED
        .iter()
        .chain(&["control", "swaps"])
        .map(|name| format!("{name}={}", value(name)))
        .collect::<Vec<_>>()
        .join(" ");
    expect(
        value("control") == "0",
        format!("the job's root could not even write a file of its own: {line}"),
    )?;
    // `root-nodev` is a question, the others are tries: the root has no device files when the answer is 0.
    let open: Vec<&str> = REFUSED
        .iter()
        .copied()
        .filter(|name| match (*name, value(name)) {
            (_, "not tried") => true,
            ("root-nodev", answer) => answer != "0",
            (_, answer) => answer == "0",
        })
        .collect();
    expect(
        open.is_empty() && value("swaps") == "0",
        format!(
            "the job's root got at its own machine ({}): {line}",
            open.join(", ")
        ),
    )?;
    // The kernel took xino=on: a folder keeps its inode number when memory pressure drops it (disks.rs).
    expect(
        value("root-xino") == "0",
        format!(
            "the job's root has no stable inode numbers: root-xino={}",
            value("root-xino")
        ),
    )?;
    // The kernel has nft_limit, which a job's own rules with a rate limit need (guest.rs, MODULES).
    expect(
        value("nft-limit") == "0",
        format!(
            "the guest's kernel has no nft_limit, so a job's rules with a limit are refused: nft-limit={}",
            value("nft-limit")
        ),
    )?;
    // What the job wrote at the pipe its end is reported on changed nothing: its end is its own exit code.
    ended(&finished, "failed")?;
    expect(
        finished.state["end"]["summary"]["exit_code"] == 7,
        format!("the job's end is not its own: {}", finished.state["end"]),
    )?;
    tidy(bench, "it-inside")?;
    Ok(vec![
        took_out,
        format!("no planted key or token in the vm-host's environment nor anywhere in the guest: {keys}"),
        "refused to the job's root, whose job then ended with its own exit code 7:".to_string(),
        line,
    ])
}

#[cfg(target_os = "macos")]
fn launchd(bench: &Bench) -> Fallible<Vec<String>> {
    let job = "it-launchd";
    let uid = output("id", &["-u"]).trim().to_string();
    // An agent touches no other volume without the owner's consent, and waits for it for good. So all it touches
    // is in the temporary folder: the binary, its own files and a state folder with the image.
    let folder = std::env::temp_dir().join(AGENT);
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir_all(&folder)?;
    let path = |name: &str| folder.join(name).display().to_string();
    let binary = folder.join("codefusion-runner");
    fs::copy(&bench.binary, &binary)?;
    let bench = &Bench {
        binary: binary.clone(),
        state: folder.join("state"),
        work: folder.clone(),
        image: bench.image.clone(),
        release: bench.release.clone(),
    };
    install(&binary, &bench.release, &bench.image, &bench.state)?;
    fs::write(
        path("launchd.json"),
        request(
            bench,
            job,
            512,
            120,
            "echo waiting; sleep 15; echo survived",
            Docker::No,
        )
        .to_string(),
    )?;
    // The daemon's stand-in: it starts a vm-host and is gone two seconds later.
    fs::write(
        path("launchd.sh"),
        format!(
            "#!/bin/sh\n'{}' vm --state-dir '{}' < '{}' > '{}' 2> '{}' &\nsleep 2\n",
            path("codefusion-runner"),
            bench.state.display(),
            path("launchd.json"),
            path("launchd.out"),
            path("launchd.err")
        ),
    )?;
    fs::write(
        path("launchd.plist"),
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>Label</key><string>{AGENT}</string>
<key>ProgramArguments</key><array><string>/bin/sh</string><string>{}</string></array>
<key>RunAtLoad</key><true/>
</dict></plist>
"#,
            path("launchd.sh")
        ),
    )?;
    let domain = format!("gui/{uid}");
    let loaded = Command::new("launchctl")
        .args(["bootstrap", &domain, &path("launchd.plist")])
        .status()?;
    expect(loaded.success(), "launchctl bootstrap refused the test's agent")?;
    let outcome = (|| {
        // The first job in a state folder makes its disk's template first.
        let started = within(Duration::from_secs(90), || {
            console_of(bench, job).contains("waiting")
        });
        let said =
            fs::read_to_string(path("launchd.err")).unwrap_or_else(|error| format!("no output: {error}"));
        expect(
            started,
            format!("the job never started under launchd: {}", tail(&said)),
        )?;
        let gone = within(Duration::from_secs(10), || {
            !output("launchctl", &["print", &format!("{domain}/{AGENT}")]).contains("state = running")
        });
        expect(gone, "the agent's own process did not end")?;
        let host = state_of(bench, job)["pid"]
            .as_u64()
            .ok_or("the state file names no pid")? as u32;
        sleep(Duration::from_secs(3));
        expect(
            alive(host),
            "launchd took the vm-host with the agent that started it",
        )?;
        expect(
            within(Duration::from_secs(60), || {
                state_of(bench, job)["stage"] == "ended"
            }),
            "the job did not end",
        )?;
        let state = state_of(bench, job);
        expect(
            state["end"]["end"] == "ok" && console_of(bench, job).contains("survived"),
            format!("the job ended {}", state["end"]),
        )?;
        expect(
            within(Duration::from_secs(10), || !alive(host)),
            "the vm-host stayed after its job",
        )
    })();
    let _ = Command::new("launchctl")
        .args(["bootout", &format!("{domain}/{AGENT}")])
        .stderr(Stdio::null())
        .status();
    // A vm-host that is still there has failed the scenario: it is not left to run on.
    let hosts = || output("pgrep", &["-f", &path("codefusion-runner")]);
    for host in hosts().lines().filter_map(|line| line.trim().parse().ok()) {
        signal(host, "KILL");
    }
    within(Duration::from_secs(20), || hosts().trim().is_empty());
    let _ = fs::remove_dir_all(&folder);
    outcome?;
    Ok(vec![
        "a vm-host started by a launchd agent that ended 2 s later ran its job to `ok`, 15 s on".to_string(),
    ])
}

#[cfg(target_os = "macos")]
fn timers(bench: &Bench) -> Fallible<Vec<String>> {
    // 1500 timers of 2 ms, how late each fired, then how many times a loop spins in a second.
    let script = r#"node -e '
const d = []; let n = 0;
function step() { const t = performance.now(); setTimeout(() => { d.push(performance.now() - t - 2); if (++n < 1500) step(); else done(); }, 2); }
function done() { d.sort((a, b) => a - b); let spins = 0; const until = performance.now() + 1000; while (performance.now() < until) spins++;
  console.log("late-us p50=" + Math.round(d[750] * 1000) + " p99=" + Math.round(d[1485] * 1000) + " most=" + Math.round(d[1499] * 1000) + " spins=" + spins); }
step();'"#;
    let mut lines = Vec::new();
    for (name, wrap) in [
        ("as started", &[][..]),
        ("taskpolicy -c utility", &["taskpolicy", "-c", "utility"][..]),
        (
            "taskpolicy -c background",
            &["taskpolicy", "-c", "background"][..],
        ),
    ] {
        let running = start(bench, "it-timers", 1024, 120, script, wrap)?;
        let finished = match finish(bench, running, Duration::from_secs(150), &mut |_, _| Ok(())) {
            Ok(finished) => finished,
            // A clamped tier gets what the Mac's other work leaves. With more work than CPUs that can be nothing,
            // which is what this scenario is here to show, so it is a number and no failure. Any other end is one.
            Err(error) => {
                let (average, cpus) = load();
                if wrap.is_empty() || !error.is::<StillRunning>() || average <= cpus as f64 {
                    return Err(error);
                }
                lines.push(format!(
                    "{name}: not done on a Mac with a load average of {average:.0} on {cpus} CPUs: {error}"
                ));
                continue;
            }
        };
        ended(&finished, "ok")?;
        let line = finished
            .console
            .lines()
            .find(|line| line.contains("late-us"))
            .ok_or("the job printed no timing")?;
        lines.push(format!(
            "{name}: {} (boot {} ms)",
            line.trim(),
            finished.state["boot_ms"]
        ));
    }
    Ok(lines)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_replacement_that_finds_nothing_is_an_error() {
        assert_eq!(replaced("a 200 b", "200", "100").expect("it is there"), "a 100 b");
        for text in ["a 300 b", "", "200 and 200"] {
            assert!(replaced(text, "200", "100").is_err(), "{text:?}");
        }
        assert!(replaced(HOLDS_ALL_IT_GETS, "200 * 1048576", "100 * 1048576").is_ok());
    }

    #[test]
    fn the_guests_search_names_the_planted_markers_without_holding_them() {
        for marker in [KEY_MARKER, TOKEN_MARKER, "-----BEGIN", "cfr_"] {
            assert!(!INSIDE_PROBES.contains(marker), "{marker}");
            assert!(holds_a_secret(&format!("A={marker}x")), "{marker}");
        }
        // The script's pieces, as bash joins them.
        let joined = INSIDE_PROBES.replace("''", "");
        assert!(joined.contains(&format!("k='{KEY_MARKER}'")));
        assert!(joined.contains(&format!("t='{TOKEN_MARKER}'")));
        assert!(joined.contains("b='-----BEGIN'") && joined.contains("c='cfr_'"));
        assert!(!holds_a_secret("PATH=/usr/bin\nHOME=/Users/someone\n"));
    }

    #[test]
    fn a_network_is_read_with_its_mask() {
        assert_eq!(cidr("172.17.0.0/16"), Some((0xac11_0000, 0xffff_0000)));
        assert_eq!(
            cidr("172.17.9.9/16"),
            Some((0xac11_0000, 0xffff_0000)),
            "the network, not the address"
        );
        assert_eq!(cidr("10.0.0.1/32"), Some((0x0a00_0001, u32::MAX)));
        assert_eq!(cidr("0.0.0.0/0"), Some((0, 0)));
        for bad in ["172.17.0.0/33", "172.17.0.0", "fd00::/8", "/16", "a.b.c.d/8"] {
            assert_eq!(cidr(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_boot_time_is_read_in_its_own_unit() {
        let line = |time: &str| format!("kernel 6.12: ready after {time}, ended after 2.10s (power-off)");
        assert_eq!(ms_after(&line("271.00ms"), "ready after "), Some(271.0));
        assert_eq!(ms_after(&line("1.52s"), "ready after "), Some(1520.0));
        assert_eq!(ms_after(&line("900.00µs"), "ready after "), Some(0.9));
        assert_eq!(ms_after(&line("soon"), "ready after "), None);
        assert_eq!(ms_after("nothing", "ready after "), None);
    }

    #[test]
    fn kill_is_never_given_a_number_that_names_a_group() {
        assert_eq!(pid_arg(0), None);
        assert_eq!(pid_arg(1).as_deref(), Some("1"));
        assert_eq!(pid_arg(i32::MAX as u32).as_deref(), Some("2147483647"));
        assert_eq!(pid_arg(i32::MAX as u32 + 1), None);
        assert_eq!(pid_arg(u32::MAX), None);
    }
}
