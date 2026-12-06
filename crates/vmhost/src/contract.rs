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
//! refuses fields it does not know, which the guard checks). Anything else raises it: a field renamed, removed,
//! retyped or made required, a value added to or renamed in a closed enum, a path, a command line or a program
//! changed. Tests write each part down in a file named after the number and keep that file's hash beside the number
//! ([`guard`], behind the `guard` feature). The guard tells a change that only adds from any other: only then does
//! it offer to keep the number and write the file over, and the new hash still goes in by hand.
//!
//! Not pinned, on purpose:
//! - `JobRequest::trusted`, the trusted class's rules: JSON the vm-host passes on to the guest unread.
//! - What [`crate::JobRequest::check`] accepts, as `cf_image::store::is_version` of the image an older service
//!   names: a check made stricter refuses a vm-host's start, never a machine that runs.
//! - The macOS store's file names and manifest: a new build that changes them leaves running machines alone as a
//!   drain would, and a drain does not protect the next start either.
//! - A serde alias taken away (none today): the guard writes what a type writes, and an alias is only read.
//!
//! What `codefusion-runner version --contract` says of a build is this number and the record's rules, one line
//! each, and nothing else: a build that reads it refuses any line it does not know, so a number added later reads
//! as "not the same" to every build before it.

/// The number of what a service and a vm-host of another build share. Two builds with the same number (and the same
/// record rules, `cf_daemon::RULES`) may swap the service while the other's vm-hosts run.
pub const VMHOST_CONTRACT: u32 = 1;

/// The SHA-256 of `contract/vm-host-<VMHOST_CONTRACT>.txt`, which the daemon's guard writes. Changing it while
/// [`VMHOST_CONTRACT`] stays is the claim that the change only adds, which the guard checked when it wrote the file.
#[cfg(any(test, feature = "guard"))]
pub const VM_HOST_FIXTURE_SHA256: &str = "f64aab74e0214a9b2ac61d0aa5121ba6710764c585d6c0d9bb2b8c0ab68273b6";

/// The SHA-256 of `contract/sandbox-<VMHOST_CONTRACT>.txt`, which cf-vmm-ch's guard writes. Changing it while
/// [`VMHOST_CONTRACT`] stays is the claim that the change only adds, which the guard checked when it wrote the file.
#[cfg(any(test, feature = "guard"))]
pub const SANDBOX_FIXTURE_SHA256: &str = "0e322ca7b219fba148be5190d5b4f12c39f3194e7f4d597722729f3a55ed3191";

#[cfg(any(test, feature = "guard"))]
pub use guard::{WRITE, guard};

#[cfg(any(test, feature = "guard"))]
mod guard {
    use serde_json::Value;
    use sha2::{Digest as _, Sha256};
    use std::path::Path;

    /// Asks that a missing fixture be written, or one written over when the change only adds: `CF_CONTRACT_WRITE=1`.
    pub const WRITE: &str = "CF_CONTRACT_WRITE";

    /// How many characters of a line are shown on each side of where it first differs.
    const WINDOW: usize = 60;

    /// Checks `rendered`, what the current code makes of the part `part` of a contract numbered `number` (`bump`
    /// names that number in the code), against `<dir>/<part>-<number>.txt`, and that file against `sha256`, its
    /// hash kept beside the number.
    ///
    /// `rendered` is lines of `<key>: <rest>`, each key once. A line whose key has ` field ` names a field and ends
    /// with `, required` or `, may be left out` when it is a key of an object; one whose rest is a JSON object is a
    /// sample; any other must stay as it is. A change only adds when no kept line is gone or changed, but for a
    /// sample that keeps all it had, and each new line is a field that may be left out or is below one that is new
    /// and may be. A file that is not there is written when [`WRITE`] is set and the code names no hash for it yet;
    /// one that differs is written over when [`WRITE`] is set and the change only adds; never otherwise.
    pub fn guard(
        dir: &Path,
        part: &str,
        number: u32,
        rendered: &str,
        bump: &str,
        sha256: &str,
    ) -> Result<(), String> {
        check(
            dir,
            part,
            number,
            rendered,
            bump,
            sha256,
            std::env::var_os(WRITE).is_some(),
        )
    }

    fn check(
        dir: &Path,
        part: &str,
        number: u32,
        rendered: &str,
        bump: &str,
        sha256: &str,
        write: bool,
    ) -> Result<(), String> {
        let name = format!("{part}-{number}.txt");
        let path = dir.join(&name);
        let next = number + 1;
        lines(rendered).map_err(|why| format!("{part}: {why} in what the code writes"))?;
        let save = || std::fs::write(&path, rendered).map_err(|e| format!("{}: {e}", path.display()));
        let kept = match std::fs::read_to_string(&path) {
            Ok(kept) => Some(kept),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        let written = match kept {
            None if !sha256.is_empty() => {
                return Err(format!(
                    "{name} is not there, and the code names its hash: put it back, and the guard tells whether \
                     the change only adds"
                ));
            }
            None if !write => {
                return Err(format!(
                    "{name} is not there: run the test with {WRITE}=1 to write it from this build"
                ));
            }
            None => {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                save()?;
                "was written from this build"
            }
            Some(kept) if kept != rendered => match adds_only(&kept, rendered) {
                Err(why) => {
                    return Err(format!(
                        "{part} is no longer what {name} keeps: {why}. A build before this one would misread it: \
                         raise {bump} to {next}, empty the hash beside it, run the test again with {WRITE}=1 to \
                         write {part}-{next}.txt, and put its hash beside the number"
                    ));
                }
                Ok(first) if !write => {
                    return Err(format!(
                        "{part} only adds to what {name} keeps, first at `{first}`: a build before this one passes \
                         over what is new. Keep {bump} at {number}: run the test again with {WRITE}=1 to write \
                         {name} over, and put its new hash beside the number"
                    ));
                }
                Ok(_) => {
                    save()?;
                    "was written over, as the change only adds"
                }
            },
            Some(_) => "",
        };
        let hash = format!("{:x}", Sha256::digest(rendered.as_bytes()));
        match (hash == sha256, written) {
            (true, _) => Ok(()),
            (false, "") => Err(format!(
                "{name} is not the file the code names: its SHA-256 is {hash}, the code says {sha256}. It was \
                 written again under {bump} {number}: put the file the code names back, and the guard tells \
                 whether the change only adds"
            )),
            (false, written) => Err(format!(
                "{name} {written}: put its SHA-256, {hash}, beside {bump}"
            )),
        }
    }

    /// The lines of `text` as key and rest, or which key is said twice.
    fn lines(text: &str) -> Result<Vec<(&str, &str)>, String> {
        let mut lines: Vec<(&str, &str)> = Vec::new();
        for line in text.lines() {
            let (key, rest) = line.split_once(": ").unwrap_or((line, ""));
            if lines.iter().any(|(known, _)| *known == key) {
                return Err(format!("`{}` is said twice", short(key)));
            }
            lines.push((key, rest));
        }
        Ok(lines)
    }

    /// Whether `now` only adds to `kept`: the key of the first line new or changed, or why not.
    fn adds_only<'a>(kept: &str, now: &'a str) -> Result<&'a str, String> {
        let (kept, now) = (lines(kept)?, lines(now)?);
        let mut first: Option<&'a str> = None;
        // A field's line says best why a sample changed: those first.
        let mut in_order = kept.clone();
        in_order.sort_by_key(|(key, _)| !key.contains(" field "));
        for (key, old) in &in_order {
            let Some((&now_key, new)) = now
                .iter()
                .find(|(known, _)| known == key)
                .map(|(known, rest)| (known, *rest))
            else {
                return Err(format!("`{}` is gone", short(key)));
            };
            if *old == new {
                continue;
            }
            let sample = !key.contains(" field ")
                && matches!(
                    (object(old), object(new)),
                    (Some(old), Some(new)) if within(&old, &new)
                );
            if !sample {
                return Err(format!(
                    "`{}` changed: kept {}, now {}",
                    short(key),
                    around(old, new),
                    around(new, old)
                ));
            }
            first.get_or_insert(now_key);
        }
        let optional = |rest: &str| rest.ends_with(", may be left out");
        let is_new = |key: &str| !kept.iter().any(|(known, _)| *known == key);
        for &(key, rest) in &now {
            if !is_new(key) {
                continue;
            }
            first.get_or_insert(key);
            let Some((owner, path)) = key.split_once(" field ") else {
                return Err(format!("`{}` is new", short(key)));
            };
            let below_new_optional = now.iter().any(|&(other, other_rest)| {
                is_new(other)
                    && optional(other_rest)
                    && other
                        .split_once(" field ")
                        .is_some_and(|(other_owner, parent)| other_owner == owner && below(path, parent))
            });
            if !optional(rest) && !below_new_optional {
                return Err(format!("`{}` is new and may not be left out", short(key)));
            }
        }
        Ok(first.unwrap_or("the order of the lines"))
    }

    fn object(rest: &str) -> Option<Value> {
        serde_json::from_str::<Value>(rest).ok().filter(Value::is_object)
    }

    /// Whether `old` is in `new`: each key of an object with what is in it, arrays element by element.
    fn within(old: &Value, new: &Value) -> bool {
        match (old, new) {
            (Value::Object(old), Value::Object(new)) => old
                .iter()
                .all(|(key, value)| new.get(key).is_some_and(|other| within(value, other))),
            (Value::Array(old), Value::Array(new)) => {
                old.len() == new.len() && old.iter().zip(new).all(|(a, b)| within(a, b))
            }
            (old, new) => old == new,
        }
    }

    /// Whether field `path` is below field `parent`.
    fn below(path: &str, parent: &str) -> bool {
        path.strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with(['.', '[', '{', ':']))
    }

    fn short(key: &str) -> String {
        key.chars().take(80).collect()
    }

    /// `line` around where it first differs from `other`, at most [`WINDOW`] characters on each side.
    fn around(line: &str, other: &str) -> String {
        let at = line
            .char_indices()
            .zip(other.chars())
            .find(|((_, a), b)| a != b)
            .map_or(line.len().min(other.len()), |((at, _), _)| at);
        let mut from = at.saturating_sub(WINDOW).min(line.len());
        while !line.is_char_boundary(from) {
            from -= 1;
        }
        let mut to = (at + WINDOW).min(line.len());
        while !line.is_char_boundary(to) {
            to += 1;
        }
        format!(
            "{}{}{}",
            if from > 0 { "…" } else { "" },
            &line[from..to],
            if to < line.len() { "…" } else { "" }
        )
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        fn hash(text: &str) -> String {
            format!("{:x}", Sha256::digest(text.as_bytes()))
        }

        const KEPT: &str = "# header, never edited by hand.\nx: {\"a\":1,\"e\":\"one\"}\nx least: {\"a\":1}\nx field \
                            .: struct X\nx field .a: u32, required\nx field .e: E::one, may be left out\nvalues: \
                            [\"one\",\"two\"]\npath: /state/run\n";

        /// A guard over `KEPT` kept as `part-3.txt`, run on `now`: what it says, and the file after.
        fn guarded(now: &str, write: bool) -> (Result<(), String>, String) {
            let dir = tempfile::tempdir().expect("dir");
            let file = dir.path().join("part-3.txt");
            std::fs::write(&file, KEPT).expect("write");
            let said = check(dir.path(), "part", 3, now, "N", &hash(KEPT), write);
            (said, std::fs::read_to_string(&file).expect("read"))
        }

        /// A change that is more than an addition: the guard says only to raise the number, and never writes over
        /// the file, even when asked to.
        fn refused(now: &str, why: &str) {
            for write in [false, true] {
                let (said, file) = guarded(now, write);
                assert_eq!(
                    said,
                    Err(format!(
                        "part is no longer what part-3.txt keeps: {why}. A build before this one would misread it: \
                         raise N to 4, empty the hash beside it, run the test again with CF_CONTRACT_WRITE=1 to \
                         write part-4.txt, and put its hash beside the number"
                    ))
                );
                assert_eq!(file, KEPT);
            }
        }

        #[test]
        fn a_key_said_twice_by_the_code_is_refused() {
            assert_eq!(
                guarded(&format!("{KEPT}path: /other\n"), true),
                (
                    Err("part: `path` is said twice in what the code writes".to_string()),
                    KEPT.to_string()
                )
            );
        }

        #[test]
        fn the_same_text_with_its_hash_passes() {
            assert_eq!(guarded(KEPT, false).0, Ok(()));
            assert_eq!(guarded(KEPT, true), (Ok(()), KEPT.to_string()));
        }

        #[test]
        fn a_field_renamed_is_more_than_an_addition() {
            refused(
                &KEPT.replace("\"a\"", "\"b\"").replace(".a:", ".b:"),
                "`x field .a` is gone",
            );
        }

        #[test]
        fn a_field_made_required_is_more_than_an_addition() {
            refused(
                &KEPT
                    .replace("x least: {\"a\":1}", "x least: {\"a\":1,\"e\":\"one\"}")
                    .replace("E::one, may be left out", "E::one, required"),
                "`x field .e` changed: kept E::one, may be left out, now E::one, required",
            );
        }

        #[test]
        fn a_field_given_another_type_is_more_than_an_addition() {
            refused(
                &KEPT
                    .replace("{\"a\":1,", "{\"a\":\"1\",")
                    .replace(".a: u32", ".a: str"),
                "`x field .a` changed: kept u32, required, now str, required",
            );
            // A sample that no longer holds what it held, its fields as they were.
            refused(
                &KEPT.replace("{\"a\":1,", "{\"a\":2,"),
                "`x` changed: kept {\"a\":1,\"e\":\"one\"}, now {\"a\":2,\"e\":\"one\"}",
            );
        }

        #[test]
        fn an_enum_value_taken_away_or_added_is_more_than_an_addition() {
            refused(
                &KEPT.replace("[\"one\",\"two\"]", "[\"one\"]"),
                "`values` changed: kept [\"one\",\"two\"], now [\"one\"]",
            );
            refused(
                &KEPT.replace("[\"one\",\"two\"]", "[\"one\",\"two\",\"three\"]"),
                "`values` changed: kept [\"one\",\"two\"], now [\"one\",\"two\",\"three\"]",
            );
        }

        #[test]
        fn a_line_gone_or_a_path_changed_is_more_than_an_addition() {
            refused(&KEPT.replace("path: /state/run\n", ""), "`path` is gone");
            refused(
                &KEPT.replace("/state/run", "/state/running"),
                "`path` changed: kept /state/run, now /state/running",
            );
        }

        #[test]
        fn a_new_field_that_must_be_there_is_more_than_an_addition() {
            refused(
                &KEPT
                    .replace("{\"a\":1,", "{\"a\":1,\"n\":2,")
                    .replace("x least: {\"a\":1}", "x least: {\"a\":1,\"n\":2}")
                    .replace("values:", "x field .n: u32, required\nvalues:"),
                "`x field .n` is new and may not be left out",
            );
            refused(&KEPT.replace("values:", "extra: 1\nvalues:"), "`extra` is new");
        }

        /// A field that may be left out, with fields of its own that must be there when it is, only adds: the guard
        /// offers to keep the number, writes the file over only when asked, and then wants the new hash.
        #[test]
        fn a_new_field_that_may_be_left_out_only_adds_and_keeps_the_number() {
            let now = KEPT.replace("{\"a\":1,", "{\"a\":1,\"p\":{\"q\":1},").replace(
                "values:",
                "x field .p: optional struct P, may be left out\nx field .p.q: u32, required\nvalues:",
            );
            let (said, file) = guarded(&now, false);
            assert_eq!(
                said,
                Err("part only adds to what part-3.txt keeps, first at `x`: a build before this one passes over \
                     what is new. Keep N at 3: run the test again with CF_CONTRACT_WRITE=1 to write part-3.txt over, \
                     and put its new hash beside the number"
                    .to_string())
            );
            assert_eq!(file, KEPT);
            let (said, file) = guarded(&now, true);
            assert_eq!(
                said,
                Err(format!(
                    "part-3.txt was written over, as the change only adds: put its SHA-256, {}, beside N",
                    hash(&now)
                ))
            );
            assert_eq!(file, now);
            let dir = tempfile::tempdir().expect("dir");
            std::fs::write(dir.path().join("part-3.txt"), &now).expect("write");
            assert_eq!(
                check(dir.path(), "part", 3, &now, "N", &hash(&now), false),
                Ok(())
            );
        }

        /// The file written again under the same number, with what it holds or anything else, fails while the
        /// code names the hash it had.
        #[test]
        fn a_file_written_again_fails_until_the_one_the_code_names_is_back() {
            let dir = tempfile::tempdir().expect("dir");
            std::fs::write(dir.path().join("part-1.txt"), "b\n").expect("write");
            assert_eq!(
                check(dir.path(), "part", 1, "b\n", "N", &hash("a\n"), true),
                Err(format!(
                    "part-1.txt is not the file the code names: its SHA-256 is {}, the code says {}. It was written \
                     again under N 1: put the file the code names back, and the guard tells whether the change only \
                     adds",
                    hash("b\n"),
                    hash("a\n")
                ))
            );
        }

        /// A missing file whose hash the code names is not written again; one of a new number is, when asked.
        #[test]
        fn a_missing_file_is_written_only_for_a_number_with_no_hash_yet() {
            let dir = tempfile::tempdir().expect("dir");
            assert_eq!(
                check(dir.path(), "part", 1, "a\n", "N", &hash("a\n"), true),
                Err("part-1.txt is not there, and the code names its hash: put it back, and the guard tells whether \
                     the change only adds"
                    .to_string())
            );
            assert!(!dir.path().join("part-1.txt").exists());
            assert_eq!(
                check(dir.path(), "part", 1, "a\n", "N", "", false),
                Err("part-1.txt is not there: run the test with CF_CONTRACT_WRITE=1 to write it from this build"
                    .to_string())
            );
            assert_eq!(
                check(dir.path(), "part", 1, "a\n", "N", "", true),
                Err(format!(
                    "part-1.txt was written from this build: put its SHA-256, {}, beside N",
                    hash("a\n")
                ))
            );
            assert_eq!(
                check(dir.path(), "part", 1, "a\n", "N", &hash("a\n"), false),
                Ok(())
            );
        }

        /// A change deep in a long line is shown as a short window of each side.
        #[test]
        fn a_change_in_a_long_line_is_shown_short() {
            let dir = tempfile::tempdir().expect("dir");
            let kept = format!("long: [{},\"field\"]\n", "9".repeat(500));
            std::fs::write(dir.path().join("part-3.txt"), &kept).expect("write");
            let now = kept.replace("\"field\"", "\"renamed\"");
            let said = check(dir.path(), "part", 3, &now, "N", &hash(&kept), false).expect_err("changed");
            assert!(said.contains("`long` changed: kept …9"), "{said}");
            assert!(
                said.contains("\"field\"]") && said.contains("\"renamed\"]"),
                "{said}"
            );
            assert!(said.len() < 600, "{} characters: {said}", said.len());
        }
    }
}
