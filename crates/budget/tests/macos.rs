//! A macOS machine's vCPUs (`Limits::macos_vcpus`): the owner sets them apart from its size's, and admission counts
//! them against the CPUs CI may use as it counts any machine's.

mod common;

use cf_budget::{Limits, Refusal, Settings, SettingsError, Size, Turn};
use common::*;

/// A Mac with 10 cores that gives CI 8 of them, with macOS machines of `vcpus` vCPUs.
fn mac(vcpus: Option<u32>) -> Result<Settings, SettingsError> {
    dedicated().limited(&Limits {
        ci_cpus: Some(8),
        macos_vcpus: vcpus,
        ..Limits::default()
    })
}

fn macos() -> Turn {
    Turn {
        macos: true,
        ..Turn::default()
    }
}

#[test]
fn a_macos_machine_has_from_2_vcpus_to_the_cpus_ci_may_use() {
    for vcpus in [2, 6, 8] {
        assert_eq!(mac(Some(vcpus)).unwrap().macos_vcpus, Some(vcpus));
    }
    for vcpus in [0, 1, 9, u32::MAX] {
        assert_eq!(
            mac(Some(vcpus)).unwrap_err(),
            SettingsError::MacosVcpus { vcpus, cpus: 8 },
            "{vcpus}"
        );
    }
    assert_eq!(mac(None).unwrap().macos_vcpus, None, "no macOS machines");
    let error = mac(Some(9)).unwrap_err().to_string();
    assert_eq!(
        error,
        "macOS machines with 9 vCPUs, where CI may use 8: from 2 to 8"
    );
}

/// Fewer CPUs for CI later, as the tray or the console set them live, refuse macOS machines that no longer fit.
#[test]
fn fewer_cpus_for_ci_refuse_macos_vcpus_they_no_longer_hold() {
    let six = mac(Some(6)).unwrap();
    let fewer = six.clone().limited(&Limits {
        ci_cpus: Some(4),
        macos_vcpus: Some(6),
        ..Limits::default()
    });
    assert_eq!(
        fewer.unwrap_err(),
        SettingsError::MacosVcpus { vcpus: 6, cpus: 4 }
    );
    let mut changed = six;
    changed.away.cpus = 5;
    changed.in_use.cpus = 5;
    assert_eq!(
        changed.check().unwrap_err(),
        SettingsError::MacosVcpus { vcpus: 6, cpus: 5 }
    );
}

#[test]
fn a_macos_machine_gets_its_vcpus_claimed_assigned_or_adopted() {
    let mut budget = open(mac(Some(6)).unwrap());
    let now = secs(61);
    assert_eq!(budget.claim_in_turn(now, Size::G8, &macos()).unwrap().cpus, 6);
    assert_eq!(budget.cpus_committed(), 6);

    let mut budget = open(mac(Some(6)).unwrap());
    assert_eq!(starts(budget.assign_in_turn(now, Size::G8, macos())).cpus, 6);

    let mut budget = open(mac(Some(6)).unwrap());
    assert_eq!(budget.adopt_in_turn(Size::G8, &macos()).cpus, 6);
    assert_eq!(budget.adopt(Size::G8).cpus, 4, "a Linux machine keeps its size's");
}

/// The Linux job that would take the vCPUs past the 8 CI may use waits while a 6-vCPU macOS job runs; one that
/// fits in what is left starts.
#[test]
fn a_linux_job_past_the_cpus_ci_may_use_beside_a_macos_job_is_refused() {
    let mut budget = open(mac(Some(6)).unwrap());
    let now = secs(61);
    let settings = budget.settings().clone();
    assert_eq!((settings.vcpus_of(Size::G2), settings.vcpus_of(Size::G4)), (2, 4));
    budget.claim_in_turn(now, Size::G8, &macos()).unwrap();
    assert_eq!(
        budget.claim(now, Size::G4).unwrap_err(),
        Refusal::Cpus { cap: 8, committed: 6 }
    );
    assert_eq!(
        waits(budget.assign(now, Size::G4)).1,
        Refusal::Cpus { cap: 8, committed: 6 }
    );
}

#[test]
fn a_linux_job_that_fits_what_the_macos_job_leaves_starts() {
    let mut budget = open(mac(Some(6)).unwrap());
    let now = secs(61);
    budget.claim_in_turn(now, Size::G8, &macos()).unwrap();
    assert_eq!(budget.claim(now, Size::G2).unwrap().cpus, 2);
    assert_eq!(budget.cpus_committed(), 8);
}

/// A macOS machine that would itself take the vCPUs past what CI may use is refused by its own vCPUs, not its
/// size's.
#[test]
fn a_macos_job_is_refused_by_its_own_vcpus() {
    let mut budget = open(mac(Some(8)).unwrap());
    let now = secs(61);
    budget.claim(now, Size::G2).unwrap();
    assert_eq!(
        budget.claim_in_turn(now, Size::G8, &macos()).unwrap_err(),
        Refusal::Cpus { cap: 8, committed: 2 }
    );
    assert!(
        budget.claim(now, Size::G8).is_ok(),
        "a Linux cf-8g of 4 vCPUs fits"
    );
}

/// Without macOS vCPUs set, a macOS machine has its size's, as it did before the setting.
#[test]
fn without_the_setting_a_macos_machine_has_its_sizes_vcpus() {
    let mut budget = open(mac(None).unwrap());
    assert_eq!(
        budget.claim_in_turn(secs(61), Size::G8, &macos()).unwrap().cpus,
        4
    );
}
