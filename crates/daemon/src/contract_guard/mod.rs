//! The guards of what a service and the vm-hosts and records of another build share ([`cf_vmhost::contract`],
//! [`crate::RULES`]). Each part is written out from the current types and code and compared byte for byte with the
//! file kept for its number, whose hash the code keeps beside the number: a change fails here until the code says
//! it is one.
//!
//! Each shape is read from a sample that fills every field it has (`full`) and one with only what must be there
//! (`least`), and written again: the two must come out as they went in. The full sample's every field is then listed
//! with its kind ([`fields`]), a field the type leaves out included, and the test fails while one is not filled: a
//! field added to a shared type lands in the file. Every value of each closed enum that reaches a shared file or the
//! wire is written out, and a value added fails to compile here until it is listed.

mod fields;

use std::path::{Path, PathBuf};

use cf_budget::Origin;
use cf_guest_proto::{GuestEnd, StopReason, Workload};
use cf_lifecycle::{End as SlotEnd, Phase};
use cf_vmhost::contract::VM_HOST_FIXTURE_SHA256;
use cf_vmhost::control::Request;
use cf_vmhost::{End, GuestKind, JobDisks, JobRequest, JobState, Layout, Stage, VMHOST_CONTRACT};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::EndKind;
use crate::records::{ENDS, PHASES, RECORDS_FIXTURE_SHA256, RULES, Record};
use crate::vms::{Spawned, VmHosts, scope_unit};

const JOB: &str = "j0000001";

fn vm_host_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../vmhost/contract")
}

fn records_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("contract")
}

/// `sample` read as a `T` and written again, which must give `sample` back: what the line says is what the type
/// reads and writes. A `full` sample must fill every field the type has, and each is listed after it.
fn shape<T: Serialize + DeserializeOwned>(name: &str, sample: Value, full: bool) -> String {
    let read: T = serde_json::from_value(sample.clone())
        .unwrap_or_else(|error| panic!("{name}: the current type does not read its sample: {error}"));
    let written = serde_json::to_value(&read).expect("written");
    assert_eq!(
        written, sample,
        "{name}: the current type does not write its sample back as it was"
    );
    let mut text = format!("{name}: {}\n", serde_json::to_string(&read).expect("written"));
    if full {
        for line in fields::of(&read) {
            assert!(
                !line.ends_with(": skipped") && !line.ends_with(": none"),
                "{name}: the sample leaves `{line}` out: fill it, so that the field is written down"
            );
            text += &format!("{name} field {line}\n");
        }
    }
    text
}

/// The values of `values`, as they are written, on one line.
fn values<T: Serialize>(name: &str, values: &[T]) -> String {
    let written: Vec<Value> = values
        .iter()
        .map(|value| serde_json::to_value(value).expect("written"))
        .collect();
    format!("{name}: {}\n", serde_json::to_string(&written).expect("written"))
}

// Each `every_` function lists every value of an enum. Its match has no `_`: a value added fails to compile there
// until it is listed below it.

fn every_stage() -> [Stage; 6] {
    match Stage::Booting {
        Stage::Booting | Stage::Running | Stage::Stopping | Stage::Done | Stage::Killing | Stage::Ended => {}
    }
    [
        Stage::Booting,
        Stage::Running,
        Stage::Stopping,
        Stage::Done,
        Stage::Killing,
        Stage::Ended,
    ]
}

fn every_end() -> [End; 10] {
    match End::Ok {
        End::Ok
        | End::Oom
        | End::EvictedMemory
        | End::EvictedDisk
        | End::Timeout
        | End::GuestLost
        | End::HostSlept
        | End::Failed
        | End::Cancelled
        | End::BootFailed => {}
    }
    [
        End::Ok,
        End::Oom,
        End::EvictedMemory,
        End::EvictedDisk,
        End::Timeout,
        End::GuestLost,
        End::HostSlept,
        End::Failed,
        End::Cancelled,
        End::BootFailed,
    ]
}

fn every_stop_reason() -> [StopReason; 5] {
    match StopReason::Cancelled {
        StopReason::Cancelled
        | StopReason::Timeout
        | StopReason::EvictedMemory
        | StopReason::EvictedDisk
        | StopReason::HostSlept => {}
    }
    [
        StopReason::Cancelled,
        StopReason::Timeout,
        StopReason::EvictedMemory,
        StopReason::EvictedDisk,
        StopReason::HostSlept,
    ]
}

fn every_guest_end() -> Vec<GuestEnd> {
    match GuestEnd::Exited {
        GuestEnd::Exited | GuestEnd::Stopped(_) => {}
    }
    std::iter::once(GuestEnd::Exited)
        .chain(every_stop_reason().map(GuestEnd::Stopped))
        .collect()
}

fn every_request() -> Vec<Request> {
    match Request::State {
        Request::State | Request::Stop { .. } => {}
    }
    std::iter::once(Request::State)
        .chain(every_stop_reason().map(|reason| Request::Stop {
            reason,
            grace_ms: 30_000,
        }))
        .collect()
}

fn every_workload() -> [Value; 2] {
    let sample = |workload: Value| {
        let read: Workload = serde_json::from_value(workload.clone()).expect("a workload");
        match read {
            Workload::ActionsRunner { .. } | Workload::Command { .. } => {}
        }
        workload
    };
    [
        sample(json!({"kind": "actions-runner", "jit_config": "jit"})),
        sample(json!({"kind": "command", "argv": ["/bin/true", "x"]})),
    ]
}

fn every_guest_kind() -> [GuestKind; 2] {
    match GuestKind::Linux {
        GuestKind::Linux | GuestKind::MacOs => {}
    }
    [GuestKind::Linux, GuestKind::MacOs]
}

fn every_phase() -> [Phase; 10] {
    match Phase::Reserved {
        Phase::Reserved
        | Phase::Starting
        | Phase::Retrying
        | Phase::Idle
        | Phase::Running
        | Phase::Finishing
        | Phase::Stopping
        | Phase::Killing
        | Phase::Released
        | Phase::Asking => {}
    }
    [
        Phase::Reserved,
        Phase::Starting,
        Phase::Retrying,
        Phase::Idle,
        Phase::Running,
        Phase::Finishing,
        Phase::Stopping,
        Phase::Killing,
        Phase::Released,
        Phase::Asking,
    ]
}

fn every_slot_end() -> [SlotEnd; 11] {
    match SlotEnd::Ok {
        SlotEnd::Ok
        | SlotEnd::Oom
        | SlotEnd::EvictedMemory
        | SlotEnd::EvictedDisk
        | SlotEnd::Timeout
        | SlotEnd::GuestLost
        | SlotEnd::HostSlept
        | SlotEnd::Stopped
        | SlotEnd::Lost
        | SlotEnd::StartFailed
        | SlotEnd::NoJob => {}
    }
    [
        SlotEnd::Ok,
        SlotEnd::Oom,
        SlotEnd::EvictedMemory,
        SlotEnd::EvictedDisk,
        SlotEnd::Timeout,
        SlotEnd::GuestLost,
        SlotEnd::HostSlept,
        SlotEnd::Stopped,
        SlotEnd::Lost,
        SlotEnd::StartFailed,
        SlotEnd::NoJob,
    ]
}

fn every_end_kind() -> [EndKind; 15] {
    match EndKind::Success {
        EndKind::Success
        | EndKind::Failure
        | EndKind::Cancelled
        | EndKind::Finished
        | EndKind::Timeout
        | EndKind::GuestLost
        | EndKind::EvictedMemory
        | EndKind::EvictedDisk
        | EndKind::HostSlept
        | EndKind::HostShutdown
        | EndKind::DaemonRestart
        | EndKind::Stopped
        | EndKind::StartFailed
        | EndKind::NoJob
        | EndKind::Lost => {}
    }
    [
        EndKind::Success,
        EndKind::Failure,
        EndKind::Cancelled,
        EndKind::Finished,
        EndKind::Timeout,
        EndKind::GuestLost,
        EndKind::EvictedMemory,
        EndKind::EvictedDisk,
        EndKind::HostSlept,
        EndKind::HostShutdown,
        EndKind::DaemonRestart,
        EndKind::Stopped,
        EndKind::StartFailed,
        EndKind::NoJob,
        EndKind::Lost,
    ]
}

fn every_origin() -> [Origin; 4] {
    match Origin::Claimed {
        Origin::Claimed | Origin::Assigned | Origin::AssignedInUse | Origin::Adopted => {}
    }
    [
        Origin::Claimed,
        Origin::Assigned,
        Origin::AssignedInUse,
        Origin::Adopted,
    ]
}

fn psi(some: u32, full: u32) -> Value {
    json!({"some": some, "full": full})
}

fn usage() -> Value {
    json!({
        "memory_bytes": 1, "memory_peak_bytes": 2, "cpu_usec": 3, "disk_bytes": 4, "pids": 5,
        "memory_file_bytes": 6, "pressure": {"memory": psi(1, 2), "cpu": psi(3, 4), "io": psi(5, 6)},
        "memory_peak_no_cache_bytes": 7,
    })
}

fn oom() -> Value {
    let process = |pid: u32| json!({"pid": pid, "name": "cc1", "memory_bytes": 9});
    json!({"process": process(10), "limit_bytes": 11, "largest": [process(10), process(12)]})
}

fn job_state_full() -> Value {
    json!({
        "job": JOB, "pid": 4242, "started_at": 1_700_000_000u64, "stage": "running", "vm_bytes": 2u64 << 30,
        "limit_bytes": 1u64 << 30, "cpus": 2, "image": "1.2.3", "boots": 2, "boot_ms": 900, "usage": usage(),
        "resident_bytes": 13, "scratch_bytes": 14, "cpu_load": 150,
        "pressure_peak": {"memory": psi(1, 2), "cpu": psi(3, 4), "io": psi(5, 6)}, "host_cpu": psi(7, 8),
        "host_cpu_at": 15, "host_cpu_peak": psi(9, 10), "disk_read_bytes": 16, "disk_written_bytes": 17,
        "oom": oom(),
        "end": {
            "end": "failed", "message": "it failed", "at": 1_700_000_100u64,
            "summary": {
                "end": {"kind": "stopped", "reason": "timeout"}, "exit_code": 1, "signal": 9, "usage": usage(),
                "disk_peak_bytes": 18, "oom": oom(), "wall_ms": 19,
            },
        },
    })
}

fn job_state_least() -> Value {
    json!({
        "job": JOB, "pid": 4242, "started_at": 1_700_000_000u64, "stage": "booting", "vm_bytes": 2u64 << 30,
        "limit_bytes": 1u64 << 30, "cpus": 2, "image": "1.2.3", "boots": 1,
    })
}

fn job_request_full() -> Value {
    json!({
        "job": JOB, "host": "host-a", "memory_bytes": 2u64 << 30, "cpus": 2, "scratch_bytes": 8u64 << 30,
        "image": "1.2.3", "workload": {"kind": "actions-runner", "jit_config": "jit"},
        "env": [["NAME", "value"]], "deadline_s": 3600, "docker": true, "trusted": {"allow": {}},
        "guest": "macos", "macos_store": "/store",
    })
}

fn job_request_least() -> Value {
    json!({
        "job": JOB, "host": "host-a", "memory_bytes": 2u64 << 30, "cpus": 2, "scratch_bytes": 8u64 << 30,
        "image": "1.2.3", "workload": {"kind": "command", "argv": ["/bin/true"]}, "env": [], "deadline_s": 3600,
        "docker": false,
    })
}

/// What a service and a vm-host of another build share, as this build has it.
fn vm_host_contract() -> String {
    let mut text = format!(
        "# What a service and a vm-host of another build share under VMHOST_CONTRACT {VMHOST_CONTRACT}. Written by \
         the daemon's contract_guard; never edited: a change takes a new number.\n"
    );
    text += &shape::<JobState>("job-state full", job_state_full(), true);
    text += &shape::<JobState>("job-state least", job_state_least(), false);
    // The socket answers with a state: the same shapes.
    text += &shape::<JobState>(
        "job-state ended least",
        json!({
            "job": JOB, "pid": 4242, "started_at": 1_700_000_000u64, "stage": "ended", "vm_bytes": 1,
            "limit_bytes": 1, "cpus": 1, "image": "1.2.3", "boots": 1, "end": {"end": "ok", "at": 1},
        }),
        false,
    );
    text += &values("stages", &every_stage());
    text += &values("ends", &every_end());
    text += &values("guest ends", &every_guest_end());
    text += &values("stop reasons", &every_stop_reason());
    // The fields of a state and a stop request are listed once: the other stops differ only by their reason.
    for (at, request) in every_request().into_iter().enumerate() {
        let sample = serde_json::to_value(request).expect("written");
        text += &shape::<Request>("request", sample, at < 2);
    }
    text += &shape::<JobRequest>("job-request full", job_request_full(), true);
    text += &shape::<JobRequest>("job-request least", job_request_least(), false);
    for workload in every_workload() {
        text += &shape::<Workload>("workload", workload, true);
    }
    text += &values("guest kinds", &every_guest_kind());
    text += &shape::<Spawned>(
        "pid-note full",
        json!({"pid": 4242, "at": 1_700_000_000u64, "mark": 77}),
        true,
    );
    text += &shape::<Spawned>(
        "pid-note least",
        json!({"pid": 4242, "at": 1_700_000_000u64}),
        false,
    );
    for (name, layout) in [
        ("layout", Layout::new("/state")),
        (
            "layout with job disks",
            Layout::new("/state").with_job_disks(Some(JobDisks::new("/disks"))),
        ),
    ] {
        let paths: [(&str, PathBuf); 13] = [
            ("run", layout.run()),
            ("state", layout.state(JOB)),
            ("socket", layout.socket(JOB)),
            ("pid-note", layout.spawned(JOB)),
            ("job-dir", layout.job_dir(JOB)),
            ("state-job-dir", layout.state_job_dir(JOB)),
            ("console", layout.console(JOB)),
            ("images", layout.images()),
            ("rootfs", layout.rootfs("1.2.3")),
            ("logs", layout.logs()),
            ("machines", layout.machines()),
            ("programs", layout.programs()),
            ("scratch", layout.scratch_templates()),
        ];
        for (what, path) in paths {
            text += &format!("{name} {what}: {}\n", path.display());
        }
    }
    for (name, hosts) in [
        (
            "vm-host command",
            VmHosts::new("/opt/codefusion-runner", "/state"),
        ),
        (
            "vm-host command with job disks",
            VmHosts::new("/opt/codefusion-runner", "/state").with_job_disks(Some(JobDisks::new("/disks"))),
        ),
        (
            "vm-host command in an engine",
            VmHosts::new("/opt/codefusion-runner", "/state").in_engine("/run/engine.sock", "host-a"),
        ),
    ] {
        let command = hosts.command(JOB).expect("a command");
        let words: Vec<String> = std::iter::once(command.get_program())
            .chain(command.get_args())
            .map(|word| word.to_string_lossy().into_owned())
            .collect();
        text += &format!("{name}: {}\n", words.join(" "));
    }
    text += &format!("vm-host scope: {}\n", scope_unit(JOB));
    text
}

fn saved_slot() -> Value {
    json!({"phase": 4, "starts": 1, "end": 7, "oom": true, "ran_job": true, "up": true, "completed": true})
}

fn record_full() -> Value {
    json!({
        "job": JOB, "runner": "host-a-j0000001", "runner_id": 1, "scale_set_id": 7, "repo": "org/app",
        "size": "cf-2g", "docker": true, "macos": true, "memory_bytes": 2u64 << 30, "limit_bytes": 1u64 << 30,
        "cpus": 2, "origin": "claimed", "slot": saved_slot(), "created_at": 1, "boot": "boot-1",
        "unregistered": true,
        "github": {
            "repo": "org/app", "job": "build", "workflow": "ci.yml", "run_id": 42, "event": "push",
            "queued_at": 2, "started_at": 3, "result": "succeeded", "completed_at": 4, "inferred": true,
        },
        "start_reported": true,
        "ended": {
            "kind": "success", "at": 5, "boot_ms": 6, "memory_peak_bytes": 7, "memory_peak_no_cache_bytes": 8,
            "disk_peak_bytes": 9, "cpu_usec": 10, "wall_ms": 11,
            "pressure_peak": {"memory": psi(1, 2), "cpu": psi(3, 4), "io": psi(5, 6)}, "host_cpu_peak": psi(7, 8),
            "disk_read_bytes": 12, "disk_written_bytes": 13, "message": "done",
        },
        "end_reported": true, "oom": true, "rules": RULES,
        "test_run": {"label": "cf-2g", "started_at": 14}, "probe": true,
    })
}

fn record_least() -> Value {
    json!({
        "job": JOB, "runner": "host-a-j0000001", "runner_id": null, "scale_set_id": 7, "repo": "org/app",
        "size": null, "docker": false, "memory_bytes": 2u64 << 30, "limit_bytes": 1u64 << 30, "cpus": 2,
        "origin": "claimed", "slot": null, "created_at": 1, "boot": "boot-1", "unregistered": false,
        "github": null, "start_reported": false, "ended": null, "end_reported": false, "oom": false,
        "rules": RULES,
    })
}

/// The record as this build writes it, under [`RULES`].
fn records_contract() -> String {
    let mut text = format!(
        "# The machine's record under RULES {RULES}. Written by the daemon's contract_guard; never edited: a change \
         takes a new number.\n"
    );
    text += &shape::<Record>("record full", record_full(), true);
    text += &shape::<Record>("record least", record_least(), false);
    // A record keeps its slot's phase and end by their place in these lists.
    let places = |names: Vec<String>| names.join(" ");
    text += &format!(
        "phases by number: {}\n",
        places(PHASES.iter().map(|p| format!("{p:?}")).collect())
    );
    text += &format!(
        "ends by number: {}\n",
        places(ENDS.iter().map(|e| format!("{e:?}")).collect())
    );
    text += &format!(
        "end kinds: {}\n",
        places(every_end_kind().iter().map(|k| k.name().to_string()).collect())
    );
    text += &format!(
        "origins: {}\n",
        places(every_origin().iter().map(|o| o.name().to_string()).collect())
    );
    text
}

#[test]
fn what_a_vm_host_of_another_build_shares_changes_only_with_its_number() {
    let checked = cf_vmhost::contract::guard(
        &vm_host_dir(),
        "vm-host",
        VMHOST_CONTRACT,
        &vm_host_contract(),
        "VMHOST_CONTRACT (crates/vmhost/src/contract.rs)",
        VM_HOST_FIXTURE_SHA256,
    );
    assert_eq!(checked, Ok(()));
}

#[test]
fn a_record_changes_only_with_its_rules() {
    let checked = cf_vmhost::contract::guard(
        &records_dir(),
        "records",
        RULES,
        &records_contract(),
        "RULES (crates/daemon/src/records.rs)",
        RECORDS_FIXTURE_SHA256,
    );
    assert_eq!(checked, Ok(()));
}

/// A record writes its slot's phase and end by their place in `PHASES` and `ENDS`, and one that is not there by
/// the first place, which reads back as another phase or end. Every one has its place, and one place each.
#[test]
fn every_phase_and_end_of_a_slot_has_a_place_of_its_own_in_a_record() {
    let mut places: Vec<usize> = every_phase()
        .iter()
        .map(|phase| {
            PHASES
                .iter()
                .position(|p| p == phase)
                .unwrap_or_else(|| panic!("{phase:?} has no place in PHASES"))
        })
        .collect();
    places.sort_unstable();
    places.dedup();
    assert_eq!(places.len(), PHASES.len());
    let mut places: Vec<usize> = every_slot_end()
        .iter()
        .map(|end| {
            ENDS.iter()
                .position(|e| e == end)
                .unwrap_or_else(|| panic!("{end:?} has no place in ENDS"))
        })
        .collect();
    places.sort_unstable();
    places.dedup();
    assert_eq!(places.len(), ENDS.len());
    assert_eq!(every_end_kind(), EndKind::ALL, "EndKind::ALL misses a kind");
}
