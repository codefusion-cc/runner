//! What a Runner's service and a vm-host of another build of it share, under one number: [`VMHOST_CONTRACT`].
//!
//! A service that starts again adopts the vm-hosts that run ([`crate::control`]). After an update those vm-hosts
//! are of the build before, and after a failed start of a new build, the service is. Both read and write the same
//! things, and each must read what the other wrote:
//!
//! - `run/<job>.json`, the [`crate::JobState`], with its closed enums [`crate::Stage`] and [`crate::End`];
//! - the control socket's requests ([`crate::control::Request`], with `cf_guest_proto::StopReason`) and its answer,
//!   a [`crate::JobState`];
//! - `run/<job>.pid`, what the service notes of a vm-host it started;
//! - the folders and files of [`crate::Layout`];
//! - the command line a service starts a vm-host with, the sandbox's command line, and the paths of the programs a
//!   vm-host starts (cloud-hypervisor, the sandbox).
//!
//! Any change to one of these takes a new number. Tests write each down, byte for byte, in a file named after the
//! number ([`guard`]): a change with the number left as it is fails them.

use std::path::Path;

/// The number of what a service and a vm-host of another build share. Two builds with the same number (and the same
/// record rules, `cf_daemon::RULES`) may swap the service while the other's vm-hosts run.
pub const VMHOST_CONTRACT: u32 = 1;

/// Asks that a missing fixture be written rather than reported: `CF_CONTRACT_WRITE=1`.
pub const WRITE: &str = "CF_CONTRACT_WRITE";

/// Checks `rendered`, what the current code makes of the part `part` of a contract numbered `number`, against
/// `<dir>/<part>-<number>.txt`, byte for byte. A file that is not there is written when [`WRITE`] is set, else
/// reported with what to write. A file that differs is never written over: the change needs a new number.
pub fn guard(dir: &Path, part: &str, number: u32, rendered: &str, bump: &str) -> Result<(), String> {
    let path = dir.join(format!("{part}-{number}.txt"));
    match std::fs::read_to_string(&path) {
        Ok(kept) if kept == rendered => Ok(()),
        Ok(kept) => Err(format!(
            "{part} is no longer what {} keeps, and {bump} is still {number}: a build before this one would \
             misread it. Raise {bump} to {} and run the test again with {WRITE}=1 to write {part}-{}.txt. What \
             changed:\n{}",
            path.display(),
            number + 1,
            number + 1,
            first_difference(&kept, rendered)
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            if std::env::var_os(WRITE).is_some() {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                std::fs::write(&path, rendered).map_err(|e| format!("{}: {e}", path.display()))
            } else {
                Err(format!(
                    "{} is not there: run the test with {WRITE}=1 to write it from this build",
                    path.display()
                ))
            }
        }
        Err(error) => Err(format!("{}: {error}", path.display())),
    }
}

/// The first line where `kept` and `now` differ, both ways.
fn first_difference(kept: &str, now: &str) -> String {
    let mut kept_lines = kept.lines();
    let mut now_lines = now.lines();
    loop {
        match (kept_lines.next(), now_lines.next()) {
            (Some(a), Some(b)) if a == b => {}
            (None, None) => return "  (only the line ends)".into(),
            (a, b) => {
                return format!(
                    "  kept: {}\n  now:  {}",
                    a.unwrap_or("(nothing)"),
                    b.unwrap_or("(nothing)")
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_same_text_passes_a_changed_one_names_the_line_and_the_next_number() {
        let dir = tempfile::tempdir().expect("dir");
        std::fs::write(dir.path().join("part-3.txt"), "a\nb\n").expect("write");
        assert_eq!(guard(dir.path(), "part", 3, "a\nb\n", "N"), Ok(()));
        let said = guard(dir.path(), "part", 3, "a\nc\n", "N").expect_err("changed");
        assert!(said.contains("Raise N to 4"), "{said}");
        assert!(said.contains("kept: b\n  now:  c"), "{said}");
        // A file that differs is never written over.
        assert_eq!(
            std::fs::read_to_string(dir.path().join("part-3.txt")).expect("read"),
            "a\nb\n"
        );
    }

    #[test]
    fn a_missing_file_is_reported_and_not_taken_for_a_pass() {
        let dir = tempfile::tempdir().expect("dir");
        let said = guard(dir.path(), "part", 1, "a\n", "N").expect_err("missing");
        assert!(said.contains("part-1.txt is not there"), "{said}");
        assert!(!dir.path().join("part-1.txt").exists());
    }
}
