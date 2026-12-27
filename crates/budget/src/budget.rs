use std::collections::{BTreeMap, BTreeSet, VecDeque};

use thiserror::Error;

use crate::level::{Watch, disk_low, person_there, profile_for, under_stop};
use crate::settings::KeptRoom;
use crate::{
    CPU_WAIT_FRESH, CPU_WAIT_READINGS, CPU_WAIT_SETTLE, CPU_WINDOW, DEFER_LIMIT, HOLD_WAIT, Hold,
    HostReading, Kind, Level, Millis, Now, Profile, Settings, SettingsError, Size, Trouble,
};

/// What decides an assigned job's place in line besides when it came ([`Budget::assign_in_turn`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Turn {
    /// A job of the main branch or a deploy: it goes before the other jobs that wait, as long as none of those has
    /// waited [`DEFER_LIMIT`].
    pub urgent: bool,
    /// The repository, `owner/name`. Of the jobs of one kind, those of the repository that started a job least
    /// recently go first, so one busy repository does not keep another waiting.
    pub repo: String,
    /// Not GitHub's job but one the Mac may turn away (a test run): it gets room only as a claim does, while the Mac
    /// takes jobs and under the limits in force (the in-use ones while the person is there), never as a job that is
    /// already the Mac's. Waiting, it is passed over while it does not fit so, and those behind it go on.
    pub refusable: bool,
    /// A job of a scale set the owner put first (the Runner's `first_labels`): short and light, such as the plan and
    /// apply of a host's infrastructure. It goes before every other job that waits, and it may take one machine of
    /// its size beyond the owner's counts ([`Budget::claim_first`]), so it never waits for a slot behind them.
    pub first: bool,
    /// A macOS machine (`cf-macos-gpu`): it gets the macOS vCPUs ([`Settings::macos_vcpus`]), not its size's, and
    /// admission counts those.
    pub macos: bool,
    /// A job of a scale set a headless host could serve too: neither a macOS machine nor one asking for a host label
    /// (`cf-macos` and the like). The budget only carries it, to [`Waiting::pool`]: a host that decides alone keeps
    /// no room made for such a job once GitHub took it back, since a host of the pool may run it at once.
    pub pool: bool,
}

/// One assigned job that waits for room.
#[derive(Clone, Debug)]
struct Waiter {
    slot: SlotId,
    size: Size,
    turn: Turn,
    /// When it began to wait.
    since: Millis,
}

impl Status {
    /// How many more slots of `size`, a machine size or a twin of one, would fit now.
    pub fn free_of(&self, size: Size) -> u32 {
        let of = |sizes: &[Size], free: &[u32]| {
            let at = sizes.iter().position(|other| *other == size)?;
            free.get(at).copied()
        };
        of(&Size::DEPLOY, &self.free_deploys)
            .or_else(|| of(&Size::MERGE, &self.free_merges))
            .unwrap_or_else(|| self.free.of(size))
    }
}

/// One slot of the budget: the memory and CPUs of one VM, from its reservation to its release.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SlotId(pub u64);

/// What a slot was granted. The VM is created with exactly this; none of it changes while the slot lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Grant {
    /// The slot, to confirm, report usage for and release.
    pub slot: SlotId,
    /// The size asked for.
    pub size: Size,
    /// The VM's memory.
    pub vm_bytes: u64,
    /// The job's memory limit inside the VM.
    pub job_limit_bytes: u64,
    /// The VM's vCPUs.
    pub cpus: u32,
    /// When the reservation is given back unless [`Budget::confirm`] came first. `None` for an adopted slot and
    /// for a job that was assigned ([`Budget::assign`]): those never run out.
    pub expires: Option<Millis>,
    /// How the slot came to be counted: say it where the job's start is logged and reported.
    pub origin: Origin,
}

/// How a slot came to be counted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Origin {
    /// The Runner asked for it ([`Budget::claim`]) and the Mac was open.
    Claimed,
    /// GitHub assigned the job without asking ([`Budget::assign`]) and the Mac had room for it.
    Assigned,
    /// The same, while the person was at the Mac, when no claim is granted: the job runs at low priority.
    AssignedInUse,
    /// A VM found running after a restart ([`Budget::adopt`]).
    Adopted,
}

impl Origin {
    /// A short fixed name for reports and logs.
    pub const fn name(self) -> &'static str {
        match self {
            Origin::Claimed => "claimed",
            Origin::Assigned => "assigned",
            Origin::AssignedInUse => "assigned-in-use",
            Origin::Adopted => "adopted",
        }
    }
}

/// Why a slot was not granted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Someone set a hold.
    Held(Hold),
    /// There is no reading of the host that is new enough to act on.
    Blind,
    /// A reading shows something wrong.
    Trouble(Trouble),
    /// Nothing is wrong any more, but not for long enough yet: `left` as of the newest reading.
    Calming { left: Millis },
    /// The person is at this Mac and it takes no job while they are.
    PersonThere,
    /// The sizes of the VMs would add up to more than the cap.
    Full { cap_bytes: u64, committed_bytes: u64 },
    /// The vCPUs of the VMs would add up to more than the CPU cap.
    Cpus { cap: u32, committed: u32 },
    /// The vCPUs would add up past the CPUs CI may use, which the overcommit allows only while the host has cores to
    /// spare, and it has not: how busy its cores were, in percent, or `None` when it did not say
    /// ([`Settings::overcommit_busy_percent`]).
    CpusBusy { busy_percent: Option<u32> },
    /// The vCPUs would add up past the CPUs CI may use, and the running machines' vCPUs waited for the host's CPUs
    /// more than the owner allows ([`Settings::overcommit_wait_percent`]): the wait the rule saw, in hundredths of a
    /// percent ([`Budget::host_cpu_wait`]), and the limit in force, in percent: the reopen figure under it while the
    /// wait closed the host ([`Settings::overcommit_reopen_percent`]).
    CpusWaiting { wait: u32, limit_percent: u32 },
    /// As many VMs run as the owner allows at once ([`Settings::max_machines`]).
    Machines { cap: u32 },
    /// The Mac could not keep its floor if every VM grew to its full size.
    Memory { short_bytes: u64 },
    /// Jobs that GitHub assigned without asking wait for room, and they go first: so many of them.
    AssignedFirst { waiting: usize },
    /// Room is made for a machine of another size ([`Budget::make_room`]).
    MakingRoom { size: Size },
    /// As many macOS machines (`cf-macos-gpu`) run as the owner allows, 2 at most: Apple's own limit
    /// ([`macos_admit`]).
    MacOs { cap: u32 },
    /// Room the host keeps for deploy jobs ([`Settings::deploy_reserve`]): one more machine of this size would fit
    /// without the `machines` kept, and only a deploy job books them.
    KeptForDeploys { machines: u32 },
}

impl Refusal {
    /// A short fixed name for reports and logs.
    pub const fn name(&self) -> &'static str {
        match self {
            Refusal::Held(hold) => hold.name(),
            Refusal::Blind => Trouble::Blind.name(),
            Refusal::Trouble(trouble) => trouble.name(),
            Refusal::Calming { .. } => "calming",
            Refusal::PersonThere => "person-there",
            Refusal::Full { .. } => "full",
            Refusal::Cpus { .. } => "cpus",
            Refusal::CpusBusy { .. } => "cpus-busy",
            Refusal::CpusWaiting { .. } => "cpus-waiting",
            Refusal::Machines { .. } => "max-jobs",
            Refusal::Memory { .. } => "memory",
            Refusal::AssignedFirst { .. } => "assigned-first",
            Refusal::MakingRoom { .. } => "making-room",
            Refusal::MacOs { .. } => "macos-full",
            Refusal::KeptForDeploys { .. } => "kept-for-deploys",
        }
    }

    /// Whether it says the CPUs are what is missing: their count, how busy they are or how long machines wait for
    /// them. On a host that overcommits, a job kept out so holds nobody else up.
    pub const fn lacks_cpus(&self) -> bool {
        matches!(
            self,
            Refusal::Cpus { .. } | Refusal::CpusBusy { .. } | Refusal::CpusWaiting { .. }
        )
    }

    const fn level(&self) -> Level {
        match self {
            Refusal::Held(_) | Refusal::Blind => Level::Hold,
            Refusal::Trouble(trouble) if !trouble.is_memory() => Level::Hold,
            _ => Level::Tight,
        }
    }
}

/// What became of a job that GitHub assigned without asking ([`Budget::assign`]). The job is never dropped: it
/// starts, or it waits until it can.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Assigned {
    /// It starts now. The slot is the job's until it is released.
    Start(Grant),
    /// It waits under this name, for this reason. [`Budget::observe`] hands out its grant
    /// ([`Observed::started`]) when the Mac has room; until then no other slot is granted, unless the host itself
    /// keeps it out ([`Budget::holds_up`]).
    Waits { slot: SlotId, why: Refusal },
    /// This Mac can never run a VM of this size with its settings, so nothing waits. Hand the job back, and do
    /// not offer this size here ([`Settings::can_run`]).
    Never(Refusal),
}

/// A slot the budget does not hold: never granted, expired, or given back already.
#[derive(Clone, Copy, Debug, Error, PartialEq, Eq)]
#[error("slot {} is not held: it was never granted, it expired, or it was given back already", .0.0)]
pub struct UnknownSlot(pub SlotId);

/// What a release gave back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Released {
    /// The slot's size.
    pub size: Size,
    /// The memory that is no longer promised.
    pub vm_bytes: u64,
    /// The vCPUs that are no longer promised.
    pub cpus: u32,
}

/// What a running VM uses, as its vm-host measures it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// The physical memory the VM's process holds now: its resident size, which is its footprint less what macOS
    /// compressed or swapped out of it. Not the footprint itself: those pages left the Mac's memory, show as
    /// available again, and come back when the guest touches them, so they are still to come. Nor the resident
    /// size `ps` shows, which counts a guest's memory more than once.
    pub resident_bytes: u64,
    /// The size of the job's scratch disk on the host.
    pub scratch_bytes: u64,
}

/// Why a job has to stop for the Mac's sake.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EvictionCause {
    /// The Mac is short of memory.
    Memory,
    /// The Mac's disk is nearly full.
    Disk,
}

/// A job to stop, with the reason to tell it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Eviction {
    /// The slot whose VM has to stop. It stays counted until it is released.
    pub slot: SlotId,
    /// Why.
    pub cause: EvictionCause,
}

/// What one reading led to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observed {
    /// The level after this reading.
    pub level: Level,
    /// How long the Mac slept since the reading before; zero when it did not.
    pub slept: Millis,
    /// Reservations that ran out and were given back. Their slots are gone.
    pub expired: Vec<SlotId>,
    /// A job to stop now. At most one per [`Settings::evict_every`].
    pub evict: Option<Eviction>,
    /// Assigned jobs that waited and start now, oldest first. Each grant's slot is the name the job waited under.
    pub started: Vec<Grant>,
}

/// How many more slots of each machine size would fit now, each size counted alone, in the order of [`Size::ALL`].
/// A twin's are [`Status::free_of`] and [`Budget::free_of`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Free(pub [u32; 4]);

impl Free {
    /// How many more slots of this machine size would fit if no other size were claimed; 0 for a twin.
    pub fn of(&self, size: Size) -> u32 {
        self.0.get(size.index()).copied().unwrap_or(0)
    }
}

/// The budget's state for the tray, the console and `status`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
    /// The level.
    pub level: Level,
    /// Why no slot opens; `None` when the level is open.
    pub closed_by: Option<Refusal>,
    /// The limits in force.
    pub limits: Profile,
    /// The sizes of all VMs and reservations together.
    pub committed_bytes: u64,
    /// The host memory the VMs hold now, as last reported.
    pub resident_bytes: u64,
    /// The vCPUs of all VMs and reservations together.
    pub cpus_committed: u32,
    /// Whether the person counts as being at the Mac: running jobs go on at low priority.
    pub person_there: bool,
    /// Every slot that counts, in the order of their ids, with how it came to be: an assigned job that started while the
    /// person was there is why memory is committed under a cap of zero.
    pub slots: Vec<Held>,
    /// The assigned jobs that wait for room, first in line first, each with what keeps it waiting.
    pub waiting: Vec<Waiting>,
    /// The newest reading, if there is one new enough.
    pub reading: Option<HostReading>,
    /// What would fit now.
    pub free: Free,
    /// What would fit now of each deploy size, in the order of [`Size::DEPLOY`].
    pub free_deploys: [u32; 2],
    /// What would fit now of each merge size, in the order of [`Size::MERGE`].
    pub free_merges: [u32; 3],
    /// The machines kept for deploys ([`Settings::deploy_reserve`]), one entry a deploy size that keeps any.
    pub kept: Vec<Kept>,
    /// On a host that overcommits its CPUs, how long the running machines' vCPUs waited for the host's as of the
    /// newest reading: what a machine past the CPUs is held to ([`Budget::host_cpu_wait`]). `None` elsewhere, and
    /// while no machine says.
    pub cpu_wait: Option<u32>,
    /// The wait limit in force, in percent, read with `cpu_wait` so the two always go together:
    /// [`Settings::overcommit_wait_percent`], or [`crate::CPU_WAIT_REOPEN`] under it while the wait closed the host.
    pub cpu_wait_limit_percent: u32,
}

/// The machines of one deploy size the host keeps for deploy jobs, as [`Status`] shows them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Kept {
    /// The deploy size.
    pub size: Size,
    /// How many the owner keeps.
    pub count: u32,
    /// How many of them no deploy job books now.
    pub free: u32,
}

/// One slot the budget counts, as [`Status`] shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Held {
    /// The slot.
    pub slot: SlotId,
    /// Its size.
    pub size: Size,
    /// How it came to be counted.
    pub origin: Origin,
}

/// One assigned job that waits, as [`Status`] shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Waiting {
    /// The name it waits under.
    pub slot: SlotId,
    /// Its size.
    pub size: Size,
    /// What keeps it waiting now: what is wrong with the Mac, what it is short of, or
    /// [`Refusal::AssignedFirst`] with the number of jobs before it. `None` when nothing does any more and the
    /// next reading starts it.
    pub why: Option<Refusal>,
    /// Whether the settings in force rule its size out altogether (`why` says which limit). It keeps its place
    /// and holds nobody up, but it starts only if the settings change: withdraw it or change them.
    pub never: bool,
    /// How long it has waited.
    pub waited: Millis,
    /// Whether it holds the host now: whether no slot of any size is granted past it ([`Budget::holds_up`]). Never
    /// while the host is closed for all alike: `why` then says what closes it.
    pub holds: bool,
    /// Whether it is a job a headless host could run too ([`Turn::pool`]).
    pub pool: bool,
}

/// One VM's share of the host, as admission counts it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Charge {
    /// The VM's size, counted against the cap.
    pub vm_bytes: u64,
    /// The size plus the host's overhead for the VM: the most it can take from the host.
    pub host_bytes: u64,
    /// What it held when the Mac was last read. Unknown counts as nothing, so all of it is still to come.
    pub resident_bytes: u64,
    /// Its vCPUs.
    pub cpus: u32,
}

impl Charge {
    /// Both charges as one.
    pub(crate) fn plus(self, other: Charge) -> Charge {
        Charge {
            vm_bytes: self.vm_bytes.saturating_add(other.vm_bytes),
            host_bytes: self.host_bytes.saturating_add(other.host_bytes),
            resident_bytes: self.resident_bytes.saturating_add(other.resident_bytes),
            cpus: self.cpus.saturating_add(other.cpus),
        }
    }
}

/// Whether one more macOS machine may start while `held` of them hold a slot and the owner allows `cap` at once.
/// Apple lets a Mac run two macOS machines at most, so a cap above 2 counts as 2, and a cap of 0 starts none. Each
/// macOS machine is also counted with every other machine by [`admit`].
pub fn macos_admit(held: usize, cap: usize) -> Result<(), Refusal> {
    let cap = cap.min(2);
    if held >= cap {
        return Err(Refusal::MacOs { cap: cap as u32 });
    }
    Ok(())
}

/// Whether one more VM of `size` fits: the arithmetic of admission, with no memory of its own.
///
/// It fits when the VMs stay within [`Settings::max_machines`], the sizes within `limits.cap_bytes`, the sizes with
/// their overheads within [`Settings::ci_bytes`], the vCPUs within `limits.cpus` (each machine's always, all of them
/// together within [`Settings::booked_cpus`], and past `limits.cpus` never here, where no reading says the host has
/// cores to spare), and `available_bytes` covers what the VMs in `charges` may still grow by, the new VM in full
/// with its overhead, and the floor. More available memory, fewer charges or looser limits never turn a yes into a
/// no.
pub fn admit(
    settings: &Settings,
    limits: &Profile,
    available_bytes: u64,
    charges: &[Charge],
    size: Size,
) -> Result<(), Refusal> {
    admit_with(
        settings,
        limits,
        available_bytes,
        charges,
        size,
        settings.vcpus_of(size),
        CpuRoom::of(settings, limits, None, 0, None),
    )
}

/// [`admit`] of one machine alone beside the machines kept for deploys ([`Settings::deploy_reserve`]), none of them
/// booked but by `size` itself: whether it fits once every machine of ours ended, since the kept ones stay kept.
pub fn admit_alone(
    settings: &Settings,
    limits: &Profile,
    available_bytes: u64,
    size: Size,
) -> Result<(), Refusal> {
    admit_kept(
        settings,
        limits,
        available_bytes,
        &[],
        &settings.kept_room(size, []),
        size,
        settings.vcpus_of(size),
        CpuRoom::of(settings, limits, None, 0, None),
    )
}

/// [`admit`] on cores that are idle: whether `size` fits beside `charges` at all, the CPUs overcommitted as the
/// settings allow. For what the settings could ever hold, where no reading says how busy the cores are.
pub(crate) fn admit_idle(
    settings: &Settings,
    limits: &Profile,
    available_bytes: u64,
    charges: &[Charge],
    kept: &KeptRoom,
    size: Size,
) -> Result<(), Refusal> {
    admit_kept(
        settings,
        limits,
        available_bytes,
        charges,
        kept,
        size,
        settings.vcpus_of(size),
        CpuRoom::of(settings, limits, Some(0), 0, None),
    )
}

/// [`admit_idle`] for a macOS machine of `size`, with the macOS vCPUs ([`Settings::macos_vcpus`]).
pub(crate) fn admit_idle_macos(settings: &Settings, kept: &KeptRoom, size: Size) -> Result<(), Refusal> {
    let limits = &settings.away;
    admit_kept(
        settings,
        limits,
        settings.total_bytes,
        &[],
        kept,
        size,
        settings.vcpus_as(size, true),
        CpuRoom::of(settings, limits, Some(0), 0, None),
    )
}

/// [`admit_with`] beside the machines kept for deploys (`kept`): they count as booked, their vCPUs as machines about
/// to start. What smaller deploys leave of a larger kept machine is no machine of its own: it counts with one that
/// runs, or not at all when nothing else does, since then the deploy admitted is the one that books it. A refusal
/// that only the kept machines cause is [`Refusal::KeptForDeploys`].
#[allow(clippy::too_many_arguments)]
fn admit_kept(
    settings: &Settings,
    limits: &Profile,
    available_bytes: u64,
    charges: &[Charge],
    kept: &KeptRoom,
    size: Size,
    cpus: u32,
    room: CpuRoom,
) -> Result<(), Refusal> {
    // With nothing else counted, the deploy admitted is the one that books the rest.
    let rest = kept
        .rest
        .filter(|_| !charges.is_empty() || !kept.machines.is_empty());
    if kept.machines.is_empty() && rest.is_none() {
        return admit_with(settings, limits, available_bytes, charges, size, cpus, room);
    }
    let mut all = charges.to_vec();
    all.extend_from_slice(&kept.machines);
    if let Some(rest) = rest {
        all[0] = all[0].plus(rest);
    }
    let kept_cpus = kept
        .machines
        .iter()
        .chain(&rest)
        .fold(0u32, |sum, charge| sum.saturating_add(charge.cpus));
    let kept_room = CpuRoom {
        unshown: room.unshown.saturating_add(kept_cpus),
        ..room
    };
    admit_with(settings, limits, available_bytes, &all, size, cpus, kept_room).map_err(|why| {
        if admit_with(settings, limits, available_bytes, charges, size, cpus, room).is_ok() {
            Refusal::KeptForDeploys {
                machines: kept.count(),
            }
        } else {
            why
        }
    })
}

/// Whether a start of `size` past the CPUs waits for the machines' wait for them ([`Settings::overcommit_wait_percent`]):
/// not a job put first ([`Turn::first`]), which is short and goes first, nor a deploy ([`Size::is_deploy`]), which
/// must not wait behind the CI jobs whose wait closes the host. A merge job is judged as any other: its tests go red
/// on CPUs it has to wait for. The busy share bounds both as it bounds every start.
/// Every [`CpuRoom`] that carries a wait is built by [`Budget::cpu_room`], which asks this; the rooms that ask only
/// whether something other than the CPUs says no ([`Budget::lacks_only_cpus`], [`Budget::holds_up`]) carry none.
fn judged_on_wait(size: Size, first: bool) -> bool {
    !first && !size.is_deploy()
}

/// The CPUs admission books vCPUs against.
#[derive(Clone, Copy, Debug)]
struct CpuRoom {
    /// The CPUs CI may use: no machine has more vCPUs, and a sum past them needs cores to spare.
    cpus: u32,
    /// The most all machines' vCPUs may add up to ([`Settings::booked_cpus`]).
    booked: u32,
    /// [`HostReading::cpu_busy_percent`].
    busy_percent: Option<u32>,
    /// The vCPUs of the machines too new for that busy share to show them all ([`CPU_WINDOW`]).
    unshown: u32,
    /// [`Budget::host_cpu_wait`]: `None` when no reading says.
    wait: Option<u32>,
    /// The most `wait` may be for a machine to start past the CPUs, in percent ([`Budget::wait_limit`]).
    wait_limit_percent: u32,
}

impl CpuRoom {
    fn of(
        settings: &Settings,
        limits: &Profile,
        busy_percent: Option<u32>,
        unshown: u32,
        wait: Option<u32>,
    ) -> CpuRoom {
        CpuRoom {
            cpus: limits.cpus,
            booked: settings.booked_cpus(limits.cpus),
            busy_percent,
            unshown,
            wait,
            wait_limit_percent: settings.overcommit_wait_percent,
        }
    }

    /// Room for `cpus` more, as for one machine beyond the counts: the overcommit does not grow with it. That machine
    /// may go past the CPUs without a look at the cores, as a first turn could before the overcommit; the cores
    /// decide only for the machines past the raised CPUs.
    fn raised(self, cpus: u32) -> CpuRoom {
        CpuRoom {
            cpus: self.cpus.saturating_add(cpus),
            booked: self.booked.saturating_add(cpus),
            ..self
        }
    }
}

/// [`admit`] for a VM of `size` with `cpus` vCPUs, which are not its size's for a macOS machine, on the CPUs of
/// `room`.
fn admit_with(
    settings: &Settings,
    limits: &Profile,
    available_bytes: u64,
    charges: &[Charge],
    size: Size,
    cpus: u32,
    room: CpuRoom,
) -> Result<(), Refusal> {
    let mut committed_bytes = 0u64;
    let mut committed_cpus = 0u32;
    let mut to_come = 0u64;
    let mut held_bytes = 0u64;
    if let Some(cap) = settings.max_machines
        && charges.len() >= cap as usize
    {
        return Err(Refusal::Machines { cap });
    }
    for charge in charges {
        committed_bytes = committed_bytes.saturating_add(charge.vm_bytes);
        committed_cpus = committed_cpus.saturating_add(charge.cpus);
        to_come = to_come.saturating_add(charge.host_bytes.saturating_sub(charge.resident_bytes));
        held_bytes = held_bytes.saturating_add(charge.host_bytes);
    }
    if committed_bytes.saturating_add(size.vm_bytes()) > limits.cap_bytes {
        return Err(Refusal::Full {
            cap_bytes: limits.cap_bytes,
            committed_bytes,
        });
    }
    // Memory for CI counts every machine with its overhead, the new one too.
    if let Some(ci_bytes) = settings.ci_bytes
        && held_bytes.saturating_add(settings.host_bytes(size)) > ci_bytes
    {
        return Err(Refusal::Full {
            cap_bytes: ci_bytes,
            committed_bytes: held_bytes,
        });
    }
    let after_cpus = committed_cpus.saturating_add(cpus);
    let too_big = cpus > room.cpus;
    if too_big || after_cpus > room.booked {
        return Err(Refusal::Cpus {
            cap: if too_big { room.cpus } else { room.booked },
            committed: committed_cpus,
        });
    }
    // Past the CPUs, only onto cores the host has to spare: what its cores were busy with, and every vCPU of the
    // machines the reading cannot show yet and of this one counted as half a busy core, stay within the share of the
    // CPUs the owner allows. A machine that has run a whole window counts as what it was measured at. Only a host
    // that overcommits gets here: at 100% the booked CPUs are the CPUs.
    if after_cpus > room.cpus {
        let starting =
            u64::from(room.unshown.saturating_add(cpus)) * u64::from(Settings::OVERCOMMIT_YOUNG_VCPU);
        let spare = room.busy_percent.is_some_and(|busy| {
            u64::from(settings.cores) * u64::from(busy) + starting
                <= u64::from(room.cpus) * u64::from(settings.overcommit_busy_percent)
        });
        if !spare {
            return Err(Refusal::CpusBusy {
                busy_percent: room.busy_percent,
            });
        }
        // And only while the machines that run are not kept waiting for the cores already. No reading is no word:
        // the busy share above still bounds the start.
        if let Some(wait) = room.wait
            && wait > room.wait_limit_percent.saturating_mul(100)
        {
            return Err(Refusal::CpusWaiting {
                wait,
                limit_percent: room.wait_limit_percent,
            });
        }
    }
    let needed = to_come
        .saturating_add(settings.host_bytes(size))
        .saturating_add(limits.floor_bytes);
    if available_bytes < needed {
        return Err(Refusal::Memory {
            short_bytes: needed - available_bytes,
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
struct Slot {
    size: Size,
    cpus: u32,
    host_bytes: u64,
    /// When the reservation runs out; `None` once a VM is to be started for it.
    expires: Option<Millis>,
    origin: Origin,
    /// When it was granted ([`Now::elapsed`]); `None` for a VM adopted after a restart, which ran before it.
    began: Option<Millis>,
    /// The newest measurement, and when it came.
    usage: Option<(Millis, Usage)>,
    /// Its newest readings of how long its vCPUs waited for the host's CPUs, newest first: when each was read on the
    /// host ([`Now::elapsed`]'s clock) and the share, in hundredths of a percent ([`Budget::cpu_wait`]).
    waits: [Option<(Millis, u32)>; CPU_WAIT_READINGS],
    /// What of the VM's size admission takes as gone from the host already: its resident size as far as the
    /// reading in hand can show it. A measurement newer than that reading does not raise it.
    settled_bytes: u64,
    evicting: bool,
    /// Its place among the slots by when it began to hold memory. A job that waited has an older id than that.
    order: u64,
}

impl Slot {
    fn charge(&self) -> Charge {
        Charge {
            vm_bytes: self.size.vm_bytes(),
            host_bytes: self.host_bytes,
            resident_bytes: self.settled_bytes.min(self.host_bytes),
            cpus: self.cpus,
        }
    }

    /// Takes a measurement as settled once a reading taken no earlier is in hand: that reading's available
    /// memory is already without what the VM held then.
    fn settle(&mut self, reading: &HostReading) {
        if let Some((at, usage)) = self.usage
            && at <= reading.at.elapsed
        {
            self.settled_bytes = usage.resident_bytes;
        }
    }

    /// What the VM holds now; all of it when nobody measured yet, nothing while it is only reserved.
    fn held_bytes(&self) -> u64 {
        if self.expires.is_some() {
            return 0;
        }
        self.usage.map_or(self.host_bytes, |(_, usage)| {
            usage.resident_bytes.min(self.host_bytes)
        })
    }
}

/// The budget of one Mac. Every method takes the time from the caller, so the same calls in the same order always
/// give the same answers.
///
/// `claim` checks and reserves in one call on `&mut self`: two callers can never both be told that the same
/// memory is free. Share it behind one mutex.
#[derive(Clone, Debug)]
pub struct Budget {
    settings: Settings,
    watch: Watch,
    slots: BTreeMap<SlotId, Slot>,
    /// Assigned jobs that have no room yet, in the order they came. They hold nothing; [`Budget::line`] says
    /// which goes first.
    waiting: VecDeque<Waiter>,
    /// For each repository, when it last started an assigned job, as a count of such starts.
    started_last: BTreeMap<String, u64>,
    starts: u64,
    next_slot: u64,
    /// How many slots ever held memory here.
    inserted: u64,
    holds: BTreeSet<Hold>,
    last_eviction: Option<Millis>,
    /// The size room is made for ([`Budget::make_room`]).
    making_room: Option<Size>,
    /// Whether the machines' wait for the host's CPUs went over its limit and has not yet fallen
    /// [`crate::CPU_WAIT_REOPEN`] under it ([`Budget::wait_limit`]). Cleared whenever there is no figure.
    wait_closed: bool,
}

impl Budget {
    /// A budget with no slot and no reading: closed until readings say otherwise for the calm time.
    pub fn new(settings: Settings) -> Result<Budget, SettingsError> {
        settings.check()?;
        Ok(Budget {
            settings,
            watch: Watch::default(),
            slots: BTreeMap::new(),
            waiting: VecDeque::new(),
            started_last: BTreeMap::new(),
            starts: 0,
            next_slot: 0,
            inserted: 0,
            holds: BTreeSet::new(),
            last_eviction: None,
            making_room: None,
            wait_closed: false,
        })
    }

    /// The settings in force.
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// Replaces the settings. Slots already granted keep what they were granted and stay counted; a smaller cap
    /// stops new slots until enough of them are released. A host the machines' wait closed stays closed unless the
    /// wait limit changed or the host no longer overcommits.
    pub fn set_settings(&mut self, settings: Settings) -> Result<(), SettingsError> {
        settings.check()?;
        // The band holds while the limit it closed on holds.
        self.wait_closed &= settings.overcommits()
            && settings.overcommit_wait_percent == self.settings.overcommit_wait_percent;
        self.settings = settings;
        Ok(())
    }

    /// Sets or lifts a hold. While any hold is set no slot is granted; running jobs go on.
    pub fn hold(&mut self, hold: Hold, on: bool) {
        if on {
            self.holds.insert(hold);
        } else {
            self.holds.remove(&hold);
        }
    }

    /// Makes room for one machine of `size`, or stops making it with `None`: no slot of another size is granted,
    /// an assigned job of another size waits, and the jobs of `size` that wait go first in line: a slot of `size`
    /// waits only for them. A Mac that keeps running jobs of smaller sizes would otherwise never have the room a
    /// larger one needs.
    pub fn make_room(&mut self, size: Option<Size>) {
        self.making_room = size;
    }

    /// Takes one reading of the host, or `None` when it could not be read. Call it about once a second, also when
    /// reading failed: a missing call closes the Mac just as a missing reading does.
    pub fn observe(&mut self, now: Now, reading: Option<HostReading>) -> Observed {
        let went_back = self
            .watch
            .observed()
            .is_some_and(|before| now.elapsed < before.elapsed);
        let slept = self.watch.observe(&self.settings, now, reading);
        if went_back {
            // Deadlines set on a clock that then went back would come early or never. Neither may free memory a
            // job was promised or let jobs be stopped in a burst: start both again from now. A measurement from
            // before would look newer than every reading until the clock caught up: it counts as made now.
            let deadline = now.elapsed.plus(self.settings.reservation_ttl);
            for slot in self.slots.values_mut() {
                slot.expires = slot.expires.map(|_| deadline);
                slot.usage = slot.usage.map(|(_, usage)| (now.elapsed, usage));
            }
            self.last_eviction = self.last_eviction.map(|_| now.elapsed);
            for waiter in &mut self.waiting {
                waiter.since = waiter.since.min(now.elapsed);
            }
        }
        if let Some(reading) = self.watch.fresh(&self.settings, now) {
            for slot in self.slots.values_mut() {
                slot.settle(reading);
            }
        }
        let expired: Vec<SlotId> = self
            .slots
            .iter()
            .filter(|(_, slot)| slot.expires.is_some_and(|at| now.elapsed >= at))
            .map(|(id, _)| *id)
            .collect();
        for id in &expired {
            self.slots.remove(id);
        }
        // Closed past the CPUs while the wait is over its limit, open again once it falls 5 points under it; no
        // figure is no word, whatever the last one said.
        let wait = self.cpu_wait_of(self.watch.fresh(&self.settings, now));
        self.wait_closed = match wait {
            None => false,
            Some(wait) if wait > self.settings.overcommit_wait_percent.saturating_mul(100) => true,
            Some(wait) if wait <= self.settings.overcommit_reopen_percent().saturating_mul(100) => false,
            Some(_) => self.wait_closed,
        };
        let evict = self.pick_eviction(now);
        let mut started = Vec::new();
        // Those passed that the host keeps out for now: one that lacks only CPUs is passed only by a job that leaves
        // it the memory it needs ([`Budget::holds_up`]).
        let mut passed = Vec::new();
        for slot in self.line(now) {
            let Some(index) = self.waiting.iter().position(|waiter| waiter.slot == slot) else {
                continue;
            };
            let size = self.waiting[index].size;
            let cpus = self.settings.vcpus_as(size, self.waiting[index].turn.macos);
            if self.waiter_fits(now, size, &self.waiting[index].turn).is_err() {
                // A job that may be turned away holds up nobody behind it while it is, nor one the host itself
                // keeps out ([`Budget::holds_up`]): each behind it asks for itself.
                if self.waiting[index].turn.refusable {
                    continue;
                }
                if !self.holds_up(now, &self.waiting[index], &[]) {
                    passed.push(slot);
                    continue;
                }
                break;
            }
            // It fits, so it holds up those behind it ([`Budget::holds_up`]) while one passed keeps it out.
            if self.kept_out_by_passed(now, size, &passed).is_some() {
                break;
            }
            let Some(waiter) = self.waiting.remove(index) else {
                break;
            };
            self.started(&waiter.turn);
            started.push(self.insert(
                slot,
                size,
                cpus,
                None,
                self.assigned_origin(now),
                Some(now.elapsed),
            ));
        }
        Observed {
            level: self.level(now),
            slept,
            expired,
            evict,
            started,
        }
    }

    /// Reserves a slot of `size` if it fits now. The reservation counts in full at once and is given back after
    /// [`Settings::reservation_ttl`] unless [`Budget::confirm`] comes first.
    pub fn claim(&mut self, now: Now, size: Size) -> Result<Grant, Refusal> {
        self.claim_in_turn(now, size, &Turn::default())
    }

    /// [`Budget::claim`] for a job whose kind is known: [`Budget::claim_first`] for one put first ([`Turn::first`]),
    /// and a macOS machine ([`Turn::macos`]) with the macOS vCPUs.
    pub fn claim_in_turn(&mut self, now: Now, size: Size, turn: &Turn) -> Result<Grant, Refusal> {
        self.fits_in_turn(now, size, turn)?;
        Ok(self.reserved(now, size, self.settings.vcpus_as(size, turn.macos)))
    }

    /// Takes a job that GitHub assigned without asking: a poll with spare capacity can get one while the Mac is
    /// closed. The job is never dropped. It starts now if the Mac can carry it, else it waits and
    /// [`Budget::observe`] starts it ([`Observed::started`]); nothing runs out in either case.
    ///
    /// The job is already this Mac's, so it is treated like one that was running when the person came back: the
    /// person being there does not keep it waiting (it runs at low priority, [`Status::person_there`]), and it
    /// counts against the cap and the CPUs the Mac has while its person is away. Its grant and [`Status::slots`]
    /// say so ([`Origin::AssignedInUse`]). Everything that protects the Mac
    /// still holds for it: the floor in force (the higher one while the person is there), pressure, swapping, the
    /// calm time, heat, battery, disk, a missing reading, and every hold. Those it waits for.
    ///
    /// Jobs that wait start in the order of [`Budget::line`], and while one waits no other slot is granted
    /// ([`Refusal::AssignedFirst`], and [`Budget::free`] is zero, so the Runner offers GitHub nothing), but one of
    /// the size room is made for ([`Budget::make_room`]), which goes before the jobs of other sizes. One the host
    /// itself keeps out, which would not fit even with none of ours running ([`Budget::holds_up`]), keeps its place
    /// and holds nobody up, nor does one that waited [`Settings::hold_wait`]. On a host that overcommits its CPUs,
    /// neither does one that lacks only CPUs, but for a job that would take the memory it needs.
    pub fn assign(&mut self, now: Now, size: Size) -> Assigned {
        self.assign_in_turn(now, size, Turn::default())
    }

    /// [`Budget::assign`] for a job whose kind and repository are known: they decide its place in line.
    pub fn assign_in_turn(&mut self, now: Now, size: Size, turn: Turn) -> Assigned {
        if let Err(never) = self.settings.can_run(size) {
            return Assigned::Never(never);
        }
        let slot = self.next_id();
        let in_turn = if turn.first {
            self.first_in_turn(now, size)
        } else {
            self.in_turn(now, size)
        };
        let fits = in_turn.and_then(|()| self.waiter_fits(now, size, &turn));
        match fits {
            Ok(()) => {
                self.started(&turn);
                let cpus = self.settings.vcpus_as(size, turn.macos);
                Assigned::Start(self.insert(
                    slot,
                    size,
                    cpus,
                    None,
                    self.assigned_origin(now),
                    Some(now.elapsed),
                ))
            }
            Err(why) => {
                // A job that comes later has waited no longer, whatever a clock that went back says: the line stays
                // in the order the jobs came, and none reaches the defer limit before one that came earlier.
                let since = self
                    .waiting
                    .back()
                    .map_or(now.elapsed, |last| last.since.max(now.elapsed));
                self.waiting.push_back(Waiter {
                    slot,
                    size,
                    turn,
                    since,
                });
                Assigned::Waits { slot, why }
            }
        }
    }

    /// The jobs that wait, in the order they start: first those put first ([`Turn::first`]), oldest first; then the
    /// deploys ([`Size::is_deploy`]), then the merge jobs ([`Size::is_merge`]), each among themselves in the order below;
    /// then those of the size room is made for
    /// ([`Budget::make_room`]); then those that waited [`DEFER_LIMIT`] or longer, oldest first; then the urgent ones
    /// ([`Turn::urgent`]); then the rest. Within the urgent ones and within the rest, the repository that started a
    /// job least recently goes first, then the job that came first. A job the settings have since ruled out is not
    /// in it: it holds nobody up.
    ///
    /// No job waits for ever while room is made for no size and no job put first, deploy or merge job keeps coming: each one that waits
    /// reaches the group of the overdue after [`DEFER_LIMIT`], and nothing that comes later goes before it then but a
    /// job put first, a deploy or a merge job, unless the host itself keeps it
    /// out ([`Budget::holds_up`]): then those behind start while it keeps its place, and it holds them up again
    /// once only our jobs are in its way. Room is made for as long as the caller says.
    pub fn line(&self, now: Now) -> Vec<SlotId> {
        let mut last = self.started_last.clone();
        let mut starts = self.starts;
        let mut left: Vec<usize> = (0..self.waiting.len())
            .filter(|&index| self.settings.can_run(self.waiting[index].size).is_ok())
            .collect();
        let mut order = Vec::with_capacity(left.len());
        while let Some(pick) = left
            .iter()
            .enumerate()
            .min_by_key(|&(_, &index)| {
                let waiter = &self.waiting[index];
                let overdue = now.elapsed.since(waiter.since) >= DEFER_LIMIT;
                let made = self.making_room == Some(waiter.size);
                let repo = Some(last.get(&waiter.turn.repo).copied());
                // The usual order, the deploys' and the merge jobs' among themselves too.
                let (within, repo) = match (overdue, waiter.turn.urgent) {
                    (true, _) => (1, None),
                    (false, true) => (2, repo),
                    (false, false) => (3, repo),
                };
                match (waiter.turn.first, waiter.size.kind()) {
                    (true, _) => (0, 0, None, index),
                    (false, Kind::Deploy) => (1, within, repo, index),
                    (false, Kind::Merge) => (2, within, repo, index),
                    (false, Kind::Ordinary) if made => (3, 0, None, index),
                    (false, Kind::Ordinary) => (3, within, repo, index),
                }
            })
            .map(|(at, _)| at)
        {
            let waiter = &self.waiting[left.remove(pick)];
            starts += 1;
            last.insert(waiter.turn.repo.clone(), starts);
            order.push(waiter.slot);
        }
        order
    }

    /// Gives a job that waits another turn: what it stands for changed while it waited. It keeps the time it began
    /// to wait. An error means it does not wait.
    pub fn set_turn(&mut self, slot: SlotId, turn: Turn) -> Result<(), UnknownSlot> {
        let waiter = self
            .waiting
            .iter_mut()
            .find(|waiter| waiter.slot == slot)
            .ok_or(UnknownSlot(slot))?;
        waiter.turn = turn;
        Ok(())
    }

    /// Forgets an assigned job that still waits: GitHub took it back or it was cancelled. It held nothing. An
    /// error means it does not wait: it started (then [`Budget::release`] is the call), or it was never there.
    pub fn withdraw(&mut self, slot: SlotId) -> Result<Size, UnknownSlot> {
        let index = self.waiting.iter().position(|waiter| waiter.slot == slot);
        let waiter = index
            .and_then(|index| self.waiting.remove(index))
            .ok_or(UnknownSlot(slot))?;
        Ok(waiter.size)
    }

    /// How many assigned jobs wait for room.
    pub fn waiting(&self) -> usize {
        self.waiting.len()
    }

    /// Whether a slot of `size` would be granted now, without reserving it. The answer may be out of date by the
    /// time it is read: only [`Budget::claim`] decides.
    pub fn fits(&self, now: Now, size: Size) -> Result<(), Refusal> {
        self.fits_in_turn(now, size, &Turn::default())
    }

    /// Whether [`Budget::claim_in_turn`] would grant a slot of `size` for a job of this turn now: as
    /// [`Budget::fits_first`] for one put first, and with the macOS vCPUs for a macOS machine.
    pub fn fits_in_turn(&self, now: Now, size: Size, turn: &Turn) -> Result<(), Refusal> {
        let cpus = self.settings.vcpus_as(size, turn.macos);
        let reading = self.takes_jobs(now)?;
        let limits = profile_for(&self.settings, Some(reading));
        if turn.first {
            self.first_in_turn(now, size)?;
            self.admits_first(reading, limits, size, cpus)
        } else {
            self.in_turn(now, size)?;
            self.admits(reading, limits, size, cpus)
        }
    }

    /// Whether one more slot of `size` for a job of this turn fits now with a slot of each of `offered` counted as
    /// held, as [`Budget::free_beside`] counts them.
    pub fn fits_beside(&self, now: Now, offered: &[Size], size: Size, turn: &Turn) -> bool {
        let Ok(reading) = self.takes_jobs(now) else {
            return false;
        };
        let beside: Vec<Size> = offered.iter().copied().chain([size]).collect();
        if self.in_turn_beside(now, size, &beside).is_err() {
            return false;
        }
        let mut charges = self.charges();
        charges.extend(offered.iter().map(|&size| self.settings.unstarted(size)));
        let cpus = self.settings.vcpus_as(size, turn.macos);
        let limits = profile_for(&self.settings, Some(reading));
        admit_kept(
            &self.settings,
            limits,
            reading.available_bytes,
            &charges,
            &self.kept(size, offered),
            size,
            cpus,
            self.cpu_room(limits, reading, offered, size, turn.first),
        )
        .is_ok()
    }

    /// [`Budget::claim`] for a job put first ([`Turn::first`]): it goes before the assigned jobs that wait, but
    /// those put first, and past room made for another size, and it may take one machine of its size beyond the
    /// owner's counts ([`Budget::fits_first`]).
    pub fn claim_first(&mut self, now: Now, size: Size) -> Result<Grant, Refusal> {
        let first = Turn {
            first: true,
            ..Turn::default()
        };
        self.claim_in_turn(now, size, &first)
    }

    /// A slot of `size` with `cpus` vCPUs reserved now, which runs out after [`Settings::reservation_ttl`] unless
    /// confirmed.
    fn reserved(&mut self, now: Now, size: Size, cpus: u32) -> Grant {
        let expires = now.elapsed.plus(self.settings.reservation_ttl);
        let slot = self.next_id();
        self.insert(
            slot,
            size,
            cpus,
            Some(expires),
            Origin::Claimed,
            Some(now.elapsed),
        )
    }

    /// Whether [`Budget::claim_first`] would grant a slot of `size` now. The cap, the CPUs, CI's memory and the most
    /// machines each count one machine of `size` more than the settings say, so a job put first never waits for a
    /// slot behind the others; the memory the Mac keeps for itself (the floor), its health, the holds and the person
    /// being there count as for any claim. Nothing that runs is stopped for it.
    pub fn fits_first(&self, now: Now, size: Size) -> Result<(), Refusal> {
        let first = Turn {
            first: true,
            ..Turn::default()
        };
        self.fits_in_turn(now, size, &first)
    }

    /// The job for a reserved slot arrived: the reservation no longer runs out. Confirming twice is fine (GitHub
    /// may say so twice). An error means the reservation ran out first: nothing is held, so claim again or let
    /// the job go.
    pub fn confirm(&mut self, slot: SlotId) -> Result<(), UnknownSlot> {
        let held = self.slots.get_mut(&slot).ok_or(UnknownSlot(slot))?;
        held.expires = None;
        Ok(())
    }

    /// [`Budget::confirm`] for a job whose repository is known: its start counts for the repository's turn
    /// ([`Budget::line`]) as one through [`Budget::assign_in_turn`] does.
    pub fn confirm_in_turn(&mut self, slot: SlotId, turn: &Turn) -> Result<(), UnknownSlot> {
        self.confirm(slot)?;
        self.started(turn);
        Ok(())
    }

    /// Counts a VM that was found running after a restart. It was admitted before, so nothing is checked: the
    /// memory is taken whether the budget likes it or not. Adopt the oldest VM first, since the newest slot is
    /// the first to be stopped when memory runs short.
    pub fn adopt(&mut self, size: Size) -> Grant {
        self.adopt_in_turn(size, &Turn::default())
    }

    /// [`Budget::adopt`] for a VM whose kind is known: a macOS machine ([`Turn::macos`]) counts with the macOS vCPUs.
    pub fn adopt_in_turn(&mut self, size: Size, turn: &Turn) -> Grant {
        let cpus = self.settings.vcpus_as(size, turn.macos);
        self.adopt_booked(size, cpus)
    }

    /// [`Budget::adopt`] for a VM that was started with `cpus` vCPUs: it counts with those, whatever its size's vCPUs
    /// are now.
    pub fn adopt_booked(&mut self, size: Size, cpus: u32) -> Grant {
        let slot = self.next_id();
        self.insert(slot, size, cpus, None, Origin::Adopted, None)
    }

    /// Records what a slot's VM uses, measured no later than `now`. What the VM has taken from the host stops
    /// counting as still to come with the first reading of the Mac taken at `now` or later: the reading in hand
    /// may be older than the measurement and still show that memory as available, and taking it off twice would
    /// promise memory the Mac no longer has. A VM that holds less than before counts with less at once.
    pub fn usage(&mut self, now: Now, slot: SlotId, usage: Usage) -> Result<(), UnknownSlot> {
        let held = self.slots.get_mut(&slot).ok_or(UnknownSlot(slot))?;
        held.usage = Some((now.elapsed, usage));
        held.settled_bytes = held.settled_bytes.min(usage.resident_bytes);
        Ok(())
    }

    /// Records how long a slot's machine's vCPUs waited for the host's CPUs over the 10 s before `at`, when it was
    /// read on the host ([`Now::elapsed`]'s clock): `share` in hundredths of a percent, cut to 100%. The same reading
    /// told again, one older than the newest, and one read in the machine's first [`CPU_WAIT_SETTLE`] (its boot's
    /// stall, which the kernel's 10 s average still carries) change nothing; the slot keeps its
    /// [`CPU_WAIT_READINGS`] newest.
    pub fn cpu_wait(&mut self, slot: SlotId, at: Millis, share: u32) -> Result<(), UnknownSlot> {
        let held = self.slots.get_mut(&slot).ok_or(UnknownSlot(slot))?;
        let booting = held.began.is_some_and(|began| at.since(began) < CPU_WAIT_SETTLE);
        if booting || held.waits[0].is_some_and(|(newest, _)| at <= newest) {
            return Ok(());
        }
        held.waits.rotate_right(1);
        held.waits[0] = Some((at, share.min(10_000)));
        Ok(())
    }

    /// How long the running machines' vCPUs waited for the host's CPUs as of `at`, in hundredths of a percent: what
    /// [`Settings::overcommit_wait_percent`] is held against. Each machine counts with the mean of its readings of
    /// the last [`CPU_WAIT_FRESH`], if it has two, and the machines with their vCPUs. A machine granted less than
    /// [`CPU_WINDOW`] before is left out, as the busy share leaves it out and counts it as half a busy core a vCPU.
    /// `None`, which stops nothing, when no machine says, or when those that say have fewer than half the vCPUs of
    /// the machines past that age: a reading that is missing or old is no word, never a wait of nothing and never a
    /// stop.
    pub fn host_cpu_wait(&self, at: Millis) -> Option<u32> {
        let mut running = 0u64;
        let mut said = 0u64;
        let mut weighed = 0u64;
        for slot in self.slots.values().filter(|slot| slot.expires.is_none()) {
            if slot.began.is_some_and(|began| at.since(began) < CPU_WINDOW) {
                continue;
            }
            let cpus = u64::from(slot.cpus);
            running += cpus;
            let (count, sum) = slot
                .waits
                .iter()
                .flatten()
                .filter(|(when, _)| at.since(*when) <= CPU_WAIT_FRESH)
                .fold((0u64, 0u64), |(count, sum), (_, share)| {
                    (count + 1, sum + u64::from(*share))
                });
            if count >= 2 {
                said += cpus;
                weighed += sum * cpus / count;
            }
        }
        if said == 0 || said * 2 < running {
            return None;
        }
        u32::try_from(weighed / said).ok()
    }

    /// Whether the disk keeps `bytes` free above the hold ([`Settings::disk_hold_bytes`]) on the newest reading,
    /// with what the system frees as soon as it is needed, and is not under the stop
    /// ([`Settings::disk_evict_bytes`]): room for a job whose disk may grow by that much.
    pub fn disk_room(&self, now: Now, bytes: u64) -> Result<(), Refusal> {
        let reading = self.watch.fresh(&self.settings, now).ok_or(Refusal::Blind)?;
        if disk_low(&self.settings, reading, bytes) {
            return Err(Refusal::Trouble(Trouble::DiskLow));
        }
        Ok(())
    }

    /// What a slot's job last said its disk holds ([`Usage::scratch_bytes`]); `None` before it said.
    pub fn scratch_bytes(&self, slot: SlotId) -> Option<u64> {
        let (_, usage) = self.slots.get(&slot)?.usage?;
        Some(usage.scratch_bytes)
    }

    /// What a slot's VM is counted with on the host: the most of the Mac's memory it can take.
    pub fn host_bytes(&self, slot: SlotId) -> Result<u64, UnknownSlot> {
        self.slots
            .get(&slot)
            .map(|held| held.host_bytes)
            .ok_or(UnknownSlot(slot))
    }

    /// Gives a slot's memory and CPUs back. Call it when the VM's process is gone, or when no VM was started. A
    /// second release of the same slot is an error and changes nothing.
    pub fn release(&mut self, slot: SlotId) -> Result<Released, UnknownSlot> {
        let freed = self.slots.remove(&slot).ok_or(UnknownSlot(slot))?;
        Ok(Released {
            size: freed.size,
            vm_bytes: freed.size.vm_bytes(),
            cpus: freed.cpus,
        })
    }

    /// The sizes of all VMs and reservations together.
    pub fn committed_bytes(&self) -> u64 {
        self.slots
            .values()
            .fold(0, |sum, slot| sum.saturating_add(slot.size.vm_bytes()))
    }

    /// The vCPUs of all VMs and reservations together.
    pub fn cpus_committed(&self) -> u32 {
        self.slots
            .values()
            .fold(0, |sum, slot| sum.saturating_add(slot.cpus))
    }

    /// How many slots the budget counts, reservations included.
    pub fn slots(&self) -> usize {
        self.slots.len()
    }

    /// The level now.
    pub fn level(&self, now: Now) -> Level {
        if self.emergency(now).is_some() {
            return Level::Evict;
        }
        self.closed_by(now).map_or(Level::Open, |refusal| refusal.level())
    }

    /// How many more slots of each size would fit now, each size counted alone. This is what the Runner tells
    /// GitHub it has; a slot still needs [`Budget::claim`].
    pub fn free(&self, now: Now) -> Free {
        self.free_beside(now, &[])
    }

    /// [`Budget::free`] with a slot of each of `offered` counted as held: the room the Runner has offered GitHub
    /// for jobs not assigned yet, which another offer must not offer again.
    pub fn free_beside(&self, now: Now, offered: &[Size]) -> Free {
        Free(Size::ALL.map(|size| self.free_beside_of(now, offered, size)))
    }

    /// How many more slots of `size`, a machine size or a twin of one, would fit now: [`Budget::free`] of one size.
    pub fn free_of(&self, now: Now, size: Size) -> u32 {
        self.free_beside_of(now, &[], size)
    }

    /// [`Budget::free_beside`] of one size.
    fn free_beside_of(&self, now: Now, offered: &[Size], size: Size) -> u32 {
        let Ok(reading) = self.takes_jobs(now) else {
            return 0;
        };
        let limits = profile_for(&self.settings, Some(reading));
        let unstarted = |size: Size| self.settings.unstarted(size);
        if self.made_for(size).is_err() {
            return 0;
        }
        let mut charges = self.charges();
        charges.extend(offered.iter().copied().map(unstarted));
        let mut room = self.cpu_room(limits, reading, offered, size, false);
        let one_more = unstarted(size);
        let mut using = offered.to_vec();
        // Each slot counted leaves a job that waits for CPUs alone its memory, beside those offered before.
        let mut beside = using.clone();
        beside.push(size);
        let mut more = 0;
        // The cap is at most the Mac's memory, so this ends; the bound is for a setting that slipped through.
        while more < 1024
            && self.in_turn_beside(now, size, &beside).is_ok()
            && admit_kept(
                &self.settings,
                limits,
                reading.available_bytes,
                &charges,
                &self.kept(size, &using),
                size,
                self.settings.vcpus_of(size),
                room,
            )
            .is_ok()
        {
            charges.push(one_more);
            using.push(size);
            beside.push(size);
            room.unshown = room.unshown.saturating_add(one_more.cpus);
            more += 1;
        }
        more
    }

    /// Everything the tray, the console and `status` show.
    pub fn status(&self, now: Now) -> Status {
        let reading = self.watch.fresh(&self.settings, now).copied();
        let cpu_wait = self.cpu_wait_of(reading.as_ref());
        Status {
            level: self.level(now),
            closed_by: self.closed_by(now),
            limits: *profile_for(&self.settings, reading.as_ref()),
            committed_bytes: self.committed_bytes(),
            resident_bytes: self.slots.values().fold(0, |sum, slot| {
                sum.saturating_add(slot.usage.map_or(0, |(_, usage)| usage.resident_bytes))
            }),
            cpus_committed: self.cpus_committed(),
            person_there: person_there(&self.settings, reading.as_ref()),
            slots: self
                .slots
                .iter()
                .map(|(id, slot)| Held {
                    slot: *id,
                    size: slot.size,
                    origin: slot.origin,
                })
                .collect(),
            waiting: self.waiting_now(now),
            cpu_wait,
            // With no figure the band stops nothing, even before the next look clears it.
            cpu_wait_limit_percent: if cpu_wait.is_some() {
                self.wait_limit()
            } else {
                self.settings.overcommit_wait_percent
            },
            reading,
            free: self.free(now),
            free_deploys: Size::DEPLOY.map(|size| self.free_of(now, size)),
            free_merges: Size::MERGE.map(|size| self.free_of(now, size)),
            kept: self.kept_status(),
        }
    }

    /// The machines kept for deploys, with how many no deploy job books now.
    fn kept_status(&self) -> Vec<Kept> {
        let left = self.settings.kept_left(self.slots.values().map(|slot| slot.size));
        Size::DEPLOY
            .into_iter()
            .zip(self.settings.deploy_reserve)
            .filter(|(_, count)| *count > 0)
            .map(|(size, count)| Kept {
                size,
                count,
                free: left.iter().filter(|kept| **kept == size).count() as u32,
            })
            .collect()
    }

    /// What of the machines kept for deploys stands in the way of one more machine of `size` beside the slots and
    /// `offered`, as admission counts it ([`Settings::kept_room`]).
    fn kept(&self, size: Size, offered: &[Size]) -> KeptRoom {
        if self.settings.kept_machines() == 0 {
            return KeptRoom::default();
        }
        let booked = self.slots.values().map(|slot| slot.size);
        self.settings
            .kept_room(size, booked.chain(offered.iter().copied()))
    }

    /// Why the Mac takes no job of any size now: it does not take jobs, or jobs in line go first.
    fn closed_by(&self, now: Now) -> Option<Refusal> {
        self.takes_jobs(now)
            .err()
            .or_else(|| self.assigned_first(now, None, &[]))
    }

    /// [`Budget::health`], and a person at a Mac that takes no new job while they are.
    fn takes_jobs(&self, now: Now) -> Result<&HostReading, Refusal> {
        let reading = self.health(now)?;
        if person_there(&self.settings, Some(reading)) && self.settings.in_use.cap_bytes == 0 {
            return Err(Refusal::PersonThere);
        }
        Ok(reading)
    }

    /// What protects the Mac whoever asks: no hold, a reading to act on, nothing wrong, and not for the calm time.
    fn health(&self, now: Now) -> Result<&HostReading, Refusal> {
        if let Some(hold) = self.holds.first() {
            return Err(Refusal::Held(*hold));
        }
        let Some(reading) = self.watch.fresh(&self.settings, now) else {
            return Err(Refusal::Blind);
        };
        if let Some(trouble) = self.watch.troubles().next() {
            return Err(Refusal::Trouble(trouble));
        }
        match self.watch.calm_left(&self.settings) {
            Some(Millis::ZERO) => {}
            Some(left) => return Err(Refusal::Calming { left }),
            None => return Err(Refusal::Blind),
        }
        Ok(reading)
    }

    /// Whether an assigned job of `size` may start now: the Mac's health, the widest cap and CPUs it has, and the
    /// floor in force.
    fn assigned_fits(&self, now: Now, size: Size, cpus: u32) -> Result<(), Refusal> {
        let reading = self.health(now)?;
        self.made_for(size)?;
        self.admits(reading, &self.assigned_limits(reading), size, cpus)
    }

    /// Whether a job of this turn may start now: an assigned one as [`Budget::assigned_fits`] says, one that may be
    /// turned away ([`Turn::refusable`]) as a claim would be, under the limits in force.
    fn waiter_fits(&self, now: Now, size: Size, turn: &Turn) -> Result<(), Refusal> {
        let cpus = self.settings.vcpus_as(size, turn.macos);
        if turn.first {
            // Room made for another size holds back none put first: it is short and goes first.
            let reading = self.health(now)?;
            return self.admits_first(reading, &self.assigned_limits(reading), size, cpus);
        }
        if !turn.refusable {
            return self.assigned_fits(now, size, cpus);
        }
        let reading = self.takes_jobs(now)?;
        self.made_for(size)?;
        self.admits(reading, profile_for(&self.settings, Some(reading)), size, cpus)
    }

    /// The arithmetic for one more slot of `size` with `cpus` vCPUs under `limits`, on what `reading` shows.
    fn admits(&self, reading: &HostReading, limits: &Profile, size: Size, cpus: u32) -> Result<(), Refusal> {
        admit_kept(
            &self.settings,
            limits,
            reading.available_bytes,
            &self.charges(),
            &self.kept(size, &[]),
            size,
            cpus,
            self.cpu_room(limits, reading, &[], size, false),
        )
    }

    /// [`Budget::admits`] with one machine of `size` more allowed than the counts say: the cap, the CPUs, CI's memory
    /// and the most machines. The floor and the memory the Mac has are not raised.
    fn admits_first(
        &self,
        reading: &HostReading,
        limits: &Profile,
        size: Size,
        cpus: u32,
    ) -> Result<(), Refusal> {
        let room = self.cpu_room(limits, reading, &[], size, true).raised(cpus);
        let (settings, limits) = self.raised(limits, size);
        admit_kept(
            &settings,
            &limits,
            reading.available_bytes,
            &self.charges(),
            &self.kept(size, &[]),
            size,
            cpus,
            room,
        )
    }

    /// The settings and limits with room for one machine of `size` more; its CPUs are [`CpuRoom::raised`].
    fn raised(&self, limits: &Profile, size: Size) -> (Settings, Profile) {
        let mut settings = self.settings.clone();
        settings.max_machines = settings.max_machines.map(|cap| cap.saturating_add(1));
        settings.ci_bytes = settings
            .ci_bytes
            .map(|bytes| bytes.saturating_add(self.settings.host_bytes(size)));
        let limits = Profile {
            cap_bytes: limits.cap_bytes.saturating_add(size.vm_bytes()),
            ..*limits
        };
        (settings, limits)
    }

    /// The limits an assigned job starts under: the widest cap and CPUs the Mac has, and the floor in force.
    fn assigned_limits(&self, reading: &HostReading) -> Profile {
        Profile {
            floor_bytes: profile_for(&self.settings, Some(reading)).floor_bytes,
            ..self.settings.away
        }
    }

    /// Whether a job put first ([`Turn::first`]) may go before what waits: only the jobs put first that wait and hold
    /// up those behind them go before it.
    fn first_in_turn(&self, now: Now, size: Size) -> Result<(), Refusal> {
        self.held_up_by(now, &[size], |waiter| waiter.turn.first)
            .map_or(Ok(()), Err)
    }

    /// Whether a slot of `size` may go before what waits: room made for another size is why it may not, more than
    /// the jobs in line, since none of them gets a slot either.
    fn in_turn(&self, now: Now, size: Size) -> Result<(), Refusal> {
        self.in_turn_beside(now, size, &[size])
    }

    /// [`Budget::in_turn`] with a slot of each of `beside` about to start, the slot of `size` among them: none may
    /// take the memory a job that waits for CPUs alone needs ([`Budget::holds_up`]).
    fn in_turn_beside(&self, now: Now, size: Size, beside: &[Size]) -> Result<(), Refusal> {
        if size.goes_ahead() {
            // Only the jobs put first and the deploys that wait go before a deploy, and before a merge job those and the
            // merge jobs that wait. A job behind that waits for CPUs alone keeps none of its memory from it: once the
            // CPUs come, the one ahead in line would start first and take that memory anyway, so holding it back gains
            // that job nothing.
            return self
                .held_up_by(now, beside, |waiter| {
                    waiter.turn.first || waiter.size.kind() >= size.kind()
                })
                .map_or(Ok(()), Err);
        }
        self.made_for(size)?;
        self.assigned_first(now, Some(size), beside).map_or(Ok(()), Err)
    }

    /// Whether one of the waiting jobs `passed`, which the host keeps out for now, keeps out a slot of `size` that would
    /// take the memory it needs ([`Budget::holds_up`]): what [`Budget::observe`] and the status both ask.
    fn kept_out_by_passed(&self, now: Now, size: Size, passed: &[SlotId]) -> Option<Refusal> {
        if passed.is_empty() {
            return None;
        }
        self.held_up_by(now, &[size], |waiter| passed.contains(&waiter.slot))
    }

    /// Whether a slot of `size` may be granted while room is made ([`Budget::make_room`]).
    fn made_for(&self, size: Size) -> Result<(), Refusal> {
        match self.making_room {
            // Room made for another size holds back no deploy and no merge job: they go before it.
            Some(made) if made != size && !size.goes_ahead() => Err(Refusal::MakingRoom { size: made }),
            _ => Ok(()),
        }
    }

    /// What whoever comes after the waiting jobs is told: how many of them go first, before a slot of `size`, or
    /// of any size. A job the settings have since made impossible goes before nobody, so it does not count; nor
    /// does one of another size when room is made for `size` ([`Budget::make_room`]): that size is first in line, but
    /// for the merge jobs. Nor does one that the host itself keeps out ([`Budget::holds_up`]).
    fn assigned_first(&self, now: Now, size: Option<Size>, beside: &[Size]) -> Option<Refusal> {
        let made = size.filter(|&size| self.making_room == Some(size));
        self.held_up_by(now, beside, |waiter| {
            made.is_none_or(|made| waiter.size == made || waiter.size.is_merge())
        })
    }

    /// How many of the waiting jobs that `counts` takes go first, before the slots of `beside` (none: any slot):
    /// those the settings still run and that hold up those behind them ([`Budget::holds_up`]).
    fn held_up_by(&self, now: Now, beside: &[Size], counts: impl Fn(&Waiter) -> bool) -> Option<Refusal> {
        let waiting = self
            .waiting
            .iter()
            .filter(|waiter| counts(waiter))
            .filter(|waiter| self.settings.can_run(waiter.size).is_ok())
            .filter(|waiter| self.holds_up(now, waiter, beside))
            .count();
        (waiting > 0).then_some(Refusal::AssignedFirst { waiting })
    }

    /// Whether a waiting job holds up those behind it: whether waiting can get it room. It can when it fits now,
    /// when the Mac is closed for every job alike, and when the jobs of ours that run are what keeps it out, since
    /// they end. When it would not fit even with none of ours running, the memory, cap or CPUs it lacks are the
    /// host's, held by its person's apps or its settings: no job of ours ends to give them, and holding the others
    /// back would leave the host idle for as long as that lasts (a Mac host, five hours on 2026-11-21). It
    /// keeps its place and starts as soon as it fits; once the host gives back enough that only our jobs are in
    /// its way, it holds everyone up again until they end.
    ///
    /// A job that does not fit now holds up nobody once it waited [`Settings::hold_wait`], on any host, but a deploy or
    /// a merge job ([`Size::goes_ahead`]) on every host, and one put first ([`Turn::first`]) on a host that does not
    /// overcommit its CPUs: it holds it until it fits. Nor, those too, on a host that overcommits its CPUs
    /// ([`Settings::overcommits`]), while all it lacks is CPUs, however long it waited: the memory it needs is there
    /// now, and the cores it waits for come and go with what the jobs do, not with ours ending. Slots of `beside` that
    /// would take the memory it needs do not go before it, for the hold and at least [`HOLD_WAIT`]: it would then lack
    /// memory, which our jobs hold, and a deploy then holds the host until it fits. Either way it keeps its place, goes
    /// first whenever it is tried, and holds everyone up again the moment it fits, until it starts.
    fn holds_up(&self, now: Now, waiter: &Waiter, beside: &[Size]) -> bool {
        let Ok(reading) = self.health(now) else {
            return true;
        };
        let limits = if waiter.turn.refusable {
            *profile_for(&self.settings, Some(reading))
        } else {
            self.assigned_limits(reading)
        };
        if let Err(why) = self.waiter_fits(now, waiter.size, &waiter.turn) {
            let waited = now.elapsed.since(waiter.since);
            if self.settings.overcommits() && self.lacks_only_cpus(reading, &limits, waiter, why, &[]) {
                // It keeps the memory it needs from the slots of `beside` that would take it for the hold, and for
                // `HOLD_WAIT` however short the hold: a place whose job GitHub took back keeps none for long.
                if beside.is_empty()
                    || waited >= self.settings.hold_wait.max(HOLD_WAIT)
                    || self.lacks_only_cpus(reading, &limits, waiter, why, beside)
                {
                    return false;
                }
            } else if waited >= self.settings.hold_wait
                && !(waiter.size.goes_ahead() || (waiter.turn.first && !self.settings.overcommits()))
            {
                return false;
            }
        }
        // What our machines hold of the host's memory comes back when they end. One nobody measured yet counts with
        // all it may hold: it may already hold it (one adopted after a restart, one that just started), and
        // counting it as nothing would take the room its end gives back for the host's and let others in first.
        let ours = self.slots.values().fold(0u64, |sum, slot| {
            sum.saturating_add(slot.held_bytes().max(slot.charge().resident_bytes))
        });
        // The machines kept for deploys stay kept when ours end: one that fits only without them waits for nothing.
        let kept = self.settings.kept_room(waiter.size, []);
        admit_kept(
            &self.settings,
            &limits,
            reading.available_bytes.saturating_add(ours),
            &[],
            &kept,
            waiter.size,
            self.settings.vcpus_as(waiter.size, waiter.turn.macos),
            // Alone, it never goes past the CPUs, so how busy they are does not matter.
            CpuRoom::of(&self.settings, &limits, reading.cpu_busy_percent, 0, None),
        )
        .is_ok()
    }

    /// Whether a waiting job kept out for `why` lacks CPUs alone: the memory, the cap and the machines it needs are
    /// there now, beside every machine of ours and one more of each of `beside`, and only the vCPUs or the busy cores
    /// say no.
    fn lacks_only_cpus(
        &self,
        reading: &HostReading,
        limits: &Profile,
        waiter: &Waiter,
        why: Refusal,
        beside: &[Size],
    ) -> bool {
        // Kept for deploys may be the kept machines' vCPUs alone: the memory below says which.
        if !(why.lacks_cpus() || matches!(why, Refusal::KeptForDeploys { .. })) {
            return false;
        }
        let any_cpus = CpuRoom {
            cpus: u32::MAX,
            booked: u32::MAX,
            busy_percent: None,
            unshown: 0,
            wait: None,
            wait_limit_percent: 100,
        };
        // One put first is fitted with one machine more than the counts allow ([`Budget::admits_first`]): so here.
        let (settings, limits) = if waiter.turn.first {
            self.raised(limits, waiter.size)
        } else {
            (self.settings.clone(), *limits)
        };
        let mut charges = self.charges();
        charges.extend(beside.iter().map(|&size| self.settings.unstarted(size)));
        // The slots of `beside` book the machines kept for deploys before they take its memory.
        admit_kept(
            &settings,
            &limits,
            reading.available_bytes,
            &charges,
            &self.kept(waiter.size, beside),
            waiter.size,
            self.settings.vcpus_as(waiter.size, waiter.turn.macos),
            any_cpus,
        )
        .is_ok()
    }

    /// A repository started an assigned job: its other jobs go after those of repositories that did not since.
    fn started(&mut self, turn: &Turn) {
        self.starts += 1;
        self.started_last.insert(turn.repo.clone(), self.starts);
    }

    /// The CPUs under `limits` on what `reading` shows, with a machine of each of `offered` about to start: the
    /// vCPUs of every slot granted less than [`CPU_WINDOW`] before the reading, and of the offered ones, are not in
    /// its busy share yet, so a burst of jobs on an idle host does not all go past the CPUs at once. The machines' wait
    /// for the CPUs counts only for a start [`judged_on_wait`] says it does: for others, the busy share alone bounds
    /// a start past the CPUs.
    fn cpu_room(
        &self,
        limits: &Profile,
        reading: &HostReading,
        offered: &[Size],
        size: Size,
        first: bool,
    ) -> CpuRoom {
        let unshown = self
            .slots
            .values()
            .filter(|slot| {
                slot.began
                    .is_some_and(|began| reading.at.elapsed.since(began) < CPU_WINDOW)
            })
            .map(|slot| slot.cpus)
            .chain(offered.iter().map(|&size| self.settings.vcpus_of(size)))
            .fold(0u32, u32::saturating_add);
        CpuRoom {
            wait_limit_percent: self.wait_limit(),
            ..CpuRoom::of(
                &self.settings,
                limits,
                reading.cpu_busy_percent,
                unshown,
                self.host_cpu_wait(reading.at.elapsed)
                    .filter(|_| judged_on_wait(size, first)),
            )
        }
    }

    /// The most the machines' wait may be, in percent, for a machine to start past the CPUs:
    /// [`Settings::overcommit_wait_percent`], or [`crate::CPU_WAIT_REOPEN`] under it while the wait closed the host.
    fn wait_limit(&self) -> u32 {
        if self.wait_closed {
            self.settings.overcommit_reopen_percent()
        } else {
            self.settings.overcommit_wait_percent
        }
    }

    /// The machines' wait as of `reading` on a host that overcommits ([`Budget::host_cpu_wait`]): `None` elsewhere,
    /// without a fresh reading, and while no machine says.
    fn cpu_wait_of(&self, reading: Option<&HostReading>) -> Option<u32> {
        reading
            .filter(|_| self.settings.overcommits())
            .and_then(|reading| self.host_cpu_wait(reading.at.elapsed))
    }

    /// Every slot as admission counts it.
    fn charges(&self) -> Vec<Charge> {
        self.slots.values().map(Slot::charge).collect()
    }

    /// Every waiting job with what keeps it waiting at `now`.
    fn waiting_now(&self, now: Now) -> Vec<Waiting> {
        let mut ahead = 0;
        // Those ahead that hold up only a job that would take the memory they need, as in `observe`.
        let mut passed = Vec::new();
        // A job the settings ruled out keeps its place; the others take theirs in the order they start.
        let mut line = self.line(now).into_iter();
        // A host closed for all alike holds nobody back: it is closed, for the reason each job in line says.
        let closed = self.health(now).err();
        self.waiting
            .iter()
            .map(|waiter| match self.settings.can_run(waiter.size) {
                Ok(()) => line
                    .next()
                    .and_then(|slot| self.waiting.iter().find(|w| w.slot == slot))
                    .unwrap_or(waiter),
                Err(_) => waiter,
            })
            .map(|waiter| {
                let Waiter { slot, size, turn, .. } = waiter;
                let (slot, size) = (*slot, *size);
                let ruled_out = self.settings.can_run(size).err();
                let why = match ruled_out.or(closed) {
                    Some(why) => Some(why),
                    // What keeps the first one out is what `observe` asks of it: a test run fits as a claim would.
                    None if ahead == 0 => self
                        .waiter_fits(now, size, turn)
                        .err()
                        .or_else(|| self.kept_out_by_passed(now, size, &passed)),
                    None => Some(Refusal::AssignedFirst { waiting: ahead }),
                };
                // One the host itself keeps out goes before nobody, as in `observe`.
                let holds = ruled_out.is_none() && self.holds_up(now, waiter, &[]);
                if holds {
                    ahead += 1;
                } else if ruled_out.is_none() && !turn.refusable {
                    passed.push(slot);
                }
                Waiting {
                    slot,
                    size,
                    why,
                    never: ruled_out.is_some(),
                    waited: now.elapsed.since(waiter.since),
                    holds: holds && closed.is_none(),
                    pool: turn.pool,
                }
            })
            .collect()
    }

    /// How an assigned job that starts at `now` is marked: with the person there or not.
    fn assigned_origin(&self, now: Now) -> Origin {
        if person_there(&self.settings, self.watch.fresh(&self.settings, now)) {
            Origin::AssignedInUse
        } else {
            Origin::Assigned
        }
    }

    fn next_id(&mut self) -> SlotId {
        let slot = SlotId(self.next_slot);
        self.next_slot += 1;
        slot
    }

    /// Why a job would have to stop now, if anything says so. Only a fresh reading can say so.
    fn emergency(&self, now: Now) -> Option<EvictionCause> {
        let reading = self.watch.fresh(&self.settings, now)?;
        if self.watch.memory_emergency(&self.settings, now) {
            Some(EvictionCause::Memory)
        } else if under_stop(&self.settings, reading) {
            Some(EvictionCause::Disk)
        } else {
            None
        }
    }

    fn pick_eviction(&mut self, now: Now) -> Option<Eviction> {
        let cause = self.emergency(now)?;
        if self
            .last_eviction
            .is_some_and(|at| now.elapsed.since(at) < self.settings.evict_every)
        {
            return None;
        }
        let running = self
            .slots
            .iter()
            .filter(|(_, slot)| slot.expires.is_none() && !slot.evicting);
        let slot = match cause {
            EvictionCause::Memory => {
                // Stopping a job frees nothing worth having while CI holds next to nothing: then the shortage is
                // someone else's, and the Runner never touches a host process.
                let held = self
                    .slots
                    .values()
                    .fold(0u64, |sum, slot| sum.saturating_add(slot.held_bytes()));
                if held < self.settings.evict_min_held_bytes {
                    return None;
                }
                running.max_by_key(|(_, slot)| slot.order).map(|(id, _)| *id)?
            }
            EvictionCause::Disk => running
                .map(|(id, slot)| (slot.usage.map_or(0, |(_, usage)| usage.scratch_bytes), *id))
                .filter(|(scratch, _)| *scratch > 0)
                .max()
                .map(|(_, id)| id)?,
        };
        self.slots.get_mut(&slot)?.evicting = true;
        self.last_eviction = Some(now.elapsed);
        Some(Eviction { slot, cause })
    }

    fn insert(
        &mut self,
        slot: SlotId,
        size: Size,
        cpus: u32,
        expires: Option<Millis>,
        origin: Origin,
        began: Option<Millis>,
    ) -> Grant {
        let host_bytes = self.settings.host_bytes(size);
        self.inserted += 1;
        self.slots.insert(
            slot,
            Slot {
                size,
                cpus,
                host_bytes,
                expires,
                origin,
                began,
                usage: None,
                waits: [None; CPU_WAIT_READINGS],
                settled_bytes: 0,
                evicting: false,
                order: self.inserted,
            },
        );
        Grant {
            slot,
            size,
            vm_bytes: size.vm_bytes(),
            job_limit_bytes: self.settings.job_limit_bytes(size),
            cpus,
            expires,
            origin,
        }
    }
}
