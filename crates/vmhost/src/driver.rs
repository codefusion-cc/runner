//! Runs one job against a monitor: does what [`Machine`] says and tells it what happens.

use crate::control;
use crate::layout::{Layout, make_dir, private, write_private};
use crate::machine::{Action, Event, Limits, Machine};
use crate::request::{JobRequest, RequestError};
use crate::scratch::{self, GuestFiles};
use crate::state::{End, Ended, JobState, Stage};
use crate::task::{describe, now_ns, now_s, put_down};
use cf_guest_proto::{
    HostMessage, Job, PORT, PROTOCOL, Start, Stop, StopReason, Task, read_guest_message, write_message,
};
use cf_vmm::{Channel, DiskIo, Network, Vm, Vmm};
use std::cell::Cell;
use std::collections::VecDeque;
use std::fs;
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError, SyncSender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The guest this binary carries: the kernel and the initramfs with the supervisor that speaks its protocol.
#[derive(Debug, Clone, Copy)]
pub struct Guest<'a> {
    /// The kernel, an uncompressed arm64 `Image`.
    pub kernel: &'a [u8],
    /// The initramfs.
    pub initramfs: &'a [u8],
}

/// Why a job could not be run at all. A job that started and went wrong is no error: its state says how it ended.
#[derive(Debug, thiserror::Error)]
pub enum RunError {
    /// The request is refused.
    #[error(transparent)]
    Request(#[from] RequestError),
    /// A job of this name has files in the state folder: it runs, or its end was not collected yet.
    #[error("a job named {0} is there already")]
    Exists(String),
    /// The image the job asks for is not installed.
    #[error("image {0} is not installed")]
    Image(String),
    /// A folder or file the machine boots from could be changed by another user, so what was verified when the
    /// image was installed may not be what is there now.
    #[error("{0}")]
    NotPrivate(String),
    /// A file or the socket in the state folder could not be made.
    #[error("{0}: {1}")]
    Io(String, std::io::Error),
    /// The job's disk could not be made.
    #[error("{0}")]
    Scratch(String),
    /// A macOS job's image or store is not one this host can run.
    #[error("{0}")]
    MacOs(String),
    /// The job disks' own folder is not one a job's disk can be made in now: its volume not mounted, or a folder
    /// others could change ([`crate::JobDisks::ready`]).
    #[error("{0}")]
    JobDisks(String),
}

/// What a container's guest waits past its vm-host's longest life before it ends the job by itself
/// ([`cf_guest_proto::Job::end_by_ms`]): the guest counts from its workload's start, a little before the host's `ready`.
pub const GUEST_GRACE: Duration = Duration::from_secs(30);

/// How often the machine is asked what time it is when nothing else happens.
const TICK: Duration = Duration::from_millis(200);
/// A Unix socket's path may be this long on macOS, the shorter of the two systems.
const SOCKET_PATH_MAX: usize = 103;
/// How many messages wait for the job's loop. A guest that talks faster than the loop takes waits in its write.
const QUEUE: usize = 256;

/// How long a closed channel waits for its machine's own end: one that died exits within it.
const EXIT_AFTER_CLOSE: Duration = Duration::from_millis(300);

/// Refuses a control socket path longer than a Unix socket's may be.
pub(crate) fn socket_fits(socket_path: &Path) -> Result<(), RunError> {
    if socket_path.as_os_str().len() > SOCKET_PATH_MAX {
        return Err(RunError::Io(
            socket_path.display().to_string(),
            std::io::Error::other("the state folder's path is too long for a socket"),
        ));
    }
    Ok(())
}

/// Makes the job's console log empty and its own: lines an earlier job of the name left are not added to, a link
/// put in its place is not written through, and nobody else reads it.
pub(crate) fn fresh_console(console: &Path) -> Result<(), RunError> {
    let _ = fs::remove_file(console);
    crate::layout::write_private(console, b"")
        .map_err(|error| RunError::Io(console.display().to_string(), error))
}

/// Binds the job's control socket, this user's alone whatever the mask of the process: it stops the job for
/// whoever asks. When it cannot, the state goes too: a state with no vm-host behind it would read as a job lost,
/// and keep the name taken.
pub(crate) fn bind_control(socket_path: &Path, state_path: &Path) -> Result<UnixListener, RunError> {
    let _ = fs::remove_file(socket_path);
    UnixListener::bind(socket_path)
        .and_then(|listener| {
            fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600)).map(|()| listener)
        })
        .map_err(|error| {
            let _ = fs::remove_file(state_path);
            let _ = fs::remove_file(socket_path);
            RunError::Io(socket_path.display().to_string(), error)
        })
}

/// Replaces a file whole: a reader sees the old state or the new one, never half of one.
pub(crate) fn replace(path: &Path, text: &str) {
    let partial = path.with_extension("json.new");
    let written = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)
        .and_then(|mut file| file.write_all(text.as_bytes()));
    if written.is_ok() {
        let _ = fs::rename(&partial, path);
    }
}

enum Message {
    Machine(u32, Event),
    Channel(u32, Box<dyn Channel>),
    Asked(Event),
}

/// Runs the job to its end and returns its last state, which is also what `run/<job>.json` holds. `cancel`, once
/// set, ends the job as a stop with no grace would; the binary sets it from a signal.
///
/// The state file and the console log stay for the daemon to collect; the machine's own files are gone when this
/// returns, also when it returns an error.
pub fn run(
    vmm: &dyn Vmm,
    layout: &Layout,
    guest: Guest<'_>,
    request: JobRequest,
    limits: Limits,
    cancel: &AtomicBool,
) -> Result<JobState, RunError> {
    request.check()?;
    let job = request.job.clone();
    let io = |path: &Path| {
        let path = path.display().to_string();
        move |error| RunError::Io(path, error)
    };
    if vmm.containers() {
        // The engine holds the image, and a container has none of a machine's walls: no Docker beside the job, which
        // would need a privileged container, and no trusted job, whose gate stands on a kernel of its own.
        if request.cache.is_some() {
            return Err(RequestError::Refused("a job in a container gets no cache disk").into());
        }
        if request.docker {
            return Err(RequestError::Refused("a job in a container gets no Docker").into());
        }
        if request.trusted.is_some() {
            return Err(RequestError::Refused("a trusted job runs in a virtual machine only").into());
        }
    } else {
        let rootfs = layout.rootfs(&request.image);
        if !rootfs.is_file() {
            return Err(RunError::Image(request.image));
        }
        for trusted in layout.trusted_for(&request.image) {
            private(&trusted).map_err(RunError::NotPrivate)?;
        }
    }
    let (state_path, socket_path, job_dir) = (layout.state(&job), layout.socket(&job), layout.job_dir(&job));
    for folder in [layout.run(), layout.logs()] {
        make_dir(&folder).map_err(io(&folder))?;
        private(&folder).map_err(RunError::NotPrivate)?;
    }
    // Never the state folder in their place: a job whose disks' volume is not there does not start.
    if let Some(disks) = layout.job_disks() {
        disks.ready().map_err(RunError::JobDisks)?;
    }
    socket_fits(&socket_path)?;
    if state_path.exists() {
        return Err(RunError::Exists(job));
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&job_dir)
        .map_err(|error| match error.kind() {
            std::io::ErrorKind::AlreadyExists => RunError::Exists(job.clone()),
            _ => RunError::Io(job_dir.display().to_string(), error),
        })?;
    let result = run_in(vmm, layout, guest, request, limits, cancel);
    let _ = fs::remove_dir_all(&job_dir);
    let _ = fs::remove_file(&socket_path);
    result
}

fn run_in(
    vmm: &dyn Vmm,
    layout: &Layout,
    guest: Guest<'_>,
    mut request: JobRequest,
    limits: Limits,
    cancel: &AtomicBool,
) -> Result<JobState, RunError> {
    let job = request.job.clone();
    let containers = vmm.containers();
    let (state_path, socket_path, job_dir, console) = (
        layout.state(&job),
        layout.socket(&job),
        layout.job_dir(&job),
        layout.console(&job),
    );
    fresh_console(&console)?;
    let started = Instant::now();
    let files = GuestFiles {
        kernel: job_dir.join("kernel"),
        initramfs: job_dir.join("initramfs"),
        rootfs: layout.rootfs(&request.image),
    };
    for (path, bytes) in [(&files.kernel, guest.kernel), (&files.initramfs, guest.initramfs)] {
        write_private(path, bytes).map_err(|error| RunError::Io(path.display().to_string(), error))?;
    }

    // The registration leaves this process with the guest's task; nothing here keeps a second copy for longer
    // than a second boot may need it.
    let guest_limits = request.limits_in(containers);
    let limit_bytes = guest_limits.memory_bytes;
    let mut task = Some(Job {
        name: job.clone(),
        host: request.host.clone(),
        workload: std::mem::replace(
            &mut request.workload,
            cf_guest_proto::Workload::Command { argv: Vec::new() },
        ),
        limits: guest_limits,
        env: std::mem::take(&mut request.env),
        oom_grace_ms: 15_000,
        end_by_ms: containers.then(|| (limits.longest_life() + GUEST_GRACE).as_millis() as u64),
        blocked: crate::host_net::host_networks(),
        docker: request.docker,
        cache: request.cache.is_some(),
        trusted: request.trusted.clone(),
    });

    let snapshot = |machine: Option<&Machine>, stage: Stage| JobState {
        job: job.clone(),
        pid: std::process::id(),
        started_at: now_s() - started.elapsed().as_secs(),
        stage,
        vm_bytes: request.memory_bytes,
        limit_bytes,
        cpus: request.cpus,
        image: request.image.clone(),
        boots: machine.map_or(0, Machine::boots),
        boot_ms: machine.and_then(Machine::boot_ms),
        usage: machine.and_then(Machine::usage).cloned(),
        resident_bytes: None,
        scratch_bytes: None,
        cpu_load: machine.and_then(Machine::cpu_load),
        pressure_peak: machine.and_then(Machine::pressure_peak),
        host_cpu: None,
        host_cpu_at: None,
        host_cpu_peak: None,
        host_io_peak: None,
        disk_read_bytes: None,
        disk_written_bytes: None,
        oom: machine.and_then(Machine::oom).cloned(),
        end: machine
            .filter(|_| stage == Stage::Ended)
            .and_then(|machine| machine.ended(now_s())),
    };
    let published = Arc::new(Mutex::new(String::new()));
    let publish = |state: &JobState| {
        let text = serde_json::to_string(state).unwrap_or_default();
        replace(&state_path, &text);
        if let Ok(mut published) = published.lock() {
            *published = text;
        }
    };

    publish(&snapshot(None, Stage::Booting));

    let listener = bind_control(&socket_path, &state_path)?;
    let (sender, messages) = mpsc::sync_channel::<Message>(QUEUE);
    let done = Arc::new(AtomicBool::new(false));
    let asked = sender.clone();
    control::serve(
        listener,
        published.clone(),
        move |event| drop(asked.send(Message::Asked(event))),
        done.clone(),
    );

    // Making the first disk of an image and size takes a machine and seconds: a stop does not wait for it.
    let stopped = Cell::new(None);
    let stop_asked = || {
        if cancel.load(Ordering::Relaxed) {
            stopped.set(stopped.get().or(Some(StopReason::Cancelled)));
        }
        // No machine of the job's runs yet, so all there can be is what the socket was asked.
        while let Ok(message) = messages.try_recv() {
            if let Message::Asked(Event::StopAsked { reason, .. }) = message {
                stopped.set(stopped.get().or(Some(reason)));
            }
        }
        stopped.get().is_some()
    };
    let scratch_disk = job_dir.join("scratch.img");
    // A container writes into its own layer, which goes with it: there is no disk to make.
    let prepared = if containers {
        Ok(())
    } else {
        scratch::template(
            vmm,
            layout,
            &files,
            &request.image,
            request.scratch_bytes,
            &console,
            &stop_asked,
        )
        .and_then(|template| scratch::copy(&template, &scratch_disk))
    };
    if stop_asked() {
        done.store(true, Ordering::Relaxed);
        let mut state = snapshot(None, Stage::Ended);
        state.end = stopped.get().map(|reason| Ended {
            end: End::of_stop(reason),
            message: Some("stopped before its machine started".into()),
            summary: None,
            at: now_s(),
        });
        publish(&state);
        return Ok(state);
    }
    if let Err(error) = prepared {
        done.store(true, Ordering::Relaxed);
        let _ = fs::remove_file(&state_path);
        return Err(RunError::Scratch(error));
    }
    // The job's copy of its repository's cache, which the guest finds by its id.
    let cache = request.cache.iter().map(|path| cf_vmm::Disk {
        path: path.clone(),
        id: cf_guest_proto::CACHE_DISK.into(),
        read_only: false,
    });
    let spec = if containers {
        files.container(
            request.memory_bytes,
            request.cpus as usize,
            request.scratch_bytes,
            Network::Nat,
            &console,
        )
    } else {
        files.machine(
            &scratch_disk,
            cache.collect(),
            request.memory_bytes,
            request.cpus as usize,
            Network::Nat,
            &console,
        )
    };
    // The job's clock starts here: the wait for a guest's `ready` is for the boot, not for a disk made before it.
    let (mut machine, first) = Machine::new(limits, started.elapsed());
    // The worst wait of the machine's vCPUs for the host's CPUs: only the host sees it, so the guest's peaks have it not.
    let mut host_cpu_peak: Option<cf_vmm::Psi> = None;
    // The worst wait of the host's tasks for its disks while a machine of the job ran.
    let mut host_io_peak: Option<cf_vmm::Psi> = None;
    // What the job's machines read and wrote: the earlier boots' machines, and the last look at the current one. A
    // machine that ended can no longer be read, so each is looked at before it is put down.
    let mut disk = Disk::default();
    let generation = Arc::new(AtomicU32::new(0));
    let mut vm: Option<Arc<dyn Vm>> = None;
    let mut channel: Option<Box<dyn Channel>> = None;
    let mut actions: VecDeque<Action> = first.into();
    let mut events: VecDeque<Event> = VecDeque::new();
    let mut cancelled = false;
    let (mut looked, mut console_full) = (Instant::now(), false);
    // On a volume of their own, the job's disk is looked at with the console: a volume that goes away mid-job takes
    // the disk with it, and the machine's writes fail from then on.
    let mut disk_kept = layout
        .job_disks()
        .filter(|_| !containers)
        .and_then(|_| fs::metadata(&scratch_disk).ok())
        .map(|found| (found.dev(), found.ino()));
    loop {
        while let Some(action) = actions.pop_front() {
            match action {
                Action::Boot => {
                    let current = generation.fetch_add(1, Ordering::SeqCst) + 1;
                    if let Some(channel) = channel.take() {
                        channel.shutdown();
                    }
                    if let Some(old) = vm.take() {
                        disk.look(old.as_ref());
                        disk.next_machine();
                        put_down(old.as_ref(), Duration::from_secs(3));
                        let_go(old);
                    }
                    match vmm.start(&spec) {
                        Ok(machine) => {
                            let machine: Arc<dyn Vm> = Arc::from(machine);
                            watch(machine.clone(), current, generation.clone(), sender.clone());
                            if containers {
                                measure(
                                    machine.clone(),
                                    current,
                                    generation.clone(),
                                    sender.clone(),
                                    limits.layer_look,
                                );
                            }
                            vm = Some(machine);
                        }
                        Err(error) => events.push_back(Event::StartFailed(error.to_string())),
                    }
                }
                Action::SendStart => {
                    let sent = match (&mut channel, &task) {
                        (Some(channel), Some(task)) => write_message(
                            channel,
                            &HostMessage::Start(Start {
                                protocol: PROTOCOL,
                                time_ns: now_ns(),
                                task: Task::Job(task.clone()),
                            }),
                        )
                        .is_ok(),
                        _ => false,
                    };
                    if !sent {
                        events.push_back(Event::ChannelClosed);
                    }
                }
                Action::SendStop { reason, grace } => {
                    if let Some(channel) = &mut channel {
                        let _ = write_message(
                            channel,
                            &HostMessage::Stop(Stop {
                                reason,
                                grace_ms: grace.as_millis() as u64,
                            }),
                        );
                    }
                }
                Action::CloseChannel => {
                    if let Some(channel) = &channel {
                        channel.shutdown();
                    }
                }
                Action::StopVm => {
                    if let Some(vm) = &vm {
                        disk.look(vm.as_ref());
                    }
                    // A machine that takes no stop has ended by itself, which a look finds out, or never will.
                    if let Some(vm) = &vm
                        && vm.stop().is_err()
                        && vm.wait(Duration::ZERO).is_none()
                    {
                        vm.kill();
                    }
                }
                Action::Publish => {
                    let host_cpu = vm.as_ref().and_then(|vm| vm.cpu_pressure());
                    host_cpu_peak = host_cpu
                        .map(|now| host_cpu_peak.map_or(now, |peak| peak.max(now)))
                        .or(host_cpu_peak);
                    // The host's disk wait counts while the job's machine is up, as its CPU wait does: not once the
                    // machine is seen ended. The reading comes first: where the host has none (a Mac), the machine
                    // is not asked, which there waits on its queue.
                    if let Some(now) = vmm.host_io_pressure()
                        && vm.as_ref().is_some_and(|vm| vm.wait(Duration::ZERO).is_none())
                    {
                        host_io_peak = Some(host_io_peak.map_or(now, |peak| peak.max(now)));
                    }
                    if let Some(vm) = &vm {
                        disk.look(vm.as_ref());
                    }
                    let io = disk.total();
                    publish(&JobState {
                        resident_bytes: vm.as_ref().and_then(|vm| vm.resident()),
                        host_cpu,
                        host_cpu_at: host_cpu.map(|_| cf_clock::now().elapsed.0),
                        host_cpu_peak,
                        host_io_peak,
                        disk_read_bytes: io.map(|io| io.read_bytes),
                        disk_written_bytes: io.map(|io| io.written_bytes),
                        ..snapshot(Some(&machine), machine.stage())
                    })
                }
                Action::Finish => {
                    generation.fetch_add(1, Ordering::SeqCst);
                    done.store(true, Ordering::Relaxed);
                    if let Some(channel) = channel.take() {
                        channel.shutdown();
                    }
                    if let Some(vm) = vm.take() {
                        disk.look(vm.as_ref());
                        put_down(vm.as_ref(), Duration::from_secs(2));
                        let_go(vm);
                    }
                    let io = disk.total();
                    let state = JobState {
                        host_cpu_peak,
                        host_io_peak,
                        disk_read_bytes: io.map(|io| io.read_bytes),
                        disk_written_bytes: io.map(|io| io.written_bytes),
                        ..snapshot(Some(&machine), Stage::Ended)
                    };
                    publish(&state);
                    return Ok(state);
                }
            }
        }
        if machine.stage() != Stage::Booting {
            task = None;
        }
        let now = started.elapsed();
        if let Some(event) = events.pop_front() {
            actions.extend(machine.handle(event, now));
            continue;
        }
        if !cancelled && cancel.load(Ordering::Relaxed) {
            cancelled = true;
            actions.extend(machine.handle(
                Event::StopAsked {
                    reason: StopReason::Cancelled,
                    grace: Duration::ZERO,
                },
                now,
            ));
            continue;
        }
        if (!console_full || disk_kept.is_some()) && looked.elapsed() >= TICK {
            looked = Instant::now();
            if let Some(kept) = disk_kept
                && let Some(why) = disk_gone(&scratch_disk, kept)
            {
                disk_kept = None;
                actions.extend(machine.handle(Event::DiskGone(why), now));
                continue;
            }
            if !console_full && fs::metadata(&spec.console).is_ok_and(|log| log.len() > limits.console_bytes)
            {
                console_full = true;
                actions.extend(machine.handle(Event::ConsoleFull, now));
                continue;
            }
        }
        let event = match messages.recv_timeout(TICK) {
            Ok(Message::Machine(of, event)) if of == generation.load(Ordering::SeqCst) => event,
            Ok(Message::Channel(of, opened)) if of == generation.load(Ordering::SeqCst) => {
                if let Ok(reader) = opened.try_clone() {
                    read(reader, of, sender.clone());
                }
                channel = Some(opened);
                Event::Connected
            }
            Ok(Message::Asked(event)) => event,
            // What a machine that was let go of still says: nothing to the job, and no reason to miss a wait.
            Ok(Message::Machine(..) | Message::Channel(..)) => Event::Tick,
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => Event::Tick,
        };
        // A machine that dies closes its guest's channel too, and which of the two threads says so first is the
        // scheduler's choice: the machine's own word of why is worth a moment.
        let event = match (event, &vm) {
            (Event::ChannelClosed, Some(vm)) => vm
                .wait(EXIT_AFTER_CLOSE)
                .map_or(Event::ChannelClosed, |exit| Event::VmExited(describe(&exit))),
            (event, _) => event,
        };
        // A container's layer is on the host's disk, which it may fill no more than its own disk would hold.
        if let Event::Layer(bytes) = event
            && bytes > request.scratch_bytes
        {
            events.push_back(Event::DiskFull(request.scratch_bytes));
        }
        // The guest's failure on its disk's errors, or its machine's end, may come before the next look: a disk gone
        // by then is why.
        if let Some(kept) = disk_kept
            && !matches!(event, Event::Tick)
            && let Some(why) = disk_gone(&scratch_disk, kept)
        {
            disk_kept = None;
            actions.extend(machine.handle(Event::DiskGone(why), started.elapsed()));
        }
        actions.extend(machine.handle(event, started.elapsed()));
    }
}

/// Why the job's disk, which was the file `kept` (its device and inode), is not there any more; `None` while it is.
fn disk_gone(disk: &Path, kept: (u64, u64)) -> Option<String> {
    let gone = |what: String| {
        Some(format!(
            "the job's disk {} {what}: the volume it was on went away, so the job ended",
            disk.display()
        ))
    };
    match fs::metadata(disk) {
        Ok(found) if (found.dev(), found.ino()) == kept => None,
        Ok(_) => gone("is another file now".into()),
        Err(error) => gone(format!("is not there ({error})")),
    }
}

/// What a job's machines read from and wrote to their disks. A machine's counts start at nothing, so a job booted
/// twice adds the first machine's last look to the second's.
#[derive(Default)]
struct Disk {
    earlier: Option<DiskIo>,
    current: Option<DiskIo>,
}

impl Disk {
    /// Takes the machine's counts, unless it can no longer be read: then its last look stands. A machine's counts
    /// only grow, so a look that found less (its monitor gone, its network helper left) keeps the most seen.
    fn look(&mut self, vm: &dyn Vm) {
        if let Some(io) = vm.disk_io() {
            let seen = self.current.unwrap_or_default();
            self.current = Some(DiskIo {
                read_bytes: seen.read_bytes.max(io.read_bytes),
                written_bytes: seen.written_bytes.max(io.written_bytes),
            });
        }
    }

    /// The machine looked at so far is done with; the next one starts at nothing.
    fn next_machine(&mut self) {
        self.earlier = add(self.earlier, self.current.take());
    }

    /// Over the whole job; `None` while no machine of it could be read.
    fn total(&self) -> Option<DiskIo> {
        add(self.earlier, self.current)
    }
}

fn add(a: Option<DiskIo>, b: Option<DiskIo>) -> Option<DiskIo> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.plus(b)),
        (a, b) => a.or(b),
    }
}

/// Lets go of a machine that was put down once its watcher has, which sees the new generation within a nap: the
/// last hold removes what the machine still had (a container and its network), and that is gone before the job's
/// end is told. A watcher held up by a full queue is waited for no longer than a second.
fn let_go(vm: Arc<dyn Vm>) {
    let since = Instant::now();
    while Arc::strong_count(&vm) > 1 && since.elapsed() < Duration::from_secs(1) {
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Watches one machine: opens the channel as soon as the guest listens, and says when the machine is gone.
fn watch(vm: Arc<dyn Vm>, of: u32, generation: Arc<AtomicU32>, sender: SyncSender<Message>) {
    std::thread::spawn(move || {
        let mut connected = false;
        while generation.load(Ordering::SeqCst) == of {
            if !connected && let Ok(channel) = vm.channel(PORT) {
                connected = true;
                if sender.send(Message::Channel(of, channel)).is_err() {
                    return;
                }
            }
            // Until the guest listens every nap is time the job starts later.
            let nap = Duration::from_millis(if connected { 250 } else { 5 });
            if let Some(exit) = vm.wait(nap) {
                let _ = sender.send(Message::Machine(of, Event::VmExited(describe(&exit))));
                return;
            }
        }
    });
}

/// Measures a container's writable layer every `look` while the machine is the job's. A look that cannot be
/// queued is dropped: the next one tells the same, and the watcher is never held up by the queue.
fn measure(
    vm: Arc<dyn Vm>,
    of: u32,
    generation: Arc<AtomicU32>,
    sender: SyncSender<Message>,
    look: Duration,
) {
    std::thread::spawn(move || {
        while generation.load(Ordering::SeqCst) == of {
            if let Some(bytes) = vm.layer_bytes() {
                let _ = sender.try_send(Message::Machine(of, Event::Layer(bytes)));
            }
            // Naps short enough that a machine let go of is not held for long.
            let since = Instant::now();
            while since.elapsed() < look && generation.load(Ordering::SeqCst) == of {
                std::thread::sleep(look.min(Duration::from_millis(50)));
            }
        }
    });
}

/// Reads what the guest says until the channel ends, or says what no guest of ours would: a frame larger than a
/// host takes, or one that is no message.
fn read(mut channel: Box<dyn Channel>, of: u32, sender: SyncSender<Message>) {
    std::thread::spawn(move || {
        loop {
            let event = match read_guest_message(&mut channel) {
                Ok(Some(message)) => Event::Guest(message),
                _ => Event::ChannelClosed,
            };
            let last = event == Event::ChannelClosed;
            if sender.send(Message::Machine(of, event)).is_err() || last {
                return;
            }
        }
    });
}
