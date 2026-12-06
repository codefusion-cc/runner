//! The guard of what a vm-host of the build before an update starts of the build after it: until each build keeps
//! programs of its own, a machine's next boot in an old vm-host runs the sandbox (the installed program, replaced)
//! and the cloud-hypervisor in `programs/` (unpacked again by the first new vm-host). Their command line, names and
//! the pinned cloud-hypervisor are part of `cf_vmhost::VMHOST_CONTRACT`, written down here byte for byte.
#![cfg(target_os = "linux")]

use std::path::{Path, PathBuf};

use cf_vmhost::{Layout, VMHOST_CONTRACT};
use cf_vmm::Network;
use cf_vmm_ch::pins::{CLOUD_HYPERVISOR, CLOUD_HYPERVISOR_VERSION};
use cf_vmm_ch::programs::PROGRAM;
use cf_vmm_ch::sandbox::{Access, Sandbox};

fn sandbox_contract() -> String {
    let mut text = format!(
        "# What a vm-host starts of another build under VMHOST_CONTRACT {VMHOST_CONTRACT}. Written by cf-vmm-ch's \
         tests/contract.rs; never edited: a change takes a new number.\n"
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
    for network in [Network::Nat, Network::None] {
        let mut sandbox = Sandbox::new(
            network,
            vec![([192, 168, 1, 0], 24), ([10, 0, 0, 0], 8)],
            PathBuf::from("/state/machines/j0000001/root"),
        );
        sandbox.show(programs.join(PROGRAM), Access::Run);
        sandbox.show("/state/images/1.2.3/kernel", Access::Read);
        sandbox.show("/state/run/j0000001/disk.img", Access::Write);
        let words: Vec<String> = sandbox
            .command(
                Path::new("/opt/codefusion-runner"),
                vec!["cloud-hypervisor".into(), "--kernel".into()],
            )
            .iter()
            .map(|word| word.to_string_lossy().into_owned())
            .collect();
        text += &format!("sandbox command {network:?}: {}\n", words.join(" "));
    }
    let empty = Sandbox::new(Network::None, Vec::new(), PathBuf::from("/root"));
    let words: Vec<String> = empty
        .command(Path::new("/opt/codefusion-runner"), Vec::new())
        .iter()
        .map(|word| word.to_string_lossy().into_owned())
        .collect();
    text += &format!("sandbox command bare: {}\n", words.join(" "));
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
    );
    assert_eq!(checked, Ok(()));
}
