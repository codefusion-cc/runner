//! The CPU wait rule of the overcommit (`Settings::overcommit_wait_percent`): on a host that books more vCPUs than its
//! CPUs, a machine that takes the sum past them starts only while the running machines' vCPUs waited for the host's
//! CPUs no more than the owner allows, as `Budget::host_cpu_wait` combines their readings. Every number of a wait is
//! in hundredths of a percent, as the pressure files give it: 4000 is 40%.

mod common;

use Size::G2;
use cf_budget::{
    Assigned, Budget, CPU_WAIT_FRESH, CPU_WAIT_REOPEN, CPU_WAIT_SETTLE, CPU_WINDOW, GIB, HostFacts, Limits,
    Millis, Refusal, Settings, SettingsError, Size, SlotId,
};
use common::*;

/// A host whose memory never decides: 64 GB, 8 cores, all of them for CI, a cf-2g of 2 vCPUs, the vCPUs booked up to
/// `overcommit` percent of the CPUs and the wait limit `wait` (the default when `None`).
fn host(overcommit: u32, wait: Option<u32>) -> Settings {
    let mut vcpus = [None; 4];
    vcpus[G2.index()] = Some(2);
    Settings::for_headless(
        HostFacts {
            total_bytes: 64 * GIB,
            cores: 8,
        },
        0,
    )
    .limited(&Limits {
        ci_cpus: Some(8),
        vcpus,
        cpu_overcommit_percent: Some(overcommit),
        overcommit_wait_percent: wait,
        ..Limits::default()
    })
    .expect("settings the budget takes")
}

/// A budget on an idle host (0% busy) with `machines` cf-2g machines granted at 60 s, and readings up to `at`.
struct Rig {
    budget: Budget,
    slots: Vec<SlotId>,
    at: u64,
}

impl Rig {
    fn new(settings: Settings, machines: usize) -> Rig {
        let total = settings.total_bytes;
        let mut budget = Budget::new(settings).expect("settings");
        read_busy(&mut budget, 0, 60, total, Some(0));
        let slots = (0..machines)
            .map(|_| {
                let grant = budget.claim(secs(60), G2).expect("on its CPUs, a cf-2g starts");
                budget.confirm(grant.slot).expect("granted");
                grant.slot
            })
            .collect();
        let mut rig = Rig {
            budget,
            slots,
            at: 60,
        };
        rig.pass(40);
        rig
    }

    /// Host readings, one a second, for `seconds` more.
    fn pass(&mut self, seconds: u64) {
        let total = self.budget.settings().total_bytes;
        read_busy(&mut self.budget, self.at + 1, self.at + seconds, total, Some(0));
        self.at += seconds;
    }

    /// Machine `i` read `share` at `seconds_ago` before now.
    fn says(&mut self, i: usize, seconds_ago: u64, share: u32) {
        let at = Millis::secs(self.at - seconds_ago);
        self.budget
            .cpu_wait(self.slots[i], at, share)
            .expect("a slot it holds");
    }

    /// Machines `which` read `share` now.
    fn now_say(&mut self, which: std::ops::Range<usize>, share: u32) {
        for i in which {
            self.says(i, 0, share);
        }
    }

    /// Host readings, idle, from the next second to `seconds` from now; the assigned jobs that started, with the
    /// second.
    fn look(&mut self, seconds: u64) -> Vec<(u64, cf_budget::Grant)> {
        let total = self.budget.settings().total_bytes;
        let started = watch(&mut self.budget, self.at + 1, self.at + seconds, |reading| {
            reading.available_bytes = total;
            reading.cpu_busy_percent = Some(0);
        });
        self.at += seconds;
        started
    }

    /// Every machine read `share` now and 10 s ago, as a vm-host publishes.
    fn all_say(&mut self, share: u32) {
        for i in 0..self.slots.len() {
            self.says(i, 10, share);
            self.says(i, 0, share);
        }
    }

    /// One more cf-2g now: its vCPUs, or why not.
    fn one_more(&mut self) -> Result<u32, Refusal> {
        let granted = self.budget.claim(secs(self.at), G2);
        granted.map(|grant| {
            self.budget.confirm(grant.slot).expect("granted");
            self.slots.push(grant.slot);
            grant.cpus
        })
    }

    fn wait(&self) -> Option<u32> {
        self.budget.host_cpu_wait(Millis::secs(self.at))
    }

    /// Every machine reads `share` three times, a second apart, each followed by a reading of the host, until the
    /// figure is `share`; the budget has read the host since.
    fn settle(&mut self, share: u32) {
        for _ in 0..3 {
            self.pass(1);
            self.now_say(0..self.slots.len(), share);
        }
        self.pass(1);
        assert_eq!(self.wait(), Some(share));
    }

    /// Whether one more cf-2g would start now, or why not.
    fn fits(&self) -> Result<(), Refusal> {
        self.budget.fits(secs(self.at), G2)
    }

    /// The wait limit in force, as the status says it.
    fn limit(&self) -> u32 {
        self.budget.status(secs(self.at)).cpu_wait_limit_percent
    }
}

fn waiting(wait: u32, limit_percent: u32) -> Result<u32, Refusal> {
    Err(Refusal::CpusWaiting { wait, limit_percent })
}

#[test]
fn past_the_cpus_a_machine_starts_up_to_the_limit_and_not_over_it() {
    let settings = host(200, None);
    assert_eq!(settings.overcommit_wait_percent, 40, "the default");
    for (share, fifth) in [
        (0, Ok(2)),
        (3900, Ok(2)),
        (4000, Ok(2)),
        (4001, waiting(4001, 40)),
        (4100, waiting(4100, 40)),
        (10_000, waiting(10_000, 40)),
    ] {
        // Four cf-2g are the 8 CPUs; the fifth goes past them.
        let mut rig = Rig::new(settings.clone(), 4);
        rig.all_say(share);
        assert_eq!(rig.wait(), Some(share));
        assert_eq!(rig.one_more(), fifth, "{share}");
    }
    assert_eq!(
        Refusal::CpusWaiting {
            wait: 4100,
            limit_percent: 40
        }
        .name(),
        "cpus-waiting"
    );
}

#[test]
fn the_limit_is_the_owners_from_10_to_100_where_it_stops_nothing() {
    for (limit, share, fifth) in [
        (10, 1000, Ok(2)),
        (10, 1001, waiting(1001, 10)),
        (100, 9999, Ok(2)),
        (100, 10_000, Ok(2)),
        // A reading past 100% cannot be: it counts as 100%, which stops nothing at 100.
        (100, 50_000, Ok(2)),
    ] {
        let mut rig = Rig::new(host(200, Some(limit)), 4);
        rig.all_say(share);
        assert_eq!(rig.one_more(), fifth, "{limit}% at {share}");
    }
}

#[test]
fn a_limit_outside_10_to_100_is_refused() {
    for percent in [0, 1, 9, 101, 1000, u32::MAX] {
        let refused = Settings::for_headless(
            HostFacts {
                total_bytes: 64 * GIB,
                cores: 8,
            },
            0,
        )
        .limited(&Limits {
            overcommit_wait_percent: Some(percent),
            ..Limits::default()
        });
        assert_eq!(
            refused,
            Err(SettingsError::OvercommitWait { percent, least: 10 }),
            "{percent}"
        );
    }
    for percent in [10, 45, 100] {
        assert_eq!(host(200, Some(percent)).overcommit_wait_percent, percent);
    }
}

#[test]
fn the_busy_rule_still_bounds_a_start_whatever_the_wait() {
    // 8 CPUs at 90%: a fifth cf-2g, half a busy core a vCPU, starts up to 77% busy. Busier, the wait does not matter.
    let mut rig = Rig::new(host(200, None), 4);
    let total = rig.budget.settings().total_bytes;
    read_busy(&mut rig.budget, rig.at + 1, rig.at + 1, total, Some(80));
    rig.at += 1;
    rig.all_say(0);
    assert_eq!(
        rig.one_more(),
        Err(Refusal::CpusBusy {
            busy_percent: Some(80)
        })
    );
}

#[test]
fn with_no_machine_there_is_no_wait_and_nothing_is_stopped() {
    let mut rig = Rig::new(host(200, None), 4);
    rig.all_say(9000);
    assert_eq!(rig.one_more(), waiting(9000, 40));
    // Every machine ends: what they read goes with them.
    for slot in rig.slots.drain(..) {
        rig.budget.release(slot).expect("held");
    }
    assert_eq!(rig.wait(), None);
    assert_eq!(rig.budget.status(secs(rig.at)).cpu_wait, None);
    for _ in 0..5 {
        assert_eq!(rig.one_more(), Ok(2));
    }
}

#[test]
fn one_machine_alone_counts_with_the_mean_of_its_readings() {
    let mut rig = Rig::new(host(200, None), 1);
    rig.says(0, 20, 9000);
    rig.says(0, 10, 3000);
    rig.says(0, 0, 3000);
    assert_eq!(rig.wait(), Some(5000));
}

#[test]
fn a_single_noisy_reading_of_one_small_machine_does_not_close_an_idle_host() {
    let mut rig = Rig::new(host(200, None), 4);
    // Three machines read nothing; one read all of its time waiting once.
    for i in 1..4 {
        rig.says(i, 10, 0);
        rig.says(i, 0, 0);
    }
    rig.says(0, 0, 10_000);
    assert_eq!(rig.wait(), Some(0), "one reading of a machine is no word yet");
    // Its second reading is calm: its mean, weighed by its 2 of 8 vCPUs, is 12.5%.
    rig.pass(10);
    rig.says(0, 0, 0);
    rig.now_say(1..4, 0);
    assert_eq!(rig.wait(), Some(1250));
    assert_eq!(rig.one_more(), Ok(2));
}

#[test]
fn machines_are_weighed_by_their_vcpus() {
    let mut rig = Rig::new(host(200, None), 4);
    // 9000 on 6 vCPUs, 0 on 2: 67.5%.
    for i in 0..3 {
        rig.says(i, 10, 9000);
        rig.says(i, 0, 9000);
    }
    rig.says(3, 10, 0);
    rig.says(3, 0, 0);
    assert_eq!(rig.wait(), Some(6750));
}

#[test]
fn readings_from_fewer_than_half_the_vcpus_are_no_word() {
    let mut rig = Rig::new(host(200, None), 4);
    rig.says(0, 10, 9000);
    rig.says(0, 0, 9000);
    assert_eq!(rig.wait(), None, "2 of 8 vCPUs said");
    assert_eq!(rig.one_more(), Ok(2), "missing readings stop nothing");

    let mut rig = Rig::new(host(200, None), 4);
    for i in 0..2 {
        rig.says(i, 10, 9000);
        rig.says(i, 0, 9000);
    }
    assert_eq!(rig.wait(), Some(9000), "4 of 8 vCPUs said");
    assert_eq!(rig.one_more(), waiting(9000, 40));
}

#[test]
fn a_reading_older_than_30_seconds_is_no_word() {
    assert_eq!(CPU_WAIT_FRESH, Millis::secs(30));
    let mut rig = Rig::new(host(200, None), 4);
    // Readings from after the machines' first 20 s.
    rig.pass(20);
    for i in 0..4 {
        rig.says(i, 30, 9000);
        rig.says(i, 20, 9000);
    }
    assert_eq!(rig.one_more(), waiting(9000, 40), "30 s old still counts");
    rig.pass(1);
    assert_eq!(rig.wait(), None, "31 s old does not");
    assert_eq!(rig.one_more(), Ok(2));
}

#[test]
fn the_same_reading_told_again_or_an_older_one_changes_nothing() {
    let mut rig = Rig::new(host(200, None), 1);
    rig.says(0, 10, 2000);
    rig.says(0, 0, 4000);
    // A look that finds the state the vm-host published before, and one older than the newest.
    rig.says(0, 0, 4000);
    rig.says(0, 5, 9000);
    rig.says(0, 0, 9000);
    assert_eq!(rig.wait(), Some(3000));
}

#[test]
fn a_young_machine_and_what_it_read_while_young_are_left_out() {
    let mut rig = Rig::new(host(200, None), 4);
    rig.all_say(0);
    assert_eq!(rig.one_more(), Ok(2));
    // The fifth machine, granted now, waits for the cores as it boots: it is not counted, nor in the vCPUs that must
    // say.
    let young = 4;
    rig.pass(8);
    rig.says(young, 8, 10_000);
    rig.says(young, 0, 10_000);
    rig.now_say(0..4, 0);
    assert_eq!(rig.wait(), Some(0));
    // Past its window it is among the vCPUs, but what it reads in its first 20 s still is its boot's.
    assert_eq!(
        (CPU_WINDOW, CPU_WAIT_SETTLE),
        (Millis::secs(10), Millis::secs(20))
    );
    rig.pass(4);
    rig.says(young, 0, 10_000);
    assert_eq!(rig.wait(), Some(0));
    // At 20 s its readings count, once it has two.
    rig.pass(8);
    rig.says(young, 0, 10_000);
    rig.now_say(0..4, 0);
    assert_eq!(rig.wait(), Some(0), "one reading of its own");
    rig.pass(10);
    rig.says(young, 0, 10_000);
    rig.now_say(0..4, 0);
    assert_eq!(rig.wait(), Some(2000), "its 2 of 10 vCPUs");
}

#[test]
fn at_or_under_the_cpus_the_wait_stops_nothing() {
    // Three cf-2g of 6 vCPUs waited all their time: a fourth takes the sum to 8 of 8 and starts.
    let mut rig = Rig::new(host(200, None), 3);
    rig.all_say(10_000);
    assert_eq!(rig.one_more(), Ok(2));
    rig.pass(1);
    rig.all_say(10_000);
    // The host read the wait over the limit: closed, it opens again at 35%.
    assert_eq!(rig.one_more(), waiting(10_000, 35), "the fifth goes past them");
}

#[test]
fn a_host_that_books_1_to_1_decides_as_before_whatever_the_wait() {
    let run = |share: Option<u32>| {
        let mut rig = Rig::new(host(100, None), 4);
        if let Some(share) = share {
            rig.all_say(share);
        }
        (
            rig.one_more(),
            rig.budget.free(secs(rig.at)),
            rig.budget.status(secs(rig.at)).cpu_wait,
        )
    };
    let before = run(None);
    assert_eq!(before.0, Err(Refusal::Cpus { cap: 8, committed: 8 }));
    assert_eq!(run(Some(10_000)), before);
    assert_eq!(run(Some(0)), before);
}

#[test]
fn a_job_that_waits_for_the_wait_starts_at_the_next_look_once_it_falls() {
    let mut rig = Rig::new(host(200, None), 4);
    rig.all_say(6000);
    let (slot, why) = waits(rig.budget.assign(secs(rig.at), G2));
    assert_eq!(
        why,
        Refusal::CpusWaiting {
            wait: 6000,
            limit_percent: 40
        }
    );
    // It keeps its place and holds the host for nobody: what it waits for is not what our machines hold.
    let status = rig.budget.status(secs(rig.at));
    assert_eq!(status.waiting[0].why, Some(why));
    assert_eq!(status.cpu_wait, Some(6000), "the figure the rule used");
    assert!(
        !matches!(status.closed_by, Some(Refusal::AssignedFirst { .. })),
        "{:?}",
        status.closed_by
    );
    // The machines read less now: the mean of 60%, 60% and 0 is 40%, at the limit but not 5 points under it, so the
    // host the wait closed stays closed.
    rig.pass(10);
    rig.now_say(0..4, 0);
    assert_eq!(rig.wait(), Some(4000));
    assert!(rig.look(1).is_empty(), "closed down to 35%");
    // At 20% the next reading of the host starts it.
    rig.pass(9);
    rig.now_say(0..4, 0);
    assert_eq!(rig.wait(), Some(2000));
    let next = rig.at + 1;
    let started = rig.look(1);
    assert_eq!(started.len(), 1, "it starts at the next look");
    assert_eq!((started[0].0, started[0].1.slot), (next, slot));
}

#[test]
fn a_job_that_waits_starts_once_the_machines_fall_silent_or_end() {
    // Silent: their readings grow old, and the first look at which each machine has fewer than two of the last 30 s
    // starts the job, with no new event.
    let mut rig = Rig::new(host(200, None), 4);
    rig.all_say(9000);
    let (slot, _) = waits(rig.budget.assign(secs(rig.at), G2));
    let said_at = rig.at;
    let started = rig.look(40);
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].1.slot, slot);
    assert_eq!(
        started[0].0,
        said_at + 21,
        "the older reading of each is past 30 s"
    );

    // Ended: the job starts at the next look.
    let mut rig = Rig::new(host(200, None), 4);
    rig.all_say(9000);
    let (slot, _) = waits(rig.budget.assign(secs(rig.at), G2));
    let gone = rig.slots.pop().expect("a machine");
    rig.budget.release(gone).expect("held");
    let started = rig.look(1);
    assert_eq!(started.len(), 1, "on its CPUs again");
    assert_eq!(started[0].1.slot, slot);
    assert!(matches!(
        rig.budget.assign(secs(rig.at), G2),
        Assigned::Waits { .. }
    ));
}

#[test]
fn a_young_machine_is_not_among_the_vcpus_that_must_say() {
    // Four machines on the 8 CPUs, silent: the fifth starts past them. Then two of the four say they wait: 4 of the 8
    // vCPUs past their window, enough for a word, though the young fifth makes 10.
    let mut rig = Rig::new(host(200, None), 4);
    assert_eq!(rig.one_more(), Ok(2));
    rig.pass(1);
    for i in 0..2 {
        rig.says(i, 1, 9000);
        rig.says(i, 0, 9000);
    }
    assert_eq!(rig.wait(), Some(9000));
    assert_eq!(rig.one_more(), waiting(9000, 40));
}

#[test]
fn a_young_machine_counts_among_the_vcpus_at_exactly_10_seconds() {
    // Four machines on the 8 CPUs and a fifth granted now; two of the four say they wait.
    let mut rig = Rig::new(host(200, None), 4);
    assert_eq!(rig.one_more(), Ok(2));
    rig.pass(9);
    for i in 0..2 {
        rig.says(i, 1, 9000);
        rig.says(i, 0, 9000);
    }
    assert_eq!(
        rig.wait(),
        Some(9000),
        "at 9 s the fifth is young: 4 of 8 vCPUs said"
    );
    rig.pass(1);
    assert_eq!(rig.wait(), None, "at 10 s it counts: 4 of 10 vCPUs said");
}

#[test]
fn closed_by_the_wait_a_host_opens_again_only_5_points_under_the_limit() {
    assert_eq!(CPU_WAIT_REOPEN, 5);
    let mut rig = Rig::new(host(200, None), 4);
    rig.settle(4000);
    assert_eq!((rig.fits(), rig.limit()), (Ok(()), 40), "at the limit");
    rig.settle(4001);
    assert_eq!(
        rig.fits(),
        Err(Refusal::CpusWaiting {
            wait: 4001,
            limit_percent: 35
        })
    );
    assert_eq!(rig.limit(), 35, "the status says where it opens");
    for share in [3900, 3600, 3501] {
        rig.settle(share);
        assert_eq!(
            rig.fits(),
            Err(Refusal::CpusWaiting {
                wait: share,
                limit_percent: 35
            }),
            "{share}"
        );
    }
    rig.settle(3500);
    assert_eq!((rig.fits(), rig.limit()), (Ok(()), 40), "open at exactly 35%");
    rig.settle(3900);
    assert_eq!(rig.fits(), Ok(()), "open, it holds to the limit again");
}

#[test]
fn the_band_never_closes_at_100_and_opens_at_5_under_a_limit_of_10() {
    let mut rig = Rig::new(host(200, Some(100)), 4);
    rig.settle(10_000);
    assert_eq!((rig.fits(), rig.limit()), (Ok(()), 100));

    let mut rig = Rig::new(host(200, Some(10)), 4);
    rig.settle(1001);
    assert_eq!(rig.limit(), 5);
    rig.settle(600);
    assert_eq!(
        rig.fits(),
        Err(Refusal::CpusWaiting {
            wait: 600,
            limit_percent: 5
        })
    );
    rig.settle(500);
    assert_eq!((rig.fits(), rig.limit()), (Ok(()), 10));
}

#[test]
fn with_no_figure_the_band_lets_go_within_30_seconds() {
    // Silent: within 30 s of their last readings there is no figure, and the band with it. Machines that then say
    // 38%, under the limit, are not held to 35%.
    let mut rig = Rig::new(host(200, None), 4);
    rig.settle(9000);
    assert_eq!(rig.limit(), 35);
    rig.pass(30);
    assert_eq!((rig.wait(), rig.limit()), (None, 40));
    rig.settle(3800);
    assert_eq!(rig.fits(), Ok(()));

    // Released: with no machine there is no figure either; the next ones are held to the limit, not the band.
    let mut rig = Rig::new(host(200, None), 4);
    rig.settle(9000);
    for slot in rig.slots.drain(..) {
        rig.budget.release(slot).expect("held");
    }
    assert_eq!(rig.limit(), 40, "no figure, before the next look too");
    rig.pass(1);
    assert_eq!(rig.limit(), 40);
    for _ in 0..4 {
        assert_eq!(rig.one_more(), Ok(2));
    }
    rig.pass(21);
    rig.settle(3800);
    assert_eq!(rig.fits(), Ok(()));
}

#[test]
fn a_job_put_first_does_not_wait_for_the_wait() {
    // Six cf-2g, 12 vCPUs on the 8 CPUs, past their window: a first job is raised by its own 2 vCPUs to 10 CPUs, and
    // its 14 go past them.
    let mut rig = Rig::new(host(200, None), 4);
    for _ in 0..2 {
        assert_eq!(rig.one_more(), Ok(2));
    }
    rig.pass(11);
    rig.all_say(9000);
    assert_eq!(rig.wait(), Some(9000));
    assert_eq!(
        rig.fits(),
        Err(Refusal::CpusWaiting {
            wait: 9000,
            limit_percent: 40
        })
    );
    assert_eq!(
        rig.budget.fits_first(secs(rig.at), G2),
        Ok(()),
        "a first job starts"
    );
}

#[test]
fn a_new_wait_limit_or_no_overcommit_opens_the_band_until_the_next_reading_of_the_host() {
    for (what, settings, limit) in [
        ("a new limit", host(200, Some(50)), 50),
        ("no overcommit", host(100, None), 40),
    ] {
        let mut rig = Rig::new(host(200, None), 4);
        rig.settle(9000);
        assert_eq!(rig.limit(), 35);
        rig.budget.set_settings(settings).expect("settings");
        assert_eq!(rig.limit(), limit, "{what}: cleared with the settings");
    }
    let mut rig = Rig::new(host(200, None), 4);
    rig.settle(9000);
    rig.budget.set_settings(host(200, Some(50))).expect("settings");
    rig.pass(1);
    assert_eq!(
        rig.limit(),
        45,
        "the next reading closes it again, 5 under the new limit"
    );
}

#[test]
fn another_setting_changed_leaves_a_closed_host_closed() {
    let mut rig = Rig::new(host(200, None), 4);
    rig.settle(3800);
    assert_eq!(rig.fits(), Ok(()), "open under the limit");
    rig.settle(9000);
    rig.settle(3800);
    assert_eq!(rig.limit(), 35, "closed, 38% is over where it opens");
    let mut settings = host(200, None);
    settings.idle_after = Millis::secs(1200);
    rig.budget.set_settings(settings).expect("settings");
    assert_eq!(rig.limit(), 35);
    assert_eq!(
        rig.fits(),
        Err(Refusal::CpusWaiting {
            wait: 3800,
            limit_percent: 35
        })
    );
}

#[test]
fn a_job_kept_out_by_the_wait_holds_the_host_for_nobody_that_fits_on_its_cpus() {
    // Three cf-2g take 6 of the 8 CPUs and wait 90% of their time: a cf-4g of 4 vCPUs would go past the CPUs and
    // waits.
    let mut vcpus = [None; 4];
    vcpus[G2.index()] = Some(2);
    vcpus[Size::G4.index()] = Some(4);
    let settings = host(200, None)
        .limited(&Limits {
            vcpus,
            ..Limits::default()
        })
        .expect("settings");
    let mut rig = Rig::new(settings, 3);
    rig.all_say(9000);
    let cpus = rig.budget.settings().vcpus_of(Size::G4);
    assert!(6 + cpus > 8, "a cf-4g of {cpus} vCPUs goes past the CPUs");
    let (waiter, why) = waits(rig.budget.assign(secs(rig.at), Size::G4));
    assert_eq!(
        why,
        Refusal::CpusWaiting {
            wait: 9000,
            limit_percent: 40
        }
    );
    // A cf-2g after it fits on the CPUs: it starts at once, no hold for the cf-4g.
    assert!(matches!(rig.budget.assign(secs(rig.at), G2), Assigned::Start(_)));
    let status = rig.budget.status(secs(rig.at));
    assert_eq!(status.waiting[0].slot, waiter, "the cf-4g keeps its place");
    assert!(
        !matches!(status.closed_by, Some(Refusal::AssignedFirst { .. })),
        "{:?}",
        status.closed_by
    );
}

/// [`host`] with a cf-4g of 4 vCPUs, and the deploy sizes with it: a `cf-deploy-4g` runs in a cf-4g.
fn host_with_g4(reserve: [u32; 2]) -> Settings {
    let mut vcpus = [None; 4];
    vcpus[G2.index()] = Some(2);
    vcpus[Size::G4.index()] = Some(4);
    let mut settings = host(200, None)
        .limited(&Limits {
            vcpus,
            ..Limits::default()
        })
        .expect("settings");
    settings.deploy_reserve = reserve;
    settings
}

#[test]
fn a_deploy_starts_past_the_cpus_while_the_wait_keeps_a_cf_4g_out() {
    // Four cf-2g fill the 8 CPUs and wait 90% of their time, so the band closed the host: a cf-4g would take the
    // vCPUs to 12 and waits, a cf-deploy-4g of the same 4 vCPUs starts on the busy rule alone (idle cores).
    let mut rig = Rig::new(host_with_g4([0; 2]), 4);
    rig.settle(9000);
    assert_eq!(rig.limit(), 35, "closed");
    let now = secs(rig.at);
    let wait = Refusal::CpusWaiting {
        wait: 9000,
        limit_percent: 35,
    };
    assert_eq!(rig.budget.fits(now, Size::G4), Err(wait));
    assert_eq!(rig.budget.fits(now, Size::Deploy4), Ok(()));
    let status = rig.budget.status(now);
    // A merge job is a test: on CPUs it has to wait for it would go red, so it waits as the cf-4g does.
    assert_eq!(rig.budget.fits(now, Size::Merge4), Err(wait));
    assert_eq!(status.free_merges, [0; 3]);
    // The deploys fill the 16 vCPUs booked: four of 2, two of 4.
    assert_eq!((status.free.of(Size::G4), status.free_deploys), (0, [4, 2]));
    let (_, why) = waits(rig.budget.assign(now, Size::G4));
    assert_eq!(why, wait);
    let deploy = starts(rig.budget.assign(now, Size::Deploy4));
    assert_eq!(deploy.cpus, 4);
    let status = rig.budget.status(now);
    assert_eq!(status.waiting.len(), 1, "only the cf-4g waits");
    assert_eq!(status.waiting[0].size, Size::G4);
}

#[test]
fn a_deploy_is_still_held_to_the_busy_rule() {
    // 8 CPUs, a share of 90% of them: 7.2 cores. A cf-deploy-4g counts its 4 vCPUs as 2 busy cores, so it starts
    // up to 65% busy (5.2 + 2) and not at 66% (5.28 + 2) or 95% (7.6 + 2), whatever the wait says. A cf-4g at 65% is
    // kept out by the wait, a refusal a deploy never gets.
    for (busy, deploy, g4) in [
        (
            65,
            Ok(()),
            Err(Refusal::CpusWaiting {
                wait: 9000,
                limit_percent: 40,
            }),
        ),
        (
            66,
            Err(Refusal::CpusBusy {
                busy_percent: Some(66),
            }),
            Err(Refusal::CpusBusy {
                busy_percent: Some(66),
            }),
        ),
        (
            95,
            Err(Refusal::CpusBusy {
                busy_percent: Some(95),
            }),
            Err(Refusal::CpusBusy {
                busy_percent: Some(95),
            }),
        ),
    ] {
        let mut rig = Rig::new(host_with_g4([0; 2]), 4);
        let total = rig.budget.settings().total_bytes;
        read_busy(&mut rig.budget, rig.at + 1, rig.at + 1, total, Some(busy));
        rig.at += 1;
        rig.all_say(9000);
        let now = secs(rig.at);
        assert_eq!(rig.budget.fits(now, Size::Deploy4), deploy, "{busy}%");
        assert_eq!(rig.budget.fits(now, Size::G4), g4, "{busy}%");
        match rig.budget.assign(now, Size::Deploy4) {
            Assigned::Start(_) => assert_eq!(deploy, Ok(()), "{busy}%"),
            Assigned::Waits { why, .. } => {
                assert_eq!(Err(why), deploy, "{busy}%");
                let status = rig.budget.status(now);
                assert_eq!(
                    status.waiting[0].why,
                    Some(why),
                    "the status says the busy rule, not the wait"
                );
            }
            other => panic!("{other:?}"),
        }
    }
}

#[test]
fn a_deploy_starts_on_its_kept_machine_whatever_the_wait() {
    // One cf-deploy-4g machine kept: its 4 vCPUs count as about to start beside four cf-2g on the 8 CPUs. Over the
    // wait, a cf-4g waits; the deploy books the kept machine, 12 vCPUs past the 8 CPUs, and starts.
    let mut rig = Rig::new(host_with_g4([0, 1]), 4);
    rig.settle(9000);
    let now = secs(rig.at);
    assert_eq!(
        rig.budget.fits(now, Size::G4),
        Err(Refusal::CpusWaiting {
            wait: 9000,
            limit_percent: 35
        })
    );
    let deploy = starts(rig.budget.assign(now, Size::Deploy4));
    assert_eq!(deploy.cpus, 4);
    let kept = rig.budget.status(now).kept;
    assert_eq!(
        (kept[0].size, kept[0].count, kept[0].free),
        (Size::Deploy4, 1, 0),
        "it booked the kept machine"
    );
}
