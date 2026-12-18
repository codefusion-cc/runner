//! The guards of what a service and the vm-hosts and records of another build share ([`cf_vmhost::contract`],
//! [`crate::RULES`]). Each part is written out from the current types and code and compared byte for byte with the
//! file kept for its number, whose hash the code keeps beside the number: a change fails here until the code says
//! it is one.
//!
//! Each shape is read from samples that fill every field it has, and written again: each must come out as it went
//! in. Every field is listed with its kinds ([`fields`]), one the type leaves out included, and the test fails while
//! a sample does not fill one: a field added to a shared type lands in the file. Each field is tried without its key:
//! it is `required` when the type then refuses the sample, else `may be left out`, and the least sample, kept in the
//! file as the type writes it, is the full one without all that may be left out: a default changed or a new field
//! written as `null` changes it. Every object of a sample, given a key no build knows, must still be read: the
//! contract's rule that an added field keeps the number rests on that. Every value of each closed enum that reaches
//! a shared file or the wire is written out, and a value added fails to compile here until it is listed.

mod fields;

use std::path::{Path, PathBuf};

use cf_budget::Origin;
use cf_guest_proto::{CacheFound, GuestEnd, StopReason, Workload};
use cf_lifecycle::{End as SlotEnd, Phase};
use cf_vmhost::contract::VMHOST_NUMBERED;
use cf_vmhost::control::Request;
use cf_vmhost::{End, GuestKind, JobDisks, JobRequest, JobState, Layout, Stage, VMHOST_CONTRACT};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::EndKind;
use crate::records::{ENDS, PHASES, RECORDS_NUMBERED, RULES, Record};
use crate::vms::{Spawned, VmHosts, scope_unit};

const JOB: &str = "j0000001";

fn vm_host_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../vmhost/contract")
}

fn records_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("contract")
}

/// A key no build knows, added to every object of a sample.
const UNKNOWN: &str = "added_by_a_later_build";

/// One step down a sample: a key of an object, or every element of an array.
#[derive(Clone, PartialEq)]
enum Step {
    Key(String),
    Each,
}

/// The path of `steps` as [`fields`] writes it.
fn path_of(steps: &[Step]) -> String {
    steps
        .iter()
        .map(|step| match step {
            Step::Key(key) => format!(".{key}"),
            Step::Each => "[]".into(),
        })
        .collect()
}

/// Every key of every object in `value`, a parent's before its children's, each once.
fn keys(value: &Value, at: &mut Vec<Step>, found: &mut Vec<Vec<Step>>) {
    match value {
        Value::Object(map) => {
            for (key, inner) in map {
                at.push(Step::Key(key.clone()));
                if !found.contains(at) {
                    found.push(at.clone());
                }
                keys(inner, at, found);
                at.pop();
            }
        }
        Value::Array(items) => {
            at.push(Step::Each);
            for item in items {
                keys(item, at, found);
            }
            at.pop();
        }
        _ => {}
    }
}

/// `value` without the key that `steps` lead to, in every element of an array on the way.
fn remove(value: &mut Value, steps: &[Step]) {
    match (steps, value) {
        ([Step::Key(key)], Value::Object(map)) => {
            map.remove(key);
        }
        ([Step::Key(key), rest @ ..], Value::Object(map)) => {
            if let Some(inner) = map.get_mut(key) {
                remove(inner, rest);
            }
        }
        ([Step::Each, rest @ ..], Value::Array(items)) => {
            for item in items {
                remove(item, rest);
            }
        }
        _ => {}
    }
}

/// `value` with [`UNKNOWN`] in every object.
fn add_unknown(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.values_mut().for_each(add_unknown);
            map.insert(UNKNOWN.into(), json!(1));
        }
        Value::Array(items) => items.iter_mut().for_each(add_unknown),
        _ => {}
    }
}

/// The lines of a shared type `T`, from `samples` (a label, empty for the only one, and a sample that fills every
/// field it has): each field of all of them once, with its kinds and, for a key of an object, whether it is
/// required; then the least of each sample as `T` writes it, which pins the defaults of what may be left out and the
/// tags of an enum's values.
fn shape<T: Serialize + DeserializeOwned>(name: &str, samples: &[(&str, Value)]) -> String {
    let reads = |value: &Value| serde_json::from_value::<T>(value.clone());
    let mut text = String::new();
    let mut leasts = String::new();
    let mut fields: Vec<fields::Field> = Vec::new();
    let mut required: Vec<(String, bool)> = Vec::new();
    for (label, sample) in samples {
        let key = if label.is_empty() {
            name.to_string()
        } else {
            format!("{name} {label}")
        };
        let read = reads(sample)
            .unwrap_or_else(|error| panic!("{key}: the current type does not read its sample: {error}"));
        let written = serde_json::to_value(&read).expect("written");
        assert_eq!(
            &written, sample,
            "{key}: the current type does not write its sample back as it was"
        );
        for (path, kinds) in fields::of(&read) {
            assert!(
                !kinds.iter().any(|kind| kind == "skipped" || kind == "none"),
                "{key}: the sample leaves `{path}` out: fill it, so that the field is written down"
            );
            match fields.iter_mut().find(|(known, _)| *known == path) {
                Some((_, known)) => {
                    for kind in kinds {
                        if !known.contains(&kind) {
                            known.push(kind);
                        }
                    }
                }
                None => fields.push((path, kinds)),
            }
        }
        let mut later = sample.clone();
        add_unknown(&mut later);
        if let Err(error) = reads(&later) {
            panic!(
                "{key}: the current type refuses a field it does not know ({error}), so a field a later build adds \
                 would stop it: the contract's rule rests on every side passing over such fields"
            );
        }
        let mut found = Vec::new();
        keys(sample, &mut Vec::new(), &mut found);
        let mut least = sample.clone();
        for steps in &found {
            let mut without = sample.clone();
            remove(&mut without, steps);
            let needed = reads(&without).is_err();
            if !needed {
                remove(&mut least, steps);
            }
            let path = path_of(steps);
            match required.iter_mut().find(|(known, _)| *known == path) {
                Some((_, known)) => *known |= needed,
                None => required.push((path, needed)),
            }
        }
        let least = reads(&least).unwrap_or_else(|error| {
            panic!("{key}: the sample without all that may be left out is not read: {error}")
        });
        leasts += &format!(
            "{key} least: {}\n",
            serde_json::to_string(&least).expect("written")
        );
    }
    for (path, kinds) in fields {
        text += &format!("{name} field {path}: {}", kinds.join(" "));
        match required.iter().find(|(known, _)| *known == path) {
            Some((_, true)) => text += ", required",
            Some((_, false)) => text += ", may be left out",
            None => {}
        }
        text += "\n";
    }
    text + &leasts
}

/// The values of the enum `name`, as they are written, on one line: `values <name>`, which the guard asks for each
/// enum a field names.
fn values<T: Serialize>(name: &str, values: &[T]) -> String {
    let written: Vec<Value> = values
        .iter()
        .map(|value| serde_json::to_value(value).expect("written"))
        .collect();
    format!(
        "values {name}: {}\n",
        serde_json::to_string(&written).expect("written")
    )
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

fn every_cache_found() -> [CacheFound; 3] {
    match CacheFound::Fresh {
        CacheFound::Fresh | CacheFound::Reused | CacheFound::Replaced => {}
    }
    [CacheFound::Fresh, CacheFound::Reused, CacheFound::Replaced]
}

fn cache_end() -> Value {
    json!({"found": "reused", "clean": true, "docker": true})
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

fn every_workload() -> [(&'static str, Value); 2] {
    let sample = |workload: Value| {
        let read: Workload = serde_json::from_value(workload.clone()).expect("a workload");
        match read {
            Workload::ActionsRunner { .. } | Workload::Command { .. } => {}
        }
        workload
    };
    [
        (
            "actions-runner",
            sample(json!({"kind": "actions-runner", "jit_config": "jit"})),
        ),
        (
            "command",
            sample(json!({"kind": "command", "argv": ["/bin/true", "x"]})),
        ),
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
    EndKind::ALL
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
        "host_cpu_at": 15, "host_cpu_peak": psi(9, 10), "host_io_peak": psi(11, 12),
        "disk_read_bytes": 16, "disk_written_bytes": 17,
        "oom": oom(),
        "end": {
            "end": "failed", "message": "it failed", "at": 1_700_000_100u64,
            "summary": {
                "end": {"kind": "stopped", "reason": "timeout"}, "exit_code": 1, "signal": 9, "usage": usage(),
                "disk_peak_bytes": 18, "oom": oom(), "wall_ms": 19, "cache": cache_end(),
            },
        },
    })
}

fn job_request_full() -> Value {
    json!({
        "job": JOB, "host": "host-a", "memory_bytes": 2u64 << 30, "cpus": 2, "scratch_bytes": 8u64 << 30,
        "image": "1.2.3", "workload": {"kind": "actions-runner", "jit_config": "jit"},
        "env": [["NAME", "value"]], "deadline_s": 3600, "docker": true, "trusted": {"allow": {}},
        "guest": "macos", "macos_store": "/store", "cache": "/cache/job.img",
    })
}

/// What a service and a vm-host of another build share, as this build has it.
fn vm_host_contract() -> String {
    let mut text = format!(
        "# What a service and a vm-host of another build share under VMHOST_CONTRACT {VMHOST_CONTRACT}. Written by \
         the daemon's contract_guard; never edited by hand.\n"
    );
    text += &shape::<JobState>("job-state", &[("", job_state_full())]);
    text += &values("CacheFound", &every_cache_found());
    text += &values("Stage", &every_stage());
    text += &values("End", &every_end());
    text += &values("GuestEnd", &every_guest_end());
    text += &values("StopReason", &every_stop_reason());
    let requests: Vec<(String, Value)> = every_request()
        .into_iter()
        .map(|request| {
            let sample = serde_json::to_value(request).expect("written");
            let label = [&sample["cmd"], &sample["reason"]]
                .into_iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ");
            (label, sample)
        })
        .collect();
    let requests: Vec<(&str, Value)> = requests
        .iter()
        .map(|(label, sample)| (label.as_str(), sample.clone()))
        .collect();
    text += &shape::<Request>("request", &requests);
    text += &shape::<JobRequest>("job-request", &[("", job_request_full())]);
    text += &shape::<Workload>("workload", &every_workload());
    text += &values("GuestKind", &every_guest_kind());
    text += &shape::<Spawned>(
        "pid-note",
        &[("", json!({"pid": 4242, "at": 1_700_000_000u64, "mark": 77}))],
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
        // How a Linux service starts each: in a scope of its own, which lets the machine outlive the service.
        (
            "vm-host command in a scope",
            VmHosts::new("/opt/codefusion-runner", "/state").in_scopes("/usr/bin/systemd-run"),
        ),
    ] {
        let words: Vec<String> = hosts
            .words(JOB)
            .iter()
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
        "cache_copy": {
            "key": "repo-7", "repo_id": 7, "path": "/cache/job.img", "from": 1,
            "default_branch": "main", "end": cache_end(),
            "run": {
                "head_branch": "main", "head_repository": "org/app", "event": "push",
                "head_sha": "a".repeat(40), "on_default_branch": true,
            },
        },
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
            "host_io_peak": psi(9, 10), "disk_read_bytes": 12, "disk_written_bytes": 13, "message": "done",
        },
        "end_reported": true, "oom": true, "rules": RULES,
        "test_run": {"label": "cf-2g", "started_at": 14}, "probe": true,
    })
}

/// The record as this build writes it, under [`RULES`].
fn records_contract() -> String {
    let mut text = format!(
        "# The machine's record under RULES {RULES}. Written by the daemon's contract_guard; never edited by \
         hand.\n"
    );
    text += &shape::<Record>("record", &[("", record_full())]);
    text += &values("CacheFound", &every_cache_found());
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
    let checked =
        cf_vmhost::contract::guard(&vm_host_dir(), &VMHOST_NUMBERED, "vm-host", &vm_host_contract());
    assert_eq!(checked, Ok(()));
}

#[test]
fn a_record_changes_only_with_its_rules() {
    let checked =
        cf_vmhost::contract::guard(&records_dir(), &RECORDS_NUMBERED, "records", &records_contract());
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
}
