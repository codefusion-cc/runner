//! A macOS machine's configuration, built and validated without a machine ever being made or started: CI's Macs
//! cannot boot one, and no test boots one on a Mac that also runs CI.
#![cfg(target_os = "macos")]

use cf_vmm::{Disk, MacOsGuest, Network, VmSpec, VmmError};
use cf_vmm_vz::check_macos;
use std::path::{Path, PathBuf};

fn spec(folder: &Path, image: &Path) -> VmSpec {
    let share = folder.join("share");
    std::fs::create_dir_all(&share).unwrap();
    VmSpec {
        kernel: PathBuf::new(),
        initramfs: PathBuf::new(),
        memory_bytes: 6 << 30,
        cpus: 4,
        disks: vec![Disk {
            path: image.join("disk.img"),
            id: "macos".into(),
            read_only: false,
        }],
        network: Network::Nat,
        console: folder.join("console.log"),
        layer_bytes: None,
        macos: Some(MacOsGuest {
            aux: image.join("aux.img"),
            hardware_model: image.join("hardware-model.bin"),
            share,
        }),
    }
}

fn refusal(result: Result<(), VmmError>) -> String {
    match result {
        Err(VmmError::Spec(why)) => why,
        other => panic!("not refused as a specification: {other:?}"),
    }
}

#[test]
fn a_hardware_model_the_framework_cannot_read_is_refused_before_any_machine() {
    let folder = tempfile::tempdir().unwrap();
    for name in ["disk.img", "aux.img"] {
        std::fs::write(folder.path().join(name), b"not an image").unwrap();
    }
    std::fs::write(folder.path().join("hardware-model.bin"), b"\x00garbage").unwrap();
    let why = refusal(check_macos(&spec(folder.path(), folder.path())));
    assert!(why.contains("hardware model"), "{why}");

    // No model file at all, and a Linux machine, are refused too.
    std::fs::remove_file(folder.path().join("hardware-model.bin")).unwrap();
    let why = refusal(check_macos(&spec(folder.path(), folder.path())));
    assert!(why.contains("hardware model"), "{why}");
    let linux = VmSpec {
        macos: None,
        ..spec(folder.path(), folder.path())
    };
    assert!(refusal(check_macos(&linux)).contains("not a macOS"));
}

/// With `CF_MACOS_IMAGE` set to an installed image's folder (`disk.img`, `aux.img`, `hardware-model.bin`), the whole
/// configuration of a job's machine validates: GPU, display, share, keyboard, pointer, platform. Without it there is
/// nothing real to build from, and the test says so and passes. A copy of the image is not needed: nothing starts.
#[test]
fn a_real_images_configuration_validates_without_booting() {
    let Some(image) = std::env::var_os("CF_MACOS_IMAGE") else {
        eprintln!("CF_MACOS_IMAGE is not set: no macOS image to build a configuration from");
        return;
    };
    let folder = tempfile::tempdir().unwrap();
    check_macos(&spec(folder.path(), Path::new(&image))).expect("the configuration validates");
}
