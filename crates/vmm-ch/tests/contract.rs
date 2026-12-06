//! The guard of what a vm-host of the build before an update starts of the build after it: until each build keeps
//! programs of its own, a machine's next boot in an old vm-host runs the sandbox (the installed program, replaced)
//! and the cloud-hypervisor in `programs/` (unpacked again by the first new vm-host). Their command line, names and
//! the pinned cloud-hypervisor are part of `cf_vmhost::VMHOST_CONTRACT`, written down here byte for byte.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use cf_vmhost::contract::SANDBOX_FIXTURE_SHA256;
use cf_vmhost::{Layout, VMHOST_CONTRACT};
use cf_vmm::{Disk, Network, VmSpec};
use cf_vmm_ch::pins::{CLOUD_HYPERVISOR, CLOUD_HYPERVISOR_VERSION};
use cf_vmm_ch::programs::PROGRAM;
use cf_vmm_ch::sandbox::{Access, HOST_FACTS, Sandbox};

fn sandbox_contract() -> String {
    let mut text = format!(
        "# What a vm-host starts of another build under VMHOST_CONTRACT {VMHOST_CONTRACT}. Written by cf-vmm-ch's \
         tests/contract.rs; never edited by hand.\n"
    );
    let programs = Layout::new("/state").programs();
    text += &format!("cloud-hypervisor: {}\n", programs.join(PROGRAM).display());
    text += &format!("cloud-hypervisor version: {CLOUD_HYPERVISOR_VERSION}\n");
    for pin in &CLOUD_HYPERVISOR {
        text += &format!(
            "cloud-hypervisor {}: {} {} {}\n",
            pin.arch, pin.asset, pin.size, pin.sha256
        );
    }
    let mut sandboxes = Vec::new();
    for network in [Network::Nat, Network::None] {
        let mut sandbox = Sandbox::new(
            network,
            vec![([192, 168, 1, 0], 24), ([10, 0, 0, 0], 8)],
            PathBuf::from("/state/machines/j0000001/root"),
        );
        sandbox.show(programs.join(PROGRAM), Access::Run);
        sandbox.show("/state/images/1.2.3/kernel", Access::Read);
        sandbox.show("/state/run/j0000001/disk.img", Access::Write);
        sandboxes.push((format!("sandbox command {network:?}"), sandbox));
    }
    // A machine's sandbox as a vm-host makes it: what `for_machine` shows, and the host's facts (shown there only
    // where they are, here always).
    let spec = VmSpec {
        kernel: "/state/images/1.2.3/kernel".into(),
        initramfs: "/state/images/1.2.3/initramfs".into(),
        memory_bytes: 2 << 30,
        cpus: 2,
        disks: vec![
            Disk {
                path: "/state/images/1.2.3/rootfs.img".into(),
                id: "root".into(),
                read_only: true,
            },
            Disk {
                path: "/state/run/j0000001/scratch.img".into(),
                id: "scratch".into(),
                read_only: false,
            },
        ],
        network: Network::Nat,
        console: "/state/logs/j0000001.console.log".into(),
        layer_bytes: None,
        macos: None,
    };
    let mut machine = Sandbox::for_machine(
        &spec,
        &programs.join(PROGRAM),
        Path::new("/state/machines/j0000001"),
        vec![([192, 168, 1, 0], 24)],
    );
    for fact in HOST_FACTS {
        machine.show(fact, Access::Read);
    }
    sandboxes.push(("sandbox command for a machine".into(), machine));
    // One with no host networks, which the command line marks with a word of its own.
    let alone = Sandbox::for_machine(
        &VmSpec {
            network: Network::None,
            ..spec.clone()
        },
        &programs.join(PROGRAM),
        Path::new("/state/machines/j0000001"),
        Vec::new(),
    );
    sandboxes.push((
        "sandbox command for a machine without host networks".into(),
        alone,
    ));
    for (name, sandbox) in sandboxes {
        let monitor: Vec<OsString> = vec!["cloud-hypervisor".into(), "--kernel".into()];
        let command = sandbox.command(Path::new("/opt/codefusion-runner"), monitor.clone());
        // What a sandbox of the next build reads back from this line: the same sandbox and monitor.
        assert_eq!(
            Sandbox::parse(&command[2..]),
            Ok((sandbox, monitor)),
            "{name}: the sandbox does not read its own command line back"
        );
        let words: Vec<String> = command
            .iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect();
        text += &format!("{name}: {}\n", words.join(" "));
    }
    text
}

#[test]
fn what_an_old_vm_host_starts_of_a_new_build_changes_only_with_the_contract_number() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../vmhost/contract");
    let checked = cf_vmhost::contract::guard(
        &dir,
        "sandbox",
        VMHOST_CONTRACT,
        &sandbox_contract(),
        "VMHOST_CONTRACT (crates/vmhost/src/contract.rs)",
        SANDBOX_FIXTURE_SHA256,
    );
    assert_eq!(checked, Ok(()));
}
