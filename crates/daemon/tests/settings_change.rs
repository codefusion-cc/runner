//! The console's `settings` command as the Runner reads it: the console's keys, each a value of its kind or `null`,
//! read into the settings files' keys.

use cf_daemon::update::{SETTINGS, SettingsChange, setting};
use proptest::prelude::*;
use serde_json::{Value, json};

fn read(args: Value) -> Result<SettingsChange, String> {
    SettingsChange::from_args(Some(&args))
}

/// The change of these settings, by the files' keys; `null` puts one back.
fn change(values: &[(&'static str, Value)]) -> SettingsChange {
    SettingsChange::of(
        values
            .iter()
            .map(|(key, value)| (*key, (!value.is_null()).then(|| value.clone()))),
    )
}

/// The value the command gives the setting with this key in the files.
fn value_of(args: Value, file: &str) -> Result<Option<Option<Value>>, String> {
    read(args).map(|change| change.get(file).map(|value| value.cloned()))
}

#[test]
fn each_key_the_runner_has_is_read_and_null_puts_it_back() {
    assert_eq!(
        read(json!({
            "maxJobs": 3, "idleMinutes": 20, "minFreeMemoryPercent": 8, "maxJobHours": 6,
            "ciMemoryGb": 24.5, "ciCpus": 6, "vcpus": {"cf-4g": 2}, "cpuOvercommitPercent": 150
        })),
        Ok(change(&[
            ("max_jobs", json!(3)),
            ("idle_minutes", json!(20)),
            ("min_free_memory_percent", json!(8)),
            ("deadline_minutes", json!(360)),
            ("ci_memory_gb", json!(24.5)),
            ("ci_cpus", json!(6)),
            ("vcpus", json!({"cf-4g": 2})),
            ("cpu_overcommit_percent", json!(150)),
        ]))
    );
    let every: serde_json::Map<String, Value> = SETTINGS
        .iter()
        .map(|setting| (setting.console.to_string(), Value::Null))
        .collect();
    let cleared = read(Value::Object(every)).expect("read");
    assert_eq!(cleared.values().count(), SETTINGS.len());
    assert!(cleared.values().all(|(_, value)| value.is_none()), "{cleared:?}");
    assert_eq!(
        read(json!({"maxJobs": 1})),
        Ok(change(&[("max_jobs", json!(1))])),
        "a key left out is left as it is"
    );
}

/// Every setting has one name at the console and one key in the files, none twice, and the console's is never the
/// file's: nothing the console says names a key of the file it may not set.
#[test]
fn each_setting_has_its_own_names() {
    let mut console: Vec<_> = SETTINGS.iter().map(|setting| setting.console).collect();
    let mut file: Vec<_> = SETTINGS.iter().map(|setting| setting.file).collect();
    console.sort_unstable();
    console.dedup();
    file.sort_unstable();
    file.dedup();
    assert_eq!((console.len(), file.len()), (SETTINGS.len(), SETTINGS.len()));
    for name in [
        "machine",
        "state_dir",
        "console",
        "image",
        "class",
        "console_limits",
        "use",
    ] {
        assert!(!file.contains(&name), "{name}");
    }
    assert_eq!(setting("maxJobs").map(|s| s.file), Some("max_jobs"));
    assert_eq!(setting("max_jobs").map(|s| s.file), None);
    let live: Vec<_> = SETTINGS
        .iter()
        .filter(|setting| setting.live)
        .map(|setting| setting.console)
        .collect();
    assert_eq!(
        live,
        [
            "maxJobs",
            "idleMinutes",
            "minFreeMemoryPercent",
            "ciMemoryGb",
            "ciCpus",
            "vcpus",
            "cpuOvercommitPercent"
        ],
        "the budget's numbers apply at once; labels, repositories and the longest job take a start"
    );
}

#[test]
fn labels_kept_labels_and_repositories_are_lists_of_names_and_null_puts_them_back() {
    assert_eq!(
        read(
            json!({"labels": ["cf-linux", "cf-ops"], "onlyLabels": ["cf-ops"], "repos": ["codefusion-cc/heimforge"]})
        ),
        Ok(change(&[
            ("labels", json!(["cf-linux", "cf-ops"])),
            ("only_labels", json!(["cf-ops"])),
            ("repos", json!(["codefusion-cc/heimforge"])),
        ]))
    );
    assert_eq!(
        read(json!({"labels": null, "onlyLabels": null, "repos": null})),
        Ok(change(&[
            ("labels", Value::Null),
            ("only_labels", Value::Null),
            ("repos", Value::Null)
        ]))
    );
    assert_eq!(
        value_of(json!({"onlyLabels": []}), "only_labels"),
        Ok(Some(Some(json!([])))),
        "an empty list is a list"
    );
    assert_eq!(
        value_of(json!({"labels": []}), "labels"),
        Ok(Some(Some(json!([])))),
        "a host of no labels serves the jobs that ask for none"
    );
    assert_eq!(
        read(json!({"repos": []})),
        Err(
            "repositories: an empty list would serve every private repository; send null for the host's own"
                .into()
        ),
        "in the file an empty list serves them all"
    );
    let hundred: Vec<String> = (0..100).map(|i| format!("org/app{i}")).collect();
    assert!(read(json!({"repos": hundred})).is_ok(), "a hundred names");
    let too_many: Vec<String> = (0..101).map(|i| format!("org/app{i}")).collect();
    assert_eq!(
        read(json!({"repos": too_many})),
        Err("repositories: a list of owner/name".into())
    );
    for bad in [
        json!("cf-ops"),
        json!(["cf-ops", 3]),
        json!([null]),
        json!({"cf-ops": true}),
        json!([["cf-ops"]]),
        json!(["x".repeat(201)]),
        json!(3),
    ] {
        assert_eq!(
            read(json!({"onlyLabels": bad})),
            Err("only labels: a list of host labels".into()),
            "{bad}"
        );
    }
}

#[test]
fn whole_numbers_may_come_as_floats_and_nothing_else_is_whole() {
    assert_eq!(
        value_of(json!({"maxJobs": 2.0}), "max_jobs"),
        Ok(Some(Some(json!(2))))
    );
    assert_eq!(
        value_of(json!({"maxJobs": 0}), "max_jobs"),
        Ok(Some(Some(json!(0)))),
        "the file says 0 is too few"
    );
    for bad in [
        json!(2.5),
        json!(-1),
        json!("2"),
        json!(true),
        json!([2]),
        json!({"n": 2}),
        json!(4_294_967_296_u64),
    ] {
        assert_eq!(
            read(json!({"maxJobs": bad})),
            Err("jobs at once: a whole number".into()),
            "{bad}"
        );
        assert_eq!(
            read(json!({"ciCpus": bad})),
            Err("CPUs for CI: a whole number".into()),
            "{bad}"
        );
    }
    assert_eq!(
        read(json!({"minFreeMemoryPercent": 8.5})),
        Err("the memory kept free: a whole number".into())
    );
    assert_eq!(
        read(json!({"idleMinutes": -0.5})),
        Err("idle minutes: a whole number".into())
    );
    assert_eq!(
        value_of(json!({"idleMinutes": 4_294_967_295_u64}), "idle_minutes"),
        Ok(Some(Some(json!(u32::MAX))))
    );
}

#[test]
fn the_longest_job_is_hours_in_whole_minutes() {
    assert_eq!(
        value_of(json!({"maxJobHours": 0.5}), "deadline_minutes"),
        Ok(Some(Some(json!(30))))
    );
    assert_eq!(
        value_of(json!({"maxJobHours": 72}), "deadline_minutes"),
        Ok(Some(Some(json!(4320))))
    );
    assert_eq!(
        value_of(json!({"maxJobHours": 0}), "deadline_minutes"),
        Ok(Some(Some(json!(0))))
    );
    for bad in [json!(1.0 / 7.0), json!(-1), json!("6"), json!(1e300)] {
        assert_eq!(
            read(json!({"maxJobHours": bad})),
            Err("the longest job: hours in whole minutes".into()),
            "{bad}"
        );
    }
}

/// CI's memory is any number of GB the file then bounds, kept as sent.
#[test]
fn cis_memory_is_a_number_of_gb() {
    for gb in [json!(0), json!(0.5), json!(24), json!(24.25), json!(1e300)] {
        assert_eq!(
            value_of(json!({ "ciMemoryGb": gb }), "ci_memory_gb"),
            Ok(Some(Some(gb.clone()))),
            "{gb}"
        );
    }
    for bad in [
        json!(-1),
        json!(-0.5),
        json!("24"),
        json!(true),
        json!([24]),
        json!({"gb": 24}),
    ] {
        assert_eq!(
            read(json!({ "ciMemoryGb": bad })),
            Err("memory for CI: a number of GB".into()),
            "{bad}"
        );
    }
}

/// vCPUs per size: an object of labels and whole numbers. Whether a label is a size is the file's to say, so a label
/// that names none, or a path, is read as sent and never becomes more than a key.
#[test]
fn vcpus_per_size_are_an_object_of_labels_and_whole_numbers() {
    assert_eq!(
        value_of(json!({"vcpus": {"cf-4g": 2.0, "cf-8g": 4}}), "vcpus"),
        Ok(Some(Some(json!({"cf-4g": 2, "cf-8g": 4}))))
    );
    assert_eq!(value_of(json!({"vcpus": {}}), "vcpus"), Ok(Some(Some(json!({})))));
    assert_eq!(
        value_of(json!({"vcpus": {"../../etc/passwd": 2}}), "vcpus"),
        Ok(Some(Some(json!({"../../etc/passwd": 2})))),
        "the file refuses it as no size"
    );
    let wrong = Err("vCPUs per size: an object of size labels and whole numbers".to_string());
    let nine: serde_json::Map<String, Value> = (0..9).map(|i| (format!("cf-{i}g"), json!(1))).collect();
    for bad in [
        json!(2),
        json!(["cf-4g", 2]),
        json!({"cf-4g": 2.5}),
        json!({"cf-4g": -1}),
        json!({"cf-4g": "2"}),
        json!({"cf-4g": null}),
        json!({"cf-4g": {"vcpus": 2}}),
        json!({ "x".repeat(41): 2 }),
        Value::Object(nine),
    ] {
        assert_eq!(read(json!({ "vcpus": bad })), wrong, "{bad}");
    }
}

/// The CPU overcommit is a whole percent or `null`; whether the file takes that percent on this host is the file's to
/// say, so a percent out of its range is read as sent.
#[test]
fn the_cpu_overcommit_is_a_whole_percent_and_null_puts_it_back() {
    let overcommit =
        |value: Value| value_of(json!({ "cpuOvercommitPercent": value }), "cpu_overcommit_percent");
    for percent in [0, 99, 100, 101, 150, 200, 201, u32::MAX] {
        assert_eq!(
            overcommit(json!(percent)),
            Ok(Some(Some(json!(percent)))),
            "{percent}"
        );
    }
    assert_eq!(overcommit(json!(150.0)), Ok(Some(Some(json!(150)))));
    assert_eq!(overcommit(Value::Null), Ok(Some(None)));
    for bad in [
        json!(150.5),
        json!(-1),
        json!(-150),
        json!("150"),
        json!(true),
        json!([150]),
        json!({"percent": 150}),
        json!(4_294_967_296_u64),
        json!(1e300),
    ] {
        assert_eq!(
            overcommit(bad.clone()),
            Err("CPU overcommit: a whole percent".into()),
            "{bad}"
        );
    }
    assert_eq!(
        read(json!({"maxJobs": 2, "cpuOvercommitPercent": 150, "repos": null})),
        Ok(change(&[
            ("max_jobs", json!(2)),
            ("repos", Value::Null),
            ("cpu_overcommit_percent", json!(150))
        ])),
        "beside other keys"
    );
    assert_eq!(
        value_of(json!({"maxJobs": 2}), "cpu_overcommit_percent"),
        Ok(None),
        "a command that does not name it leaves it as it is"
    );
    assert_eq!(
        read(json!({"cpuOvercommitPercent": 150, "cpuAdmission": "measured"})),
        Err("`cpuAdmission` is no setting of the Runner".into()),
        "an unknown key beside it is still refused by name"
    );
    assert_eq!(
        read(json!({"cpu_overcommit_percent": 150})),
        Err("`cpu_overcommit_percent` is no setting of the Runner".into()),
        "the file's own name is not the console's"
    );
}

#[test]
fn the_cf_runners_managers_settings_are_refused_by_name() {
    assert_eq!(
        read(json!({"maxJobs": 2, "jobMemoryGb": 6})),
        Err("memory per job: each job gets the memory its label names, cf-2g to cf-8g".into())
    );
    assert_eq!(
        read(json!({"jobCpus": 4})),
        Err("CPUs per job: each job gets the CPUs of its machine's size".into())
    );
    assert_eq!(
        read(json!({"maxLoadPerCpu": 1.5})),
        Err("load per CPU: the Runner starts jobs by the memory and CPUs they get, not by load".into())
    );
    assert_eq!(
        read(json!({"color": "blue"})),
        Err("`color` is no setting of the Runner".into())
    );
    let long = "k".repeat(500);
    assert_eq!(
        read(json!({ long: 1 })),
        Err(format!("`{}` is no setting of the Runner", "k".repeat(40)))
    );
    assert_eq!(
        read(json!({"a\u{1b}[2J\r\nb": 1})),
        Err("`a [2J  b` is no setting of the Runner".into()),
        "control characters are said as spaces"
    );
    for key in [
        "state_dir",
        "machine",
        "console_limits",
        "../console-settings.json",
    ] {
        assert_eq!(
            read(json!({ key: 1 })),
            Err(format!("`{key}` is no setting of the Runner")),
            "{key}"
        );
    }
}

/// Ten thousand keys: the first one the Runner does not have is refused, whatever follows.
#[test]
fn a_command_of_ten_thousand_keys_is_refused_by_the_first_unknown() {
    let mut args: serde_json::Map<String, Value> =
        (0..10_000).map(|i| (format!("k{i:05}"), json!(i))).collect();
    args.insert("maxJobs".into(), json!(2));
    assert_eq!(
        read(Value::Object(args)),
        Err("`k00000` is no setting of the Runner".into())
    );
}

#[test]
fn a_command_with_no_settings_is_refused() {
    assert_eq!(
        SettingsChange::from_args(None),
        Err("the command names no settings".into())
    );
    for args in [json!(null), json!([]), json!("maxJobs"), json!(3)] {
        assert_eq!(
            read(args.clone()),
            Err("the command names no settings".into()),
            "{args}"
        );
    }
    assert_eq!(read(json!({})), Err("the command changes no setting".into()));
}

proptest! {
    /// Any change the console's dialog can send is read as it was meant, whatever it holds.
    #[test]
    fn what_the_console_sends_is_read_as_sent(
        jobs in prop::option::of(prop::option::of(1u32..=32)),
        idle in prop::option::of(prop::option::of(0u32..=1440)),
        floor in prop::option::of(prop::option::of(1u32..=90)),
        half_hours in prop::option::of(prop::option::of(1u64..=144)),
        overcommit in prop::option::of(prop::option::of(100u32..=200)),
        cpus in prop::option::of(prop::option::of(1u32..=64)),
        quarter_gb in prop::option::of(prop::option::of(1u32..=1024)),
        vcpus in prop::option::of(prop::option::of(prop::collection::btree_map(
            prop::sample::select(vec!["cf-2g", "cf-4g", "cf-6g", "cf-8g"]),
            1u32..=8,
            0..4,
        ))),
    ) {
        let mut args = serde_json::Map::new();
        let mut expected = Vec::new();
        let mut put = |console: &str, file: &'static str, sent: Option<Option<Value>>, read: Option<Option<Value>>| {
            if let (Some(sent), Some(read)) = (sent, read) {
                args.insert(console.into(), sent.unwrap_or(Value::Null));
                expected.push((file, read.unwrap_or(Value::Null)));
            }
        };
        put("maxJobs", "max_jobs", jobs.map(|v| v.map(Value::from)), jobs.map(|v| v.map(Value::from)));
        put("idleMinutes", "idle_minutes", idle.map(|v| v.map(Value::from)), idle.map(|v| v.map(Value::from)));
        put(
            "minFreeMemoryPercent",
            "min_free_memory_percent",
            floor.map(|v| v.map(Value::from)),
            floor.map(|v| v.map(Value::from)),
        );
        put(
            "maxJobHours",
            "deadline_minutes",
            half_hours.map(|v| v.map(|h| Value::from(h as f64 / 2.0))),
            half_hours.map(|v| v.map(|h| Value::from(h * 30))),
        );
        put(
            "cpuOvercommitPercent",
            "cpu_overcommit_percent",
            overcommit.map(|v| v.map(Value::from)),
            overcommit.map(|v| v.map(Value::from)),
        );
        put("ciCpus", "ci_cpus", cpus.map(|v| v.map(Value::from)), cpus.map(|v| v.map(Value::from)));
        let gb = quarter_gb.map(|v| v.map(|q| Value::from(f64::from(q) / 4.0)));
        put("ciMemoryGb", "ci_memory_gb", gb.clone(), gb);
        let sizes = vcpus.map(|v| v.map(|sizes| json!(sizes)));
        put("vcpus", "vcpus", sizes.clone(), sizes);
        let read = SettingsChange::from_args(Some(&Value::Object(args.clone())));
        if args.is_empty() {
            prop_assert!(read.is_err());
        } else {
            prop_assert_eq!(read, Ok(change(&expected)));
        }
    }

    /// Whatever the console sends, the command is read or refused; nothing it sends is taken without its setting's
    /// check.
    #[test]
    fn anything_sent_is_read_as_a_setting_or_refused(
        key in prop::sample::select(SETTINGS.iter().map(|setting| setting.console).collect::<Vec<_>>()),
        value in prop_oneof![
            any::<i64>().prop_map(Value::from),
            any::<f64>().prop_map(|f| json!(f)),
            ".{0,8}".prop_map(Value::from),
            any::<bool>().prop_map(Value::from),
            Just(json!([[1]])),
            Just(json!({"a": {"b": 1}})),
        ],
    ) {
        if let Ok(read) = read(json!({ key: value.clone() })) {
            let file = setting(key).expect("a setting").file;
            let taken = read.get(file).expect("the key it names").expect("a value");
            prop_assert!(taken.is_number() || taken.is_array() || taken.is_object(), "{key}: {value} as {taken}");
            prop_assert!(!(value.is_string() || value.is_boolean()), "{key}: {value}");
        }
    }
}
