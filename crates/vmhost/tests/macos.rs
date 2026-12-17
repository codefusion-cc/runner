//! macOS jobs: installing an image, whether a host can run one, a job against a scripted machine, and what a
//! Runner that stopped left behind.

use cf_guest_proto::{Secret, StopReason, Workload};
use cf_vmhost::control::{self, Request};
use cf_vmhost::macos::{
    self, AUX, BLOCKED, DISK, HARDWARE_MODEL, IMAGE_FILES, Installed, JITCONFIG, MACHINE_FILE, MANIFEST,
    MacOsSettings, MacStore, MacWaits, OWNER_FILE, SHARE, blocked_networks, clear_job, run_macos, sweep,
};
use cf_vmhost::{End, JobRequest, JobState, Layout, Limits, RunError, Stage};
use cf_vmm::testing::{FakeVmm, Script, Stop};
use cf_vmm::{GuestKind, Owner, VmmError};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

const TOKEN: &str = "jit-registration-do-not-leak-7f3a";
const HOST: Option<&str> = Some("26.1");

fn hex(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn contents(name: &str) -> Vec<u8> {
    format!("the bytes of {name}").into_bytes()
}

/// A bundle of version `v1` with macOS `macos`, as `macos-image install` reads one.
fn bundle(dir: &Path, macos: &str) -> PathBuf {
    let bundle = dir.join("bundle");
    fs::create_dir_all(&bundle).unwrap();
    let mut files = BTreeMap::new();
    for name in IMAGE_FILES {
        let bytes = contents(name);
        fs::write(bundle.join(name), &bytes).unwrap();
        files.insert(
            name.to_string(),
            serde_json::json!({ "sha256": hex(&bytes), "size": bytes.len() }),
        );
    }
    let manifest = serde_json::json!({
        "version": "v1",
        "macos_version": macos,
        "macos_build": "25B78",
        "ipsw_sha256": "a".repeat(64),
        "runner_version": "2.330.0",
        "files": files,
    });
    fs::write(bundle.join(MANIFEST), manifest.to_string()).unwrap();
    bundle
}

/// The SHA-256 of a bundle's manifest as it is now: the owner's word for it.
fn sha_of(bundle: &Path) -> String {
    hex(&fs::read(bundle.join(MANIFEST)).unwrap())
}

/// The SHA-256 of the manifest of the bundle [`installed`] installs.
fn installed_sha() -> String {
    let dir = tempfile::tempdir().unwrap();
    sha_of(&bundle(dir.path(), "26.0"))
}

/// A store under `dir` with `v1` installed.
fn installed(dir: &Path) -> MacStore {
    let store = MacStore::new(dir.join("store"));
    let bundle = bundle(dir, "26.0");
    assert!(matches!(
        store.install(&bundle, "v1", &sha_of(&bundle), HOST),
        Ok(Installed::New(_))
    ));
    store
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

// --- install ---

#[test]
fn an_install_verifies_every_file_into_a_store_of_this_user_alone_and_a_second_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let store = installed(dir.path());
    assert_eq!(mode(store.root()), 0o700);
    for name in IMAGE_FILES {
        assert_eq!(fs::read(store.image("v1").join(name)).unwrap(), contents(name));
        assert_eq!(mode(&store.image("v1").join(name)), 0o600);
    }
    let manifest = store.installed("v1").unwrap();
    assert_eq!(manifest.macos_version, "26.0");
    let bundle = dir.path().join("bundle");
    let again = store.install(&bundle, "v1", &sha_of(&bundle), HOST).unwrap();
    assert_eq!(again, Installed::Already(manifest));
    assert!(store.installed("v2").unwrap_err().contains("not installed"));
}

/// Changes the bundle one way and expects the install to refuse it with these words, leaving nothing installed.
fn refused(change: impl FnOnce(&Path), version: &str, host: Option<&str>, words: &str) {
    let dir = tempfile::tempdir().unwrap();
    let bundle = bundle(dir.path(), "26.0");
    change(&bundle);
    let store = MacStore::new(dir.path().join("store"));
    let error = store
        .install(&bundle, version, &sha_of(&bundle), host)
        .unwrap_err();
    assert!(error.contains(words), "{error:?} does not say {words:?}");
    assert!(store.installed(version).is_err());
    if store.images().exists() {
        let left: Vec<_> = fs::read_dir(store.images())
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name())
            .collect();
        assert!(left.is_empty(), "the refused install left {left:?}");
    }
}

#[test]
fn a_bundle_missing_a_file_is_refused() {
    refused(
        |bundle| fs::remove_file(bundle.join(AUX)).unwrap(),
        "v1",
        HOST,
        "aux.img is missing",
    );
}

#[test]
fn a_bundle_with_a_file_the_manifest_does_not_name_is_refused() {
    refused(
        |bundle| fs::write(bundle.join("extra.img"), b"x").unwrap(),
        "v1",
        HOST,
        "extra.img is not in the manifest",
    );
}

#[test]
fn a_file_of_another_size_is_refused() {
    refused(
        |bundle| fs::write(bundle.join(DISK), b"short").unwrap(),
        "v1",
        HOST,
        "5 bytes where the manifest says",
    );
}

#[test]
fn a_file_of_the_same_size_and_other_bytes_is_refused() {
    let change = |bundle: &Path| {
        let mut bytes = contents(HARDWARE_MODEL);
        bytes[0] ^= 1;
        fs::write(bundle.join(HARDWARE_MODEL), bytes).unwrap();
    };
    refused(change, "v1", HOST, "where the manifest says");
}

#[test]
fn a_symbolic_link_in_place_of_a_file_is_refused() {
    let change = |bundle: &Path| {
        let elsewhere = bundle.parent().unwrap().join("elsewhere");
        fs::rename(bundle.join(DISK), &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, bundle.join(DISK)).unwrap();
    };
    refused(change, "v1", HOST, "symbolic link");
}

#[test]
fn an_image_newer_than_the_hosts_macos_is_refused_and_one_as_new_is_not() {
    refused(|_| {}, "v1", Some("25.9.9"), "newer than this Mac's 25.9.9");
    refused(|_| {}, "v1", None, "could not be read");
    let dir = tempfile::tempdir().unwrap();
    let store = MacStore::new(dir.path().join("store"));
    let bundle = bundle(dir.path(), "26.0");
    assert!(
        store
            .install(&bundle, "v1", &sha_of(&bundle), Some("26.0"))
            .is_ok()
    );
}

#[test]
fn a_bundle_of_another_version_or_a_version_with_a_path_in_it_is_refused() {
    refused(|_| {}, "v2", HOST, "is version v1 and was to be installed as v2");
    refused(|_| {}, "../v1", HOST, "is not a version");
}

#[test]
fn an_image_whose_verified_mark_or_a_file_is_gone_is_not_installed() {
    let dir = tempfile::tempdir().unwrap();
    let store = installed(dir.path());
    fs::write(store.image("v1").join(DISK), b"grown or shrunk").unwrap();
    assert!(
        store
            .installed("v1")
            .unwrap_err()
            .contains("not the file the image was installed with")
    );
    let store = MacStore::new(dir.path().join("store"));
    fs::remove_file(store.image("v1").join("verified")).unwrap();
    assert!(store.installed("v1").unwrap_err().contains("not installed"));
}

// --- whether the host offers cf-macos-gpu ---

fn settings(store: &Path) -> MacOsSettings {
    MacOsSettings {
        store: store.to_path_buf(),
        image: "v1".into(),
        image_sha256: installed_sha(),
        max_jobs: 1,
    }
}

#[test]
fn a_store_on_a_volume_that_is_not_mounted_is_not_ready_whether_its_folder_is_gone_or_left_plain() {
    let dir = tempfile::tempdir().unwrap();
    let volumes = dir.path().join("Volumes");
    fs::create_dir_all(&volumes).unwrap();
    let store = volumes.join("External/codefusion-runner/macos");
    let error = macos::check(&settings(&store), &volumes, HOST).unwrap_err();
    assert!(error.contains("is not mounted"), "{error}");
    // A plain folder where the volume would be is on the same file system as `/Volumes`: not mounted either.
    installed(&volumes.join("External/codefusion-runner"));
    fs::rename(volumes.join("External/codefusion-runner/store"), &store).unwrap();
    let error = macos::check(&settings(&store), &volumes, HOST).unwrap_err();
    assert!(error.contains(&format!(
        "{} of the macOS store is not mounted",
        volumes.join("External").display()
    )));
}

#[test]
fn a_store_off_the_volumes_is_ready_once_installed_private_and_no_newer_than_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let volumes = dir.path().join("Volumes");
    fs::create_dir_all(&volumes).unwrap();
    let path = dir.path().join("store");
    assert!(
        macos::check(&settings(&path), &volumes, HOST)
            .unwrap_err()
            .contains("is not there")
    );
    let store = installed(dir.path());
    assert_eq!(
        macos::check(&settings(&path), &volumes, HOST).unwrap().version,
        "v1"
    );
    assert!(
        macos::check(&settings(&path), &volumes, Some("15.7"))
            .unwrap_err()
            .contains("newer than this Mac's")
    );
    fs::set_permissions(store.root(), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        macos::check(&settings(&path), &volumes, HOST)
            .unwrap_err()
            .contains("alone (0700)")
    );
    fs::set_permissions(store.root(), fs::Permissions::from_mode(0o700)).unwrap();
    let other = MacOsSettings {
        image: "v2".into(),
        ..settings(&path)
    };
    assert!(
        macos::check(&other, &volumes, HOST)
            .unwrap_err()
            .contains("not installed")
    );
}

// --- a job ---

fn request(job: &str, store: &Path) -> JobRequest {
    JobRequest {
        cache: None,
        job: job.into(),
        host: "mac-1".into(),
        memory_bytes: 8 << 30,
        cpus: 4,
        scratch_bytes: 1 << 30,
        image: "v1".into(),
        workload: Workload::ActionsRunner {
            jit_config: Secret::new(TOKEN.to_string()),
        },
        env: Vec::new(),
        deadline_s: 3600,
        docker: false,
        trusted: None,
        guest: GuestKind::MacOs,
        macos_store: Some(store.to_path_buf()),
    }
}

fn quick(deadline: Duration) -> Limits {
    Limits {
        deadline,
        publish: Duration::ZERO,
        ..Limits::for_deadline(deadline)
    }
}

const WAITS: MacWaits = MacWaits {
    request: Duration::from_millis(300),
    stop: Duration::from_millis(300),
};

struct Job {
    _dir: tempfile::TempDir,
    layout: Layout,
    store: MacStore,
}

fn job() -> Job {
    let dir = tempfile::tempdir().unwrap();
    let store = installed(dir.path());
    Job {
        layout: Layout::new(dir.path().join("state")),
        store,
        _dir: dir,
    }
}

impl Job {
    fn run(&self, vmm: &FakeVmm, deadline: Duration, cancel: &AtomicBool) -> Result<JobState, RunError> {
        run_macos(
            vmm,
            &self.layout,
            request("job-1", self.store.root()),
            quick(deadline),
            WAITS,
            HOST,
            cancel,
        )
    }

    /// Nothing of the job's is left but its state and its console log, and neither holds the registration.
    fn left_clean(&self, state: &JobState) {
        assert!(!self.store.job("job-1").exists(), "the job's folder is left");
        assert!(!self.layout.socket("job-1").exists());
        let on_disk = fs::read_to_string(self.layout.state("job-1")).unwrap();
        assert_eq!(serde_json::from_str::<JobState>(&on_disk).unwrap(), *state);
        for text in [
            on_disk,
            fs::read_to_string(self.layout.console("job-1")).unwrap(),
            format!("{state:?}"),
        ] {
            assert!(!text.contains(TOKEN));
        }
    }
}

fn ended(state: &JobState) -> (End, String) {
    let ended = state.end.as_ref().expect("an end");
    (ended.end, ended.message.clone().unwrap_or_default())
}

/// Waits for job-1 to run, then sends `stop` once and returns when it was answered. The wait only asks the state: a
/// stop sent while the job boots is a real one, which ends it before its machine starts.
fn stop_once_running(layout: &Layout, stop: &Request) -> Instant {
    let since = Instant::now();
    while control::ask(layout, "job-1", &Request::State, Duration::from_secs(1))
        .map(|state| state.stage)
        .ok()
        != Some(Stage::Running)
    {
        assert!(since.elapsed() < Duration::from_secs(5), "never running");
        std::thread::sleep(Duration::from_millis(20));
    }
    let answer = control::ask(layout, "job-1", stop, Duration::from_secs(1)).expect("an answer to the stop");
    assert_eq!(
        answer.stage,
        Stage::Running,
        "the stop came to a job that was running"
    );
    Instant::now()
}

#[test]
fn a_guest_that_powers_off_ends_the_job_ok_with_its_share_read_only_and_everything_of_it_gone() {
    let job = job();
    let vmm = FakeVmm::new([Script::Machine {
        powers_off_after: Some(Duration::from_millis(600)),
        heeds_request: true,
        stop: Stop::Obeys,
    }]);
    let share = job.store.job("job-1").join(SHARE);
    // What the guest would read, looked at while its machine runs.
    let looked = std::thread::spawn(move || {
        let since = Instant::now();
        while since.elapsed() < Duration::from_secs(5) {
            if let Ok(bytes) = fs::read(share.join(JITCONFIG)) {
                return Some((
                    bytes,
                    mode(&share),
                    mode(&share.join(JITCONFIG)),
                    mode(share.parent().unwrap()),
                ));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    });
    let state = job
        .run(&vmm, Duration::from_secs(60), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(
        looked.join().unwrap(),
        Some((TOKEN.as_bytes().to_vec(), 0o500, 0o400, 0o700))
    );
    assert_eq!(state.stage, Stage::Ended);
    assert_eq!(
        ended(&state),
        (
            End::Ok,
            "the guest powered off by itself; GitHub has the job's result".into()
        )
    );
    assert!(state.boot_ms.is_some(), "a job whose machine ran came up");
    assert_eq!((vmm.requests(), vmm.stops(), vmm.kills()), (0, 0, 0));
    let started = vmm.started();
    assert_eq!(started.len(), 1);
    let spec = &started[0];
    let folder = job.store.job("job-1");
    let guest = spec.macos.as_ref().expect("a macOS machine");
    assert_eq!(spec.guest(), GuestKind::MacOs);
    assert_eq!(
        (guest.aux.clone(), guest.share.clone()),
        (folder.join(AUX), folder.join(SHARE))
    );
    assert_eq!(guest.hardware_model, job.store.image("v1").join(HARDWARE_MODEL));
    assert_eq!(spec.disks.len(), 1);
    assert_eq!(
        (spec.disks[0].path.clone(), spec.disks[0].read_only),
        (folder.join(DISK), false)
    );
    assert_eq!((spec.memory_bytes, spec.cpus), (8 << 30, 4));
    job.left_clean(&state);
    // The image's own files are as installed: the machine wrote to its clones.
    assert_eq!(
        fs::read(job.store.image("v1").join(DISK)).unwrap(),
        contents(DISK)
    );
}

/// The networks the guest's firewall blocks: every private and special range, loopback, and the host's own networks
/// after them, each once.
const RANGES: &str = "10.0.0.0/8\n172.16.0.0/12\n192.168.0.0/16\n169.254.0.0/16\n100.64.0.0/10\n0.0.0.0/8\n\
                      192.0.0.0/24\n198.18.0.0/15\n224.0.0.0/4\n240.0.0.0/4\n127.0.0.0/8\n";

#[test]
fn the_blocked_list_is_the_ranges_then_loopback_then_the_hosts_networks_each_once() {
    assert_eq!(blocked_networks(&[]), RANGES);
    assert_eq!(
        blocked_networks(&[
            ([192, 168, 0, 0], 16),
            ([203, 0, 113, 0], 24),
            ([203, 0, 113, 0], 24),
            ([10, 0, 0, 0], 8)
        ]),
        format!("{RANGES}203.0.113.0/24\n")
    );
}

#[test]
fn the_share_holds_the_blocked_networks_of_this_host_read_only_next_to_the_registration() {
    let job = job();
    let vmm = FakeVmm::new([Script::Machine {
        powers_off_after: Some(Duration::from_millis(600)),
        heeds_request: true,
        stop: Stop::Obeys,
    }]);
    let share = job.store.job("job-1").join(SHARE);
    let looked = std::thread::spawn(move || {
        let since = Instant::now();
        while since.elapsed() < Duration::from_secs(5) {
            if fs::symlink_metadata(&share).is_ok_and(|found| found.permissions().mode() & 0o777 == 0o500) {
                return fs::read_to_string(share.join(BLOCKED))
                    .ok()
                    .map(|text| (text, mode(&share.join(BLOCKED))));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    });
    let state = job
        .run(&vmm, Duration::from_secs(60), &AtomicBool::new(false))
        .unwrap();
    let mut expected = RANGES.to_string();
    for (network, prefix) in cf_vmhost::host_networks() {
        let line = format!(
            "{}.{}.{}.{}/{prefix}\n",
            network[0], network[1], network[2], network[3]
        );
        if !expected.lines().any(|seen| format!("{seen}\n") == line) {
            expected.push_str(&line);
        }
    }
    assert_eq!(looked.join().unwrap(), Some((expected, 0o400)));
    job.left_clean(&state);
}

#[test]
fn at_the_deadline_the_guest_is_asked_to_shut_down_and_one_that_does_ends_as_a_timeout() {
    let job = job();
    let vmm = FakeVmm::new([Script::Machine {
        powers_off_after: None,
        heeds_request: true,
        stop: Stop::Obeys,
    }]);
    let state = job
        .run(&vmm, Duration::from_millis(300), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(ended(&state).0, End::Timeout);
    assert_eq!((vmm.requests(), vmm.stops(), vmm.kills()), (1, 0, 0));
    job.left_clean(&state);
}

#[test]
fn a_guest_that_ignores_the_request_is_stopped_and_one_that_hangs_in_the_stop_is_killed() {
    let job = job();
    let vmm = FakeVmm::new([Script::Machine {
        powers_off_after: None,
        heeds_request: false,
        stop: Stop::Hangs,
    }]);
    let since = Instant::now();
    let state = job
        .run(&vmm, Duration::from_millis(200), &AtomicBool::new(false))
        .unwrap();
    assert_eq!(ended(&state).0, End::Timeout);
    assert_eq!((vmm.requests(), vmm.stops(), vmm.kills()), (1, 1, 1));
    // The deadline, the wait for the request and the wait for the stop, each once.
    assert!(
        since.elapsed() >= Duration::from_millis(800),
        "{:?}",
        since.elapsed()
    );
    job.left_clean(&state);
}

#[test]
fn a_stop_from_the_daemon_ends_the_job_with_its_reason_and_a_cancel_as_cancelled() {
    let job = job();
    let vmm = FakeVmm::new([Script::Machine {
        powers_off_after: None,
        heeds_request: true,
        stop: Stop::Obeys,
    }]);
    let layout = job.layout.clone();
    let asker = std::thread::spawn(move || {
        let stop = Request::Stop {
            reason: StopReason::EvictedDisk,
            grace_ms: 0,
        };
        stop_once_running(&layout, &stop);
    });
    let state = job
        .run(&vmm, Duration::from_secs(60), &AtomicBool::new(false))
        .unwrap();
    asker.join().unwrap();
    assert_eq!(ended(&state).0, End::EvictedDisk);
    assert_eq!(vmm.requests(), 1);
    job.left_clean(&state);

    let job = self::job();
    let vmm = FakeVmm::new([Script::Machine {
        powers_off_after: None,
        heeds_request: true,
        stop: Stop::Obeys,
    }]);
    let state = job
        .run(&vmm, Duration::from_secs(60), &AtomicBool::new(true))
        .unwrap();
    assert_eq!(
        ended(&state),
        (End::Cancelled, "stopped before its machine started".into())
    );
    assert!(vmm.started().is_empty());
    job.left_clean(&state);
}

#[test]
fn a_machine_the_framework_refuses_to_start_fails_the_job_once_with_its_reason() {
    let job = job();
    let vmm = FakeVmm::new([
        Script::FailToStart(VmmError::Start(
            "the maximum number of macOS machines runs".into(),
        )),
        Script::Machine {
            powers_off_after: Some(Duration::ZERO),
            heeds_request: true,
            stop: Stop::Obeys,
        },
    ]);
    let state = job
        .run(&vmm, Duration::from_secs(60), &AtomicBool::new(false))
        .unwrap();
    let (end, message) = ended(&state);
    assert_eq!(end, End::BootFailed);
    assert!(
        message.contains("the maximum number of macOS machines runs"),
        "{message}"
    );
    assert_eq!(vmm.started().len(), 1, "no second start");
    assert_eq!(state.boot_ms, None);
    job.left_clean(&state);
}

#[test]
fn a_job_the_host_cannot_run_is_refused_before_anything_is_made_and_says_nothing_of_its_registration() {
    let job = job();
    let vmm = FakeVmm::new([]);
    let run = |request: JobRequest, host| {
        let error = run_macos(
            &vmm,
            &job.layout,
            request,
            quick(Duration::from_secs(60)),
            WAITS,
            host,
            &AtomicBool::new(false),
        )
        .unwrap_err();
        assert!(!format!("{error} {error:?}").contains(TOKEN));
        error.to_string()
    };
    let store = job.store.root();
    assert!(
        run(
            JobRequest {
                image: "v2".into(),
                ..request("job-1", store)
            },
            HOST
        )
        .contains("not installed")
    );
    assert!(run(request("job-1", store), Some("15.0")).contains("newer than this Mac's"));
    let linux = JobRequest {
        guest: GuestKind::Linux,
        macos_store: None,
        ..request("job-1", store)
    };
    assert!(run(linux, HOST).contains("not a macOS job"));
    let command = JobRequest {
        workload: Workload::Command {
            argv: vec!["true".into()],
        },
        ..request("job-1", store)
    };
    assert!(run(command, HOST).contains("Actions runner only"));
    assert!(vmm.started().is_empty());
    assert!(!job.store.job("job-1").exists());
    assert!(!job.layout.state("job-1").exists());
    assert!(!format!("{:?}", request("job-1", store)).contains(TOKEN));
}

#[test]
fn the_folder_names_its_vm_host_and_the_machines_process_while_it_runs() {
    let job = job();
    let vmm = FakeVmm::new([Script::Machine {
        powers_off_after: Some(Duration::from_millis(600)),
        heeds_request: true,
        stop: Stop::Obeys,
    }]);
    let child = Owner::of(std::process::id()).unwrap();
    vmm.run_in(Some(child));
    let folder = job.store.job("job-1");
    let looked = std::thread::spawn(move || {
        let since = Instant::now();
        while since.elapsed() < Duration::from_secs(5) {
            if let (Ok(owner), Ok(machine)) = (
                fs::read_to_string(folder.join(OWNER_FILE)),
                fs::read_to_string(folder.join(MACHINE_FILE)),
            ) {
                return Some((owner, machine));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    });
    let state = job
        .run(&vmm, Duration::from_secs(60), &AtomicBool::new(false))
        .unwrap();
    let me = Owner::this().unwrap().label();
    assert_eq!(looked.join().unwrap(), Some((me, child.label())));
    job.left_clean(&state);
}

// --- what a Runner that stopped left ---

/// A process of this test's that runs until killed, reaped by a thread of its own so its end is seen.
fn machine_process() -> (Owner, std::thread::JoinHandle<std::process::ExitStatus>) {
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("30")
        .spawn()
        .unwrap();
    let owner = Owner::of(child.id()).unwrap();
    (owner, std::thread::spawn(move || child.wait().unwrap()))
}

/// The owner of a process that ran and ended.
fn gone() -> Owner {
    let mut child = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let owner = Owner::of(child.id());
    child.wait().unwrap();
    let owner = owner.unwrap_or(Owner {
        pid: child.id(),
        ..Owner::this().unwrap()
    });
    assert!(!owner.alive());
    owner
}

fn left_folder(store: &MacStore, name: &str, owner: Option<Owner>, machine: Option<Owner>) -> PathBuf {
    let folder = store.job(name);
    fs::create_dir_all(folder.join(SHARE)).unwrap();
    fs::write(folder.join(SHARE).join(JITCONFIG), TOKEN).unwrap();
    fs::set_permissions(folder.join(SHARE), fs::Permissions::from_mode(0o500)).unwrap();
    fs::write(folder.join(DISK), b"clone").unwrap();
    if let Some(owner) = owner {
        fs::write(folder.join(OWNER_FILE), owner.label()).unwrap();
    }
    if let Some(machine) = machine {
        fs::write(folder.join(MACHINE_FILE), machine.label()).unwrap();
    }
    folder
}

#[test]
fn a_machine_left_running_without_its_vm_host_is_killed_and_its_folder_removed() {
    let dir = tempfile::tempdir().unwrap();
    let store = installed(dir.path());
    let (machine, reaped) = machine_process();
    let folder = left_folder(&store, "job-1", Some(gone()), Some(machine));
    let said = sweep(&store);
    let status = reaped.join().unwrap();
    use std::os::unix::process::ExitStatusExt as _;
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(!folder.exists());
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said[0].contains("ended (process"));
    assert!(said.iter().all(|line| !line.contains(TOKEN)));
}

#[test]
fn a_job_whose_vm_host_runs_is_left_to_it_and_a_reused_process_number_is_not_killed() {
    let dir = tempfile::tempdir().unwrap();
    let store = installed(dir.path());
    let (machine, reaped) = machine_process();
    let running = left_folder(&store, "job-1", Owner::this(), Some(machine));
    // The number of a live process with another start: not the machine's process, whatever its number.
    let reused = Owner {
        start: machine.start + 1,
        ..machine
    };
    let left = left_folder(&store, "job-2", Some(gone()), Some(reused));
    let said = sweep(&store);
    assert!(running.join(SHARE).join(JITCONFIG).exists());
    assert!(!left.exists());
    assert!(machine.alive(), "a process that was not the machine's was killed");
    assert_eq!(
        said,
        vec!["the macOS job folder job-2 was left behind: removed".to_string()]
    );
    // SAFETY: kill takes two numbers; the process is this test's own child.
    unsafe { libc::kill(machine.pid as i32, libc::SIGKILL) };
    reaped.join().unwrap();
}

#[test]
fn a_folder_with_no_owner_is_left_while_young_and_a_file_in_jobs_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let store = installed(dir.path());
    let making = left_folder(&store, "job-1", None, None);
    fs::write(store.jobs().join("stray"), b"x").unwrap();
    assert!(sweep(&store).is_empty());
    assert!(making.exists());
    assert!(!store.jobs().join("stray").exists());
    assert!(sweep(&MacStore::new(dir.path().join("none"))).is_empty());
}

/// The registration goes first: a folder whose clones cannot be removed (a disk the system holds) keeps no share.
/// macOS only: it holds the disks with a BSD file flag.
#[cfg(target_os = "macos")]
#[test]
fn a_job_folder_loses_its_share_before_its_disks() {
    let dir = tempfile::tempdir().unwrap();
    let store = installed(dir.path());
    let folder = left_folder(&store, "job-1", Some(gone()), None);
    for name in [AUX, "a-disk", "z-disk"] {
        fs::write(folder.join(name), b"clone").unwrap();
    }
    let held: Vec<PathBuf> = [DISK, AUX, "a-disk", "z-disk"]
        .iter()
        .map(|name| folder.join(name))
        .collect();
    let flag = |path: &Path, flags: u32| {
        let path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a path that lives for the call, and a flag word.
        assert_eq!(unsafe { libc::chflags(path.as_ptr(), flags) }, 0);
    };
    for disk in &held {
        flag(disk, libc::UF_IMMUTABLE);
    }
    let removed = macos::remove_job_folder(&folder);
    let share_left = folder.join(SHARE).exists();
    for disk in &held {
        flag(disk, 0);
    }
    assert!(removed.is_err());
    assert!(!share_left, "the share outlived the disks");
}

/// The daemon clears one job whose vm-host it saw go: its machine is ended and its folder removed, young or not, and
/// only while no vm-host of it runs.
#[test]
fn a_job_cleared_after_its_vm_host_went_loses_its_machine_and_folder_and_one_whose_vm_host_runs_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let store = installed(dir.path());
    let (machine, reaped) = machine_process();
    let left = left_folder(&store, "job-1", Some(gone()), Some(machine));
    let said = clear_job(&store, "job-1");
    use std::os::unix::process::ExitStatusExt as _;
    assert_eq!(reaped.join().unwrap().signal(), Some(libc::SIGKILL));
    assert!(!left.exists());
    assert_eq!(said.len(), 2, "{said:?}");
    assert!(said.iter().all(|line| !line.contains(TOKEN)));

    let young = left_folder(&store, "job-2", None, None);
    assert_eq!(clear_job(&store, "job-2").len(), 1);
    assert!(!young.exists(), "a vm-host that is gone makes no folder");

    let running = left_folder(&store, "job-3", Owner::this(), None);
    assert!(clear_job(&store, "job-3").is_empty());
    assert!(running.join(SHARE).join(JITCONFIG).exists());
    assert!(clear_job(&store, "job-4").is_empty(), "a job with no folder");
}

/// A macOS machine has no guest that counts its disk: its state says what its clones own of the store's volume, the
/// blocks not shared with the image, so the daemon stops the job that fills it. Fresh clones on APFS own nothing.
#[test]
fn a_running_macos_job_says_what_its_clones_own_of_the_disk() {
    let job = job();
    let vmm = FakeVmm::new([Script::Machine {
        powers_off_after: Some(Duration::from_millis(800)),
        heeds_request: true,
        stop: Stop::Obeys,
    }]);
    let (layout, folder) = (job.layout.clone(), job.store.job("job-1"));
    let looked = std::thread::spawn(move || {
        let since = Instant::now();
        while since.elapsed() < Duration::from_secs(5) {
            if let Ok(text) = fs::read_to_string(layout.state("job-1"))
                && let Ok(state) = serde_json::from_str::<JobState>(&text)
                && state.stage == Stage::Running
                && let Some(said) = state.scratch_bytes
            {
                let owned: u64 = [DISK, AUX]
                    .iter()
                    .filter_map(|name| macos::owned_bytes(&folder.join(name)))
                    .sum();
                return Some((said, owned));
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        None
    });
    let state = job
        .run(&vmm, Duration::from_secs(60), &AtomicBool::new(false))
        .unwrap();
    let (said, owned) = looked
        .join()
        .unwrap()
        .expect("a running state that says what its clones take");
    assert_eq!(said, owned);
    #[cfg(target_os = "macos")]
    assert_eq!(said, 0, "fresh clones of the image own none of its blocks");
    job.left_clean(&state);
}

/// The settings name the image by its manifest's SHA-256: an install of a bundle whose manifest is another refuses
/// it, whatever else in it checks out, and a store whose installed manifest is another is not ready.
#[test]
fn an_image_is_installed_and_offered_only_when_its_manifest_is_the_one_the_settings_name() {
    let dir = tempfile::tempdir().unwrap();
    let bundle = bundle(dir.path(), "26.0");
    let store = MacStore::new(dir.path().join("store"));
    let other = "0".repeat(64);
    let error = store.install(&bundle, "v1", &other, HOST).unwrap_err();
    assert!(
        error.contains(&format!("manifest.json has the SHA-256 {}", sha_of(&bundle)))
            && error.contains(&format!("macos.image_sha256 names {other}")),
        "{error}"
    );
    assert!(store.installed("v1").is_err(), "a refused install left an image");
    assert!(matches!(
        store.install(&bundle, "v1", &sha_of(&bundle), HOST),
        Ok(Installed::New(_))
    ));

    let volumes = dir.path().join("Volumes");
    fs::create_dir_all(&volumes).unwrap();
    let path = dir.path().join("store");
    assert_eq!(
        macos::check(&settings(&path), &volumes, HOST).unwrap().version,
        "v1"
    );
    let named_other = MacOsSettings {
        image_sha256: other.clone(),
        ..settings(&path)
    };
    let error = macos::check(&named_other, &volumes, HOST).unwrap_err();
    assert!(error.contains("not the one the settings name"), "{error}");
}

/// A clone of an image shares every block with it: only what is written into the clone after is the job's own, which
/// is what the daemon counts and the disk loses. Here on an APFS volume (the build's own folder).
#[cfg(target_os = "macos")]
#[test]
fn a_clone_owns_only_the_blocks_written_into_it() {
    use std::io::{Seek as _, SeekFrom, Write as _};
    use std::os::unix::ffi::OsStrExt as _;
    const MIB: u64 = 1 << 20;
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let (image, clone) = (dir.path().join("image"), dir.path().join("clone"));
    let mut file = fs::File::create(&image).unwrap();
    file.write_all(&vec![7u8; (16 * MIB) as usize]).unwrap();
    file.sync_all().unwrap();
    drop(file);
    assert!(
        macos::owned_bytes(&image).unwrap() >= 16 * MIB,
        "a file alone owns its blocks"
    );
    let path = |path: &Path| std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: two NUL terminated paths that live for the call.
    assert_eq!(
        unsafe { libc::clonefile(path(&image).as_ptr(), path(&clone).as_ptr(), 0) },
        0,
        "an APFS clone"
    );
    let owned = macos::owned_bytes(&clone).unwrap();
    assert!(owned < 64 * 1024, "a fresh clone owns {owned} bytes");

    let mut file = fs::OpenOptions::new().write(true).open(&clone).unwrap();
    file.seek(SeekFrom::Start(4 * MIB)).unwrap();
    file.write_all(&vec![9u8; MIB as usize]).unwrap();
    file.sync_all().unwrap();
    drop(file);
    let owned = macos::owned_bytes(&clone).unwrap();
    assert!(
        (MIB..MIB + 64 * 1024).contains(&owned),
        "a clone with 1 MiB written owns {owned} bytes"
    );
    assert!(macos::owned_bytes(&dir.path().join("none")).is_none());
}

/// A guest that floods its console (the job's user writing to the virtio tty) is ended as a Linux one is past
/// `Limits::console_bytes`, before it fills the host's disk: stopped by force at once, lost, with the reason.
#[test]
fn a_guest_flooding_its_console_is_ended() {
    let job = job();
    let vmm = FakeVmm::new([Script::Machine {
        powers_off_after: None,
        heeds_request: true,
        stop: Stop::Obeys,
    }]);
    let console = job.layout.console("job-1");
    let limit = quick(Duration::from_secs(20)).console_bytes;
    let writer = std::thread::spawn(move || {
        let until = Instant::now() + Duration::from_secs(5);
        while !console.exists() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(20));
        }
        std::thread::sleep(Duration::from_millis(300));
        let mut file = fs::OpenOptions::new().append(true).open(&console).unwrap();
        std::io::Write::write_all(&mut file, &vec![b'x'; (limit * 2) as usize]).unwrap();
    });
    let started = Instant::now();
    let state = job
        .run(&vmm, Duration::from_secs(20), &AtomicBool::new(false))
        .unwrap();
    writer.join().unwrap();
    let took = started.elapsed();
    assert!(took < Duration::from_secs(5), "ran on for {took:?}");
    assert_eq!(
        ended(&state),
        (
            End::GuestLost,
            "the machine wrote more to its console than a job's log may hold".to_string()
        )
    );
    assert!(!job.store.job("job-1").exists(), "the job's folder is left");
}

/// A machine whose process cannot be named in the job's folder is one neither the sweep nor `clear_job` could end
/// once its vm-host is gone: it is killed at once and the job fails, as one whose owner cannot be written does.
#[test]
fn a_machine_whose_process_cannot_be_found_is_killed_and_the_job_fails() {
    let job = job();
    let vmm = FakeVmm::new([Script::Machine {
        powers_off_after: None,
        heeds_request: true,
        stop: Stop::Obeys,
    }]);
    vmm.run_in(None);
    let started = Instant::now();
    let failed = job.run(&vmm, Duration::from_secs(20), &AtomicBool::new(false));
    assert!(started.elapsed() < Duration::from_secs(5), "ran on");
    let error = failed.expect_err("a job whose machine cannot be named");
    assert!(error.to_string().contains("machine"), "{error}");
    assert_eq!(vmm.kills(), 1);
    assert!(!job.store.job("job-1").exists(), "the job's folder is left");
    assert!(!job.layout.state("job-1").exists(), "the state is left");
    assert!(!job.layout.socket("job-1").exists());
}

/// A stop's grace is the guest's to shut down in, as a Linux job's is, not the vm-host's own wait: the daemon kills a
/// vm-host it stopped after the grace it sent, and a machine stopped later would outlive its vm-host. A later stop
/// that ends sooner wins.
#[test]
fn a_stop_gives_the_guest_the_grace_it_names() {
    let ask = |layout: Layout, grace_ms: u64| {
        std::thread::spawn(move || {
            let stop = Request::Stop {
                reason: StopReason::EvictedDisk,
                grace_ms,
            };
            stop_once_running(&layout, &stop)
        })
    };
    let long = MacWaits {
        request: Duration::from_secs(20),
        stop: Duration::from_millis(300),
    };
    let run = |job: &Job, vmm: &FakeVmm| {
        run_macos(
            vmm,
            &job.layout,
            request("job-1", job.store.root()),
            quick(Duration::from_secs(60)),
            long,
            HOST,
            &AtomicBool::new(false),
        )
        .unwrap()
    };
    let deaf = || {
        FakeVmm::new([Script::Machine {
            powers_off_after: None,
            heeds_request: false,
            stop: Stop::Obeys,
        }])
    };
    for grace_ms in [0, 800] {
        let job = job();
        let vmm = deaf();
        let asker = ask(job.layout.clone(), grace_ms);
        let state = run(&job, &vmm);
        let took = asker.join().unwrap().elapsed();
        let grace = Duration::from_millis(grace_ms);
        assert!(
            took + Duration::from_millis(100) >= grace && took < grace + Duration::from_secs(2),
            "a stop with {grace:?} of grace ended after {took:?}"
        );
        assert_eq!(ended(&state).0, End::EvictedDisk);
        assert_eq!((vmm.requests(), vmm.stops()), (1, 1));
        job.left_clean(&state);
    }

    // A stop with 10 seconds, then one with none: the sooner end holds, with the first stop's reason.
    let job = job();
    let vmm = deaf();
    let first = ask(job.layout.clone(), 10_000);
    let layout = job.layout.clone();
    let second = std::thread::spawn(move || {
        let at = first.join().unwrap();
        let stop = Request::Stop {
            reason: StopReason::Cancelled,
            grace_ms: 0,
        };
        control::ask(&layout, "job-1", &stop, Duration::from_secs(1)).unwrap();
        at
    });
    let state = run(&job, &vmm);
    let took = second.join().unwrap().elapsed();
    assert!(took < Duration::from_secs(3), "the sooner stop waited {took:?}");
    assert_eq!(ended(&state).0, End::EvictedDisk);
    job.left_clean(&state);
}

/// A sooner stop that comes after the deadline's own stop, or after a cancel, still wins: those two are asked once,
/// not on every tick, so the daemon's stops behind them are read. The first reason stays the job's.
#[test]
fn a_sooner_stop_after_the_deadline_or_a_cancel_wins() {
    for after_cancel in [false, true] {
        let job = job();
        let vmm = FakeVmm::new([Script::Machine {
            powers_off_after: None,
            heeds_request: false,
            stop: Stop::Obeys,
        }]);
        let layout = job.layout.clone();
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let flag = cancel.clone();
        let asker = std::thread::spawn(move || {
            let since = Instant::now();
            loop {
                assert!(since.elapsed() < Duration::from_secs(10), "never stopping");
                if after_cancel {
                    if let Ok(state) = control::ask(&layout, "job-1", &Request::State, Duration::from_secs(1))
                        && state.stage == Stage::Running
                    {
                        std::thread::sleep(Duration::from_millis(500));
                        flag.store(true, std::sync::atomic::Ordering::Relaxed);
                        std::thread::sleep(Duration::from_millis(500));
                        break;
                    }
                } else if let Ok(state) =
                    control::ask(&layout, "job-1", &Request::State, Duration::from_secs(1))
                    && state.stage == Stage::Stopping
                {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            std::thread::sleep(Duration::from_millis(500));
            let stop = Request::Stop {
                reason: StopReason::Cancelled,
                grace_ms: 0,
            };
            let _ = control::ask(&layout, "job-1", &stop, Duration::from_secs(1));
            Instant::now()
        });
        let deadline = if after_cancel {
            Duration::from_secs(60)
        } else {
            Duration::from_millis(300)
        };
        let state = run_macos(
            &vmm,
            &job.layout,
            request("job-1", job.store.root()),
            quick(deadline),
            MacWaits {
                request: Duration::from_secs(20),
                stop: Duration::from_millis(300),
            },
            HOST,
            &cancel,
        )
        .unwrap();
        let took = asker.join().unwrap().elapsed();
        assert!(
            took < Duration::from_secs(3),
            "after_cancel={after_cancel}: the sooner stop waited {took:?}, {:?}",
            ended(&state)
        );
        let first = if after_cancel {
            End::Cancelled
        } else {
            End::Timeout
        };
        assert_eq!(ended(&state).0, first, "after_cancel={after_cancel}");
        job.left_clean(&state);
    }
}

/// A store others may write is not this Runner's to act on: a `machine` planted in a job's folder there would have the
/// Runner kill a live process of its own user. `clear_job` refuses it as the sweep does and says so; a store that is
/// not there says nothing, since every job's end, a Linux one's too, asks.
#[test]
fn a_job_in_a_store_others_may_write_is_not_cleared_and_its_planted_machine_lives() {
    let dir = tempfile::tempdir().unwrap();
    let store = installed(dir.path());
    let (machine, reaped) = machine_process();
    let left = left_folder(&store, "job-1", Some(gone()), Some(machine));
    fs::set_permissions(store.root(), fs::Permissions::from_mode(0o770)).unwrap();
    let said = clear_job(&store, "job-1");
    assert!(machine.alive(), "a planted machine's process was killed");
    assert!(left.join(SHARE).join(JITCONFIG).exists());
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(said[0].contains("not a folder of this user's alone"), "{said:?}");
    // SAFETY: kill takes two numbers; the process is this test's own child.
    unsafe { libc::kill(machine.pid as i32, libc::SIGKILL) };
    reaped.join().unwrap();
    fs::set_permissions(store.root(), fs::Permissions::from_mode(0o700)).unwrap();

    let nowhere = MacStore::new(dir.path().join("none"));
    assert!(clear_job(&nowhere, "job-1").is_empty());
}

/// A `share` that is a link opens up nothing it points at when its folder is removed.
#[test]
fn removing_a_job_folder_whose_share_is_a_link_leaves_what_it_points_at_alone() {
    let dir = tempfile::tempdir().unwrap();
    let elsewhere = dir.path().join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o500)).unwrap();
    let folder = dir.path().join("job-1");
    fs::create_dir(&folder).unwrap();
    std::os::unix::fs::symlink(&elsewhere, folder.join(SHARE)).unwrap();
    let removed = macos::remove_job_folder(&folder);
    let mode = fs::metadata(&elsewhere).unwrap().permissions().mode() & 0o777;
    fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(mode, 0o500, "the link's target was opened up");
    assert!(removed.is_ok());
    assert!(!folder.exists());
    assert!(elsewhere.exists());
}
