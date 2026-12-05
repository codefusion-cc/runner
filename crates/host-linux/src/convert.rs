use cf_budget::{Battery, HostError, HostReading, Millis, Now, Pressure, Thermal};

use crate::parse::{CpuTicks, Meminfo, Psi, Swap};

/// What Linux answered, before anything is made of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Raw {
    /// `/proc/meminfo`. zram counts as swap.
    pub memory: Meminfo,
    /// `pswpout` of `/proc/vmstat`: pages written to swap since the host started, to zram too.
    pub swapouts: u64,
    /// The swap areas of `/proc/swaps`; `None` when it could not be read or said something else.
    pub swaps: Option<Vec<Swap>>,
    /// `/proc/pressure/memory`; `None` on a kernel without pressure stall information (built without it, or with
    /// it off by default and no `psi=1`). Never zeros in its place: an absent signal is not a calm one.
    pub memory_pressure: Option<Psi>,
    /// The thermal zones that are on, with what the kernel says of their temperatures.
    pub zones: Vec<Zone>,
    /// The power supplies the kernel knows (`/sys/class/power_supply`).
    pub supplies: Vec<Supply>,
    /// `statvfs` of the state folder: blocks an unprivileged process may use, in bytes.
    pub disk_free_bytes: u64,
}

/// One thermal zone (`/sys/class/thermal/thermal_zone*`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Zone {
    /// Its `type`, such as `soc-thermal`.
    pub name: String,
    /// Its temperature, in thousandths of a degree Celsius.
    pub millidegrees: i32,
    /// Its trip points: where the kernel starts a fan, holds the CPUs back, or shuts the host down.
    pub trips: Vec<Trip>,
}

/// A trip point of a thermal zone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Trip {
    /// What the kernel does there.
    pub kind: TripKind,
    /// Where, in thousandths of a degree Celsius.
    pub millidegrees: i32,
}

/// What the kernel does at a trip point (`trip_point_*_type`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TripKind {
    /// `active`: a fan runs.
    Active,
    /// `passive`: the CPUs are held back. An RK3588 has one at 85 C, and one at 60 C where its power allocator
    /// starts to watch.
    Passive,
    /// `hot`: the platform is told it is about to overheat.
    Hot,
    /// `critical`: the kernel shuts the host down.
    Critical,
}

impl TripKind {
    /// The kind a `trip_point_*_type` file names.
    pub fn named(name: &str) -> Option<TripKind> {
        match name.trim() {
            "active" => Some(TripKind::Active),
            "passive" => Some(TripKind::Passive),
            "hot" => Some(TripKind::Hot),
            "critical" => Some(TripKind::Critical),
            _ => None,
        }
    }
}

/// One power supply of the host (`/sys/class/power_supply/*`). One whose `scope` is `Device`, such as a wireless
/// mouse's battery, powers that device and not the host, and is never read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Supply {
    /// Its folder's name, such as `BAT0` or `AC`.
    pub name: String,
    /// Whether its `type` is `Battery`. Every other type (`Mains`, `USB`, `UPS`, ...) powers the host from outside.
    pub battery: bool,
    /// `online` of an outside supply: whether it powers the host now.
    pub online: Option<bool>,
    /// `present` of a battery: `false` for an empty battery bay.
    pub present: Option<bool>,
    /// `status` of a battery: `Charging`, `Discharging`, `Not charging`, `Full` or `Unknown`.
    pub status: Option<String>,
    /// `capacity` of a battery: its charge, 0 to 100.
    pub capacity: Option<u32>,
}

/// From this share of time with some task stalled on memory over 10 s (PSI `some avg10`, in hundredths of a
/// percent), memory counts as under pressure: the kernel reclaims or swaps in in the way of programs a tenth of
/// the time. Like macOS's warning, it closes new slots, and with swap growing fast it stops a job.
pub(crate) const PRESSURE_WARNING: u32 = 10_00;

/// From this share of time with every task stalled on memory at once (PSI `full avg10`), memory counts as
/// critical: the host does a fifth less work than it could. Like macOS's critical level, it stops a job when it
/// lasts ([`Settings::critical_for`](cf_budget::Settings::critical_for)). Well under the 50% to 60% at which
/// systemd-oomd stops whole programs.
pub(crate) const PRESSURE_CRITICAL: u32 = 20_00;

/// The budget's pressure level from PSI. Without PSI it is [`Pressure::Normal`]: the budget then decides from
/// `MemAvailable` against its floor and from swap-outs, which close new slots alone, and stops no job for memory.
pub fn pressure_of(psi: Option<Psi>) -> Pressure {
    match psi {
        Some(psi) if psi.full >= PRESSURE_CRITICAL => Pressure::Critical,
        Some(psi) if psi.some >= PRESSURE_WARNING => Pressure::Warning,
        _ => Pressure::Normal,
    }
}

/// The budget's thermal state from the zones: the hottest zone's, by its own trip points.
///
/// - Critical: at or over a `hot` or `critical` trip, where the kernel is about to shut the host down.
/// - Serious: at or over the zone's highest `passive` trip, where the kernel holds the CPUs back. This closes
///   new slots.
/// - Fair: at or over an `active` trip or a lower `passive` one: a fan runs, or the kernel starts to watch.
/// - Nominal: under all of them, and for a zone without trips. A host without thermal zones (a virtual machine,
///   some boards) is Nominal: the kernel's own protection still holds there.
///
/// Trips at or under 0 C are left out: firmware writes those for a trip it does not use.
pub fn thermal_of(zones: &[Zone]) -> Thermal {
    zones
        .iter()
        .map(|zone| {
            let at = |kinds: &'static [TripKind]| {
                zone.trips
                    .iter()
                    .filter(|trip| trip.millidegrees > 0 && kinds.contains(&trip.kind))
                    .map(|trip| trip.millidegrees)
            };
            let reached = |threshold: Option<i32>| threshold.is_some_and(|at| zone.millidegrees >= at);
            if reached(at(&[TripKind::Hot, TripKind::Critical]).min()) {
                Thermal::Critical
            } else if reached(at(&[TripKind::Passive]).max()) {
                Thermal::Serious
            } else if reached(at(&[TripKind::Active, TripKind::Passive]).min()) {
                Thermal::Fair
            } else {
                Thermal::Nominal
            }
        })
        .max()
        .unwrap_or(Thermal::Nominal)
}

/// The batteries that power the host, by name.
fn batteries(supplies: &[Supply]) -> impl Iterator<Item = &Supply> {
    supplies
        .iter()
        .filter(|supply| supply.battery && supply.present != Some(false))
}

/// Whether the host runs on its battery.
///
/// A host without a battery runs on the mains, whatever its supplies say: a board on a USB-C supply has no
/// battery to run on. With a battery, an outside supply that is online means the mains; outside supplies that are
/// all offline mean the battery. With no word from an outside supply, a battery that charges, is full or is not
/// charging means the mains, and any other state (discharging, unknown, none) the battery, the cautious side.
pub(crate) fn on_battery_of(supplies: &[Supply]) -> bool {
    if batteries(supplies).next().is_none() {
        return false;
    }
    // Any outside supply online wins over one offline, which wins over none that says: None < false < true.
    let outside = supplies
        .iter()
        .filter(|supply| !supply.battery)
        .map(|supply| supply.online)
        .max()
        .flatten();
    if let Some(online) = outside {
        return !online;
    }
    let mut states = batteries(supplies).map(|battery| battery.status.as_deref());
    !states.all(|status| matches!(status, Some("Charging" | "Full" | "Not charging")))
}

/// The host's battery for the console's page: the first battery by name that says its charge. `None` on a host
/// without a battery, which is not a battery at 0%.
pub(crate) fn battery_of(supplies: &[Supply]) -> Option<Battery> {
    let (battery, percent) = batteries(supplies)
        .filter_map(|battery| Some((battery, battery.capacity.filter(|percent| *percent <= 100)?)))
        .min_by(|(one, _), (other, _)| one.name.cmp(&other.name))?;
    Some(Battery {
        on_battery: on_battery_of(supplies),
        percent,
        charging: battery.status.as_deref() == Some("Charging"),
    })
}

/// The swap-outs the budget watches, of which only a change matters. Pages that go to zram stay in memory,
/// compressed: on a host with zram they are not swapping, and PSI's memory pressure says when memory is short.
///
/// - Without zram, or when `/proc/swaps` could not be read: `pswpout`, every page written to swap.
/// - With zram: what is in use on the swap areas that are not zram, in bytes, which moves when pages go to the
///   disk or come back from it. `pswpout` does not say which area a page went to. With zram alone it stays 0.
pub fn swapouts_of(pswpout: u64, swaps: Option<&[Swap]>) -> u64 {
    match swaps {
        Some(swaps) if swaps.iter().any(|swap| swap.zram) => swaps
            .iter()
            .filter(|swap| !swap.zram)
            .fold(0, |sum, swap| sum.saturating_add(swap.used_bytes)),
        _ => pswpout,
    }
}

/// The budget's reading from Linux's answers. An answer that cannot be right is an error and closes the host; it
/// is never guessed at.
///
/// Every field, and what it means on Linux:
///
/// - `available_bytes`: `MemAvailable`, never more than `MemTotal`.
/// - `pressure`: PSI's memory pressure ([`pressure_of`]), Normal on a kernel without PSI.
/// - `swap_used_bytes`: `SwapTotal` less `SwapFree`.
/// - `swapouts`: what was written to swap on a disk ([`swapouts_of`]). The budget counts the host as swapping for
///   30 s after it moved between two readings.
/// - `idle`: zero. Linux has no person's idle time for a service to read, and a headless host has no person;
///   such a host is [`Mode::Dedicated`](cf_budget::Mode::Dedicated), where the budget never reads it. On a
///   workstation zero counts the person as there, the cautious side, as on a Mac whose idle time is not known.
/// - `thermal`: the hottest zone by its trip points ([`thermal_of`]).
/// - `on_battery`: [`on_battery_of`]; false on a host without a battery.
/// - `disk_free_bytes`: `statvfs` of the state folder.
pub fn reading(at: Now, raw: &Raw) -> Result<HostReading, HostError> {
    let memory = &raw.memory;
    if memory.available_bytes > memory.total_bytes {
        return Err(HostError::Implausible {
            what: "MemAvailable",
            value: format!("{} bytes of {}", memory.available_bytes, memory.total_bytes),
        });
    }
    let Some(swap_used_bytes) = memory.swap_total_bytes.checked_sub(memory.swap_free_bytes) else {
        return Err(HostError::Implausible {
            what: "SwapFree",
            value: format!("{} bytes of {}", memory.swap_free_bytes, memory.swap_total_bytes),
        });
    };
    Ok(HostReading {
        at,
        available_bytes: memory.available_bytes,
        pressure: pressure_of(raw.memory_pressure),
        swap_used_bytes,
        swapouts: swapouts_of(raw.swapouts, raw.swaps.as_deref()),
        idle: Millis::ZERO,
        thermal: thermal_of(&raw.zones),
        on_battery: on_battery_of(&raw.supplies),
        disk_free_bytes: raw.disk_free_bytes,
        disk_reclaimable_bytes: 0,
        cpu_busy_percent: None,
    })
}

/// The span [`CpuWindow`] measures how busy the cores were over: [`cf_budget::CPU_WINDOW`].
pub const CPU_WINDOW: Millis = cf_budget::CPU_WINDOW;

/// How busy the cores were over the last [`CPU_WINDOW`], from counts of `/proc/stat` taken at each reading
/// ([`HostReading::cpu_busy_percent`](cf_budget::HostReading::cpu_busy_percent)). Unknown until the counts span at
/// least half the window, again after a gap in them longer than the window (the host did not read, or `/proc/stat`
/// would not say), and whenever the newest count is missing.
#[derive(Clone, Debug, Default)]
pub struct CpuWindow {
    counts: std::collections::VecDeque<(Millis, CpuTicks)>,
}

impl CpuWindow {
    /// Takes the count read at `at` (`None` when Linux would not say) and answers the busy share over the window,
    /// in whole percent rounded up.
    pub fn see(&mut self, at: Millis, ticks: Option<CpuTicks>) -> Option<u32> {
        while self
            .counts
            .front()
            .is_some_and(|(then, _)| at.since(*then) > CPU_WINDOW || *then > at)
        {
            self.counts.pop_front();
        }
        let ticks = ticks?;
        self.counts.push_back((at, ticks));
        let (first, before) = *self.counts.front()?;
        if at.since(first) < Millis(CPU_WINDOW.0 / 2) {
            return None;
        }
        // In whole ticks, so an exact share stays itself: 7 of 100 is 7, where 7.000000000000001 rounded up was 8.
        let busy = ticks.busy.checked_sub(before.busy)?;
        let all = busy
            .checked_add(ticks.idle.checked_sub(before.idle)?)
            .filter(|all| *all > 0)?;
        let percent = (u128::from(busy) * 100).div_ceil(u128::from(all));
        Some(u32::try_from(percent.min(100)).unwrap_or(100))
    }
}

/// The share of the CPUs' time that was not idle between two counts of
/// [`LinuxHost::cpu_ticks`](crate::LinuxHost::cpu_ticks), in percent; `None` when no time passed between them or a
/// count went back (the host started again).
pub fn cpu_percent(before: CpuTicks, now: CpuTicks) -> Option<f64> {
    let busy = now.busy.checked_sub(before.busy)?;
    let idle = now.idle.checked_sub(before.idle)?;
    let all = busy.checked_add(idle).filter(|all| *all > 0)?;
    #[allow(clippy::cast_precision_loss)]
    Some(busy as f64 / all as f64 * 100.0)
}
