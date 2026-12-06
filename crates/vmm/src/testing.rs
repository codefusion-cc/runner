//! A monitor whose machines are scripted, for tests of everything above [`Vmm`](crate::Vmm).
//!
//! A [`FakeVmm`] is given one [`Script`] per machine it will be asked to start, in order. A script's guest is a
//! closure that gets the guest's end of the channel and plays the supervisor on a thread of its own.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crate::{Channel, DiskIo, ExitCell, Owner, Psi, Vm, VmExit, VmSpec, Vmm, VmmError};

/// What the guest of one scripted machine does with its end of the channel. When it returns, the machine has
/// powered itself off.
pub type Guest = Box<dyn FnOnce(UnixStream, PowerSwitch) + Send>;

/// How one scripted machine behaves.
pub enum Script {
    /// [`Vmm::start`] fails with this error.
    FailToStart(VmmError),
    /// The machine starts; `guest` runs when the host opens the channel.
    Boot {
        /// How many attempts to open the channel fail first, as while a guest is still booting.
        refuse_channel: usize,
        /// The guest.
        guest: Guest,
        /// What [`Vm::stop`] does to the machine.
        stop: Stop,
    },
    /// The machine starts and nobody talks to it, as a macOS guest that runs its job from its share.
    Machine {
        /// When its guest powers it off by itself; `None` for never.
        powers_off_after: Option<Duration>,
        /// Whether its guest shuts down when asked to ([`Vm::request_stop`]).
        heeds_request: bool,
        /// What [`Vm::stop`] does to the machine.
        stop: Stop,
    },
}

/// What a scripted machine does when the host stops it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// It ends.
    Obeys,
    /// It takes the stop and goes on running, as a machine that hangs in its stop.
    Hangs,
    /// It takes no stop: [`Vm::stop`] is an error, and the machine goes on running.
    Refuses,
}

impl Script {
    /// A machine whose guest is `guest`, reachable at the first attempt, that obeys a stop.
    pub fn boot(guest: impl FnOnce(UnixStream, PowerSwitch) + Send + 'static) -> Self {
        Script::Boot {
            refuse_channel: 0,
            guest: Box::new(guest),
            stop: Stop::Obeys,
        }
    }
}

/// Lets a scripted guest end its machine in other ways than returning.
#[derive(Clone)]
pub struct PowerSwitch(Arc<ExitCell>);

impl PowerSwitch {
    /// The monitor loses the machine, as when its process dies.
    pub fn crash(&self, reason: &str) {
        self.0.end(VmExit::Error(reason.into()));
    }

    /// Blocks until the host has ended the machine (stop, kill or drop).
    pub fn wait_for_the_end(&self) {
        self.0.wait(Duration::MAX);
    }
}

/// A monitor that starts scripted machines and remembers what it was asked for.
#[derive(Default)]
pub struct FakeVmm {
    scripts: Mutex<VecDeque<Script>>,
    started: Mutex<Vec<VmSpec>>,
    stops: Arc<Mutex<usize>>,
    resident: Arc<Mutex<Option<u64>>>,
    stalls: Arc<Mutex<Option<Psi>>>,
    disks: Arc<Mutex<Option<DiskIo>>>,
    layers: Arc<Mutex<Option<u64>>>,
    host_io: Mutex<Option<Psi>>,
    containers: bool,
    linger: Duration,
    dropped: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    kills: Arc<AtomicUsize>,
    process: Arc<Mutex<Option<Owner>>>,
}

impl FakeVmm {
    /// How often a machine of this monitor was asked to shut down by itself ([`Vm::request_stop`]).
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    /// How often a machine of this monitor was killed ([`Vm::kill`]).
    pub fn kills(&self) -> usize {
        self.kills.load(Ordering::SeqCst)
    }

    /// The process each machine of this monitor runs in from now on ([`Vm::process`]), from the start this one;
    /// `None` for one that cannot be found.
    pub fn run_in(&self, process: Option<Owner>) {
        *self.process.lock().unwrap() = process;
    }

    /// The same monitor, as an engine whose machines are containers ([`Vmm::containers`]).
    #[must_use]
    pub fn of_containers(self) -> Self {
        Self {
            containers: true,
            ..self
        }
    }

    /// The same monitor, whose machines take `linger` to be let go of, as a container and its network take to be
    /// removed.
    #[must_use]
    pub fn lingering(self, linger: Duration) -> Self {
        Self { linger, ..self }
    }

    /// How many of this monitor's machines were let go of (dropped) so far.
    pub fn dropped(&self) -> usize {
        self.dropped.load(Ordering::SeqCst)
    }

    /// A monitor that will start these machines, in this order.
    pub fn new(scripts: impl IntoIterator<Item = Script>) -> Self {
        Self {
            scripts: Mutex::new(scripts.into_iter().collect()),
            process: Arc::new(Mutex::new(Owner::this())),
            ..Self::default()
        }
    }

    /// The specifications of every start asked for so far, failed ones included.
    pub fn started(&self) -> Vec<VmSpec> {
        self.started.lock().unwrap().clone()
    }

    /// How often a machine of this monitor was told to stop.
    pub fn stops(&self) -> usize {
        *self.stops.lock().unwrap()
    }

    /// What of the host's memory each machine of this monitor holds from now on ([`Vm::resident`]); `None`, the
    /// start, when it cannot be told.
    pub fn hold(&self, bytes: Option<u64>) {
        *self.resident.lock().unwrap() = bytes;
    }

    /// How long each machine of this monitor waits for the host's CPUs from now on ([`Vm::cpu_pressure`]); `None`,
    /// the start, when it cannot be told.
    pub fn stall(&self, share: Option<Psi>) {
        *self.stalls.lock().unwrap() = share;
    }

    /// What each machine of this monitor read and wrote since it started, from now on ([`Vm::disk_io`]); `None`,
    /// the start, when it cannot be told.
    pub fn disk(&self, io: Option<DiskIo>) {
        *self.disks.lock().unwrap() = io;
    }

    /// How long the host's tasks wait for its disks from now on ([`Vmm::host_io_pressure`]); `None`, the start, when
    /// it cannot be told.
    pub fn host_io(&self, share: Option<Psi>) {
        *self.host_io.lock().unwrap() = share;
    }

    /// What each machine of this monitor holds in its writable layer from now on ([`Vm::layer_bytes`]); `None`,
    /// the start, when it cannot be told.
    pub fn layer(&self, bytes: Option<u64>) {
        *self.layers.lock().unwrap() = bytes;
    }
}

impl Vmm for FakeVmm {
    fn containers(&self) -> bool {
        self.containers
    }

    fn host_io_pressure(&self) -> Option<Psi> {
        *self.host_io.lock().unwrap()
    }

    fn start(&self, spec: &VmSpec) -> Result<Box<dyn Vm>, VmmError> {
        spec.validate()?;
        self.started.lock().unwrap().push(spec.clone());
        let script = self
            .scripts
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| VmmError::Start("the test scripted no further machine".into()))?;
        let (guest, refuse_channel, stop, heeds_request) = match script {
            Script::FailToStart(error) => return Err(error),
            Script::Boot {
                refuse_channel,
                guest,
                stop,
            } => (Some(guest), refuse_channel, stop, false),
            Script::Machine {
                powers_off_after,
                heeds_request,
                stop,
            } => {
                let power = Arc::new(ExitCell::default());
                if let Some(after) = powers_off_after {
                    let power = power.clone();
                    std::thread::spawn(move || {
                        if power.wait(after).is_none() {
                            power.end(VmExit::Guest);
                        }
                    });
                }
                return Ok(Box::new(self.machine(
                    power,
                    None,
                    usize::MAX,
                    stop,
                    heeds_request,
                )));
            }
        };
        Ok(Box::new(self.machine(
            Arc::default(),
            guest,
            refuse_channel,
            stop,
            heeds_request,
        )))
    }
}

impl FakeVmm {
    fn machine(
        &self,
        power: Arc<ExitCell>,
        guest: Option<Guest>,
        refuse_channel: usize,
        stop: Stop,
        heeds_request: bool,
    ) -> FakeVm {
        FakeVm {
            power,
            guest: Mutex::new(guest),
            refuse_channel: Mutex::new(refuse_channel),
            stop,
            heeds_request,
            requests: self.requests.clone(),
            kills: self.kills.clone(),
            process: *self.process.lock().unwrap(),
            stops: self.stops.clone(),
            resident: self.resident.clone(),
            stalls: self.stalls.clone(),
            disks: self.disks.clone(),
            layers: self.layers.clone(),
            linger: self.linger,
            dropped: self.dropped.clone(),
        }
    }
}

struct FakeVm {
    power: Arc<ExitCell>,
    guest: Mutex<Option<Guest>>,
    refuse_channel: Mutex<usize>,
    stop: Stop,
    heeds_request: bool,
    requests: Arc<AtomicUsize>,
    kills: Arc<AtomicUsize>,
    process: Option<Owner>,
    stops: Arc<Mutex<usize>>,
    resident: Arc<Mutex<Option<u64>>>,
    stalls: Arc<Mutex<Option<Psi>>>,
    disks: Arc<Mutex<Option<DiskIo>>>,
    layers: Arc<Mutex<Option<u64>>>,
    linger: Duration,
    dropped: Arc<AtomicUsize>,
}

impl Vm for FakeVm {
    fn channel(&self, port: u32) -> Result<Box<dyn Channel>, VmmError> {
        let refuse = |reason: &str| VmmError::Connect {
            port,
            reason: reason.into(),
        };
        if self.power.wait(Duration::ZERO).is_some() {
            return Err(refuse("the machine has ended"));
        }
        let mut refusals = self.refuse_channel.lock().unwrap();
        if *refusals > 0 {
            *refusals -= 1;
            return Err(refuse("nothing listens yet"));
        }
        let guest = self
            .guest
            .lock()
            .unwrap()
            .take()
            .ok_or_else(|| refuse("the guest accepts one connection"))?;
        let (host, guest_end) = UnixStream::pair().map_err(|error| refuse(&error.to_string()))?;
        let power = self.power.clone();
        std::thread::spawn(move || {
            guest(guest_end, PowerSwitch(power.clone()));
            power.end(VmExit::Guest);
        });
        Ok(Box::new(Pipe(host)))
    }

    fn wait(&self, timeout: Duration) -> Option<VmExit> {
        self.power.wait(timeout)
    }

    fn stop(&self) -> Result<(), VmmError> {
        *self.stops.lock().unwrap() += 1;
        match self.stop {
            Stop::Obeys => self.power.end(VmExit::Stopped),
            Stop::Hangs => {}
            Stop::Refuses => return Err(VmmError::Stop("the machine takes no stop now".into())),
        }
        Ok(())
    }

    fn kill(&self) {
        self.kills.fetch_add(1, Ordering::SeqCst);
        self.power.end(VmExit::Stopped);
    }

    fn request_stop(&self) -> Result<(), VmmError> {
        self.requests.fetch_add(1, Ordering::SeqCst);
        if self.heeds_request {
            self.power.end(VmExit::Guest);
        }
        Ok(())
    }

    fn process(&self) -> Option<Owner> {
        self.process
    }

    fn resident(&self) -> Option<u64> {
        // A machine that ended has no process left to read.
        if self.power.wait(Duration::ZERO).is_some() {
            return None;
        }
        *self.resident.lock().unwrap()
    }

    fn cpu_pressure(&self) -> Option<Psi> {
        if self.power.wait(Duration::ZERO).is_some() {
            return None;
        }
        *self.stalls.lock().unwrap()
    }

    fn disk_io(&self) -> Option<DiskIo> {
        if self.power.wait(Duration::ZERO).is_some() {
            return None;
        }
        *self.disks.lock().unwrap()
    }

    fn layer_bytes(&self) -> Option<u64> {
        if self.power.wait(Duration::ZERO).is_some() {
            return None;
        }
        *self.layers.lock().unwrap()
    }
}

impl Drop for FakeVm {
    fn drop(&mut self) {
        self.power.end(VmExit::Stopped);
        std::thread::sleep(self.linger);
        self.dropped.fetch_add(1, Ordering::SeqCst);
    }
}

struct Pipe(UnixStream);

impl Read for Pipe {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        self.0.read(buffer)
    }
}

impl Write for Pipe {
    fn write(&mut self, buffer: &[u8]) -> std::io::Result<usize> {
        self.0.write(buffer)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Channel for Pipe {
    fn try_clone(&self) -> std::io::Result<Box<dyn Channel>> {
        Ok(Box::new(Pipe(self.0.try_clone()?)))
    }

    fn shutdown(&self) {
        let _ = self.0.shutdown(Shutdown::Both);
    }
}
