//! One job: its disks, its limits, its container, and the watch over it until it ends.

use super::container::{STATUS_FD, Spec};
use super::init::{Event, Failure, Host, spawn_self};
use super::net::Network;
use super::sys::{self, context, say};
use super::{cache as disk_cache, docker};
use cf_guest_proto::{
    CacheEnd, CacheFound, GuestEnd, GuestMessage, HostMessage, Job, OomEvent, Pressure, Process as Used,
    StopReason, Summary, Usage, Workload,
};
use cf_supervisor::cache::{self as plan, MOUNT};
use cf_supervisor::disks::{SCRATCH_OPTIONS, SCRATCH_SHARE, WRITEBACK, overlay_options};
use cf_supervisor::environment::{find_user, groups_of, workload_environment};
use cf_supervisor::gate::{self, GateConfig};
use cf_supervisor::memory;
use cf_supervisor::oom::{self, Kill};
use cf_supervisor::outcome::{REPORT_BYTES, workload_end};
use cf_supervisor::processes::{Process, Table, Tree, parse_stat};
use cf_supervisor::tell::{self, JobFacts};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::process::{Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

const IMAGE: &str = "/mnt/image";
const SCRATCH: &str = "/mnt/scratch";
const ROOT: &str = "/mnt/root";
const SHARED: &str = "/run/cf";
/// The limits are set here; the container sees only the group below, so its root cannot lift them.
const CGROUP: &str = "/sys/fs/cgroup/job";
const USER: &str = "runner";
/// How often the job is looked at.
const TICK: Duration = Duration::from_millis(500);
const HEARTBEAT: Duration = Duration::from_secs(2);
/// How long a job's cache may take to be written out and let go before it is given up. The job is over by then, and
/// holds its place on the host meanwhile.
const CACHE_END: Duration = Duration::from_secs(180);
/// How much of the workload's own output the console log takes; the rest is read and dropped.
const OUTPUT_CAP: usize = 4 << 20;

/// A summary of a task that ran no job.
pub fn empty_summary(exit_code: Option<i32>) -> Summary {
    Summary {
        end: GuestEnd::Exited,
        exit_code,
        signal: None,
        usage: usage(),
        disk_peak_bytes: 0,
        oom: None,
        wall_ms: sys::uptime_ms(),
        cache: None,
    }
}

/// The device of the disk the host attached under this name.
pub(super) fn disk(id: &str) -> Result<String, String> {
    sys::until(Duration::from_secs(5), Duration::from_millis(10), || {
        fs::read_dir("/sys/block")
            .into_iter()
            .flatten()
            .flatten()
            .find(|entry| {
                fs::read_to_string(entry.path().join("serial")).is_ok_and(|serial| serial.trim() == id)
            })
            .map(|entry| format!("/dev/{}", entry.file_name().to_string_lossy()))
    })
    .ok_or_else(|| format!("the machine has no disk {id}"))
}

fn mount_image() -> Result<(), String> {
    sys::mount_at(
        &disk(cf_guest_proto::IMAGE_DISK)?,
        IMAGE,
        "erofs",
        libc::MS_RDONLY | libc::MS_NODEV,
        "",
    )
}

/// Makes the file system of a job's disk, with the image's own tool. The host keeps the result and gives every
/// job a copy.
pub fn format_scratch() -> Result<Summary, String> {
    mount_image()?;
    let device = disk(cf_guest_proto::SCRATCH_DISK)?;
    let status = image_tool(&mke2fs_args(&device, false, false))?;
    if !status.success() {
        return Err(format!("the image's mke2fs ended with {status}"));
    }
    // The one disk of a scratch that is kept: every job's is a copy of it.
    context(
        "write the empty disk out",
        File::open(&device).and_then(|disk| disk.sync_all()),
    )?;
    Ok(empty_summary(status.code()))
}

/// `mke2fs`'s arguments for an ext4 file system on `device`, owned by root, with no blocks kept for root. A disk
/// that outlives its machine (a Docker cache) keeps a journal, so a machine stopped mid-write leaves it whole; a
/// scratch disk, gone with its machine, needs none. On a disk that reads as zeros (`prezeroed`, a sparse file the
/// host just made) nothing is zeroed, by mke2fs or later by the kernel, so the host's file stays as small as what
/// the job writes.
pub(super) fn mke2fs_args(device: &str, journal: bool, prezeroed: bool) -> Vec<String> {
    let mut args = vec!["mke2fs", "-q", "-F", "-t", "ext4"];
    if !journal {
        args.extend(["-O", "^has_journal"]);
    }
    let extended = if prezeroed {
        "assume_storage_prezeroed=1,nodiscard,root_owner=0:0"
    } else {
        "lazy_itable_init=1,nodiscard,root_owner=0:0"
    };
    args.extend(["-m", "0", "-E", extended, device]);
    args.iter().map(|arg| arg.to_string()).collect()
}

/// Runs a program of the image's own (`mke2fs`, `e2fsck`), from inside the mounted image with its `/dev`, as the
/// machine's root. The image is read-only and the job has not run yet, so the program is the image's as released.
pub(super) fn image_tool(argv: &[String]) -> Result<std::process::ExitStatus, String> {
    let devices = format!("{IMAGE}/dev");
    let mounted = sys::mount("devtmpfs", &devices, "devtmpfs", 0, "").is_ok();
    let mut command = Command::new(&argv[0]);
    command
        .args(&argv[1..])
        .env_clear()
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .stdin(Stdio::null());
    let image = sys::cstr(IMAGE);
    // SAFETY: chroot and chdir are async-signal-safe and read strings that live as long as the command.
    unsafe {
        command.pre_exec(move || {
            if libc::chroot(image.as_ptr()) != 0 || libc::chdir(c"/".as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let status = context(&format!("the image's {}", argv[0]), command.status());
    if mounted {
        let _ = sys::umount(&devices, libc::MNT_DETACH);
    }
    status
}

fn usage() -> Usage {
    usage_of(CGROUP, Some(SCRATCH))
}

/// What the job in this control group uses, its disk the file system at `disk` where it has one of its own. Its
/// `memory_peak_no_cache_bytes` is this one reading's; a [`Watch`] keeps the peak over the job's.
pub(super) fn usage_of(cgroup: &str, disk: Option<&str>) -> Usage {
    let cpu = fs::read_to_string(format!("{cgroup}/cpu.stat")).unwrap_or_default();
    let current = sys::read_number(format!("{cgroup}/memory.current"));
    let stat = fs::read_to_string(format!("{cgroup}/memory.stat")).ok();
    Usage {
        memory_bytes: current.unwrap_or(0),
        memory_peak_bytes: sys::number(format!("{cgroup}/memory.peak")),
        cpu_usec: cpu
            .lines()
            .find_map(|line| line.strip_prefix("usage_usec "))
            .and_then(|text| text.trim().parse().ok())
            .unwrap_or(0),
        disk_bytes: disk.map_or(0, sys::disk_used),
        pids: sys::number(format!("{cgroup}/pids.current")) as u32,
        memory_file_bytes: stat
            .as_deref()
            .and_then(|stat| memory::stat_value(stat, "file"))
            .unwrap_or(0),
        pressure: pressure(cgroup),
        memory_peak_no_cache_bytes: current
            .zip(stat)
            .and_then(|(current, stat)| memory::without_cache(current, &stat)),
    }
}

/// What the job's cgroup stalled on, from its pressure files; `None` when the kernel keeps no such account.
fn pressure(cgroup: &str) -> Option<Pressure> {
    let read =
        |name: &str| cf_guest_proto::psi(&fs::read_to_string(format!("{cgroup}/{name}.pressure")).ok()?);
    Some(Pressure {
        memory: read("memory")?,
        cpu: read("cpu")?,
        io: read("io")?,
    })
}

fn limits(job: &Job) -> Result<(), String> {
    sys::set("/sys/fs/cgroup/cgroup.subtree_control", "+memory +pids")?;
    // Processor time too where the kernel has the controller, for a Docker job's containers (`--cpus`).
    let _ = fs::write("/sys/fs/cgroup/cgroup.subtree_control", "+cpu");
    for (group, delegate) in [(CGROUP.to_string(), true), (format!("{CGROUP}/run"), false)] {
        context("the job's control group", fs::create_dir_all(&group))?;
        sys::set(
            format!("{group}/memory.max"),
            &job.limits.memory_bytes.to_string(),
        )?;
        sys::set(format!("{group}/pids.max"), &job.limits.pids.to_string())?;
        // The kernel has the file only when it was built with swap; the guest has none either way.
        let _ = fs::write(format!("{group}/memory.swap.max"), "0");
        if delegate {
            sys::set(format!("{group}/cgroup.subtree_control"), "+memory +pids")?;
            let _ = fs::write(format!("{group}/cgroup.subtree_control"), "+cpu");
        }
    }
    Ok(())
}

/// Slows the job down, for as long as the machine runs, where the kernel would stop it for files the disk has not taken
/// yet ([`memory::soft_limit`]), and each container of a Docker job's that has a limit of its own.
fn wait_for_the_disk(limit: u64, docker: bool) {
    std::thread::spawn(move || {
        // The groups that have a soft limit of this thread's.
        let mut set: HashMap<String, u64> = HashMap::new();
        loop {
            let mut groups = vec![(CGROUP.to_string(), limit)];
            if docker {
                own_limits(&format!("{CGROUP}/docker"), limit, &mut groups);
            }
            // A container that is gone, or whose own limit was lifted.
            set.retain(|group, _| {
                groups.iter().any(|(known, _)| known == group) || {
                    let _ = set_soft_limit(group, None);
                    false
                }
            });
            for (group, limit) in groups {
                let now = set.get(&group).copied();
                let stat = fs::read_to_string(format!("{group}/memory.stat")).unwrap_or_default();
                let wanted = memory::soft_limit(limit, &stat, now.is_some());
                // One somebody else set (a container's own) is theirs.
                let theirs = now.is_none()
                    && wanted.is_some()
                    && fs::read_to_string(format!("{group}/memory.high"))
                        .is_ok_and(|high| high.trim() != "max");
                if wanted != now && !theirs && set_soft_limit(&group, wanted).is_ok() {
                    match wanted {
                        Some(bytes) => _ = set.insert(group, bytes),
                        None => _ = set.remove(&group),
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    });
}

/// The groups below `group` with a hard limit of their own, each with it: a container started with `--memory`.
fn own_limits(group: &str, job: u64, found: &mut Vec<(String, u64)>) {
    for entry in fs::read_dir(group).into_iter().flatten().flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let below = format!("{group}/{}", entry.file_name().to_string_lossy());
        let limit = fs::read_to_string(format!("{below}/memory.max")).unwrap_or_default();
        found.extend(memory::own_limit(&limit, job).map(|limit| (below.clone(), limit)));
        own_limits(&below, job, found);
    }
}

fn set_soft_limit(group: &str, bytes: Option<u64>) -> std::io::Result<()> {
    let text = bytes.map_or("max".to_string(), |bytes| bytes.to_string());
    // Without O_NONBLOCK the kernel frees the group's memory within the write, and nothing lifts the limit while it
    // waits for the disk, nor looks after the other groups.
    fs::OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(format!("{group}/memory.high"))
        .and_then(|mut file| file.write_all(text.as_bytes()))
}

/// What a job's tools expect of a machine and a container's root cannot set for itself.
fn settings() {
    for (path, value) in [
        ("net/ipv4/ping_group_range", "0 2147483647"),
        ("net/ipv4/ip_unprivileged_port_start", "0"),
        ("fs/inotify/max_user_watches", "1048576"),
        ("fs/inotify/max_user_instances", "8192"),
        ("vm/max_map_count", "262144"),
    ]
    .into_iter()
    .chain(WRITEBACK)
    {
        let _ = fs::write(format!("/proc/sys/{path}"), value);
    }
}

fn host_name(job: &Job) -> String {
    let name: String = job
        .name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(63)
        .collect();
    if name.trim_matches('-').is_empty() {
        "codefusion".to_string()
    } else {
        name.to_ascii_lowercase()
    }
}

fn write_root(path: &str, text: &str) -> Result<(), String> {
    let path = format!("{ROOT}{path}");
    // An image may have a link here; the file must be the container's own.
    let _ = fs::remove_file(&path);
    context(&path, fs::write(&path, text))
}

/// Stops every process of the job at once, whatever it ignores: the kernel kills the whole control group.
fn kill_job() {
    let _ = fs::write(format!("{CGROUP}/cgroup.kill"), "1");
}

/// After [`kill_job`]: waits up to `longest` for the job's control group to hold no process, so nothing of the job
/// changes the cache while the guest's root tidies it. Says whether it emptied.
fn job_gone(longest: Duration) -> bool {
    sys::until(longest, Duration::from_millis(20), || {
        fs::read_to_string(format!("{CGROUP}/cgroup.events"))
            .is_ok_and(|events| events.lines().any(|line| line == "populated 0"))
            .then_some(())
    })
    .is_some()
}

fn share(name: &str, text: &str, mode: u32) -> Result<(), String> {
    share_in(SHARED, name, text, mode)
}

/// Puts a file in the folder the workload sees at `/run/codefusion`, whole or not at all.
pub(super) fn share_in(folder: &str, name: &str, text: &str, mode: u32) -> Result<(), String> {
    let path = format!("{folder}/{name}");
    let temporary = format!("{path}.new");
    context(
        &path,
        fs::write(&temporary, text)
            .and_then(|()| fs::set_permissions(&temporary, fs::Permissions::from_mode(mode)))
            .and_then(|()| fs::rename(&temporary, &path)),
    )
}

/// Puts the gate (`cf_supervisor::gate`) in the place of the image's Worker, so the listener of a trusted job
/// starts the gate with the job's message, and the gate starts the Worker only for a job its rules accept.
fn install_gate(home: &str, policy: &cf_trusted::Policy) -> Result<(), String> {
    let bin = format!("{ROOT}{home}/bin");
    let worker = format!("{bin}/Runner.Worker");
    let kind = context(&worker, fs::symlink_metadata(&worker))?.file_type();
    if !kind.is_file() {
        return Err(format!("{worker} is not the image's Worker but a {kind:?}"));
    }
    context(
        &worker,
        fs::rename(&worker, format!("{bin}/{}", gate::REAL_WORKER)),
    )?;
    context(
        &worker,
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(&worker)
            .and_then(|mut file| {
                file.write_all(b"#!/bin/sh\nexec /run/codefusion/supervisor worker-gate \"$@\"\n")
            })
            .and_then(|()| fs::set_permissions(&worker, fs::Permissions::from_mode(0o755))),
    )?;
    // A verdict the image came with is not this job's.
    let _ = fs::remove_file(format!("{ROOT}{home}/{}", gate::VERDICT));
    let config = GateConfig {
        policy: policy.clone(),
        worker: format!("{home}/bin/{}", gate::REAL_WORKER),
        verdict: format!("{home}/{}", gate::VERDICT),
    };
    share(
        gate::CONFIG,
        &serde_json::to_string(&config).map_err(|error| error.to_string())?,
        0o644,
    )
}

/// What the gate said of the job, read without following a link the job may have put in its place.
fn read_verdict(path: &str) -> String {
    let mut bytes = Vec::new();
    let read = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .and_then(|file| {
            if file.metadata()?.file_type().is_file() {
                file.take(gate::VERDICT_MAX as u64).read_to_end(&mut bytes)
            } else {
                Err(std::io::Error::other("not a file"))
            }
        });
    match read {
        Ok(_) => gate::read_back(&String::from_utf8_lossy(&bytes)),
        Err(error) => format!("no verdict ({error}): the Actions runner started no Worker"),
    }
}

/// Runs a job to its end.
pub fn run(
    job: Job,
    network: JoinHandle<Result<Network, String>>,
    host: &Host,
    sender: Sender<Event>,
    events: &Receiver<Event>,
) -> Result<Summary, Failure> {
    let disks = |error| ("disks", error);
    let began = sys::uptime_ms();
    if job.trusted.is_some() && (job.docker || !matches!(job.workload, Workload::ActionsRunner { .. })) {
        return Err((
            "container",
            "a trusted job runs GitHub's Actions runner only, without Docker".into(),
        ));
    }
    if !job.docker {
        // What only a Docker job loads goes at once: the machine's memory is the job's.
        let _ = fs::remove_dir_all(docker::MODULE_DIR);
    }
    mount_image().map_err(disks)?;
    let scratch = disk(cf_guest_proto::SCRATCH_DISK).map_err(disks)?;
    // The disk's size as the job asked for it; the file system on it holds a little less.
    let block = format!("/sys/block/{}", scratch.trim_start_matches("/dev/"));
    let disk_bytes = sys::number(format!("{block}/size")) * 512;
    sys::mount_at(&scratch, SCRATCH, "ext4", libc::MS_NOATIME, SCRATCH_OPTIONS).map_err(disks)?;
    // Without it the job writes more to the host's disk, and leaves its cache's files for its end.
    if let Err(error) = sys::set(format!("{block}/bdi/min_ratio"), SCRATCH_SHARE) {
        say(&error);
    }
    for directory in ["upper", "work"] {
        context(
            "the job's disk",
            fs::create_dir_all(format!("{SCRATCH}/{directory}")),
        )
        .map_err(disks)?;
    }
    // No device files: the job's root has the user ids a device file trusts, so one in the image or one the job
    // brought would be the machine's disks or memory. The container's own `/dev` is a mount of its own.
    sys::mount_at(
        "overlay",
        ROOT,
        "overlay",
        libc::MS_NODEV,
        &overlay_options(IMAGE, &format!("{SCRATCH}/upper"), &format!("{SCRATCH}/work")),
    )
    .map_err(disks)?;

    let disks_ms = sys::uptime_ms() - began;
    let network = network
        .join()
        .unwrap_or_else(|_| Err("the network thread stopped".into()))
        .map_err(|error| ("network", error))?;
    let [a, b, c, d] = network.address;
    say(&format!(
        "network up in {} ms after {} DHCP questions, address {a}.{b}.{c}.{d} and MTU {}",
        network.took.as_millis(),
        network.questions,
        network.mtu
    ));
    if let Some(refused) = &network.mtu_refused {
        say(refused);
    }

    let container = |error| ("container", error);
    let name = host_name(&job);
    let servers: String = network
        .name_servers
        .iter()
        .map(|[a, b, c, d]| format!("nameserver {a}.{b}.{c}.{d}\n"))
        .collect();
    write_root("/etc/resolv.conf", &servers).map_err(container)?;
    write_root("/etc/hostname", &format!("{name}\n")).map_err(container)?;
    write_root(
        "/etc/hosts",
        &format!("127.0.0.1 localhost\n127.0.1.1 {name}\n::1 localhost ip6-localhost ip6-loopback\n"),
    )
    .map_err(container)?;
    // SAFETY: sethostname reads `len` bytes of the string we own.
    unsafe { libc::sethostname(name.as_ptr().cast(), name.len()) };
    limits(&job).map_err(|error| ("limits", error))?;
    wait_for_the_disk(job.limits.memory_bytes, job.docker);
    settings();

    let passwd = fs::read_to_string(format!("{ROOT}/etc/passwd")).unwrap_or_default();
    let (uid, gid, home) =
        find_user(&passwd, USER).ok_or_else(|| container(format!("the image has no user {USER}")))?;
    // The job's cache, as found; a disk that cannot be had leaves npm, pnpm and Docker on the job's own disk.
    let cache: Option<(CacheFound, disk_cache::Held)> = job
        .cache
        .then(|| {
            let found = disk_cache::mount()
                .inspect_err(|error| say(&format!("no cache for this job: {error}")))
                .ok()?;
            match disk_cache::ready(uid, gid).and_then(|()| disk_cache::Held::open()) {
                Ok(held) => Some((found, held)),
                Err(error) => {
                    say(&format!("no cache for this job: {error}"));
                    let _ = sys::umount(MOUNT, libc::MNT_DETACH);
                    None
                }
            }
        })
        .flatten();
    let facts = JobFacts {
        host: job.host.clone(),
        limits: job.limits,
        disk_bytes,
        docker: job.docker,
        cache: cache.is_some(),
    };
    share(
        "job.json",
        &serde_json::to_string(&facts).unwrap_or_default(),
        0o644,
    )
    .map_err(container)?;
    for hook in ["job-started", "job-completed"] {
        share(
            &format!("{hook}.sh"),
            &format!("#!/bin/sh\nexec /run/codefusion/supervisor hook {hook}\n"),
            0o755,
        )
        .map_err(container)?;
    }

    let group = fs::read_to_string(format!("{ROOT}/etc/group")).unwrap_or_default();
    let groups = groups_of(&group, USER, gid);
    // The folder of a Docker job's daemon's socket, once the daemon is started.
    let mut sockets: Option<String> = None;
    if job.docker {
        // Started before the Actions runner, so the daemon is up by the first step. A job whose daemon cannot be
        // made runs on and is told why when it starts.
        let started = docker::prepare(
            ROOT,
            (
                SCRATCH,
                &match &cache {
                    Some(_) => format!("{MOUNT}/{}", plan::DOCKER),
                    None => format!("{SCRATCH}/docker"),
                },
            ),
            CGROUP,
            (uid, gid, &group),
            &name,
            job.limits.shm_bytes,
            &network.beside,
        )
        .and_then(|spec| {
            docker::start(&spec, &format!("{SHARED}/{}", cf_supervisor::docker::PROBLEM))?;
            Ok(spec.sockets)
        });
        match started {
            Ok(folder) => sockets = Some(folder),
            Err(error) => {
                say(&format!("no Docker for this job: {error}"));
                share(cf_supervisor::docker::PROBLEM, &error, 0o644).map_err(container)?;
            }
        }
    }
    let verdict = job
        .trusted
        .as_ref()
        .map(|_| format!("{ROOT}{home}/{}", gate::VERDICT));
    let argv = match (&job.workload, &job.trusted) {
        (Workload::ActionsRunner { jit_config }, None) => vec![
            format!("{home}/run.sh"),
            "--jitconfig".to_string(),
            jit_config.expose().to_string(),
        ],
        // The listener itself, not `run.sh`: an update it took would be started by `run.sh`, past the gate, and
        // without it the update ends the job instead.
        (Workload::ActionsRunner { jit_config }, Some(policy)) => {
            install_gate(&home, policy).map_err(container)?;
            vec![
                format!("{home}/bin/Runner.Listener"),
                "run".to_string(),
                "--jitconfig".to_string(),
                jit_config.expose().to_string(),
            ]
        }
        (Workload::Command { argv }, _) => argv.clone(),
    };
    let spec = Spec {
        root: ROOT.into(),
        shared: SHARED.into(),
        cgroup: format!("{CGROUP}/run"),
        argv,
        // The cache's entries first, so the job's own win.
        env: workload_environment(
            &home,
            USER,
            &cache
                .as_ref()
                .map(|_| plan::environment(MOUNT))
                .unwrap_or_default()
                .into_iter()
                .chain(
                    job.env
                        .iter()
                        .map(|(name, value)| (name.clone(), value.expose().clone())),
                )
                .collect::<Vec<_>>(),
        ),
        uid,
        gid,
        groups,
        home,
        shm_bytes: job.limits.shm_bytes,
        cache: cache.as_ref().map(|_| MOUNT.to_string()),
    };

    let kernel_log = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/kmsg")
        .ok();
    if let Some(log) = &kernel_log {
        // SAFETY: lseek takes no pointers. Only what the kernel says from now on is about this job.
        unsafe { libc::lseek(log.as_raw_fd(), 0, libc::SEEK_END) };
    }
    let (launcher, status) = launch(&spec, sender).map_err(container)?;
    drop(spec);
    let ready = sys::uptime_ms();
    host.send(&GuestMessage::Ready { boot_ms: ready });
    say(&format!(
        "workload started {ready} ms after the kernel: supervisor at {began} ms, disks {disks_ms} ms, network {} ms",
        network.took.as_millis()
    ));

    let mut watch = Watch::new(
        &job,
        host,
        Sandbox {
            tree: Tree::launcher(launcher),
            cgroup: CGROUP,
            shared: SHARED,
            disk: Some(SCRATCH),
            kill: kill_job,
            gone: sys::power_off,
        },
        kernel_log,
    );
    let ended = watch.until_the_end(events);
    // A process the kernel stopped in the job's last half second, which a workload that died of it ends with, was
    // not looked for yet.
    watch.last_look();
    if let Some(path) = &verdict {
        say(&format!("trusted gate: {}", read_verdict(path)));
    }
    let summary_usage = watch.at_the_end(usage());
    // A Docker job's cache is kept only when its daemon wrote down its state and stopped by itself, before the rest
    // goes. One the host stopped is never kept and its end must reach the host within the stop's slack, so nothing
    // waits for it. A daemon that never started (the image lacks a tool) says nothing of the cache: a cache is
    // dropped only when a daemon that ran on it stopped answering.
    let daemon = sockets.as_deref().filter(|_| cache.is_some()).map(|sockets| {
        let answers = docker::daemon_answers(sockets);
        // What the end hook's tidying left: a container that starts again, or a volume, is no cache's.
        let tidy = answers && docker::left_nothing(sockets);
        let stopped = answers && watch.stop.is_none() && docker::stop_daemon(&format!("{CGROUP}/docker"));
        (answers, tidy && stopped)
    });
    kill_job();
    let cache = cache.map(|(found, held)| CacheEnd {
        found,
        docker: daemon.map(|(answers, _)| answers),
        // A job the host stopped is never kept: its disk is not tidied or waited for. Nor is one whose processes
        // outlived the kill.
        clean: watch.stop.is_none()
            && daemon.is_none_or(|(_, stopped)| stopped)
            && job_gone(Duration::from_secs(5))
            && while_heard(host, events, summary_usage, move || {
                disk_cache::let_go(held, uid, gid)
            }),
    });

    let mut report = String::new();
    let _ = File::from(status).take(REPORT_BYTES).read_to_string(&mut report);
    let (exit_code, signal) = workload_end(&report, (ended.code(), ended.signal())).map_err(container)?;
    Ok(Summary {
        end: watch
            .stop
            .map_or(GuestEnd::Exited, |(reason, _)| GuestEnd::Stopped(reason)),
        exit_code,
        signal,
        disk_peak_bytes: watch.disk_peak.max(summary_usage.disk_bytes),
        usage: summary_usage,
        oom: watch.oom,
        wall_ms: watch.started.elapsed().as_millis() as u64,
        cache,
    })
}

/// Does the last of a job's work on its cache while the host hears from the guest: a slow disk takes minutes for what
/// the job left unwritten, and a guest that is silent for one is lost to its host, with the result of a job that ended
/// well. Says what `work` said, or no when it took longer than [`CACHE_END`] or the host stopped the job.
fn while_heard(
    host: &Host,
    events: &Receiver<Event>,
    usage: Usage,
    work: impl FnOnce() -> bool + Send + 'static,
) -> bool {
    let (done, ended) = channel();
    let began = Instant::now();
    std::thread::spawn(move || done.send(work()));
    loop {
        match ended.recv_timeout(HEARTBEAT) {
            Ok(clean) => return clean,
            Err(RecvTimeoutError::Disconnected) => return false,
            Err(RecvTimeoutError::Timeout) => {}
        }
        host.send(&GuestMessage::Heartbeat(usage));
        if began.elapsed() >= CACHE_END {
            say(&format!(
                "the cache was not written out within {} s: it is not kept",
                CACHE_END.as_secs()
            ));
            return false;
        }
        for event in events.try_iter() {
            match event {
                Event::Host(message) if matches!(*message, HostMessage::Stop(_)) => return false,
                Event::HostGone => sys::power_off(),
                Event::Host(_) | Event::Ended(_) => {}
            }
        }
    }
}

/// Starts the launcher: its id, and where it reports how the container ended.
fn launch(spec: &Spec, sender: Sender<Event>) -> Result<(u32, std::os::fd::OwnedFd), String> {
    let (status_read, status_write) = context("pipe", sys::pipe())?;
    let (output_read, output_write) = context("pipe", sys::pipe())?;
    let mut child = spawn_self(
        "container",
        (&status_write, STATUS_FD),
        (
            Stdio::from(context("pipe", output_write.try_clone())?),
            Stdio::from(output_write),
        ),
        spec,
    )?;
    // While the end the launcher got is open here too, the pipe never ends.
    drop(status_write);
    let launcher = child.id();
    forward_output(output_read);
    std::thread::spawn(move || {
        if let Ok(status) = child.wait() {
            let _ = sender.send(Event::Ended(status));
        }
    });
    Ok((launcher, status_read))
}

/// Copies what the workload writes to the console, up to [`OUTPUT_CAP`]; the rest is read and dropped, so the
/// workload never waits on a full pipe.
pub(super) fn forward_output(output: std::os::fd::OwnedFd) {
    std::thread::spawn(move || {
        let mut output = File::from(output);
        let (mut buffer, mut written) = (vec![0u8; 65536], 0usize);
        while let Ok(read @ 1..) = output.read(&mut buffer) {
            if written < OUTPUT_CAP {
                let _ = std::io::stderr().write_all(&buffer[..read]);
                written += read;
                if written >= OUTPUT_CAP {
                    say("the workload's output is cut here");
                }
            }
        }
    });
}

fn processes() -> Table {
    Table::new(
        fs::read_dir("/proc")
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|entry| {
                let name = entry.file_name();
                let pid = name.to_str()?;
                pid.bytes()
                    .all(|byte| byte.is_ascii_digit())
                    .then(|| fs::read_to_string(format!("/proc/{pid}/stat")).ok())
                    .flatten()
                    .and_then(|stat| parse_stat(&stat))
            }),
    )
}

/// Where a job runs, as the watch over it needs to know: in a machine's container or in an engine's.
pub(super) struct Sandbox {
    /// The job's processes.
    pub tree: Tree,
    /// The control group the job's limits and accounts are in.
    pub cgroup: &'static str,
    /// The folder the workload sees at `/run/codefusion`.
    pub shared: &'static str,
    /// The job's own file system, when it has one.
    pub disk: Option<&'static str>,
    /// Stops every process of the job at once.
    pub kill: fn(),
    /// What is left to do when nobody is there to tell how the job ends: end everything.
    pub gone: fn() -> !,
}

pub(super) struct Watch<'a> {
    job: &'a Job,
    host: &'a Host,
    sandbox: Sandbox,
    pub started: Instant,
    kernel_log: Option<File>,
    log: oom::Log,
    /// The processes at the last look, where one the kernel has since stopped is still found.
    previous: Table,
    pub oom: Option<OomEvent>,
    /// The stops the kernel counted for the job against those its log named.
    count: oom::Count,
    /// A Docker job's stops that are its containers' own, apart from the job's.
    own_limit: oom::OwnLimit,
    /// The step whose processes go when its time to fail by itself is over.
    step: Option<(Instant, Process)>,
    pub stop: Option<(StopReason, Instant)>,
    killed: bool,
    pub disk_peak: u64,
    /// The most the job held without its droppable page cache, over the readings so far.
    no_cache_peak: memory::Peak,
    heartbeat: Instant,
}

impl<'a> Watch<'a> {
    /// The watch of a job that has just started in `sandbox`.
    pub fn new(job: &'a Job, host: &'a Host, sandbox: Sandbox, kernel_log: Option<File>) -> Self {
        // SAFETY: sysconf takes no pointers.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
        Self {
            job,
            host,
            sandbox,
            started: Instant::now(),
            kernel_log,
            log: oom::Log::new(page),
            previous: Table::new([]),
            oom: None,
            count: oom::Count::default(),
            own_limit: oom::OwnLimit::default(),
            step: None,
            stop: None,
            killed: false,
            disk_peak: 0,
            no_cache_peak: memory::Peak::default(),
            heartbeat: Instant::now(),
        }
    }

    pub fn until_the_end(&mut self, events: &Receiver<Event>) -> std::process::ExitStatus {
        let mut looked = Instant::now();
        loop {
            match events.recv_timeout(TICK.saturating_sub(looked.elapsed())) {
                Ok(Event::Ended(status)) => return status,
                Ok(Event::Host(message)) => {
                    if let HostMessage::Stop(stop) = *message {
                        self.stop(stop.reason, Duration::from_millis(stop.grace_ms));
                    }
                }
                Ok(Event::HostGone) | Err(RecvTimeoutError::Disconnected) => {
                    // Nobody is left to tell how the job ends, and nothing of it may outlive its host.
                    say("the host is gone");
                    (self.sandbox.kill)();
                    (self.sandbox.gone)();
                }
                Err(RecvTimeoutError::Timeout) => {}
            }
            if looked.elapsed() >= TICK {
                looked = Instant::now();
                self.look();
            }
        }
    }

    fn stop(&mut self, reason: StopReason, grace: Duration) {
        let deadline = Instant::now() + grace;
        if let Some((_, existing)) = &mut self.stop {
            *existing = (*existing).min(deadline);
            return;
        }
        self.stop = Some((reason, deadline));
        let _ = share_in(
            self.sandbox.shared,
            "stop.json",
            &serde_json::to_string(&reason).unwrap_or_default(),
            0o644,
        );
        say(&tell::stopped(reason, &self.job.host));
        if let Some(workload) = processes().workload(self.sandbox.tree) {
            sys::kill(workload.pid, libc::SIGTERM);
        }
    }

    /// The usage a summary reports, read after the workload ended, when its own memory is already free: its peak
    /// without page cache is the heartbeats' readings', never this late one.
    pub fn at_the_end(&self, usage: Usage) -> Usage {
        Usage {
            memory_peak_no_cache_bytes: self.no_cache_peak.get(),
            ..usage
        }
    }

    /// The look the job's end cuts short: what the kernel stopped since the last one, believing its counter at
    /// once, since there is no later look to confirm it.
    pub fn last_look(&mut self) {
        let table = processes();
        for kill in self.kernel_kills(true) {
            self.out_of_memory(kill, &table);
        }
    }

    fn look(&mut self) {
        let table = processes();
        for kill in self.kernel_kills(false) {
            self.out_of_memory(kill, &table);
        }
        if self.step.as_ref().is_some_and(|(at, _)| Instant::now() >= *at)
            && let Some((_, step)) = self.step.take()
            && table.get(step.pid).is_some_and(|now| now.started == step.started)
        {
            say(&format!(
                "stopping the step that ran out of memory ({}, process {})",
                step.name, step.pid
            ));
            for pid in table.tree(step.pid) {
                sys::kill(pid, libc::SIGKILL);
            }
        }
        if !self.killed && self.stop.is_some_and(|(_, deadline)| Instant::now() >= deadline) {
            self.killed = true;
            (self.sandbox.kill)();
        }
        if self.heartbeat.elapsed() >= HEARTBEAT {
            self.heartbeat = Instant::now();
            let mut usage = usage_of(self.sandbox.cgroup, self.sandbox.disk);
            self.disk_peak = self.disk_peak.max(usage.disk_bytes);
            usage.memory_peak_no_cache_bytes = self.no_cache_peak.see(usage.memory_peak_no_cache_bytes);
            self.host.send(&GuestMessage::Heartbeat(usage));
        }
        self.previous = table;
    }

    /// The stops the kernel made since the last look: from its log, which names the process, and when the log
    /// fell behind for two looks (or at the last look), from the group's counter, which does not name it.
    fn kernel_kills(&mut self, last: bool) -> Vec<Kill> {
        let mut kills = Vec::new();
        if let Some(log) = &mut self.kernel_log {
            let reader = &mut self.log;
            oom::read_records(log, |message| kills.extend(reader.line(message)));
        }
        let cgroup = self.sandbox.cgroup;
        let mut counted =
            oom::kills_in_events(&fs::read_to_string(format!("{cgroup}/memory.events")).unwrap_or_default());
        if self.job.docker {
            // The job's limits are set on the job's group and on its container's; a container of the daemon's
            // that reached a limit of its own reached neither.
            let reached: u64 = [cgroup.to_string(), format!("{cgroup}/run")]
                .iter()
                .map(|group| {
                    oom::limit_reached(
                        &fs::read_to_string(format!("{group}/memory.events.local")).unwrap_or_default(),
                    )
                })
                .sum();
            let (ours, own) = self.own_limit.look(reached, counted);
            if !ours {
                kills.clear();
            }
            counted = own;
        }
        if self.count.look(kills.len() as u64, counted, last) {
            kills.push(Kill {
                process: Used {
                    pid: 0,
                    name: "a process".into(),
                    memory_bytes: 0,
                },
                largest: Vec::new(),
            });
        }
        kills
    }

    fn out_of_memory(&mut self, kill: Kill, table: &Table) {
        // A kill only the control group's counter told of has no process number.
        let which = match kill.process.pid {
            0 => kill.process.name.clone(),
            pid => format!("{} (process {pid})", kill.process.name),
        };
        say(&format!("out of memory: the kernel stopped {which}"));
        if self.step.is_none() {
            let step = self
                .previous
                .step_of(kill.process.pid, self.sandbox.tree)
                .or_else(|| table.step_of(kill.process.pid, self.sandbox.tree))
                // A process that lived and died between two looks is in neither table.
                .or_else(|| table.only_step(self.sandbox.tree));
            if step.is_none() {
                say("no step to stop for it: its process is gone and no single step runs");
            }
            self.step = step.map(|step| {
                (
                    Instant::now() + Duration::from_millis(self.job.oom_grace_ms),
                    step.clone(),
                )
            });
        }
        if self.oom.is_none() {
            let event = OomEvent {
                process: kill.process,
                limit_bytes: self.job.limits.memory_bytes,
                largest: kill.largest,
            };
            let _ = share_in(
                self.sandbox.shared,
                "oom.json",
                &serde_json::to_string(&event).unwrap_or_default(),
                0o644,
            );
            self.host.send(&GuestMessage::Oom(event.clone()));
            self.oom = Some(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn held(group: &str) -> u64 {
        let text = fs::read_to_string(format!("{group}/memory.current")).unwrap();
        text.trim().parse().unwrap()
    }

    /// A soft limit far below what the group holds is set at once and frees nothing itself: the write returns with the
    /// group's files still in memory, so the thread that sets it is never kept waiting for the disk.
    #[test]
    #[ignore = "needs a cgroup delegated to this user: systemd-run --user --scope -p Delegate=yes"]
    fn setting_the_soft_limit_frees_no_memory_itself() {
        let own = fs::read_to_string("/proc/self/cgroup").unwrap();
        let base = format!("/sys/fs/cgroup{}", own.trim().strip_prefix("0::").unwrap());
        // A group gives its controllers on only while no process is in it.
        let aside = format!("{base}/aside");
        fs::create_dir(&aside).unwrap();
        for pid in fs::read_to_string(format!("{base}/cgroup.procs"))
            .unwrap()
            .lines()
        {
            fs::write(format!("{aside}/cgroup.procs"), pid).unwrap();
        }
        fs::write(format!("{base}/cgroup.subtree_control"), "+memory").unwrap();
        let group = format!("{base}/soft-limit");
        fs::create_dir(&group).unwrap();

        // On the disk the tests were built on: a temporary folder may be in memory, whose files stay whatever happens.
        let file = std::env::current_exe().unwrap().with_extension("soft-limit");
        let filled = Command::new("sh")
            .args([
                "-c",
                "echo $$ > \"$1/cgroup.procs\" && dd if=/dev/zero of=\"$2\" bs=1M count=200 conv=fsync",
                "sh",
            ])
            .arg(&group)
            .arg(&file)
            .status()
            .unwrap();
        assert!(filled.success());
        let before = held(&group);
        let set = set_soft_limit(&group, Some(20 << 20));
        let after = held(&group);
        let high = fs::read_to_string(format!("{group}/memory.high")).unwrap();
        fs::remove_file(&file).unwrap();
        fs::remove_dir(&group).unwrap();

        set.unwrap();
        assert_eq!(high.trim(), (20 << 20).to_string());
        assert!(
            before > 150 << 20,
            "the group held only {before} bytes, too few to prove anything"
        );
        assert!(
            after > 150 << 20,
            "the write freed the group's files: {before} bytes before, {after} after"
        );
    }
}
