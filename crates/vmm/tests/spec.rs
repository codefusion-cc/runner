//! What a specification must refuse before a hypervisor sees it, and how the scripted monitor behaves.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::time::Duration;

use cf_vmm::testing::{FakeVmm, Script, Stop};
use cf_vmm::{Disk, GuestKind, MIN_MEMORY, MacOsGuest, Network, SpecError, VmExit, VmSpec, Vmm, VmmError};

fn spec() -> VmSpec {
    VmSpec {
        kernel: PathBuf::from("Image"),
        initramfs: PathBuf::from("initramfs"),
        memory_bytes: 1 << 30,
        cpus: 2,
        disks: vec![disk("cf-image", true), disk("cf-scratch", false)],
        network: Network::Nat,
        console: PathBuf::from("console.log"),
        layer_bytes: None,
        macos: None,
    }
}

fn disk(id: &str, read_only: bool) -> Disk {
    Disk {
        path: PathBuf::from(format!("{id}.img")),
        id: id.into(),
        read_only,
    }
}

#[test]
fn memory_is_whole_mebibytes_from_the_minimum_up() {
    for (bytes, fine) in [
        (0, false),
        (MIN_MEMORY - (1 << 20), false),
        (MIN_MEMORY, true),
        (MIN_MEMORY + 1, false),
        (MIN_MEMORY + (1 << 20), true),
        (8 << 30, true),
        (u64::MAX, false),
    ] {
        let result = VmSpec {
            memory_bytes: bytes,
            ..spec()
        }
        .validate();
        assert_eq!(result.is_ok(), fine, "{bytes}: {result:?}");
        if !fine {
            assert_eq!(result, Err(SpecError::Memory(bytes)));
        }
    }
}

#[test]
fn a_machine_has_one_to_sixty_four_cpus() {
    for (cpus, fine) in [
        (0, false),
        (1, true),
        (64, true),
        (65, false),
        (usize::MAX, false),
    ] {
        assert_eq!(VmSpec { cpus, ..spec() }.validate().is_ok(), fine, "{cpus}");
    }
}

#[test]
fn a_disk_id_is_what_the_guest_can_carry_as_a_serial() {
    for (id, fine) in [
        ("", false),
        ("a", true),
        ("cf-scratch", true),
        ("abcdefghij0123456789", true),
        ("abcdefghij0123456789x", false),
        ("Cache", false),
        ("a b", false),
        ("../x", false),
        ("naïve", false),
    ] {
        let result = VmSpec {
            disks: vec![disk(id, true)],
            ..spec()
        }
        .validate();
        assert_eq!(result.is_ok(), fine, "{id:?}");
    }
}

#[test]
fn two_disks_with_one_id_are_refused() {
    let result = VmSpec {
        disks: vec![disk("cf-image", true), disk("cf-image", false)],
        ..spec()
    }
    .validate();
    assert_eq!(result, Err(SpecError::DuplicateDisk("cf-image".into())));
}

#[test]
fn the_scripted_monitor_refuses_a_bad_specification_like_a_real_one() {
    let vmm = FakeVmm::new([Script::boot(|_, _| {})]);
    let Err(error) = vmm.start(&VmSpec { cpus: 0, ..spec() }) else {
        panic!("a machine with no CPU started");
    };
    assert!(matches!(error, VmmError::Spec(_)));
    assert!(vmm.started().is_empty());
}

#[test]
fn a_scripted_guest_talks_over_the_channel_and_its_return_is_a_power_off() {
    let vmm = FakeVmm::new([Script::Boot {
        refuse_channel: 2,
        guest: Box::new(|mut channel, _| {
            let mut byte = [0u8; 1];
            channel.read_exact(&mut byte).unwrap();
            channel.write_all(&[byte[0] + 1]).unwrap();
        }),
        stop: Stop::Obeys,
    }]);
    let vm = vmm.start(&spec()).unwrap();
    assert!(vm.channel(6000).is_err());
    assert!(vm.channel(6000).is_err());
    assert_eq!(vm.wait(Duration::from_millis(10)), None);
    let mut channel = vm.channel(6000).unwrap();
    channel.write_all(&[41]).unwrap();
    let mut answer = [0u8; 1];
    channel.read_exact(&mut answer).unwrap();
    assert_eq!(answer, [42]);
    assert_eq!(vm.wait(Duration::from_secs(5)), Some(VmExit::Guest));
    // The end is final: a stop afterwards does not change how it ended.
    vm.stop().unwrap();
    assert_eq!(vm.wait(Duration::ZERO), Some(VmExit::Guest));
}

#[test]
fn a_machine_that_ignores_its_stop_keeps_running_until_it_is_killed() {
    let vmm = FakeVmm::new([Script::Boot {
        refuse_channel: 0,
        guest: Box::new(|_, power| power.wait_for_the_end()),
        stop: Stop::Hangs,
    }]);
    let vm = vmm.start(&spec()).unwrap();
    let _channel = vm.channel(6000).unwrap();
    vm.stop().unwrap();
    assert_eq!(vm.wait(Duration::from_millis(50)), None);
    assert_eq!(vmm.stops(), 1);
    vm.kill();
    assert_eq!(vm.wait(Duration::from_secs(5)), Some(VmExit::Stopped));
}

#[test]
fn a_monitor_with_no_script_left_fails_the_start() {
    let vmm = FakeVmm::new([Script::FailToStart(VmmError::Start("no memory".into()))]);
    assert_eq!(
        vmm.start(&spec()).err(),
        Some(VmmError::Start("no memory".into()))
    );
    assert!(matches!(vmm.start(&spec()), Err(VmmError::Start(_))));
    assert_eq!(vmm.started().len(), 2);
}

#[test]
fn a_machine_that_takes_no_stop_says_so_and_runs_until_it_is_let_go() {
    let vmm = FakeVmm::new([Script::Boot {
        refuse_channel: 0,
        guest: Box::new(|_, power| power.wait_for_the_end()),
        stop: Stop::Refuses,
    }]);
    let vm = vmm.start(&spec()).unwrap();
    let _channel = vm.channel(6000).unwrap();
    assert!(matches!(vm.stop(), Err(VmmError::Stop(_))));
    assert_eq!(vm.wait(Duration::from_millis(50)), None);
    assert_eq!(vmm.stops(), 1);
    vm.kill();
    assert_eq!(vm.wait(Duration::from_secs(5)), Some(VmExit::Stopped));
}

#[test]
fn an_arm64_guest_is_told_to_hide_sme_from_its_programs_and_no_other_guest_is() {
    let nosme = cf_vmm::COMMAND_LINE.split(' ').any(|word| word == "arm64.nosme");
    assert_eq!(nosme, cfg!(target_arch = "aarch64"), "{}", cf_vmm::COMMAND_LINE);
    for word in ["console=hvc0", "panic=-1"] {
        assert!(cf_vmm::COMMAND_LINE.split(' ').any(|w| w == word), "{word}");
    }
}

#[test]
fn the_guest_kernel_keeps_the_pressure_accounts_a_jobs_stalls_are_read_from() {
    // Alpine's linux-virt has CONFIG_PSI_DEFAULT_DISABLED: without the word, no cgroup has a pressure file.
    assert!(cf_vmm::COMMAND_LINE.split(' ').any(|word| word == "psi=1"));
}

#[test]
fn a_panicking_guest_kernel_restarts_at_once_rather_than_hanging() {
    assert!(cf_vmm::COMMAND_LINE.split(' ').any(|word| word == "panic=-1"));
}

fn macos() -> MacOsGuest {
    MacOsGuest {
        aux: PathBuf::from("aux.img"),
        hardware_model: PathBuf::from("hardware-model.bin"),
        share: PathBuf::from("share"),
    }
}

#[test]
fn a_machine_is_linux_unless_it_is_given_a_macos_guest_which_needs_a_disk_of_its_own() {
    assert_eq!(spec().guest(), GuestKind::Linux);
    assert_eq!(GuestKind::default(), GuestKind::Linux);
    let mac = VmSpec {
        macos: Some(macos()),
        ..spec()
    };
    assert_eq!(mac.guest(), GuestKind::MacOs);
    assert_eq!(mac.validate(), Ok(()));
    for disks in [vec![], vec![disk("cf-image", true)]] {
        let without = VmSpec {
            disks,
            macos: Some(macos()),
            ..spec()
        };
        assert_eq!(without.validate(), Err(SpecError::NoSystemDisk));
    }
    // A Linux machine with only a read-only disk is fine, as before.
    let linux = VmSpec {
        disks: vec![disk("cf-image", true)],
        ..spec()
    };
    assert_eq!(linux.validate(), Ok(()));
}

#[test]
fn the_guest_kind_travels_as_linux_or_macos_and_is_linux_when_left_out() {
    assert_eq!(serde_json::to_string(&GuestKind::MacOs).unwrap(), r#""macos""#);
    assert_eq!(serde_json::to_string(&GuestKind::Linux).unwrap(), r#""linux""#);
    assert!(serde_json::from_str::<GuestKind>(r#""windows""#).is_err());
}

#[test]
fn a_scripted_machine_with_no_channel_powers_off_heeds_a_request_or_needs_a_kill() {
    let vmm = FakeVmm::new([
        Script::Machine {
            powers_off_after: Some(Duration::from_millis(50)),
            heeds_request: false,
            stop: Stop::Obeys,
        },
        Script::Machine {
            powers_off_after: None,
            heeds_request: true,
            stop: Stop::Obeys,
        },
        Script::Machine {
            powers_off_after: None,
            heeds_request: false,
            stop: Stop::Hangs,
        },
    ]);
    let first = vmm.start(&spec()).unwrap();
    assert!(first.channel(1).is_err(), "nobody listens in it");
    assert_eq!(first.wait(Duration::from_secs(5)), Some(VmExit::Guest));

    let second = vmm.start(&spec()).unwrap();
    assert_eq!(second.wait(Duration::from_millis(50)), None);
    second.request_stop().unwrap();
    assert_eq!(second.wait(Duration::from_secs(1)), Some(VmExit::Guest));

    let third = vmm.start(&spec()).unwrap();
    third.request_stop().unwrap();
    third.stop().unwrap();
    assert_eq!(
        third.wait(Duration::from_millis(50)),
        None,
        "it hangs in its stop"
    );
    third.kill();
    assert_eq!(third.wait(Duration::ZERO), Some(VmExit::Stopped));
    assert_eq!((vmm.requests(), vmm.stops(), vmm.kills()), (2, 1, 1));
}
