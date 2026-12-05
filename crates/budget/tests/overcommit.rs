//! The CPU overcommit (`Settings::cpu_overcommit_percent`): the vCPUs of all machines may add up past the CPUs CI
//! may use, by a share the owner sets, and the part past them starts only while the host's cores have room.

mod common;

use Size::{G2, G4};
use cf_budget::{Budget, CPU_WINDOW, GIB, HostFacts, Limits, Mode, Refusal, Settings, SettingsError, Size};
use common::*;

/// The host that queued at peak: 6 cores, 12 GB, `ci_memory_gb: 10.6`, `ci_cpus: 6`, a cf-4g of 2 vCPUs.
fn six_cores(percent: Option<u32>) -> Result<Settings, SettingsError> {
    let mut vcpus = [None; 4];
    vcpus[G4.index()] = Some(2);
    Settings::for_headless(
        HostFacts {
            total_bytes: 12 * GIB,
            cores: 6,
        },
        0,
    )
    .limited(&Limits {
        ci_bytes: Some(106 * GIB / 10),
        ci_cpus: Some(6),
        vcpus,
        cpu_overcommit_percent: percent,
        ..Limits::default()
    })
}

/// A host whose memory never decides: 64 GB, `cores` cores, all of them for CI, a cf-2g of `g2` vCPUs.
fn roomy(cores: u32, g2: u32, percent: Option<u32>) -> Settings {
    let mut vcpus = [None; 4];
    vcpus[G2.index()] = Some(g2);
    Settings::for_headless(
        HostFacts {
            total_bytes: 64 * GIB,
            cores,
        },
        0,
    )
    .limited(&Limits {
        ci_cpus: Some(cores),
        vcpus,
        cpu_overcommit_percent: percent,
        ..Limits::default()
    })
    .expect("settings the budget takes")
}

/// The seconds after a grant when the host's busy share shows the machine whole.
const SHOWN: u64 = CPU_WINDOW.0 / 1000;

/// What a budget grants, size by size, a busy share's window apart, whose host says its cores were `busy` percent
/// busy with the machines it already runs: each machine past the CPUs is the only one the reading cannot show yet.
fn grants(settings: Settings, busy: Option<u32>, sizes: &[Size]) -> Vec<Result<u32, Refusal>> {
    let total = settings.total_bytes;
    let mut budget = Budget::new(settings).expect("settings the budget takes");
    let read = |budget: &mut Budget, from, to| {
        watch(budget, from, to, |reading| {
            reading.available_bytes = total;
            reading.cpu_busy_percent = busy;
        });
    };
    read(&mut budget, 0, 60);
    let mut at = 60;
    sizes
        .iter()
        .map(|size| {
            let granted = budget.claim(secs(at), *size).map(|grant| {
                budget.confirm(grant.slot).expect("a slot just granted");
                grant.cpus
            });
            read(&mut budget, at + 1, at + SHOWN);
            at += SHOWN;
            granted
        })
        .collect()
}

#[test]
fn off_by_default_the_six_core_host_stops_at_three_cf_2g_on_its_cores() {
    let settings = six_cores(None).unwrap();
    assert_eq!(settings.cpu_overcommit_percent, 100);
    assert_eq!(settings, six_cores(Some(100)).unwrap(), "100 is the default");
    assert_eq!(
        grants(settings, Some(0), &[G2, G2, G2, G2]),
        [Ok(2), Ok(2), Ok(2), Err(Refusal::Cpus { cap: 6, committed: 6 })]
    );
}

#[test]
fn at_150_percent_the_six_core_host_runs_a_fourth_cf_2g_while_its_cores_are_idle() {
    let settings = six_cores(Some(150)).unwrap();
    assert_eq!(settings.booked_cpus(6), 9);
    // The fourth takes the vCPUs to 8 of 9; memory for CI (10.6 GB) stops a fifth before the CPUs do.
    let four = grants(settings.clone(), Some(10), &[G2, G2, G2, G2, G2]);
    assert_eq!(four[..4], [Ok(2), Ok(2), Ok(2), Ok(2)]);
    assert!(matches!(four[4], Err(Refusal::Full { .. })), "{:?}", four[4]);
    // Two cf-4g of 2 vCPUs and a cf-2g: 6 of 6, then a third cf-4g needs 4 GB the memory for CI does not have.
    let mixed = grants(settings, Some(10), &[G4, G4, G2, G4]);
    assert_eq!(mixed[..3], [Ok(2), Ok(2), Ok(2)]);
    assert!(matches!(mixed[3], Err(Refusal::Full { .. })), "{:?}", mixed[3]);
}

#[test]
fn a_machine_past_the_cpus_waits_for_spare_cores_at_and_around_the_threshold() {
    // 6 CPUs, 75%: 450 hundredths of a core. A fourth cf-2g, which the reading cannot show yet, counts 200 busy, so
    // the host may have been busy with 250 hundredths of its 6 cores: 41% (246) and not 42% (252).
    let settings = six_cores(Some(150)).unwrap();
    assert_eq!(settings.overcommit_busy_percent, 75);
    for (busy, fourth) in [
        (Some(0), Ok(2)),
        (Some(41), Ok(2)),
        (
            Some(42),
            Err(Refusal::CpusBusy {
                busy_percent: Some(42),
            }),
        ),
        (
            Some(100),
            Err(Refusal::CpusBusy {
                busy_percent: Some(100),
            }),
        ),
        // A host that does not say how busy it is starts nothing past its CPUs.
        (None, Err(Refusal::CpusBusy { busy_percent: None })),
    ] {
        let got = grants(settings.clone(), busy, &[G2, G2, G2, G2]);
        assert_eq!(
            got[..3],
            [Ok(2), Ok(2), Ok(2)],
            "{busy:?}: on its CPUs, how busy they are does not matter"
        );
        assert_eq!(got[3], fourth, "{busy:?}");
    }
    assert_eq!(Refusal::CpusBusy { busy_percent: None }.name(), "cpus-busy");
}

#[test]
fn the_threshold_is_the_owners_and_the_machine_that_starts_counts_as_busy() {
    let mut settings = roomy(8, 2, Some(200));
    settings.overcommit_busy_percent = 100;
    // 8 CPUs, 100%: 800 hundredths. Idle, 4 cf-2g on the CPUs, then 4 more past them, a window apart, fill the 16.
    assert_eq!(
        grants(settings.clone(), Some(0), &[G2; 9]),
        [
            Ok(2),
            Ok(2),
            Ok(2),
            Ok(2),
            Ok(2),
            Ok(2),
            Ok(2),
            Ok(2),
            Err(Refusal::Cpus {
                cap: 16,
                committed: 16
            })
        ]
    );
    // 75% of 8 cores is 600, and the new machine's 200 reaches 800 exactly; 76% (608) is one share over.
    assert_eq!(grants(settings.clone(), Some(75), &[G2; 5])[4], Ok(2));
    assert_eq!(
        grants(settings, Some(76), &[G2; 5])[4],
        Err(Refusal::CpusBusy {
            busy_percent: Some(76)
        })
    );
}

#[test]
fn a_burst_on_an_idle_host_goes_past_the_cpus_only_once_the_reading_shows_its_machines() {
    // 6 CPUs at 150%, 75%: 450. Three cf-2g claimed at once fill the CPUs, and a reading taken then is idle: the
    // fourth would put 6 vCPUs the reading cannot show and its own 2 on cores that may be full (800).
    let settings = roomy(6, 2, Some(150));
    let total = settings.total_bytes;
    let mut budget = Budget::new(settings).unwrap();
    let read = |budget: &mut Budget, from, to| {
        watch(budget, from, to, |reading| {
            reading.available_bytes = total;
            reading.cpu_busy_percent = Some(0);
        });
    };
    read(&mut budget, 0, 60);
    for _ in 0..3 {
        let grant = budget.claim(secs(60), G2).unwrap();
        budget.confirm(grant.slot).unwrap();
    }
    let busy = Err(Refusal::CpusBusy {
        busy_percent: Some(0),
    });
    assert_eq!(budget.fits(secs(60), G2), busy);
    assert_eq!(budget.free(secs(60)).of(G2), 0);
    // One second short of a whole window the reading still cannot show them; a whole window on, it can.
    read(&mut budget, 61, 60 + SHOWN - 1);
    assert_eq!(budget.fits(secs(60 + SHOWN - 1), G2), busy);
    read(&mut budget, 60 + SHOWN, 60 + SHOWN);
    assert_eq!(budget.fits(secs(60 + SHOWN), G2), Ok(()));
    assert_eq!(budget.free(secs(60 + SHOWN)).of(G2), 1);
    // Machines found running after a restart ran before any reading in hand: they count as shown.
    let settings = roomy(6, 2, Some(150));
    let mut adopted = Budget::new(settings).unwrap();
    for _ in 0..3 {
        adopted.adopt(G2);
    }
    read(&mut adopted, 0, 60);
    assert_eq!(adopted.fits(secs(60), G2), Ok(()));
}

#[test]
fn the_sum_may_reach_the_booked_cpus_exactly_and_not_one_more() {
    // 134% of 6 is 8.04, rounded down to 8: four cf-2g, and a fifth would be 10.
    let settings = roomy(6, 2, Some(134));
    assert_eq!(settings.booked_cpus(6), 8);
    assert_eq!(
        grants(settings, Some(0), &[G2; 5]),
        [
            Ok(2),
            Ok(2),
            Ok(2),
            Ok(2),
            Err(Refusal::Cpus { cap: 8, committed: 8 })
        ]
    );
    // With 1-vCPU cf-2g the eighth reaches 8 and the ninth is one over.
    let ones = grants(roomy(6, 1, Some(134)), Some(0), &[G2; 9]);
    assert_eq!(ones[7], Ok(1));
    assert_eq!(ones[8], Err(Refusal::Cpus { cap: 8, committed: 8 }));
}

#[test]
fn just_over_100_percent_rounds_down_to_no_overcommit() {
    let settings = roomy(6, 2, Some(101));
    assert_eq!(settings.booked_cpus(6), 6);
    assert_eq!(
        grants(settings, Some(0), &[G2; 4])[3],
        Err(Refusal::Cpus { cap: 6, committed: 6 })
    );
    assert_eq!(roomy(6, 2, Some(117)).booked_cpus(6), 7, "7.02");
    assert_eq!(roomy(6, 2, Some(200)).booked_cpus(6), 12);
}

#[test]
fn one_machine_never_has_more_vcpus_than_the_cpus() {
    // 1 CPU for CI, a cf-2g of 1 vCPU: at 200% the vCPUs may add up to 2, but the second is past the one CPU, and
    // one vCPU past one CPU is more than 75% of it however idle the host is.
    let one = roomy(1, 1, Some(200));
    assert_eq!((one.away.cpus, one.booked_cpus(1)), (1, 2));
    assert_eq!(
        grants(one, Some(0), &[G2, G2]),
        [
            Ok(1),
            Err(Refusal::CpusBusy {
                busy_percent: Some(0)
            })
        ]
    );
    // A cf-4g of 4 vCPUs on 3 CPUs at 200% (6 booked) is still refused: no machine takes more than the CPUs.
    let mut settings = roomy(3, 2, Some(200));
    settings.vcpus[G4.index()] = 4;
    assert_eq!(settings.can_run(G4), Err(Refusal::Cpus { cap: 3, committed: 0 }));
    assert_eq!(settings.side_by_side(&settings.away, G4), 0);
}

#[test]
fn the_overcommit_is_refused_outside_100_to_200() {
    for percent in [0, 1, 99, 201, 300, u32::MAX] {
        assert_eq!(
            six_cores(Some(percent)),
            Err(SettingsError::CpuOvercommit { percent, most: 200 }),
            "{percent}"
        );
    }
    for percent in [100, 101, 150, 199, 200] {
        assert_eq!(
            six_cores(Some(percent)).map(|s| s.cpu_overcommit_percent),
            Ok(percent)
        );
    }
}

#[test]
fn a_mac_and_a_trusted_host_book_their_cpus_one_to_one() {
    let overcommit = Limits {
        cpu_overcommit_percent: Some(150),
        ..Limits::default()
    };
    let mac = HostFacts {
        total_bytes: 16 * GIB,
        cores: 10,
    };
    for settings in [
        Settings::for_host(mac, Mode::Dedicated),
        Settings::for_host(mac, Mode::Workstation),
        Settings::for_headless(
            HostFacts {
                total_bytes: 16 * GIB,
                cores: 4,
            },
            0,
        )
        .one_at_a_time(0),
    ] {
        assert!(!settings.can_overcommit);
        assert_eq!(
            settings.clone().limited(&overcommit),
            Err(SettingsError::CpuOvercommitHere { percent: 150 })
        );
        // Saying 100 there is saying nothing.
        let same = Limits {
            cpu_overcommit_percent: Some(100),
            ..Limits::default()
        };
        assert_eq!(
            settings.clone().limited(&same),
            settings.limited(&Limits::default())
        );
    }
    // A trusted host made from a headless one that had overcommitted goes back to 1:1.
    let headless = roomy(4, 2, Some(150));
    assert_eq!(headless.one_at_a_time(0).cpu_overcommit_percent, 100);
}

#[test]
fn the_busy_threshold_is_a_share_from_1_to_100() {
    let mut settings = six_cores(Some(150)).unwrap();
    for percent in [0, 101] {
        settings.overcommit_busy_percent = percent;
        assert_eq!(settings.check(), Err(SettingsError::OvercommitBusy { percent }));
    }
    for percent in [1, 100] {
        settings.overcommit_busy_percent = percent;
        assert_eq!(settings.check(), Ok(()));
    }
}

#[test]
fn side_by_side_counts_the_booked_cpus_and_free_counts_the_spare_cores() {
    let off = roomy(6, 2, None);
    let on = roomy(6, 2, Some(150));
    assert_eq!(off.side_by_side(&off.away, G2), 3);
    assert_eq!(on.side_by_side(&on.away, G2), 4);
    // With `running` cf-2g that the reading shows: what is free beside them, and whether one more fits.
    let free = |settings: Settings, running: usize, busy: Option<u32>| {
        let total = settings.total_bytes;
        let mut budget = Budget::new(settings).unwrap();
        for _ in 0..running {
            budget.adopt(G2);
        }
        watch(&mut budget, 0, 60, |reading| {
            reading.available_bytes = total;
            reading.cpu_busy_percent = busy;
        });
        (budget.free(secs(60)).of(G2), budget.fits(secs(60), G2))
    };
    assert_eq!(free(off.clone(), 0, Some(0)), (3, Ok(())));
    // Offered at once, three fill the CPUs and a fourth would start on top of them before the reading shows them.
    assert_eq!(free(on.clone(), 0, Some(0)), (3, Ok(())));
    // Beside three the reading shows, the spare cores take a fourth.
    assert_eq!(free(on.clone(), 3, Some(0)), (1, Ok(())));
    assert_eq!(free(off, 3, Some(0)).0, 0);
    // Busy cores leave room for what fits on the CPUs alone.
    assert_eq!(free(on.clone(), 3, Some(90)).0, 0);
    assert_eq!(free(on.clone(), 0, Some(90)), (3, Ok(())));
    assert_eq!(free(on, 0, None), (3, Ok(())));
}

#[test]
fn a_full_host_says_its_cores_are_busy_and_not_that_none_are_left() {
    let settings = roomy(6, 2, Some(150));
    let total = settings.total_bytes;
    let mut budget = Budget::new(settings).unwrap();
    watch(&mut budget, 0, 60, |reading| {
        reading.available_bytes = total;
        reading.cpu_busy_percent = Some(60);
    });
    for _ in 0..3 {
        let grant = budget.claim(secs(60), G2).unwrap();
        budget.confirm(grant.slot).unwrap();
    }
    watch(&mut budget, 61, 60 + SHOWN, |reading| {
        reading.available_bytes = total;
        reading.cpu_busy_percent = Some(60);
    });
    let at = 60 + SHOWN;
    assert_eq!(
        budget.fits(secs(at), G2),
        Err(Refusal::CpusBusy {
            busy_percent: Some(60)
        })
    );
    // The cores calm down: the same machine fits, and nothing that runs was touched while they were busy.
    watch(&mut budget, at + 1, at + 2, |reading| {
        reading.available_bytes = total;
        reading.cpu_busy_percent = Some(20);
    });
    assert_eq!(budget.slots(), 3);
    assert_eq!(budget.fits(secs(at + 2), G2), Ok(()));
    // A reading that no longer says how busy the cores are starts nothing past them.
    watch(&mut budget, at + 3, at + 4, |reading| {
        reading.available_bytes = total
    });
    assert_eq!(
        budget.fits(secs(at + 4), G2),
        Err(Refusal::CpusBusy { busy_percent: None })
    );
}

#[test]
fn a_headless_cap_keeps_the_overhead_of_the_machines_the_overcommit_runs_side_by_side() {
    let host = HostFacts {
        total_bytes: 16 * GIB,
        cores: 4,
    };
    let with = |percent: Option<u32>, ci_bytes: Option<u64>| {
        Settings::for_headless(host, 0)
            .limited(&Limits {
                cpu_overcommit_percent: percent,
                ci_bytes,
                ..Limits::default()
            })
            .unwrap()
            .away
            .cap_bytes
    };
    // 4 CPUs, cf-2g of 2: two side by side kept in the cap. At 150%, three: one overhead more comes off.
    assert_eq!(
        with(Some(150), None),
        with(None, None) - Settings::VM_HOST_OVERHEAD
    );
    // At 200%, four: two more.
    assert_eq!(
        with(Some(200), None),
        with(None, None) - 2 * Settings::VM_HOST_OVERHEAD
    );
    // Memory for CI counts each machine's overhead as it starts: its cap stays.
    assert_eq!(with(Some(200), Some(12 * GIB)), with(None, Some(12 * GIB)));
}
