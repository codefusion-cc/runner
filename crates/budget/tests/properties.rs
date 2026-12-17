//! What must hold for every order of readings, claims, releases, failures, sleeps and clock jumps.
//!
//! The test keeps its own record of what happened (every reading with its time, every slot) and checks each
//! answer of the budget against the rules as the plan states them, not against how the budget keeps its state.

mod common;

use cf_budget::{
    Assigned, Budget, CPU_WAIT_FRESH, CPU_WAIT_REOPEN, CPU_WINDOW, Charge, EvictionCause, GIB, HOLD_WAIT,
    Hold, HostFacts, HostReading, Level, Limits, MIB, Millis, Mode, Now, Pressure, Profile, Refusal,
    Settings, Size, SlotId, Thermal, Turn, Usage, admit,
};
use common::*;
use proptest::prelude::*;

#[derive(Clone, Debug)]
enum Op {
    /// Time passes, then a reading is taken and handed over.
    Read {
        after_ms: u64,
        reading: Shape,
    },
    /// Time passes, then the reader fails.
    Fail {
        after_ms: u64,
    },
    /// Time passes and nobody reads.
    Idle {
        ms: u64,
    },
    /// The Mac sleeps: only the elapsed clock moves.
    Sleep {
        ms: u64,
    },
    /// A clock goes back (it cannot, and the budget must still not open on it).
    Back {
        ms: u64,
        both: bool,
    },
    Claim(Size),
    /// A job GitHub assigned; one put first ([`Turn::first`]) when the flag says so.
    Assign(Size, bool),
    Withdraw(usize),
    Confirm(usize),
    Release(usize),
    ReleaseGone(usize),
    Usage {
        slot: usize,
        resident_mib: u64,
        scratch_mib: u64,
    },
    Hold(bool),
}

/// What a reading shows, apart from its time.
#[derive(Clone, Debug)]
struct Shape {
    available_mib: u64,
    pressure: Pressure,
    swapped_out: u64,
    swap_grew_mib: u64,
    idle_min: u64,
    thermal: Thermal,
    on_battery: bool,
    disk_gib: u64,
    disk_reclaimable_gib: u64,
    late_ms: u64,
    /// How busy the host's cores were, in percent, if it says.
    busy: Option<u32>,
}

fn fine() -> Shape {
    Shape {
        available_mib: 16 * 1024,
        pressure: Pressure::Normal,
        swapped_out: 0,
        swap_grew_mib: 0,
        idle_min: 60,
        thermal: Thermal::Nominal,
        on_battery: false,
        disk_gib: 100,
        disk_reclaimable_gib: 0,
        late_ms: 0,
        busy: None,
    }
}

fn shape() -> impl Strategy<Value = Shape> {
    let pressure =
        prop_oneof![8 => Just(Pressure::Normal), 2 => Just(Pressure::Warning), 2 => Just(Pressure::Critical)];
    let thermal = prop_oneof![
        6 => Just(Thermal::Nominal),
        2 => Just(Thermal::Fair),
        1 => Just(Thermal::Serious),
        1 => Just(Thermal::Critical)
    ];
    let any = (
        prop_oneof![3 => Just(16 * 1024u64), 2 => 0..16 * 1024u64, 1 => 1024..5 * 1024u64],
        pressure,
        prop_oneof![6 => Just(0u64), 1 => 1..1000u64],
        prop_oneof![4 => Just(0u64), 1 => 0..400u64],
        prop_oneof![4 => Just(60u64), 1 => 0..20u64],
        thermal,
        prop::bool::weighted(0.1),
        prop_oneof![5 => Just(100u64), 1 => 0..30u64],
        prop_oneof![9 => Just(0u64), 1 => 0..8000u64],
        prop_oneof![4 => Just(0u64), 1 => 0..60u64],
    )
        .prop_map(
            |(
                available_mib,
                pressure,
                swapped_out,
                swap_grew_mib,
                idle_min,
                thermal,
                on_battery,
                disk_gib,
                late_ms,
                disk_reclaimable_gib,
            )| {
                Shape {
                    available_mib,
                    pressure,
                    swapped_out,
                    swap_grew_mib,
                    idle_min,
                    thermal,
                    on_battery,
                    disk_gib,
                    disk_reclaimable_gib,
                    late_ms,
                    busy: None,
                }
            },
        );
    // Mostly a Mac with nothing wrong, or with one thing wrong, so that sixty calm seconds do come together.
    let base = prop_oneof![
        12 => Just(fine()),
        3 => (0..16 * 1024u64).prop_map(|available_mib| Shape { available_mib, ..fine() }),
        2 => any.clone().prop_map(|s| Shape { pressure: s.pressure, swap_grew_mib: s.swap_grew_mib, ..fine() }),
        1 => any,
    ];
    // How busy the cores were decides only past the CPUs, on a host that overcommits.
    (
        base,
        prop_oneof![1 => Just(None), 2 => (0..=100u32).prop_map(Some)],
    )
        .prop_map(|(shape, busy)| Shape { busy, ..shape })
}

fn size() -> impl Strategy<Value = Size> {
    prop::sample::select(Size::ALL.to_vec())
}

/// Any size a scale set may ask for, deploy sizes included.
fn any_size() -> impl Strategy<Value = Size> {
    prop::sample::select(Size::EVERY.to_vec())
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        40 => (prop_oneof![6 => 500..5000u64, 1 => 0..9000u64], shape())
            .prop_map(|(after_ms, reading)| Op::Read { after_ms, reading }),
        2 => (0..9000u64).prop_map(|after_ms| Op::Fail { after_ms }),
        3 => prop_oneof![4 => 0..5000u64, 1 => 0..200_000u64].prop_map(|ms| Op::Idle { ms }),
        1 => (0..900_000u64).prop_map(|ms| Op::Sleep { ms }),
        1 => (1..100_000u64, any::<bool>()).prop_map(|(ms, both)| Op::Back { ms, both }),
        16 => size().prop_map(Op::Claim),
        5 => (size(), prop::bool::weighted(0.2)).prop_map(|(size, first)| Op::Assign(size, first)),
        1 => (0..4usize).prop_map(Op::Withdraw),
        5 => (0..8usize).prop_map(Op::Confirm),
        5 => (0..8usize).prop_map(Op::Release),
        1 => (0..8usize).prop_map(Op::ReleaseGone),
        4 => (0..8usize, 0..9000u64, 0..40_000u64)
            .prop_map(|(slot, resident_mib, scratch_mib)| Op::Usage { slot, resident_mib, scratch_mib }),
        1 => any::<bool>().prop_map(Op::Hold),
    ]
}

fn settings() -> impl Strategy<Value = Settings> {
    // Disk limits a small host's settings give, in GiB: the hold and the stop, the lower of the two.
    (host_settings(), prop::option::of((1..30u64, 1..30u64))).prop_map(|(settings, disk)| match disk {
        None => settings,
        Some((a, b)) => settings
            .limited(&Limits {
                disk_hold_bytes: Some(a.max(b) * GIB),
                disk_evict_bytes: Some(a.min(b) * GIB),
                ..Limits::default()
            })
            .expect("disk limits in order"),
    })
}

/// [`settings`], and now and then a headless host that overcommits its CPUs, where one that lacks only CPUs holds it
/// not at all; on either, a job that waits holds the host for the default `HOLD_WAIT` or for a hold the owner set,
/// none at all among them.
fn any_settings() -> impl Strategy<Value = Settings> {
    let hold = prop_oneof![
        1 => Just(None),
        1 => prop::sample::select(vec![0u64, 1, 5, 60, 300]).prop_map(|seconds| Some(Millis::secs(seconds))),
    ];
    (some_settings(), hold).prop_map(|(settings, hold_wait)| {
        settings
            .limited(&Limits {
                hold_wait,
                ..Limits::default()
            })
            .expect("a hold within five minutes")
    })
}

fn some_settings() -> impl Strategy<Value = Settings> {
    let overcommitting = (prop::sample::select(vec![8u64, 16, 32]), 4..16u32, 150..=200u32).prop_map(
        |(gb, cores, percent)| {
            Settings::for_headless(
                HostFacts {
                    total_bytes: gb * GIB,
                    cores,
                },
                0,
            )
            .limited(&Limits {
                cpu_overcommit_percent: Some(percent),
                ..Limits::default()
            })
            .expect("a headless host may overcommit")
        },
    );
    prop_oneof![3 => settings(), 1 => overcommitting]
}

fn host_settings() -> impl Strategy<Value = Settings> {
    (
        prop::sample::select(vec![8u64, 16, 32]),
        4..16u32,
        any::<bool>(),
        any::<bool>(),
        any::<bool>(),
        prop::option::of(0..9u32),
        0..9u32,
    )
        .prop_map(|(gb, cores, own, one_cpu, while_in_use, headless, performance)| {
            let facts = HostFacts {
                total_bytes: gb * GIB,
                cores,
            };
            let mut settings = match headless {
                // A Linux host nobody works at, with so many fast cores (0: all alike).
                Some(fast) => Settings::for_headless(facts, fast),
                // A Mac with so many performance cores (0: all alike).
                None => Settings::for_host(facts, if own { Mode::Workstation } else { Mode::Dedicated })
                    .on_fast_cores(performance),
            };
            if one_cpu {
                settings.vcpus = [1; 4];
            }
            if while_in_use && own {
                settings.in_use.cap_bytes = Settings::cap_while_in_use(settings.total_bytes);
            }
            settings
        })
}

/// The test's own record of one slot.
#[derive(Clone, Debug)]
struct Held {
    id: SlotId,
    size: Size,
    cpus: u32,
    deadline: Option<Millis>,
    /// Every measurement of its VM, with the time it was reported at.
    reports: Vec<(Millis, Usage)>,
    told_to_stop: bool,
}

impl Held {
    fn usage(&self) -> Option<Usage> {
        self.reports.last().map(|(_, usage)| *usage)
    }

    /// The most of the VM's size that may count as gone from the host in a reading taken at `read_at`: what
    /// the VM was known to hold by then, and never more than any report since. What it took after the reading
    /// is still in the reading's available memory.
    fn taken_by(&self, read_at: Millis) -> u64 {
        let known = self
            .reports
            .iter()
            .rfind(|(at, _)| *at <= read_at)
            .map_or(0, |(_, usage)| usage.resident_bytes);
        self.reports
            .iter()
            .filter(|(at, _)| *at > read_at)
            .fold(known, |least, (_, usage)| least.min(usage.resident_bytes))
    }
}

struct World {
    settings: Settings,
    budget: Budget,
    now: Now,
    /// Every call of `observe`: when, and the reading if there was one.
    seen: Vec<(Now, Option<HostReading>)>,
    held: Vec<Held>,
    /// Assigned jobs that wait, oldest first, with when each began to wait.
    waiting: Vec<(SlotId, Size, Millis)>,
    /// The assigned jobs put first, waiting or not.
    firsts: Vec<SlotId>,
    gone: Vec<SlotId>,
    swapouts: u64,
    swap_used: u64,
    hold: bool,
    last_stop: Option<Millis>,
}

impl World {
    fn limits(&self, reading: &HostReading) -> Profile {
        let away = self.settings.mode == Mode::Dedicated || reading.idle >= self.settings.idle_after;
        if away {
            self.settings.away
        } else {
            self.settings.in_use
        }
    }

    /// Whether one reading, as handed over at `at`, shows nothing wrong.
    fn clean(&self, at: Now, reading: &HostReading) -> bool {
        reading.at.elapsed <= at.elapsed
            && at.elapsed.0 - reading.at.elapsed.0 <= self.settings.stale_after.0
            && reading.pressure == Pressure::Normal
            && reading.thermal < Thermal::Serious
            && !reading.on_battery
            && reading.disk_free_bytes + reading.disk_reclaimable_bytes >= self.settings.disk_hold_bytes
            && reading.disk_free_bytes >= self.settings.disk_evict_bytes
            && reading.available_bytes >= self.limits(reading).floor_bytes
    }

    /// The plan's "open" as far as the readings go: a reading new enough to act on, and before it an unbroken
    /// watch of at least the calm time in which every reading was clean and no page was swapped out.
    fn watched_calm(&self) -> Option<HostReading> {
        let (last_at, last) = self.seen.last()?;
        let last = (*last)?;
        let in_order = self.now.elapsed >= last_at.elapsed && self.now.awake >= last_at.awake;
        // A reading's age counts from when it was taken, not from when it was handed over.
        if !in_order || self.now.elapsed.0.saturating_sub(last.at.elapsed.0) > self.settings.stale_after.0 {
            return None;
        }
        let mut newer = *last_at;
        for (at, reading) in self.seen.iter().rev() {
            let joined = at.elapsed <= newer.elapsed
                && at.awake <= newer.awake
                && newer.elapsed.0 - at.elapsed.0 <= self.settings.stale_after.0;
            let reading = (*reading)?;
            if !joined || !self.clean(*at, &reading) || reading.swapouts != last.swapouts {
                return None;
            }
            if last_at.elapsed.0 - at.elapsed.0 >= self.settings.calm_for.0 {
                return Some(last);
            }
            newer = *at;
        }
        None
    }

    /// Every slot as admission may count it against a reading taken at `read_at`.
    fn charges(&self, read_at: Millis) -> Vec<Charge> {
        self.held
            .iter()
            .map(|slot| {
                let host_bytes = slot.size.vm_bytes() + self.settings.vm_host_overhead_bytes;
                Charge {
                    vm_bytes: slot.size.vm_bytes(),
                    host_bytes,
                    resident_bytes: slot.taken_by(read_at).min(host_bytes),
                    cpus: slot.cpus,
                }
            })
            .collect()
    }

    fn committed(&self) -> u64 {
        self.held.iter().map(|slot| slot.size.vm_bytes()).sum()
    }

    /// Whether the Mac could run a VM of this size at all: alone, with all its memory, its person away.
    fn can_run(&self, size: Size) -> bool {
        let limits = &self.settings.away;
        size.vm_bytes() <= limits.cap_bytes
            && self.settings.vcpus_of(size) <= limits.cpus
            && size.vm_bytes() + self.settings.vm_host_overhead_bytes + limits.floor_bytes
                <= self.settings.total_bytes
    }

    /// How long a job that began to wait at `since` has waited, in ms.
    fn waited(&self, since: Millis) -> u64 {
        self.now.elapsed.0.saturating_sub(since.0)
    }

    /// Whether an assigned job waits that everything else has to let go first.
    fn someone_waits(&self) -> bool {
        self.waiting
            .iter()
            .any(|&(_, size, since)| self.holds_up(size, since))
    }

    /// Whether a waiting job of this size surely holds up those behind it: it could run here, and the newest
    /// reading has room for it once nothing of ours runs, counting none of what ours hold as coming back. The
    /// budget counts what they hold too, so it holds up at least these; one the host itself keeps out holds up
    /// nobody.
    ///
    /// On any host a job holds up those behind it only for the hold the settings give (`HOLD_WAIT` unless set). On a
    /// host that overcommits its CPUs, only while it lacks more than CPUs: surely so while its vCPUs fit on the CPUs
    /// beside ours, where no CPU refuses it.
    fn holds_up(&self, size: Size, since: Millis) -> bool {
        if !self.can_run(size) {
            return false;
        }
        if self.waited(since) >= self.settings.hold_wait.0 {
            return false;
        }
        if self.settings.overcommits() {
            let ours: u32 = self.held.iter().map(|slot| slot.cpus).sum();
            if ours + self.settings.vcpus_of(size) > self.settings.away.cpus {
                return false;
            }
        }
        let Some(reading) = self.watched_calm() else {
            return false;
        };
        let limits = Profile {
            floor_bytes: self.limits(&reading).floor_bytes,
            ..self.settings.away
        };
        admit(&self.settings, &limits, reading.available_bytes, &[], size).is_ok()
    }

    fn name_is_new(&self, id: SlotId) -> Result<(), TestCaseError> {
        prop_assert!(self.held.iter().all(|slot| slot.id != id));
        prop_assert!(self.waiting.iter().all(|(waiting, ..)| *waiting != id));
        prop_assert!(!self.gone.contains(&id), "a slot's name came back");
        Ok(())
    }

    /// Everything that must be true the moment a slot is granted. A job that was assigned without asking does
    /// not wait for its person to leave and counts against the cap and CPUs of a Mac without its person; nothing
    /// else is different for it.
    /// One put `first` may take one machine of its size beyond the owner's counts: the cap and the CPUs bind it only
    /// up to that machine. Nothing passes the floor.
    fn check_grant(&self, size: Size, assigned: bool, first: bool) -> Result<(), TestCaseError> {
        prop_assert!(!self.hold, "granted under a hold");
        let reading = self.watched_calm();
        prop_assert!(
            reading.is_some(),
            "granted without sixty calm, watched seconds behind a fresh reading"
        );
        let reading = reading.unwrap();
        let mut limits = self.limits(&reading);
        if assigned {
            limits = Profile {
                floor_bytes: limits.floor_bytes,
                ..self.settings.away
            };
        }
        let vm = size.vm_bytes();
        let (beyond_bytes, beyond_cpus) = if first {
            (vm, self.settings.vcpus_of(size))
        } else {
            (0, 0)
        };
        prop_assert!(
            self.committed() + vm <= limits.cap_bytes + beyond_bytes,
            "over the cap in force"
        );
        prop_assert!(self.committed() + vm <= self.settings.away.cap_bytes + beyond_bytes);
        let cpus: u32 = self.held.iter().map(|slot| slot.cpus).sum();
        prop_assert!(
            cpus + self.settings.vcpus_of(size) <= self.settings.booked_cpus(limits.cpus) + beyond_cpus,
            "CPUs overcommitted past the share the owner allows"
        );
        prop_assert!(
            cpus + self.settings.vcpus_of(size) <= limits.cpus + beyond_cpus
                || reading.cpu_busy_percent.is_some(),
            "past the CPUs on a host that did not say how busy it is"
        );
        let to_come: u64 = self
            .charges(reading.at.elapsed)
            .iter()
            .map(|c| c.host_bytes - c.resident_bytes)
            .sum();
        let needed = to_come + vm + self.settings.vm_host_overhead_bytes + limits.floor_bytes;
        prop_assert!(
            reading.available_bytes >= needed,
            "the floor would not hold if every VM grew"
        );
        Ok(())
    }

    fn step(&mut self, op: &Op) -> Result<(), TestCaseError> {
        match op {
            Op::Read { after_ms, reading } => {
                self.pass(*after_ms);
                self.swapouts += reading.swapped_out;
                self.swap_used += reading.swap_grew_mib * MIB;
                let taken = Millis(self.now.elapsed.0.saturating_sub(reading.late_ms));
                let handed = HostReading {
                    at: Now {
                        awake: self.now.awake,
                        elapsed: taken,
                    },
                    available_bytes: reading.available_mib * MIB,
                    pressure: reading.pressure,
                    swap_used_bytes: self.swap_used,
                    swapouts: self.swapouts,
                    idle: Millis::mins(reading.idle_min),
                    thermal: reading.thermal,
                    on_battery: reading.on_battery,
                    disk_free_bytes: reading.disk_gib * GIB,
                    disk_reclaimable_bytes: reading.disk_reclaimable_gib * GIB,
                    cpu_busy_percent: reading.busy,
                };
                self.observe(Some(handed))?;
            }
            Op::Fail { after_ms } => {
                self.pass(*after_ms);
                self.observe(None)?;
            }
            Op::Idle { ms } => self.pass(*ms),
            Op::Sleep { ms } => self.now.elapsed.0 += ms,
            Op::Back { ms, both } => {
                self.now.elapsed.0 = self.now.elapsed.0.saturating_sub(*ms);
                if *both {
                    self.now.awake.0 = self.now.awake.0.saturating_sub(*ms);
                }
            }
            Op::Claim(size) => {
                let fits = self.budget.fits(self.now, *size);
                let free = self.budget.free(self.now);
                match self.budget.claim(self.now, *size) {
                    Ok(grant) => {
                        self.check_grant(*size, false, false)?;
                        prop_assert!(!self.someone_waits(), "a claim went past a job that waits");
                        prop_assert_eq!(fits, Ok(()));
                        prop_assert!(free.of(*size) >= 1);
                        prop_assert_eq!(self.budget.level(self.now), Level::Open);
                        self.name_is_new(grant.slot)?;
                        prop_assert_eq!(grant.vm_bytes, size.vm_bytes());
                        prop_assert_eq!(grant.cpus, self.settings.vcpus_of(*size));
                        let deadline = Millis(self.now.elapsed.0 + self.settings.reservation_ttl.0);
                        prop_assert_eq!(grant.expires, Some(deadline));
                        self.held.push(Held {
                            id: grant.slot,
                            size: *size,
                            cpus: grant.cpus,
                            deadline: Some(deadline),
                            reports: Vec::new(),
                            told_to_stop: false,
                        });
                    }
                    Err(refusal) => {
                        prop_assert_eq!(fits, Err(refusal));
                        prop_assert_eq!(free.of(*size), 0, "said free, then refused: {:?}", refusal);
                        // The jobs that hold the host: on any host, each one that waited the hold only while it
                        // fits, to start in turn. A refusal for jobs in line comes from them, or on a
                        // host that overcommits from one that lacks only CPUs and keeps the memory it needs.
                        let waiting = self.budget.status(self.now).waiting;
                        let holding: Vec<_> = waiting.iter().filter(|waiter| waiter.holds).collect();
                        for waiter in &holding {
                            let since = self
                                .waiting
                                .iter()
                                .find(|(slot, ..)| *slot == waiter.slot)
                                .map(|w| w.2);
                            let first = self.firsts.contains(&waiter.slot);
                            if since.is_some_and(|since| self.waited(since) < self.settings.hold_wait.0)
                                || first && !self.settings.overcommits()
                            {
                                continue;
                            }
                            // Past its hold it fits, by this test's own count of the host: `why` says that only of
                            // the first in line.
                            if let Err(not) = self.check_grant(waiter.size, true, first) {
                                prop_assert!(
                                    false,
                                    "held up past the hold by {:?}, which does not fit: {}",
                                    waiter,
                                    not
                                );
                            }
                        }
                        // On a host that overcommits, one that lacks only CPUs keeps the memory it needs from the
                        // claim for the hold, and `HOLD_WAIT` at least.
                        let keeps_memory = self.settings.overcommits()
                            && waiting.iter().any(|waiter| {
                                matches!(waiter.why, Some(Refusal::Cpus { .. } | Refusal::CpusBusy { .. }))
                                    && waiter.waited < self.settings.hold_wait.max(HOLD_WAIT)
                            });
                        prop_assert!(
                            !matches!(refusal, Refusal::AssignedFirst { .. })
                                || !holding.is_empty()
                                || keeps_memory,
                            "held up by nobody"
                        );
                    }
                }
            }
            Op::Assign(size, first) => {
                let ahead = self.someone_waits();
                let assigned = if *first {
                    let turn = Turn {
                        repo: "acme/hosts".into(),
                        first: true,
                        ..Turn::default()
                    };
                    self.budget.assign_in_turn(self.now, *size, turn)
                } else {
                    self.budget.assign(self.now, *size)
                };
                match assigned {
                    Assigned::Start(grant) => {
                        // One put first goes before every job in line.
                        prop_assert!(!ahead || *first, "started past a job that waits");
                        prop_assert!(self.can_run(*size));
                        self.check_grant(*size, true, *first)?;
                        if *first {
                            self.firsts.push(grant.slot);
                        }
                        self.name_is_new(grant.slot)?;
                        prop_assert_eq!((grant.vm_bytes, grant.expires), (size.vm_bytes(), None));
                        self.held.push(Held {
                            id: grant.slot,
                            size: *size,
                            cpus: grant.cpus,
                            deadline: None,
                            reports: Vec::new(),
                            told_to_stop: false,
                        });
                    }
                    Assigned::Waits { slot, .. } => {
                        prop_assert!(self.can_run(*size), "waits for what can never be");
                        self.name_is_new(slot)?;
                        if *first {
                            self.firsts.push(slot);
                        }
                        // A job that comes later has waited no longer, whatever a clock that went back says.
                        let since = self
                            .waiting
                            .last()
                            .map_or(self.now.elapsed, |&(.., last)| last.max(self.now.elapsed));
                        self.waiting.push((slot, *size, since));
                    }
                    Assigned::Never(_) => {
                        prop_assert!(!self.can_run(*size), "refused for good what could run")
                    }
                }
            }
            Op::Withdraw(index) => {
                if *index < self.waiting.len() {
                    let (id, size, _) = self.waiting.remove(*index);
                    prop_assert!(self.budget.release(id).is_err(), "a job that waits holds nothing");
                    prop_assert_eq!(self.budget.withdraw(id), Ok(size));
                    prop_assert!(self.budget.withdraw(id).is_err());
                    self.gone.push(id);
                }
            }
            Op::Confirm(index) => {
                if let Some(slot) = self.held.get_mut(*index) {
                    prop_assert_eq!(self.budget.confirm(slot.id), Ok(()));
                    slot.deadline = None;
                }
            }
            Op::Release(index) => {
                if *index < self.held.len() {
                    let slot = self.held.remove(*index);
                    let released = self.budget.release(slot.id);
                    prop_assert_eq!(
                        released.map(|r| (r.size, r.vm_bytes, r.cpus)),
                        Ok((slot.size, slot.size.vm_bytes(), slot.cpus))
                    );
                    self.gone.push(slot.id);
                }
            }
            Op::ReleaseGone(index) => {
                if let Some(id) = self.gone.get(*index) {
                    prop_assert!(self.budget.release(*id).is_err(), "memory given back twice");
                    prop_assert!(self.budget.confirm(*id).is_err());
                }
            }
            Op::Usage {
                slot,
                resident_mib,
                scratch_mib,
            } => {
                if let Some(slot) = self.held.get_mut(*slot) {
                    let usage = Usage {
                        resident_bytes: resident_mib * MIB,
                        scratch_bytes: scratch_mib * MIB,
                    };
                    prop_assert_eq!(self.budget.usage(self.now, slot.id, usage), Ok(()));
                    slot.reports.push((self.now.elapsed, usage));
                }
            }
            Op::Hold(on) => {
                self.budget.hold(Hold::Paused, *on);
                self.hold = *on;
            }
        }
        self.check_always()
    }

    fn pass(&mut self, ms: u64) {
        self.now.elapsed.0 += ms;
        self.now.awake.0 += ms;
    }

    fn observe(&mut self, reading: Option<HostReading>) -> Result<(), TestCaseError> {
        let went_back = self
            .seen
            .last()
            .is_some_and(|(before, _)| self.now.elapsed < before.elapsed);
        if went_back {
            // A clock that went back gives every waiting reservation its full time again, and the pause between
            // stopped jobs starts over.
            let deadline = Millis(self.now.elapsed.0 + self.settings.reservation_ttl.0);
            for slot in &mut self.held {
                slot.deadline = slot.deadline.map(|_| deadline);
            }
            self.last_stop = self.last_stop.map(|_| self.now.elapsed);
            for (.., since) in &mut self.waiting {
                *since = (*since).min(self.now.elapsed);
            }
            // What was measured on the clock before it went back cannot be placed before or after a reading on
            // the clock since: it is as if it had been reported now.
            for slot in &mut self.held {
                for (at, _) in &mut slot.reports {
                    *at = self.now.elapsed;
                }
            }
        }
        let held_bytes: u64 = self
            .held
            .iter()
            .filter(|slot| slot.deadline.is_none())
            .map(|slot| {
                let host_bytes = slot.size.vm_bytes() + self.settings.vm_host_overhead_bytes;
                slot.usage()
                    .map_or(host_bytes, |usage| usage.resident_bytes.min(host_bytes))
            })
            .sum();
        let observed = self.budget.observe(self.now, reading);
        self.seen.push((self.now, reading));

        let mut due: Vec<SlotId> = self
            .held
            .iter()
            .filter(|s| s.deadline.is_some_and(|d| self.now.elapsed >= d))
            .map(|s| s.id)
            .collect();
        due.sort();
        prop_assert_eq!(&observed.expired, &due, "the reservations that ran out");
        self.gone.extend(&due);
        self.held.retain(|slot| !due.contains(&slot.id));

        prop_assert_eq!(observed.level, self.budget.level(self.now));
        if observed.level == Level::Open {
            prop_assert!(
                self.watched_calm().is_some() && !self.hold,
                "open without sixty calm seconds"
            );
        }
        if let Some(eviction) = observed.evict {
            let reading = self
                .seen
                .last()
                .and_then(|(at, reading)| reading.filter(|r| self.fresh(*at, r)));
            prop_assert!(reading.is_some(), "a job stopped without a reading");
            let reading = reading.unwrap();
            let victim = self.held.iter().find(|slot| slot.id == eviction.slot);
            prop_assert!(victim.is_some(), "a slot that is not held was told to stop");
            let victim = victim.unwrap();
            prop_assert!(victim.deadline.is_none(), "a reservation has no job to stop");
            prop_assert!(!victim.told_to_stop, "the same job told twice");
            if let Some(last) = self.last_stop {
                prop_assert!(
                    self.now.elapsed.0 - last.0 >= self.settings.evict_every.0,
                    "two jobs within 30 s"
                );
            }
            let running = || {
                self.held
                    .iter()
                    .filter(|slot| slot.deadline.is_none() && !slot.told_to_stop)
            };
            match eviction.cause {
                EvictionCause::Memory => {
                    prop_assert!(
                        reading.pressure >= Pressure::Warning,
                        "stopped for memory without pressure"
                    );
                    prop_assert!(
                        held_bytes >= self.settings.evict_min_held_bytes,
                        "stopped while CI held nothing"
                    );
                    prop_assert_eq!(
                        Some(victim.id),
                        running().map(|slot| slot.id).max(),
                        "not the newest job"
                    );
                }
                EvictionCause::Disk => {
                    prop_assert!(reading.disk_free_bytes < self.settings.disk_evict_bytes);
                    let scratch = |slot: &Held| slot.usage().map_or(0, |usage| usage.scratch_bytes);
                    prop_assert!(scratch(victim) > 0);
                    prop_assert_eq!(
                        Some(scratch(victim)),
                        running().map(scratch).max(),
                        "not the largest scratch"
                    );
                }
            }
            self.last_stop = Some(self.now.elapsed);
            self.held
                .iter_mut()
                .find(|slot| slot.id == eviction.slot)
                .unwrap()
                .told_to_stop = true;
        }
        for grant in &observed.started {
            let next = self.waiting.iter().position(|(id, ..)| *id == grant.slot);
            prop_assert!(next.is_some(), "a job started that did not wait");
            let next = next.unwrap();
            let first = self.firsts.contains(&grant.slot);
            prop_assert!(
                first
                    || self.waiting[..next]
                        .iter()
                        .all(|&(_, size, since)| !self.holds_up(size, since)),
                "started past a job that holds up those behind it"
            );
            let (id, size, _) = self.waiting.remove(next);
            prop_assert_eq!(
                (grant.slot, grant.size, grant.expires),
                (id, size, None),
                "not the job that waited longest"
            );
            self.check_grant(size, true, first)?;
            self.held.push(Held {
                id,
                size,
                cpus: grant.cpus,
                deadline: None,
                reports: Vec::new(),
                told_to_stop: false,
            });
        }
        Ok(())
    }

    fn fresh(&self, at: Now, reading: &HostReading) -> bool {
        reading.at.elapsed <= at.elapsed && at.elapsed.0 - reading.at.elapsed.0 <= self.settings.stale_after.0
    }

    /// What holds after every step, whatever it was.
    fn check_always(&self) -> Result<(), TestCaseError> {
        prop_assert_eq!(
            self.budget.committed_bytes(),
            self.committed(),
            "the budget counts what is held"
        );
        prop_assert_eq!(
            self.budget.cpus_committed(),
            self.held.iter().map(|slot| slot.cpus).sum::<u32>()
        );
        prop_assert_eq!(self.budget.slots(), self.held.len());
        prop_assert_eq!(
            self.budget.waiting(),
            self.waiting.len(),
            "a job that waits was lost or made up"
        );
        // A job put first may run on one machine beyond the cap and the CPUs.
        let beyond = self.held.iter().filter(|slot| self.firsts.contains(&slot.id));
        let (beyond_bytes, beyond_cpus) = beyond
            .map(|slot| (slot.size.vm_bytes(), slot.cpus))
            .max()
            .unwrap_or_default();
        prop_assert!(
            self.committed() <= self.settings.away.cap_bytes + beyond_bytes,
            "more promised than the cap"
        );
        // That machine is held to the floor by the reading alone, which here may show more than the host has.
        prop_assert!(
            self.committed() - beyond_bytes + self.settings.away.floor_bytes <= self.settings.total_bytes
        );
        prop_assert!(
            self.budget.cpus_committed() <= self.settings.booked_cpus(self.settings.away.cpus) + beyond_cpus,
            "more vCPUs than the CPU cap allows overcommitted"
        );
        let free = self.budget.free(self.now);
        for size in Size::ALL {
            prop_assert_eq!(free.of(size) > 0, self.budget.fits(self.now, size).is_ok());
        }
        if self.budget.level(self.now) != Level::Open {
            prop_assert_eq!(free, Default::default(), "slots offered while not open");
        }
        if self.someone_waits() {
            prop_assert_eq!(
                free,
                Default::default(),
                "slots offered while an assigned job waits"
            );
        }
        Ok(())
    }
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 400, ..ProptestConfig::default() })]

    #[test]
    fn nothing_is_promised_that_the_rules_do_not_allow(settings in any_settings(), opens in any::<bool>(), ops in prop::collection::vec(op(), 1..400)) {
        let mut world = World {
            budget: Budget::new(settings.clone()).unwrap(),
            settings,
            now: ms(1_000_000),
            seen: Vec::new(),
            held: Vec::new(),
            waiting: Vec::new(),
            gone: Vec::new(),
            swapouts: 0,
            swap_used: 0,
            hold: false,
            last_stop: None,
            firsts: Vec::new(),
        };
        // Half the runs start cold. The others open with eighty calm seconds and a claim of the smallest size: they
        // grant at least once wherever the host runs that size, so none has to be thrown away for granting nothing.
        let opening: Vec<Op> = (0..if opens { 20 } else { 0 })
            .map(|_| Op::Read { after_ms: 4000, reading: fine() })
            .chain(opens.then_some(Op::Claim(Size::G2)))
            .collect();
        let mut granted = 0;
        for op in opening.iter().chain(&ops) {
            let before = world.held.len();
            world.step(op)?;
            granted += usize::from(matches!(op, Op::Claim(_)) && world.held.len() > before);
        }
        // Everything is given back, once, and then nothing is promised.
        for slot in std::mem::take(&mut world.held) {
            prop_assert!(world.budget.release(slot.id).is_ok());
            prop_assert!(world.budget.release(slot.id).is_err());
        }
        for (id, size, _) in std::mem::take(&mut world.waiting) {
            prop_assert_eq!(world.budget.withdraw(id), Ok(size));
        }
        prop_assert_eq!((world.budget.committed_bytes(), world.budget.cpus_committed(), world.budget.slots()), (0, 0, 0));
        prop_assert_eq!(world.budget.waiting(), 0);
        // Not a rule, but a guard for this test: it must not pass because nothing was ever granted.
        prop_assert!(granted > 0 || !opens || !world.can_run(Size::G2), "nothing was ever granted");
    }

    /// More memory, fewer VMs, more of them already grown or looser limits never turn a yes into a no; the other
    /// way round a no never becomes a yes.
    #[test]
    fn admission_is_monotone(
        settings in settings(),
        available_mib in 0..40_000u64,
        less_mib in 0..40_000u64,
        charges in prop::collection::vec((size(), 0..9000u64), 0..6),
        extra in prop::collection::vec((size(), 0..9000u64), 0..3),
        grew_less_mib in 0..9000u64,
        tighter in (0..9000u64, 0..9000u64, 0..8u32),
        wanted in size(),
    ) {
        let charge = |(size, resident_mib): (Size, u64)| Charge {
            vm_bytes: size.vm_bytes(),
            host_bytes: settings.host_bytes(size),
            resident_bytes: (resident_mib * MIB).min(settings.host_bytes(size)),
            cpus: settings.vcpus_of(size),
        };
        let better: Vec<Charge> = charges.iter().copied().map(charge).collect();
        let limits = settings.away;
        let available = available_mib * MIB;
        let good = admit(&settings, &limits, available, &better, wanted);

        let mut worse: Vec<Charge> = better.clone();
        for charge in &mut worse {
            charge.resident_bytes = charge.resident_bytes.saturating_sub(grew_less_mib * MIB);
        }
        worse.extend(extra.iter().copied().map(charge));
        let worse_limits = Profile {
            cap_bytes: limits.cap_bytes.saturating_sub(tighter.0 * MIB),
            floor_bytes: limits.floor_bytes + tighter.1 * MIB,
            cpus: limits.cpus.saturating_sub(tighter.2),
        };
        let bad = admit(&settings, &worse_limits, available.saturating_sub(less_mib * MIB), &worse, wanted);
        prop_assert!(good.is_ok() || bad.is_err(), "worse on every count, and it fits now: {:?} then {:?}", good, bad);
        // A larger VM never fits where a smaller one does not.
        for larger in Size::ALL.into_iter().filter(|s| *s > wanted) {
            if settings.vcpus_of(larger) >= settings.vcpus_of(wanted) {
                prop_assert!(good.is_ok() || admit(&settings, &limits, available, &better, larger).is_err());
            }
        }
    }

    /// Two Macs with the same past: the one whose newest reading is worse in any way offers no more slots.
    #[test]
    fn slots_never_rise_when_the_host_gets_worse(
        settings in settings(),
        held in prop::collection::vec(size(), 0..3),
        base in shape(),
        less_mib in 0..16_000u64,
        pressure_up in any::<bool>(),
        heat_up in any::<bool>(),
        person_back in any::<bool>(),
        swapped in any::<bool>(),
    ) {
        let mut better = open(settings.clone());
        for size in held {
            let _ = better.claim(secs(60), size);
        }
        let mut worse = better.clone();
        let reading = |shape: &Shape| HostReading {
            at: secs(61),
            available_bytes: shape.available_mib * MIB,
            pressure: shape.pressure,
            swap_used_bytes: 0,
            swapouts: 100 + shape.swapped_out,
            idle: Millis::mins(shape.idle_min),
            thermal: shape.thermal,
            on_battery: shape.on_battery,
            disk_free_bytes: shape.disk_gib * GIB,
            disk_reclaimable_bytes: shape.disk_reclaimable_gib * GIB,
            cpu_busy_percent: None,
        };
        let mut bad = base.clone();
        bad.available_mib = bad.available_mib.saturating_sub(less_mib);
        if pressure_up { bad.pressure = Pressure::Critical; }
        if heat_up { bad.thermal = Thermal::Critical; }
        if person_back { bad.idle_min = 0; }
        if swapped { bad.swapped_out += 1; }
        better.observe(secs(61), Some(reading(&base)));
        worse.observe(secs(61), Some(reading(&bad)));
        let (more, fewer) = (better.free(secs(61)), worse.free(secs(61)));
        for size in Size::ALL {
            prop_assert!(fewer.of(size) <= more.of(size), "{:?}: {:?} against {:?}", size, fewer, more);
        }
        prop_assert!(worse.level(secs(61)) != Level::Open || better.level(secs(61)) == Level::Open);
    }

    /// Every setting the budget accepts keeps the cap and the floor inside the Mac, and what it then grants too.
    #[test]
    fn every_accepted_setting_gives_a_sane_budget(
        total_gib in 1..65u64,
        cores in 0..33u32,
        caps_mib in (0..70_000u64, 0..70_000u64),
        floors_mib in (0..70_000u64, 0..70_000u64),
        cpus in (0..40u32, 0..40u32),
        vcpus in prop::array::uniform4(0..9u32),
        overhead_mib in 0..3000u64,
        claims in prop::collection::vec(size(), 0..40),
    ) {
        let mut settings = Settings::for_host(HostFacts { total_bytes: 16 * GIB, cores: 8 }, Mode::Workstation);
        settings.total_bytes = total_gib * GIB;
        settings.cores = cores;
        settings.away = Profile { cap_bytes: caps_mib.0 * MIB, floor_bytes: floors_mib.0 * MIB, cpus: cpus.0 };
        settings.in_use = Profile { cap_bytes: caps_mib.1 * MIB, floor_bytes: floors_mib.1 * MIB, cpus: cpus.1 };
        settings.vcpus = vcpus;
        settings.vm_host_overhead_bytes = overhead_mib * MIB;
        let Ok(mut budget) = Budget::new(settings.clone()) else { return Ok(()) };
        prop_assert!(settings.away.cap_bytes + settings.away.floor_bytes <= settings.total_bytes);
        prop_assert!(settings.in_use.cap_bytes + settings.in_use.floor_bytes <= settings.total_bytes);
        prop_assert!(settings.away.floor_bytes >= GIB && settings.away.cpus <= settings.cores);
        // The Mac reports all its memory as available: the most generous reading there can be.
        for second in 0..=60 {
            let mut reading = calm(secs(second));
            reading.available_bytes = settings.total_bytes;
            budget.observe(secs(second), Some(reading));
        }
        for size in claims {
            if let Ok(grant) = budget.claim(secs(60), size) {
                prop_assert!(grant.cpus >= 1 && grant.job_limit_bytes > 0 && grant.job_limit_bytes < grant.vm_bytes + 1);
            }
            prop_assert!(budget.committed_bytes() <= settings.away.cap_bytes);
            prop_assert!(budget.committed_bytes() + settings.away.floor_bytes <= settings.total_bytes);
            prop_assert!(budget.cpus_committed() <= settings.cores);
        }
    }
}

/// Admission as it was before the CPU overcommit, kept as the oracle that the overcommit's default changes nothing:
/// every vCPU booked 1:1 against `limits.cpus`.
fn admit_before_overcommit(
    settings: &Settings,
    limits: &Profile,
    available_bytes: u64,
    charges: &[Charge],
    size: Size,
) -> Result<(), cf_budget::Refusal> {
    use cf_budget::Refusal;
    let cpus = settings.vcpus_of(size);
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
    if let Some(ci_bytes) = settings.ci_bytes
        && held_bytes.saturating_add(settings.host_bytes(size)) > ci_bytes
    {
        return Err(Refusal::Full {
            cap_bytes: ci_bytes,
            committed_bytes: held_bytes,
        });
    }
    if committed_cpus.saturating_add(cpus) > limits.cpus {
        return Err(Refusal::Cpus {
            cap: limits.cpus,
            committed: committed_cpus,
        });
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

/// Settings of a host that may overcommit (a headless one), with what the owner set: CPUs for CI, a cf-2g's vCPUs,
/// the overcommit and the busy share it starts machines under.
fn overcommitting() -> impl Strategy<Value = (Settings, u32)> {
    (
        prop::sample::select(vec![8u64, 12, 16, 64]),
        1..17u32,
        1..17u32,
        1..3u32,
        prop::option::of(100..=200u32),
        1..=100u32,
    )
        .prop_filter_map(
            "CI's CPUs within the host's",
            |(gb, cores, ci_cpus, g2, percent, busy_under)| {
                let facts = HostFacts {
                    total_bytes: gb * GIB,
                    cores,
                };
                let mut vcpus = [None; 4];
                vcpus[Size::G2.index()] = Some(g2.min(ci_cpus.min(cores)));
                let mut settings = Settings::for_headless(facts, 0)
                    .limited(&Limits {
                        ci_cpus: Some(ci_cpus.min(cores)),
                        vcpus,
                        cpu_overcommit_percent: percent,
                        ..Limits::default()
                    })
                    .ok()?;
                settings.overcommit_busy_percent = busy_under;
                Some((settings, percent.unwrap_or(100)))
            },
        )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// With the overcommit at its default, every answer of admission is the one it gave before the overcommit,
    /// whatever the host says of its CPUs.
    #[test]
    fn with_the_overcommit_off_admission_is_what_it_was(
        settings in settings(),
        available_mib in 0..40_000u64,
        charges in prop::collection::vec((size(), 0..9000u64), 0..8),
        wanted in size(),
    ) {
        prop_assert_eq!(settings.cpu_overcommit_percent, 100);
        let charges: Vec<Charge> = charges
            .into_iter()
            .map(|(size, resident_mib)| Charge {
                vm_bytes: size.vm_bytes(),
                host_bytes: settings.host_bytes(size),
                resident_bytes: (resident_mib * MIB).min(settings.host_bytes(size)),
                cpus: settings.vcpus_of(size),
            })
            .collect();
        for limits in [settings.away, settings.in_use] {
            prop_assert_eq!(
                admit(&settings, &limits, available_mib * MIB, &charges, wanted),
                admit_before_overcommit(&settings, &limits, available_mib * MIB, &charges, wanted)
            );
        }
        prop_assert_eq!(
            settings.side_by_side(&settings.away, wanted),
            (settings.away.cap_bytes / wanted.vm_bytes()).min(settings.ci_bytes.map_or(u64::MAX, |ci| ci / settings.host_bytes(wanted)))
                .min(u64::from(settings.away.cpus / settings.vcpus_of(wanted)))
                .min(u64::from(settings.max_machines.unwrap_or(u32::MAX))) as u32
        );
    }

    /// With the overcommit off, how busy the host says its cores are changes no claim and no room.
    #[test]
    fn with_the_overcommit_off_a_busy_reading_changes_nothing(
        (settings, _) in overcommitting().prop_filter("off", |(_, percent)| *percent == 100),
        busy in prop::option::of(0..=100u32),
        claims in prop::collection::vec(size(), 0..12),
    ) {
        let run = |busy: Option<u32>| {
            let total = settings.total_bytes;
            let mut budget = Budget::new(settings.clone()).unwrap();
            watch(&mut budget, 0, 60, |reading| {
                reading.available_bytes = total;
                reading.cpu_busy_percent = busy;
            });
            claims
                .iter()
                .map(|size| (budget.free(secs(60)), budget.claim(secs(60), *size).map(|grant| grant.cpus)))
                .collect::<Vec<_>>()
        };
        prop_assert_eq!(run(busy), run(None));
    }

    /// A busier reading never grants more: whatever was claimed, a host whose cores were busier has no more room
    /// for any size, and grants no size the less busy one refuses.
    #[test]
    fn a_busier_reading_never_grants_more(
        (settings, _) in overcommitting(),
        busy in (0..=100u32, 0..=100u32),
        claims in prop::collection::vec(size(), 0..12),
    ) {
        let (less, more) = (busy.0.min(busy.1), busy.0.max(busy.1));
        let total = settings.total_bytes;
        let mut budget = Budget::new(settings).unwrap();
        read_busy(&mut budget, 0, 60, total, Some(less));
        for size in claims {
            if let Ok(grant) = budget.claim(secs(60), size) {
                budget.confirm(grant.slot).unwrap();
            }
        }
        let mut busier = budget.clone();
        read_busy(&mut budget, 61, 61, total, Some(less));
        read_busy(&mut busier, 61, 61, total, Some(more));
        let (room, busier_room) = (budget.free(secs(61)), busier.free(secs(61)));
        for size in Size::ALL {
            prop_assert!(busier_room.of(size) <= room.of(size), "{:?}: {} at {}%, {} at {}%", size, busier_room.of(size), more, room.of(size), less);
            prop_assert!(busier.fits(secs(61), size).is_err() || budget.fits(secs(61), size).is_ok());
        }
    }

    /// With the overcommit on, the vCPUs never add up past their share of the CPUs, no machine has more than the
    /// CPUs, and a sum past the CPUs is granted exactly while the busy cores, with every vCPU of the machines the
    /// reading cannot show yet (granted less than its window before) and of the new one counted as half a busy core, stay within the
    /// share the owner allows.
    #[test]
    fn the_overcommit_never_books_past_its_share_nor_past_the_spare_cores(
        (settings, percent) in overcommitting(),
        busy in prop::option::of(0..=100u32),
        claims in prop::collection::vec((size(), 0..=15u64), 0..16),
    ) {
        let total = settings.total_bytes;
        let cpus = settings.away.cpus;
        let booked = u64::from(cpus) * u64::from(percent) / 100;
        let mut budget = Budget::new(settings.clone()).unwrap();
        let read = |budget: &mut Budget, from, to| read_busy(budget, from, to, total, busy);
        read(&mut budget, 0, 60);
        let mut at = 60;
        // When each granted machine began, and its vCPUs.
        let mut began: Vec<(u64, u32)> = Vec::new();
        for (size, gap) in claims {
            if gap > 0 {
                read(&mut budget, at + 1, at + gap);
                at += gap;
            }
            let before = budget.cpus_committed();
            let cpus_of = settings.vcpus_of(size);
            let unshown: u32 = began
                .iter()
                .filter(|(then, _)| (at - then) * 1000 < CPU_WINDOW.0)
                .map(|(_, cpus)| cpus)
                .sum();
            let spare = busy.is_some_and(|busy| {
                // Half a busy core for each vCPU the reading cannot show yet.
                u64::from(settings.cores) * u64::from(busy) + u64::from(unshown + cpus_of) * 50
                    <= u64::from(cpus) * u64::from(settings.overcommit_busy_percent)
            });
            let granted = budget.claim(secs(at), size);
            match &granted {
                Ok(grant) => {
                    budget.confirm(grant.slot).unwrap();
                    began.push((at, grant.cpus));
                    let after = before + grant.cpus;
                    prop_assert!(grant.cpus <= cpus, "{} vCPUs on {} CPUs", grant.cpus, cpus);
                    prop_assert!(u64::from(after) <= booked, "{} booked of {}", after, booked);
                    prop_assert!(after <= cpus || spare, "{} past {} CPUs on busy cores", after, cpus);
                }
                Err(Refusal::CpusBusy { busy_percent }) => {
                    prop_assert_eq!(*busy_percent, busy);
                    prop_assert!(before + cpus_of > cpus && !spare, "refused with cores to spare");
                }
                Err(_) => {}
            }
            prop_assert_eq!(budget.cpus_committed(), before + granted.map_or(0, |grant| grant.cpus));
        }
    }
}

proptest! {
    /// The CPU wait rule (`Settings::overcommit_wait_percent`) only ever adds a refusal of its own to what the
    /// budget decides without it: a twin of the budget that hears no wait admits everything it admits; it refuses
    /// for the wait only past the CPUs, on a host that overcommits, with a figure from readings of the last 30 s over
    /// the limit, or over the reopen figure 5 points under it while it closed the host; it never admits what the
    /// rule without that band refuses, a start past the CPUs on a figure over the limit; and wherever room, the busy
    /// share and a wait at or under the reopen figure allow a machine, it starts. A deploy is never held to the wait:
    /// it decides as its twin does whatever the figure. A host that books 1:1 decides as its twin does, room and all.
    #[test]
    fn the_wait_rule_only_refuses_past_the_cpus_on_a_fresh_wait_over_its_limit(
        (settings, _) in overcommitting(),
        limit in 10..=100u32,
        busy in prop::option::of(0..=100u32),
        steps in prop::collection::vec(
            (
                any_size(),
                0..=40u64,
                prop::collection::vec((0..16usize, 0..=12_000u32, 0..=60u64), 0..8),
            ),
            0..16,
        ),
    ) {
        let mut settings = settings;
        settings.overcommit_wait_percent = limit;
        let total = settings.total_bytes;
        let cpus = settings.away.cpus;
        let overcommits = settings.overcommits();
        let mut heard = Budget::new(settings.clone()).unwrap();
        let mut deaf = Budget::new(settings.clone()).unwrap();
        for budget in [&mut heard, &mut deaf] {
            read_busy(budget, 0, 60, total, busy);
        }
        let mut at = 60;
        let mut slots = Vec::new();
        for (size, gap, readings) in steps {
            if gap > 0 {
                for budget in [&mut heard, &mut deaf] {
                    read_busy(budget, at + 1, at + gap, total, busy);
                }
                at += gap;
            }
            for (which, share, age) in readings {
                if let Some(&slot) = slots.get(which % slots.len().max(1)) {
                    heard.cpu_wait(slot, Millis::secs(at.saturating_sub(age)), share).unwrap();
                }
            }
            let now = secs(at);
            let wait = heard.host_cpu_wait(now.elapsed);
            prop_assert!(wait.is_none_or(|wait| wait <= 10_000));
            if !overcommits {
                prop_assert_eq!(heard.free(now), deaf.free(now));
                prop_assert_eq!(heard.status(now).cpu_wait, None);
            }
            let past = heard.cpus_committed() + settings.vcpus_of(size) > cpus;
            let reopen = limit.saturating_sub(CPU_WAIT_REOPEN);
            if !overcommits || !past || size.is_deploy() || wait.is_none_or(|wait| wait <= reopen * 100) {
                prop_assert_eq!(heard.fits(now, size), deaf.fits(now, size));
            }
            let without = deaf.fits(now, size);
            match heard.claim(now, size) {
                Ok(grant) => {
                    prop_assert_eq!(without, Ok(()), "admitted what the rules without the wait refuse");
                    prop_assert!(
                        !(overcommits && past) || size.is_deploy() || wait.is_none_or(|wait| wait <= limit * 100),
                        "admitted past the CPUs on a wait over the limit"
                    );
                    heard.confirm(grant.slot).unwrap();
                    let twin = deaf.claim(now, size).unwrap();
                    prop_assert_eq!(twin.slot, grant.slot);
                    deaf.confirm(twin.slot).unwrap();
                    slots.push(grant.slot);
                }
                Err(Refusal::CpusWaiting { wait: seen, limit_percent }) => {
                    prop_assert!(overcommits && past, "refused for the wait on or under the CPUs");
                    prop_assert!(!size.is_deploy(), "a deploy refused for the wait");
                    prop_assert!(limit_percent == limit || limit_percent == reopen, "{} of {}", limit_percent, limit);
                    prop_assert_eq!(Some(seen), wait, "refused on a figure no fresh reading gives");
                    prop_assert!(seen > limit_percent * 100);
                    prop_assert_eq!(without, Ok(()), "the wait took the place of another refusal");
                }
                Err(why) => {
                    prop_assert_eq!(without, Err(why));
                }
            }
            prop_assert_eq!(heard.cpus_committed(), deaf.cpus_committed());
        }
    }

    /// Readings older than [`CPU_WAIT_FRESH`] are no word at all, whatever they say, and the figure is never more
    /// than the most any fresh reading said.
    #[test]
    fn old_readings_say_nothing_and_the_figure_stays_within_the_readings(
        machines in 1..8usize,
        readings in prop::collection::vec((0..8usize, 0..=12_000u32, 0..=90u64), 0..32),
    ) {
        let mut vcpus = [None; 4];
        vcpus[Size::G2.index()] = Some(2);
        let settings = Settings::for_headless(HostFacts { total_bytes: 64 * GIB, cores: 16 }, 0)
            .limited(&Limits { ci_cpus: Some(16), vcpus, cpu_overcommit_percent: Some(200), ..Limits::default() })
            .unwrap();
        let mut budget = Budget::new(settings).unwrap();
        read_busy(&mut budget, 0, 60, 64 * GIB, Some(0));
        let slots: Vec<_> = (0..machines)
            .map(|_| {
                let grant = budget.claim(secs(60), Size::G2).unwrap();
                budget.confirm(grant.slot).unwrap();
                grant.slot
            })
            .collect();
        let now = 200u64;
        let mut fresh_most = None::<u32>;
        for (which, share, age) in readings {
            if age <= CPU_WAIT_FRESH.0 / 1000 {
                fresh_most = fresh_most.max(Some(share.min(10_000)));
            }
            budget.cpu_wait(slots[which % machines], Millis::secs(now - age), share).unwrap();
        }
        let figure = budget.host_cpu_wait(Millis::secs(now));
        prop_assert!(fresh_most.is_some() || figure.is_none(), "{:?} from no fresh reading", figure);
        if let (Some(figure), Some(most)) = (figure, fresh_most) {
            prop_assert!(figure <= most, "{} over the most a fresh reading said, {}", figure, most);
        }
        let later = budget.host_cpu_wait(Millis::secs(now + CPU_WAIT_FRESH.0 / 1000 + 1));
        prop_assert_eq!(later, None, "every reading is past 30 s by then");
    }
}
