//! Job disks in a folder of their own (`job_disk_dir`): where a job's disk goes, a folder that is not there or not
//! safe, and a disk that goes away while its job runs.

use cf_guest_proto::{
    GuestEnd, GuestMessage, HostMessage, PROTOCOL, Secret, Summary, Task, Usage, Workload, read_message,
    write_message,
};
use cf_vmhost::{End, Guest, JobDisks, JobRequest, JobState, Layout, Limits, RunError, Stage, run};
use cf_vmm::testing::{FakeVmm, PowerSwitch, Script};
use std::os::unix::fs::PermissionsExt as _;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;
use std::time::Duration;

const GUEST: Guest<'static> = Guest {
    kernel: b"kernel",
    initramfs: b"initramfs",
};

fn request(job: &str) -> JobRequest {
    JobRequest {
        cache: None,
        job: job.into(),
        host: "mac-1".into(),
        memory_bytes: 4 << 30,
        cpus: 4,
        scratch_bytes: 1 << 30,
        image: "image-1".into(),
        workload: Workload::ActionsRunner {
            jit_config: Secret::new("jit".to_string()),
        },
        env: Vec::new(),
        deadline_s: 3600,
        docker: false,
        trusted: None,
        guest: Default::default(),
        macos_store: None,
    }
}

/// A state folder with the image installed, and job disks in a folder of their own beside it, on the same disk:
/// `<tmp>/state` and `<tmp>/disks/jobs`, with other volumes in `<tmp>/Volumes`.
struct Folders {
    _dir: tempfile::TempDir,
    root: PathBuf,
    layout: Layout,
}

impl Folders {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        // The temporary folder is reached through a link on macOS (`/var`), which job disks refuse.
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let layout = Layout::new(root.join("state")).with_job_disks(Some(JobDisks {
            dir: root.join("disks/jobs"),
            volumes: root.join("Volumes"),
        }));
        std::fs::create_dir_all(layout.rootfs("image-1").parent().unwrap()).unwrap();
        std::fs::write(layout.rootfs("image-1"), b"rootfs").unwrap();
        Self {
            _dir: dir,
            root,
            layout,
        }
    }

    fn disks(&self) -> &JobDisks {
        self.layout.job_disks().unwrap()
    }
}

fn quick() -> Limits {
    let ms = Duration::from_millis;
    Limits {
        ready: ms(400),
        heartbeat: ms(60_000),
        deadline: ms(60_000),
        deadline_grace: ms(100),
        stop_slack: ms(200),
        done: ms(300),
        kill: ms(200),
        boots: 2,
        publish: ms(0),
        console_bytes: 1 << 20,
        layer_look: ms(20),
    }
}

fn usage() -> Usage {
    Usage {
        memory_bytes: 1,
        memory_peak_bytes: 1,
        cpu_usec: 1,
        disk_bytes: 1,
        pids: 1,
        memory_file_bytes: 0,
        pressure: None,
        memory_peak_no_cache_bytes: None,
    }
}

fn exited(code: i32) -> Summary {
    Summary {
        cache: None,
        end: GuestEnd::Exited,
        exit_code: Some(code),
        signal: None,
        usage: usage(),
        disk_peak_bytes: 0,
        oom: None,
        wall_ms: 1,
    }
}

/// Waits, as the guest, until the driver's state file says the workload runs: what the guest does next then
/// happens to a running job, not one still booting.
fn until_running(state: &Path) {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while std::time::Instant::now() < deadline {
        let read = std::fs::read(state).ok();
        let job = read.and_then(|bytes| serde_json::from_slice::<JobState>(&bytes).ok());
        if job.is_some_and(|job| job.stage == Stage::Running) {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    panic!("the driver never said the job runs");
}

fn say(stream: &mut UnixStream, message: GuestMessage) {
    let _ = write_message(stream, &message);
}

fn greet(stream: &mut UnixStream) -> Option<Task> {
    say(
        stream,
        GuestMessage::Hello {
            protocol: PROTOCOL,
            kernel: "6.18".into(),
        },
    );
    match read_message::<HostMessage>(stream) {
        Ok(Some(HostMessage::Start(start))) => Some(start.task),
        _ => None,
    }
}

fn formatter() -> Script {
    Script::boot(|mut stream, _| {
        greet(&mut stream);
        say(&mut stream, GuestMessage::Ready { boot_ms: 1 });
        say(&mut stream, GuestMessage::Exited(exited(0)));
        let _ = read_message::<HostMessage>(&mut stream);
    })
}

fn job(rest: impl FnOnce(UnixStream, PowerSwitch) + Send + 'static) -> Script {
    Script::boot(move |mut stream, power| {
        greet(&mut stream);
        say(&mut stream, GuestMessage::Ready { boot_ms: 1 });
        rest(stream, power);
    })
}

fn finish(mut stream: UnixStream) {
    say(&mut stream, GuestMessage::Exited(exited(0)));
    while let Ok(Some(_)) = read_message::<HostMessage>(&mut stream) {}
}

/// Runs the job on a thread of its own: a job with no end within ten seconds fails the test.
fn go(vmm: &Arc<FakeVmm>, layout: &Layout, job: &str) -> Result<JobState, RunError> {
    let (done, result) = mpsc::channel();
    let (vmm, layout, request) = (vmm.clone(), layout.clone(), request(job));
    std::thread::spawn(move || {
        let _ = done.send(run(
            vmm.as_ref(),
            &layout,
            GUEST,
            request,
            quick(),
            &AtomicBool::new(false),
        ));
    });
    result
        .recv_timeout(Duration::from_secs(10))
        .expect("the job had no end within ten seconds")
}

fn files_under(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return found;
    };
    for entry in entries.flatten() {
        found.push(entry.path().display().to_string());
        if entry.path().is_dir() {
            found.extend(files_under(&entry.path()));
        }
    }
    found.sort();
    found
}

#[test]
fn a_jobs_disk_and_its_template_are_in_the_job_disks_folder_and_the_rest_in_the_state_folder() {
    let folders = Folders::new();
    let layout = &folders.layout;
    let vmm = Arc::new(FakeVmm::new([formatter(), job(|stream, _| finish(stream))]));
    let state = go(&vmm, layout, "a").unwrap();
    assert_eq!(state.end.unwrap().end, End::Ok);

    let specs = vmm.started();
    let disks = folders.disks();
    // The template is made in the job disks' `scratch/`, and the job's disk is a copy of it in its folder there.
    assert!(
        specs[0].disks[1].path.starts_with(disks.scratch()),
        "{:?}",
        specs[0].disks
    );
    assert_eq!(specs[1].disks[1].path, disks.run().join("a/scratch.img"));
    assert_eq!(specs[1].kernel, disks.run().join("a/kernel"));
    assert_eq!(specs[1].console, layout.console("a"));
    assert_eq!(specs[1].disks[0].path, layout.rootfs("image-1"));

    // After the job: its folder is gone from the job disks; the template stays there for the next job of its
    // size. The state folder holds the job's state and log, and no disk of any kind.
    assert!(!disks.run().join("a").exists());
    assert!(disks.scratch().join("image-1-1073741824.img").exists());
    assert!(layout.state("a").exists() && layout.console("a").exists());
    let state_dir = folders.root.join("state");
    assert!(!state_dir.join("scratch").exists() && !state_dir.join("run/a").exists());
    for mode in [disks.dir.as_path(), &disks.run(), &disks.scratch()]
        .map(|folder| std::fs::metadata(folder).unwrap().permissions().mode() & 0o777)
    {
        assert_eq!(mode, 0o700);
    }
}

#[test]
fn a_volume_that_is_not_mounted_starts_no_job_and_nothing_lands_on_the_own_disk() {
    let folders = Folders::new();
    let volumes = folders.root.join("Volumes");
    // What a volume that is not mounted leaves: a plain folder on the Mac's own disk where it would be.
    std::fs::create_dir_all(volumes.join("External")).unwrap();
    let layout = folders.layout.clone().with_job_disks(Some(JobDisks {
        dir: volumes.join("External/runner/jobs"),
        volumes: volumes.clone(),
    }));
    let vmm = Arc::new(FakeVmm::new([formatter(), job(|stream, _| finish(stream))]));
    let error = go(&vmm, &layout, "a").unwrap_err();
    assert!(
        matches!(&error, RunError::JobDisks(why) if why.contains("is not mounted")),
        "{error}"
    );
    assert_eq!(vmm.started().len(), 0, "no machine starts");
    assert_eq!(
        files_under(&volumes),
        [volumes.join("External").display().to_string()]
    );
    // Nothing of the job is left to read as a job: no state, no folder in the state folder's `run/`.
    assert!(!layout.state("a").exists() && !folders.root.join("state/run/a").exists());
    assert!(
        !folders.root.join("state/scratch").exists(),
        "no fallback to the state folder"
    );
}

#[test]
fn a_folder_others_can_write_starts_no_job_until_it_is_safe_again_without_a_restart() {
    let folders = Folders::new();
    let layout = &folders.layout;
    let disks = folders.disks().clone();
    std::fs::create_dir_all(&disks.dir).unwrap();
    std::fs::set_permissions(&disks.dir, std::fs::Permissions::from_mode(0o777)).unwrap();
    let vmm = Arc::new(FakeVmm::new([formatter(), job(|stream, _| finish(stream))]));
    let error = go(&vmm, layout, "a").unwrap_err();
    assert!(
        matches!(&error, RunError::JobDisks(why) if why.contains("can be written by other users")),
        "{error}"
    );
    assert_eq!(vmm.started().len(), 0);
    assert!(!layout.state("a").exists());

    std::fs::set_permissions(&disks.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let state = go(&vmm, layout, "a").unwrap();
    assert_eq!(
        state.end.unwrap().end,
        End::Ok,
        "the same vm-hosts take jobs again"
    );
}

#[test]
fn a_disk_that_goes_away_mid_job_ends_the_job_as_failed_and_stops_its_machine() {
    let folders = Folders::new();
    let layout = &folders.layout;
    let disks = folders.disks().clone();
    let (gone_tx, gone) = mpsc::channel();
    let state = layout.state("a");
    let vmm = Arc::new(FakeVmm::new([
        formatter(),
        job(move |mut stream, power| {
            say(&mut stream, GuestMessage::Heartbeat(usage()));
            until_running(&state);
            // The volume goes: what was on it, the job's folder with its disk, is no longer there. The guest's
            // writes would fail; it says nothing more, as a guest whose disk hangs would.
            std::fs::remove_dir_all(disks.run()).unwrap();
            gone_tx.send(()).unwrap();
            power.wait_for_the_end();
        }),
    ]));
    let state = go(&vmm, layout, "a").unwrap();
    gone.recv().unwrap();
    let ended = state.end.unwrap();
    assert_eq!(ended.end, End::Failed);
    let message = ended.message.unwrap();
    assert!(
        message.contains("the job's disk")
            && message.contains("went away")
            && message.contains(&layout.job_dir("a").join("scratch.img").display().to_string()),
        "{message}"
    );
    assert!(vmm.stops() >= 1, "the machine is stopped");
    assert_eq!(vmm.started().len(), 2, "and not booted again");
    // The state file says the same for the daemon to record, and the socket is gone.
    let written: JobState = serde_json::from_slice(&std::fs::read(layout.state("a")).unwrap()).unwrap();
    assert_eq!(written.end.unwrap().end, End::Failed);
    assert!(!layout.socket("a").exists());
}

/// The guest's own failure, or its machine's end, may come before the next look at the disk: a disk gone by then
/// is still why the job ended.
#[test]
fn a_disk_gone_just_before_the_guest_fails_or_its_machine_ends_is_why_the_job_failed() {
    for crashes in [false, true] {
        let folders = Folders::new();
        let layout = &folders.layout;
        let run = folders.disks().run();
        let state = layout.state("a");
        let vmm = Arc::new(FakeVmm::new([
            formatter(),
            job(move |mut stream, power| {
                say(&mut stream, GuestMessage::Heartbeat(usage()));
                until_running(&state);
                std::fs::remove_dir_all(&run).unwrap();
                if crashes {
                    power.crash("the storage device failed");
                } else {
                    // The job's step met the guest's I/O errors.
                    say(&mut stream, GuestMessage::Exited(exited(1)));
                }
                power.wait_for_the_end();
            }),
        ]));
        let ended = go(&vmm, layout, "a").unwrap().end.unwrap();
        assert_eq!(ended.end, End::Failed, "crashes={crashes}");
        let message = ended.message.unwrap_or_default();
        assert!(message.contains("went away"), "crashes={crashes}: {message}");
    }
}

#[test]
fn a_disk_swapped_for_another_file_mid_job_is_gone_too() {
    let folders = Folders::new();
    let layout = &folders.layout;
    let disk = layout.job_dir("a").join("scratch.img");
    let state = layout.state("a");
    let vmm = Arc::new(FakeVmm::new([
        formatter(),
        job(move |mut stream, power| {
            say(&mut stream, GuestMessage::Heartbeat(usage()));
            until_running(&state);
            // A volume mounted again in its place holds other files at the same paths. Made before the disk goes,
            // so the file system cannot give it the disk's inode again.
            let other = disk.with_extension("other");
            std::fs::write(&other, b"another file").unwrap();
            std::fs::rename(&other, &disk).unwrap();
            power.wait_for_the_end();
        }),
    ]));
    let ended = go(&vmm, layout, "a").unwrap().end.unwrap();
    assert_eq!(ended.end, End::Failed);
    assert!(ended.message.unwrap().contains("is another file now"));
}

#[test]
fn a_disk_gone_before_the_guest_is_ready_fails_the_boot_and_boots_no_second_machine() {
    let folders = Folders::new();
    let layout = &folders.layout;
    let run = folders.disks().run();
    let vmm = Arc::new(FakeVmm::new([
        formatter(),
        Script::boot(move |_stream, power| {
            std::fs::remove_dir_all(&run).unwrap();
            power.wait_for_the_end();
        }),
        job(|stream, _| finish(stream)),
    ]));
    let ended = go(&vmm, layout, "a").unwrap().end.unwrap();
    assert_eq!(ended.end, End::BootFailed);
    assert!(ended.message.unwrap().contains("went away"));
    assert_eq!(vmm.started().len(), 2, "another boot would meet no disk either");
}

#[test]
fn without_job_disks_a_deleted_disk_is_not_watched_as_before() {
    // The setting off: a job's disk in the state folder is not looked at mid-job, as before this setting.
    let dir = tempfile::tempdir().unwrap();
    let layout = Layout::new(dir.path());
    std::fs::create_dir_all(layout.rootfs("image-1").parent().unwrap()).unwrap();
    std::fs::write(layout.rootfs("image-1"), b"rootfs").unwrap();
    let disk = layout.job_dir("a").join("scratch.img");
    let vmm = Arc::new(FakeVmm::new([
        formatter(),
        job(move |mut stream, _| {
            say(&mut stream, GuestMessage::Heartbeat(usage()));
            std::fs::remove_file(&disk).unwrap();
            std::thread::sleep(Duration::from_millis(500));
            finish(stream);
        }),
    ]));
    let state = go(&vmm, &layout, "a").unwrap();
    assert_eq!(state.end.unwrap().end, End::Ok);
    assert_eq!(
        vmm.started()[1].disks[1].path,
        dir.path().join("run/a/scratch.img")
    );
    assert!(dir.path().join("scratch/image-1-1073741824.img").exists());
}
