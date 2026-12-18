//! The console's settings: what its `settings` command changed of the host's settings file, kept in a file of their
//! own in the state folder. The host's file is where the Runner starts from and the command never writes it; what
//! applies is the host's file with these on top, checked as a whole as a Runner that starts checks its file.
//!
//! The file is one JSON object of the settings file's own keys ([`cf_daemon::update::SETTINGS`]), written whole for
//! this user alone. A Runner that cannot use it (cut short, no JSON, a key it does not know, a value the host's file
//! no longer allows) starts on the host's file alone and keeps the file aside as [`SET_ASIDE`], with why in
//! [`SET_ASIDE_WHY`], until a later command writes a fresh one.

use std::path::{Path, PathBuf};

use cf_daemon::update::{SETTINGS, SettingsChange};
use serde_json::{Map, Value};

/// The console's settings, in the state folder.
pub const FILE: &str = "console-settings.json";
/// The console's settings a Runner could not start on, kept aside.
pub const SET_ASIDE: &str = "console-settings.set-aside.json";
/// Why they were kept aside, for the report.
const SET_ASIDE_WHY: &str = "console-settings.set-aside.why";
/// The most the file may hold: far more than every setting at its longest.
const MOST_BYTES: u64 = 64 * 1024;
/// The most of why the console's settings are not applied that the report carries.
const WHY_CHARS: usize = 300;

/// The console's settings: by the settings file's keys, the values that go over the host's.
pub type Overrides = Map<String, Value>;

/// The console's settings in the state folder `state`, as they are now: `None` when there is no file, else the
/// settings and the file's bytes, or why no Runner may use them.
pub fn read(state: &Path) -> Result<Option<(Overrides, Vec<u8>)>, String> {
    let Some(bytes) = load(state)? else {
        return Ok(None);
    };
    Ok(Some((settings_in(state, &bytes)?, bytes)))
}

/// The console's file's bytes, up to one past the most it may hold: `None` when there is no file, or why it could not
/// be read, which says nothing of what it holds.
pub fn load(state: &Path) -> Result<Option<Vec<u8>>, String> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let path = path(state);
    // Never blocks: a pipe or a device in its place is no file of settings.
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("{}: {error}", path.display())),
    };
    if !file.metadata().is_ok_and(|meta| meta.is_file()) {
        return Err(format!("{}: no file", path.display()));
    }
    let mut bytes = Vec::new();
    use std::io::Read as _;
    file.take(MOST_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| format!("{}: {error}", path.display()))?;
    Ok(Some(bytes))
}

/// The console's settings in its file's `bytes`, or why no Runner may use them.
pub fn settings_in(state: &Path, bytes: &[u8]) -> Result<Overrides, String> {
    let path = path(state);
    if bytes.len() as u64 > MOST_BYTES {
        return Err(format!("{}: more than {} KiB", path.display(), MOST_BYTES / 1024));
    }
    parse(bytes).map_err(|why| format!("{}: {why}", path.display()))
}

/// The console's settings in a file's bytes: one object of the settings it may set, none `null`.
fn parse(bytes: &[u8]) -> Result<Overrides, String> {
    let Value::Object(overrides) =
        serde_json::from_slice::<Value>(bytes).map_err(|error| error.to_string())?
    else {
        return Err("no JSON object".into());
    };
    for (key, value) in &overrides {
        if !SETTINGS.iter().any(|setting| setting.file == key) {
            return Err(format!(
                "`{}` is no setting this Runner takes from the console",
                key.chars().take(40).collect::<String>()
            ));
        }
        if value.is_null() {
            return Err(format!("{key}: null"));
        }
        // The console's command refuses it; in the host's file it serves every private repository.
        if key == "repos" && value.as_array().is_some_and(Vec::is_empty) {
            return Err("repos: an empty list, which would serve every private repository".into());
        }
    }
    Ok(overrides)
}

/// The text the console's settings are written as.
pub fn text(overrides: &Overrides) -> Vec<u8> {
    let mut text = serde_json::to_string_pretty(overrides).expect("a map of JSON values");
    text.push('\n');
    text.into_bytes()
}

/// Writes the console's settings whole, for this user alone, in place of the ones there: a reader sees the old file
/// or the new one, never part of one, and a crash leaves the old one whole. None at all takes the file away, so the
/// host runs as one the console never set.
pub fn write(state: &Path, overrides: &Overrides) -> Result<(), String> {
    let path = path(state);
    let said = |error: std::io::Error| format!("{}: {error}", path.display());
    if overrides.is_empty() {
        match std::fs::remove_file(&path) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => return Err(said(error)),
            _ => {}
        }
    } else {
        cf_secret::replace_private(&path, &text(overrides)).map_err(said)?;
    }
    // Written afresh: what was kept aside before is no longer why they do not apply.
    let _ = std::fs::remove_file(state.join(SET_ASIDE_WHY));
    Ok(())
}

/// The console's settings with `change` made: a new value set, `null` taken out so the host's applies.
pub fn changed(overrides: &Overrides, change: &SettingsChange) -> Overrides {
    let mut changed = overrides.clone();
    for (key, value) in change.values() {
        match value {
            Some(value) => {
                changed.insert(key.to_string(), value.clone());
            }
            None => {
                changed.remove(key);
            }
        }
    }
    changed
}

/// The host's settings (`host`, the file's object) with the console's on top: each key the console sets takes its
/// value, and an object the host's file has too (`vcpus`) keeps the host's keys the console's leaves out.
pub fn over(host: &Value, overrides: &Overrides) -> Value {
    let mut merged = host.clone();
    if let Value::Object(keys) = &mut merged {
        for (key, value) in overrides {
            match (keys.get_mut(key), value) {
                (Some(Value::Object(host)), Value::Object(console)) => {
                    host.extend(console.clone());
                }
                _ => {
                    keys.insert(key.clone(), value.clone());
                }
            }
        }
    }
    merged
}

/// Keeps the console's settings aside, as no Runner may start on them now, with why; never deletes them. Says what it
/// could not do, for the log: the Runner starts on the host's file whatever happens here.
pub fn set_aside(state: &Path, why: &str) -> Option<String> {
    let file = path(state);
    let aside = state.join(SET_ASIDE);
    let mut failed = None;
    if let Err(error) = std::fs::rename(&file, &aside)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        failed = Some(format!("{} not kept aside: {error}", file.display()));
    }
    if let Err(error) = cf_secret::replace_private(&state.join(SET_ASIDE_WHY), why_said(why).as_bytes()) {
        failed.get_or_insert(format!("why the console's settings are kept aside: {error}"));
    }
    failed
}

/// Why the console's settings are not applied, when they were kept aside and none were written since.
pub fn set_aside_why(state: &Path) -> Option<String> {
    if path(state).exists() {
        return None;
    }
    let mut why = Vec::new();
    use std::io::Read as _;
    std::fs::File::open(state.join(SET_ASIDE_WHY))
        .ok()?
        .take(4 * WHY_CHARS as u64)
        .read_to_end(&mut why)
        .ok()?;
    Some(why_said(&String::from_utf8_lossy(&why)))
}

/// `why` as the report carries it: one line, cut to fit.
pub fn why_said(why: &str) -> String {
    cf_daemon::update::plain(why)
        .chars()
        .take(WHY_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Where the console's settings are in the state folder `state`.
pub fn path(state: &Path) -> PathBuf {
    state.join(FILE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn object(value: Value) -> Overrides {
        value.as_object().expect("an object").clone()
    }

    #[test]
    fn the_consoles_values_go_over_the_hosts_and_its_vcpus_over_the_hosts_by_size() {
        let host =
            json!({"max_jobs": 3, "ci_cpus": 8, "vcpus": {"cf-2g": 1, "cf-4g": 2}, "machine": "mac-host"});
        assert_eq!(
            over(
                &host,
                &object(json!({"max_jobs": 2, "vcpus": {"cf-4g": 3, "cf-8g": 4}, "ci_memory_gb": 24}))
            ),
            json!({"max_jobs": 2, "ci_cpus": 8, "vcpus": {"cf-2g": 1, "cf-4g": 3, "cf-8g": 4}, "machine": "mac-host",
                   "ci_memory_gb": 24})
        );
        assert_eq!(over(&host, &Overrides::new()), host, "none changes nothing");
    }

    #[test]
    fn a_change_sets_values_and_null_takes_them_out() {
        let now = object(json!({"max_jobs": 2, "ci_cpus": 6}));
        let change = SettingsChange::of([("max_jobs", None), ("cpu_overcommit_percent", Some(json!(150)))]);
        assert_eq!(
            changed(&now, &change),
            object(json!({"ci_cpus": 6, "cpu_overcommit_percent": 150}))
        );
        assert_eq!(changed(&now, &SettingsChange::default()), now);
    }

    #[test]
    fn a_file_of_the_settings_the_console_sets_is_read_and_anything_else_is_refused() {
        assert_eq!(
            parse(br#"{"max_jobs": 2, "vcpus": {"cf-4g": 3}}"#),
            Ok(object(json!({"max_jobs": 2, "vcpus": {"cf-4g": 3}})))
        );
        assert_eq!(parse(b"{}"), Ok(Overrides::new()));
        assert_eq!(
            parse(br#"{"labels": [], "only_labels": []}"#),
            Ok(object(json!({"labels": [], "only_labels": []}))),
            "no labels, none kept"
        );
        for (bytes, why) in [
            (&b""[..], "EOF while parsing"),
            (b"{\"max_jobs\": 2", "EOF while parsing"),
            (b"max_jobs=2", "expected value"),
            (b"[1]", "no JSON object"),
            (b"null", "no JSON object"),
            (
                br#"{"cpu_admission": "measured"}"#,
                "`cpu_admission` is no setting this Runner takes from the console",
            ),
            (br#"{"state_dir": "/tmp"}"#, "`state_dir` is no setting"),
            (br#"{"max_jobs": null}"#, "max_jobs: null"),
            (br#"{"repos": []}"#, "repos: an empty list"),
        ] {
            let said = parse(bytes).expect_err("refused");
            assert!(said.contains(why), "{}: {said}", String::from_utf8_lossy(bytes));
        }
    }

    #[test]
    fn written_whole_for_this_user_and_read_back_and_none_takes_the_file_away() {
        use std::os::unix::fs::PermissionsExt as _;
        let state = tempfile::tempdir().expect("a folder");
        assert_eq!(read(state.path()), Ok(None));
        let overrides = object(json!({"max_jobs": 2, "repos": ["org/app"]}));
        write(state.path(), &overrides).expect("written");
        let (back, bytes) = read(state.path()).expect("read").expect("there");
        assert_eq!(back, overrides);
        assert_eq!(bytes, text(&overrides));
        let mode = std::fs::metadata(path(state.path()))
            .expect("there")
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        let left: Vec<_> = std::fs::read_dir(state.path())
            .expect("listed")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(
            left,
            vec![std::ffi::OsString::from(FILE)],
            "no partial file is left"
        );
        write(state.path(), &Overrides::new()).expect("taken away");
        assert_eq!(read(state.path()), Ok(None));
        write(state.path(), &Overrides::new()).expect("none again");
    }

    /// A crash after the new text went to its own file and before the rename: the file there is the old one, whole.
    #[test]
    fn a_crash_before_the_rename_leaves_the_old_file_whole() {
        let state = tempfile::tempdir().expect("a folder");
        let old = object(json!({"max_jobs": 2}));
        write(state.path(), &old).expect("written");
        // What replace_private leaves when it dies between its write and its rename.
        let partial = state.path().join(format!(".{FILE}.999999.0.partial"));
        std::fs::write(&partial, text(&object(json!({"max_jobs": 5})))).expect("partial");
        assert_eq!(
            read(state.path()).expect("read").map(|(o, _)| o),
            Some(old.clone())
        );
        write(state.path(), &object(json!({"max_jobs": 3}))).expect("the next write goes through");
        assert_eq!(
            read(state.path()).expect("read").map(|(o, _)| o),
            Some(object(json!({"max_jobs": 3})))
        );
    }

    #[test]
    fn a_file_too_large_is_refused_unread() {
        let state = tempfile::tempdir().expect("a folder");
        let big = format!(r#"{{"repos": ["{}"]}}"#, "x".repeat(MOST_BYTES as usize));
        std::fs::write(path(state.path()), big).expect("written");
        let said = read(state.path()).expect_err("refused");
        assert!(said.ends_with("more than 64 KiB"), "{said}");
    }

    #[test]
    fn kept_aside_with_why_until_a_fresh_file_is_written() {
        let state = tempfile::tempdir().expect("a folder");
        std::fs::write(path(state.path()), b"{\"max_j").expect("cut short");
        assert_eq!(
            set_aside_why(state.path()),
            None,
            "a file there is not kept aside yet"
        );
        assert_eq!(set_aside(state.path(), "cut short\nhere"), None);
        assert!(!path(state.path()).exists());
        assert_eq!(
            std::fs::read(state.path().join(SET_ASIDE)).expect("kept"),
            b"{\"max_j"
        );
        assert_eq!(set_aside_why(state.path()), Some("cut short here".into()));
        write(state.path(), &object(json!({"max_jobs": 2}))).expect("written");
        assert_eq!(set_aside_why(state.path()), None);
        assert!(state.path().join(SET_ASIDE).exists(), "what was kept aside stays");
        assert_eq!(why_said(&"w".repeat(1000)).len(), 300);
    }
}
