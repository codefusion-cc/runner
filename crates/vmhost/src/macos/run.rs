//! One macOS job: the machine runs GitHub's Actions runner from its share by itself and powers off; the vm-host
//! starts it, watches it end, and ends it at the deadline or on a stop.

use super::store::{AUX, DISK, HARDWARE_MODEL, MacStore, not_newer_than_host, owned_bytes};
use super::sweep::{MACHINE_FILE, OWNER_FILE, remove_job_folder};
use super::{BLOCKED, JITCONFIG, SHARE};
use crate::control;
use crate::driver::{RunError, bind_control, fresh_console, replace, socket_fits};
use crate::layout::{Layout, make_dir, private, write_private};
use crate::machine::{CONSOLE_FULL, Event, Limits};
use crate::request::{JobRequest, RequestError};
use crate::state::{End, Ended, JobState, Stage};
use crate::task::{describe, now_s};
use cf_guest_proto::{StopReason, Workload};
use cf_vmm::{Disk, GuestKind, MacOsGuest, Network, Owner, Vm, VmExit, VmSpec, Vmm};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How a macOS job is ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MacWaits {
    /// From asking the guest to shut down at the deadline or on a cancel to stopping the machine by force. A stop
    /// from the daemon gives the grace it names instead, no later than the deadline and this.
    pub request: Duration,
    /// From the forced stop to killing the framework's process.
    pub stop: Duration,
}

impl MacWaits {
    /// The waits of a job under the Runner's `limits`: the guest gets a Linux job's deadline grace to shut down, and
    /// the machine a stop's slack to end once stopped. The daemon kills a vm-host it asked to stop only after the
    /// grace, the slack and `limits.kill` more, which leaves the kill of a machine that hangs and the folder's removal
    /// time.
    pub fn of(limits: &Limits) -> Self {
        Self {
            request: limits.deadline_grace,
            stop: limits.stop_slack,
        }
    }
}

/// How often the machine is looked at when nothing else happens.
const TICK: Duration = Duration::from_millis(200);

/// Where a job is in being ended.
#[derive(Debug, Clone, Copy)]
enum Ending {
    Running,
    /// The guest was asked to shut down, until this time.
    Asked(StopReason, Instant),
    /// The machine was stopped by force, at this time: for a stop, or for a console past its cap.
    Stopped(Option<StopReason>, Instant),
    /// Its process was killed.
    Killed(Option<StopReason>),
}

/// Runs a macOS job to its end, as [`crate::run`] does a Linux one: the same state file, socket and console log,
/// but no channel to the guest. Its clones of the image's disks and its share live in `<store>/jobs/<job>/`, gone
/// when this returns. `host` is this Mac's macOS version, which the image's may not pass.
pub fn run_macos(
    vmm: &dyn Vmm,
    layout: &Layout,
    request: JobRequest,
    limits: Limits,
    waits: MacWaits,
    host: Option<&str>,
    cancel: &AtomicBool,
) -> Result<JobState, RunError> {
    request.check()?;
    let (GuestKind::MacOs, Some(store)) = (request.guest, &request.macos_store) else {
        return Err(RequestError::Refused("not a macOS job").into());
    };
    let store = MacStore::new(store);
    let manifest = store.installed(&request.image).map_err(RunError::MacOs)?;
    not_newer_than_host(&manifest.macos_version, host).map_err(RunError::MacOs)?;
    let job = request.job.clone();
    let io = |path: &Path| {
        let path = path.display().to_string();
        move |error| RunError::Io(path, error)
    };
    for folder in [layout.run(), layout.logs(), store.jobs()] {
        make_dir(&folder).map_err(io(&folder))?;
        private(&folder).map_err(RunError::NotPrivate)?;
    }
    socket_fits(&layout.socket(&job))?;
    if layout.state(&job).exists() {
        return Err(RunError::Exists(job));
    }
    let folder = store.job(&job);
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&folder)
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => RunError::Exists(job.clone()),
            _ => RunError::Io(folder.display().to_string(), error),
        })?;
    // Who runs the job, first: a Runner that starts again leaves the folder of a vm-host that runs alone.
    claim(&folder, Owner::this(), write_private)?;
    let result = run_in(vmm, layout, &store, &folder, request, limits, waits, cancel);
    let _ = remove_job_folder(&folder);
    let _ = fs::remove_file(layout.socket(&job));
    result
}

/// Writes who runs the job into its new folder, or removes the folder and fails the job: a folder with no owner is
/// one a stopped Runner left, and the next look removes it under the running machine.
fn claim(
    folder: &Path,
    owner: Option<Owner>,
    write: impl Fn(&Path, &[u8]) -> std::io::Result<()>,
) -> Result<(), RunError> {
    let path = folder.join(OWNER_FILE);
    let written = match owner {
        Some(me) => write(&path, me.label().as_bytes())
            .map_err(|error| RunError::Io(path.display().to_string(), error)),
        None => Err(RunError::MacOs(
            "the system does not say when this vm-host started, which its job's folder must name".into(),
        )),
    };
    if written.is_err() {
        let _ = remove_job_folder(folder);
    }
    written
}

/// Writes the machine's process into the job's folder, or fails the job: the machine is then killed by the caller.
fn name_machine(
    folder: &Path,
    process: Option<Owner>,
    write: impl Fn(&Path, &[u8]) -> std::io::Result<()>,
) -> Result<(), RunError> {
    let path = folder.join(MACHINE_FILE);
    match process {
        Some(process) => write(&path, process.label().as_bytes())
            .map_err(|error| RunError::Io(path.display().to_string(), error)),
        None => Err(RunError::MacOs(
            "the machine's process cannot be found, which its job's folder must name".into(),
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn run_in(
    vmm: &dyn Vmm,
    layout: &Layout,
    store: &MacStore,
    folder: &Path,
    mut request: JobRequest,
    limits: Limits,
    waits: MacWaits,
    cancel: &AtomicBool,
) -> Result<JobState, RunError> {
    let job = request.job.clone();
    let (state_path, socket_path, console) = (layout.state(&job), layout.socket(&job), layout.console(&job));
    fresh_console(&console)?;
    let started = Instant::now();
    let clones = [folder.join(DISK), folder.join(AUX)];
    let snapshot = |stage: Stage, boot_ms: Option<u64>, end: Option<Ended>| JobState {
        job: job.clone(),
        pid: std::process::id(),
        started_at: now_s() - started.elapsed().as_secs(),
        stage,
        vm_bytes: request.memory_bytes,
        limit_bytes: request.memory_bytes,
        cpus: request.cpus,
        image: request.image.clone(),
        boots: u32::from(boot_ms.is_some()),
        boot_ms,
        usage: None,
        resident_bytes: None,
        scratch_bytes: allocated(&clones),
        cpu_load: None,
        pressure_peak: None,
        host_cpu: None,
        host_cpu_at: None,
        host_cpu_peak: None,
        host_io_peak: None,
        disk_read_bytes: None,
        disk_written_bytes: None,
        oom: None,
        end,
    };
    let published = Arc::new(Mutex::new(String::new()));
    let publish = |state: &JobState| {
        let text = serde_json::to_string(state).unwrap_or_default();
        replace(&state_path, &text);
        if let Ok(mut published) = published.lock() {
            *published = text;
        }
    };
    publish(&snapshot(Stage::Booting, None, None));
    let listener = bind_control(&socket_path, &state_path)?;
    let (sender, asked) = mpsc::sync_channel::<(StopReason, Duration)>(16);
    let done = Arc::new(AtomicBool::new(false));
    control::serve(
        listener,
        published.clone(),
        move |event| {
            if let Event::StopAsked { reason, grace } = event {
                let _ = sender.try_send((reason, grace));
            }
        },
        done.clone(),
    );
    let ended = |reason: Option<StopReason>, end: End, message: String| {
        done.store(true, Ordering::Relaxed);
        let end = reason.map_or(end, End::of_stop);
        Ended {
            end,
            message: Some(message),
            summary: None,
            at: now_s(),
        }
    };

    // The machine's own copies: clones on the store's volume, which share every block until the guest writes.
    let image = store.image(&request.image);
    let (disk, aux, share) = (folder.join(DISK), folder.join(AUX), folder.join(SHARE));
    let prepared = crate::scratch::copy(&image.join(DISK), &disk)
        .and_then(|()| crate::scratch::copy(&image.join(AUX), &aux))
        .and_then(|()| share_job(&share, &mut request.workload));
    if let Err(why) = prepared {
        done.store(true, Ordering::Relaxed);
        let _ = fs::remove_file(&state_path);
        return Err(RunError::Scratch(why));
    }
    let stop_before = cancel
        .load(Ordering::Relaxed)
        .then_some(StopReason::Cancelled)
        .or_else(|| asked.try_recv().ok().map(|(reason, _)| reason));
    if let Some(reason) = stop_before {
        let state = snapshot(
            Stage::Ended,
            None,
            Some(ended(
                Some(reason),
                End::Cancelled,
                "stopped before its machine started".into(),
            )),
        );
        publish(&state);
        return Ok(state);
    }

    let spec = VmSpec {
        kernel: Default::default(),
        initramfs: Default::default(),
        memory_bytes: request.memory_bytes,
        cpus: request.cpus as usize,
        disks: vec![Disk {
            path: disk,
            id: "macos".into(),
            read_only: false,
        }],
        network: Network::Nat,
        console: console.clone(),
        layer_bytes: None,
        macos: Some(MacOsGuest {
            aux,
            hardware_model: image.join(HARDWARE_MODEL),
            share,
        }),
    };
    let vm = match vmm.start(&spec) {
        Ok(vm) => vm,
        Err(error) => {
            // Not booted again: a refusal (Apple's two machines taken by something else, an image this Mac cannot
            // run) would only be refused again. The job ends, and its slot goes back.
            let state = snapshot(
                Stage::Ended,
                None,
                Some(ended(None, End::BootFailed, error.to_string())),
            );
            publish(&state);
            return Ok(state);
        }
    };
    // A machine its folder does not name is one neither the sweep nor `clear_job` could end once this is gone.
    if let Err(error) = name_machine(folder, vm.process(), write_private) {
        vm.kill();
        drop(vm);
        done.store(true, Ordering::Relaxed);
        let _ = fs::remove_file(&state_path);
        return Err(error);
    }
    let boot_ms = Some(started.elapsed().as_millis() as u64);
    let running = Instant::now();
    publish(&snapshot(Stage::Running, boot_ms, None));

    let mut ending = Ending::Running;
    let mut console_full = false;
    let (mut cancelled, mut timed_out) = (false, false);
    let mut published_at = Instant::now();
    let exit = loop {
        if let Some(exit) = vm.wait(TICK) {
            break exit;
        }
        let now = Instant::now();
        // As a Linux job's: a guest past the console's cap is stopped by force at once, before it fills the disk.
        if !console_full && fs::metadata(&console).is_ok_and(|log| log.len() > limits.console_bytes) {
            console_full = true;
            ending = match ending {
                Ending::Running => force(vm.as_ref(), None, now),
                Ending::Asked(reason, _) => force(vm.as_ref(), Some(reason), now),
                other => other,
            };
        }
        // The waits run out on the tick after the one that started them: a guest asked with no grace gets one look.
        ending = match ending {
            Ending::Asked(reason, until) if now >= until => force(vm.as_ref(), Some(reason), now),
            Ending::Stopped(reason, at) if now.duration_since(at) >= waits.stop => {
                vm.kill();
                Ending::Killed(reason)
            }
            other => other,
        };
        // As a Linux job's stop: the guest has the grace it was given, and no stop gives it longer than the deadline
        // would have. A cancel and the deadline are asked once each, so the daemon's stops behind them are read; every
        // stop queued is taken in the order it came. The first reason is the job's; a later stop only ends it sooner.
        let mut asks = Vec::new();
        if !cancelled && cancel.load(Ordering::Relaxed) {
            cancelled = true;
            asks.push((StopReason::Cancelled, waits.request));
        }
        if !timed_out && running.elapsed() >= limits.deadline {
            timed_out = true;
            asks.push((StopReason::Timeout, waits.request));
        }
        asks.extend(asked.try_iter());
        let latest = now.max(running + limits.deadline) + waits.request;
        let until = asks
            .into_iter()
            .map(|(reason, grace)| (reason, (now + grace).min(latest)))
            .reduce(|(first, at), (_, later)| (first, at.min(later)));
        ending = match (ending, until) {
            (Ending::Running, Some((reason, until))) => {
                if vm.request_stop().is_ok() {
                    Ending::Asked(reason, until)
                } else {
                    force(vm.as_ref(), Some(reason), now)
                }
            }
            (Ending::Asked(reason, at), Some((_, sooner))) => Ending::Asked(reason, at.min(sooner)),
            (other, _) => other,
        };
        let stage = match ending {
            Ending::Running => Stage::Running,
            Ending::Asked(..) => Stage::Stopping,
            Ending::Stopped(..) | Ending::Killed(_) => Stage::Killing,
        };
        if published_at.elapsed() >= limits.publish {
            published_at = Instant::now();
            publish(&JobState {
                resident_bytes: vm.resident(),
                ..snapshot(stage, boot_ms, None)
            });
        }
    };
    let reason = match ending {
        Ending::Running => None,
        Ending::Asked(reason, _) => Some(reason),
        Ending::Stopped(reason, _) | Ending::Killed(reason) => reason,
    };
    let message = match (&exit, reason) {
        _ if console_full => CONSOLE_FULL.to_string(),
        (VmExit::Guest, None) => "the guest powered off by itself; GitHub has the job's result".to_string(),
        (exit, _) => describe(exit),
    };
    let end = match exit {
        VmExit::Guest if !console_full => End::Ok,
        _ => End::GuestLost,
    };
    // Let go of the machine before its files go: the framework's process holds them open.
    drop(vm);
    let state = snapshot(Stage::Ended, boot_ms, Some(ended(reason, end, message)));
    publish(&state);
    Ok(state)
}

/// What the guest keeps its job from: the private and special ranges, the host's loopback, and the networks the
/// host is in (a local network, a VPN), each once and in that order, one `a.b.c.d/n` a line.
pub fn blocked_networks(host: &[crate::host_net::Network]) -> String {
    let mut seen = Vec::new();
    let ranges = cf_nft::BLOCKED.iter().copied();
    for network in ranges.chain([([127, 0, 0, 0], 8)]).chain(host.iter().copied()) {
        if !seen.contains(&network) {
            seen.push(network);
        }
    }
    seen.iter()
        .map(|([a, b, c, d], prefix)| format!("{a}.{b}.{c}.{d}/{prefix}\n"))
        .collect()
}

/// What these files take of their disk that is theirs alone ([`owned_bytes`]): a clone shares every block with its
/// image until the guest writes it. `None` while none of them is there.
fn allocated(files: &[std::path::PathBuf]) -> Option<u64> {
    files
        .iter()
        .filter_map(|file| owned_bytes(file))
        .reduce(u64::saturating_add)
}

/// Stops the machine by force, or kills it at once when it takes no stop.
fn force(vm: &dyn Vm, reason: Option<StopReason>, now: Instant) -> Ending {
    if vm.stop().is_ok() {
        Ending::Stopped(reason, now)
    } else {
        vm.kill();
        Ending::Killed(reason)
    }
}

/// Makes the job's share: one folder the guest mounts read-only, with `jitconfig`, the Actions runner's one-job
/// configuration, and `blocked`, the networks the guest keeps the job from, each readable by this user alone (0400).
/// The configuration leaves the request here and nowhere else.
fn share_job(share: &Path, workload: &mut Workload) -> Result<(), String> {
    let Workload::ActionsRunner { jit_config } = workload else {
        return Err("a macOS job runs GitHub's Actions runner only".into());
    };
    let say = |error: std::io::Error| format!("the job's share: {error}");
    fs::DirBuilder::new().mode(0o700).create(share).map_err(say)?;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(share.join(JITCONFIG))
        .map_err(say)?;
    file.write_all(jit_config.expose().as_bytes()).map_err(say)?;
    drop(file);
    // The guest's firewall reads it before the job's user logs in; a guest that finds none runs no job.
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o400)
        .open(share.join(BLOCKED))
        .and_then(|mut file| file.write_all(blocked_networks(&crate::host_net::host_networks()).as_bytes()))
        .map_err(say)?;
    *workload = Workload::Command { argv: Vec::new() };
    fs::set_permissions(share, fs::Permissions::from_mode(0o500)).map_err(say)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine the folder cannot name fails the job, whether its process is unknown or the write fails.
    #[test]
    fn a_machine_that_cannot_be_named_fails_the_job() {
        let dir = std::env::temp_dir();
        let me = Owner::this().expect("this process");
        let wrote = std::cell::Cell::new(false);
        let write = |_: &Path, _: &[u8]| {
            wrote.set(true);
            Ok(())
        };
        assert!(name_machine(&dir, Some(me), write).is_ok());
        assert!(wrote.get());
        assert!(name_machine(&dir, None, |_, _| Ok(())).is_err());
        let full = name_machine(&dir, Some(me), |_, _| {
            Err(std::io::Error::other("the disk is full"))
        });
        assert!(full.unwrap_err().to_string().contains("the disk is full"));
    }

    /// A folder with no owner in it would be taken for one a stopped Runner left, and removed under the running job.
    #[test]
    fn a_job_whose_owner_cannot_be_written_or_known_fails_and_leaves_no_folder() {
        let dir = std::env::temp_dir().join(format!("cf-claim-{}", std::process::id()));
        let me = Owner::this().expect("this process");
        for (owner, fails) in [(Some(me), true), (None, false)] {
            fs::create_dir_all(&dir).unwrap();
            let refused = claim(&dir, owner, |_, _| {
                if fails {
                    Err(std::io::Error::other("the disk is full"))
                } else {
                    Ok(())
                }
            });
            assert!(refused.is_err(), "owner {owner:?}");
            assert!(!dir.exists(), "owner {owner:?}");
        }
        fs::create_dir_all(&dir).unwrap();
        claim(&dir, Some(me), write_private).unwrap();
        assert_eq!(fs::read_to_string(dir.join(OWNER_FILE)).unwrap(), me.label());
        fs::remove_dir_all(&dir).unwrap();
    }
}
