//! What a Runner's service and a vm-host of another build of it share, under one number: [`VMHOST_CONTRACT`].
//!
//! A service that starts again adopts the vm-hosts that run ([`crate::control`]). After an update those vm-hosts
//! are of the build before, and after a failed start of a new build, the service is. Both read and write the same
//! things, and each must read what the other wrote:
//!
//! - `run/<job>.json`, the [`crate::JobState`], with its closed enums [`crate::Stage`], [`crate::End`] and the
//!   guest's end in it;
//! - the control socket's requests ([`crate::control::Request`], with `cf_guest_proto::StopReason`) and its answer,
//!   a [`crate::JobState`];
//! - the [`crate::JobRequest`] on a vm-host's standard input: the service starts the installed program, which an
//!   update replaces while the service that started it may still run;
//! - `run/<job>.pid`, what the service notes of a vm-host it started;
//! - the folders and files of [`crate::Layout`];
//! - the command line a service starts a vm-host with, the sandbox's command line, and the paths of the programs a
//!   vm-host starts (cloud-hypervisor, the sandbox).
//!
//! The rule: a field added that the other side may ignore, as an absent optional one, keeps the number (neither side
//! refuses fields it does not know). Anything else raises it: a field renamed, removed, retyped or made required, a
//! value added to or renamed in a closed enum, a path, a command line or a program changed. Tests write each part
//! down, byte for byte, in a file named after the number, and keep that file's hash beside the number
//! ([`guard`], behind the `guard` feature): any change to the text, even one the rule lets through, writes a new
//! file and needs code changed beside the number, so it is seen.
//!
//! What `codefusion-runner version --contract` says of a build is this number and the record's rules, one line
//! each, and nothing else: a build that reads it refuses any line it does not know, so a number added later reads
//! as "not the same" to every build before it.

/// The number of what a service and a vm-host of another build share. Two builds with the same number (and the same
/// record rules, `cf_daemon::RULES`) may swap the service while the other's vm-hosts run.
pub const VMHOST_CONTRACT: u32 = 1;

/// The SHA-256 of `contract/vm-host-<VMHOST_CONTRACT>.txt`, which the daemon's guard writes.
#[cfg(any(test, feature = "guard"))]
pub const VM_HOST_FIXTURE_SHA256: &str = "e7c83ace5acd3bae674b9628407f20eb8d7f9f2d5d745dd977ff7e0f314b0f06";

/// The SHA-256 of `contract/sandbox-<VMHOST_CONTRACT>.txt`, which cf-vmm-ch's guard writes.
#[cfg(any(test, feature = "guard"))]
pub const SANDBOX_FIXTURE_SHA256: &str = "840afb045ad5bfb2bd7766d5fa4f88cc2b8516d485d10d01e4814c6df1148562";

#[cfg(any(test, feature = "guard"))]
pub use guard::{WRITE, guard};

#[cfg(any(test, feature = "guard"))]
mod guard {
    use sha2::{Digest as _, Sha256};
    use std::path::Path;

    /// Asks that a missing fixture be written rather than reported: `CF_CONTRACT_WRITE=1`.
    pub const WRITE: &str = "CF_CONTRACT_WRITE";

    /// How many characters of a line are shown on each side of where it first differs.
    const WINDOW: usize = 60;

    /// Checks `rendered`, what the current code makes of the part `part` of a contract numbered `number` (`bump`
    /// names that number in the code), against `<dir>/<part>-<number>.txt`, byte for byte, and that file against
    /// `sha256`, its hash kept beside the number. A file that is not there is written when [`WRITE`] is set, and
    /// still fails until its hash is in the code. A file that differs is never written over.
    pub fn guard(
        dir: &Path,
        part: &str,
        number: u32,
        rendered: &str,
        bump: &str,
        sha256: &str,
    ) -> Result<(), String> {
        let name = format!("{part}-{number}.txt");
        let path = dir.join(&name);
        let raise = |why: String| {
            format!(
                "{why}, and {bump} is still {number}: a build before this one would misread it. Raise {bump} to {}, \
                 run the test again with {WRITE}=1 to write {part}-{}.txt and put its hash beside the number. Only a \
                 field added that a build before may ignore keeps {number}: then write {name} again and put its new \
                 hash beside the number.",
                number + 1,
                number + 1
            )
        };
        let kept = match std::fs::read_to_string(&path) {
            Ok(kept) => kept,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if std::env::var_os(WRITE).is_none() {
                    return Err(format!(
                        "{} is not there: run the test with {WRITE}=1 to write it from this build",
                        path.display()
                    ));
                }
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                std::fs::write(&path, rendered).map_err(|e| format!("{}: {e}", path.display()))?;
                rendered.to_string()
            }
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        if kept != rendered {
            return Err(raise(format!(
                "{part} is no longer what {name} keeps ({})",
                first_difference(&kept, rendered)
            )));
        }
        let hash = format!("{:x}", Sha256::digest(kept.as_bytes()));
        if hash != sha256 {
            return Err(raise(format!(
                "{name} is not the file the code names (its SHA-256 is {hash}, the code says {sha256}): it was \
                 written again"
            )));
        }
        Ok(())
    }

    /// Where `kept` and `now` first differ: the line's name (what comes before its first `:`) and a short window of
    /// each side around the first character that differs.
    fn first_difference(kept: &str, now: &str) -> String {
        let (mut kept_lines, mut now_lines) = (kept.lines(), now.lines());
        loop {
            match (kept_lines.next(), now_lines.next()) {
                (Some(a), Some(b)) if a == b => {}
                (None, None) => return "only the line ends differ".into(),
                (a, b) => {
                    let (a, b) = (a.unwrap_or(""), b.unwrap_or(""));
                    let at = a
                        .char_indices()
                        .zip(b.chars())
                        .find(|((_, x), y)| x != y)
                        .map_or(a.len().min(b.len()), |((at, _), _)| at);
                    let line = if a.is_empty() { b } else { a };
                    let name = line.split_once(':').map_or(line, |(name, _)| name);
                    let window = |text: &str| {
                        let mut from = at.saturating_sub(WINDOW).min(text.len());
                        while !text.is_char_boundary(from) {
                            from -= 1;
                        }
                        let mut to = (at + WINDOW).min(text.len());
                        while !text.is_char_boundary(to) {
                            to += 1;
                        }
                        format!("…{}…", &text[from..to])
                    };
                    return format!(
                        "first at `{}`: kept {}, now {}",
                        name.chars().take(80).collect::<String>(),
                        window(a),
                        window(b)
                    );
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn hash(text: &str) -> String {
            format!("{:x}", Sha256::digest(text.as_bytes()))
        }

        /// The same text with its hash passes; a changed text names where it changed and the next number, and the
        /// kept file is not written over.
        #[test]
        fn the_same_text_passes_a_changed_one_names_the_place_and_the_next_number() {
            let dir = tempfile::tempdir().expect("dir");
            let kept = format!("a: 1\nlong: {{\"x\":{},\"field\":1}}\n", "9".repeat(500));
            std::fs::write(dir.path().join("part-3.txt"), &kept).expect("write");
            assert_eq!(guard(dir.path(), "part", 3, &kept, "N", &hash(&kept)), Ok(()));
            let now = kept.replace("\"field\"", "\"renamed\"");
            let said = guard(dir.path(), "part", 3, &now, "N", &hash(&kept)).expect_err("changed");
            assert!(said.contains("Raise N to 4"), "{said}");
            assert!(said.contains("first at `long`"), "{said}");
            assert!(
                said.contains("\"field\"") && said.contains("\"renamed\""),
                "{said}"
            );
            assert!(said.len() < 800, "{} characters: {said}", said.len());
            assert_eq!(
                std::fs::read_to_string(dir.path().join("part-3.txt")).expect("read"),
                kept
            );
        }

        /// A file written again, whatever it holds, fails while the code names another hash.
        #[test]
        fn a_file_that_is_not_the_one_the_code_names_fails() {
            let dir = tempfile::tempdir().expect("dir");
            std::fs::write(dir.path().join("part-1.txt"), "b\n").expect("write");
            let said = guard(dir.path(), "part", 1, "b\n", "N", &hash("a\n")).expect_err("rewritten");
            assert!(
                said.contains("written again") && said.contains("Raise N to 2"),
                "{said}"
            );
        }

        #[test]
        fn a_missing_file_is_reported_and_not_taken_for_a_pass() {
            let dir = tempfile::tempdir().expect("dir");
            let said = guard(dir.path(), "part", 1, "a\n", "N", &hash("a\n")).expect_err("missing");
            assert!(said.contains("part-1.txt is not there"), "{said}");
            assert!(!dir.path().join("part-1.txt").exists());
        }
    }
}
