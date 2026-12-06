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
//! The rule: a field added that the other side may ignore keeps the number: one that may be left out and that the
//! type leaves out when it holds nothing (`skip_serializing_if`), so that the least sample of each type is written as
//! it was (neither side refuses fields it does not know, which the guard checks). Anything else raises it: a field
//! renamed, removed, retyped or made required, a new field the type writes as `null` or with a default, a default
//! changed, a value added to or renamed in a closed enum, a path, a command line or a program changed. A new field's
//! absence must mean what a build without the field meant. No guard can check that; a reviewer must.
//!
//! Tests write each part down in a file named after the number and keep that file's hash beside the number
//! ([`guard`], behind the `guard` feature; [`VMHOST_NUMBERED`] lists the parts). The guard tells a change that only
//! adds from any other: only then does it offer to keep the number and write the file over, and the new hash still
//! goes in by hand. Otherwise it names each step of the raise, for every part the number covers.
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
pub const VM_HOST_FIXTURE_SHA256: &str = "ca34075b3629253d38ab3b59d7c220bbf2683acfbd334479105103b1e0ac0642";

/// The SHA-256 of `contract/sandbox-<VMHOST_CONTRACT>.txt`, which cf-vmm-ch's guard writes. Changing it while
/// [`VMHOST_CONTRACT`] stays is the claim that the change only adds, which the guard checked when it wrote the file.
#[cfg(any(test, feature = "guard"))]
pub const SANDBOX_FIXTURE_SHA256: &str = "0e322ca7b219fba148be5190d5b4f12c39f3194e7f4d597722729f3a55ed3191";

#[cfg(any(test, feature = "guard"))]
pub use guard::{Numbered, Part, WRITE, guard};

/// What [`VMHOST_CONTRACT`] numbers, for the guard: each part written down under it, and the test that writes it.
#[cfg(any(test, feature = "guard"))]
pub const VMHOST_NUMBERED: Numbered<'static> = Numbered {
    number: "VMHOST_CONTRACT",
    file: "crates/vmhost/src/contract.rs",
    value: VMHOST_CONTRACT,
    parts: &[
        Part {
            name: "vm-host",
            dir: "crates/vmhost/contract",
            hash: "VM_HOST_FIXTURE_SHA256",
            sha256: VM_HOST_FIXTURE_SHA256,
            test: "cargo test -p cf-daemon --lib contract_guard",
        },
        Part {
            name: "sandbox",
            dir: "crates/vmhost/contract",
            hash: "SANDBOX_FIXTURE_SHA256",
            sha256: SANDBOX_FIXTURE_SHA256,
            test: "cargo test -p cf-vmm-ch --test contract",
        },
    ],
};

#[cfg(any(test, feature = "guard"))]
mod guard {
    use sha2::{Digest as _, Sha256};
    use std::path::Path;

    /// Asks that a missing fixture be written, or one written over when the change only adds: `CF_CONTRACT_WRITE=1`.
    pub const WRITE: &str = "CF_CONTRACT_WRITE";

    /// How many characters of a line a message shows.
    const SHOWN: usize = 120;

    /// A number of what builds share and the parts written down under it: all the guard names when it must be
    /// raised.
    pub struct Numbered<'a> {
        /// The constant, as the code names it.
        pub number: &'a str,
        /// The file that holds the constant and the hash of each part, from the repository's root.
        pub file: &'a str,
        pub value: u32,
        pub parts: &'a [Part<'a>],
    }

    /// A part written down under a number, as `<dir>/<name>-<number>.txt`.
    pub struct Part<'a> {
        pub name: &'a str,
        /// The directory of its files, from the repository's root.
        pub dir: &'a str,
        /// The constant beside the number that keeps the file's SHA-256, and its value.
        pub hash: &'a str,
        pub sha256: &'a str,
        /// The command that runs the test that writes it.
        pub test: &'a str,
    }

    /// Checks `rendered`, what the current code makes of the part `part` of `numbered`, against
    /// `<dir>/<part>-<number>.txt`, and that file against the hash the part keeps beside the number.
    ///
    /// `rendered` is lines of `<key>: <rest>`, each key once. A line whose key has ` field ` names a field and ends
    /// with `, required` or `, may be left out` when it is a key of an object; each enum a field names (`E::value`)
    /// has its values on a line of its own, `values E`; any other line must stay as it is. A change only adds when
    /// every kept line is there byte for byte and each new one is a field that may be left out, a field below a new
    /// one that may be, or the values of an enum only new fields name. A file that is not there is written when
    /// [`WRITE`] is set and the code names no hash for it yet; one that differs is written over when [`WRITE`] is set
    /// and the change only adds; never otherwise.
    pub fn guard(dir: &Path, numbered: &Numbered, part: &str, rendered: &str) -> Result<(), String> {
        check(dir, numbered, part, rendered, std::env::var_os(WRITE).is_some())
    }

    fn check(dir: &Path, numbered: &Numbered, part: &str, rendered: &str, write: bool) -> Result<(), String> {
        let Some(at) = numbered.parts.iter().find(|known| known.name == part) else {
            return Err(format!("{part} is not a part {} numbers", numbered.number));
        };
        let (number, value) = (numbered.number, numbered.value);
        let shown = |value: u32| format!("{}/{part}-{value}.txt", at.dir);
        let name = shown(value);
        let path = dir.join(format!("{part}-{value}.txt"));
        lines(rendered)
            .and_then(|lines| listed(&lines))
            .map_err(|why| format!("{part}: {why}, in what the code writes"))?;
        let kept = match std::fs::read_to_string(&path) {
            Ok(kept) => Some(kept),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(format!("{}: {error}", path.display())),
        };
        if kept.is_none() && !at.sha256.is_empty() {
            let before = value.checked_sub(1);
            let raised = before
                .and_then(|before| std::fs::read(dir.join(format!("{part}-{before}.txt"))).ok())
                .is_some_and(|file| sha256(&file) == at.sha256);
            return Err(match before {
                Some(before) if raised => format!(
                    "{name} is not there, and {} still names the hash of {}: {number} was raised to {value}, the \
                     rest is not done: {}",
                    at.hash,
                    shown(before),
                    steps(numbered, before, false)
                ),
                _ => format!(
                    "{name} is not there, and {} names its hash: put it back, and the guard tells whether the \
                     change only adds",
                    at.hash
                ),
            });
        }
        if let Some(left) = left_over(dir, part, value)? {
            return Err(format!(
                "{} is left from {number} {left}: delete it (git keeps it)",
                shown(left)
            ));
        }
        let save = || std::fs::write(&path, rendered).map_err(|e| format!("{}: {e}", path.display()));
        let written = match kept {
            None if !write => {
                return Err(format!(
                    "{name} is not there: run {} with {WRITE}=1 to write it from this build",
                    at.test
                ));
            }
            None => {
                std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
                save()?;
                "was written from this build"
            }
            Some(kept) if kept == rendered => "",
            Some(kept) if kept.replace("\r\n", "\n") == rendered => {
                return Err(format!(
                    "{name} holds what the code writes, but its line endings differ: each line must end in \\n \
                     alone, as .gitattributes keeps it in a checkout (git checkout -- {name})"
                ));
            }
            Some(kept) => match adds_only(&kept, rendered) {
                Err(why) => {
                    let revert = if adds_only(rendered, &kept).is_ok() {
                        format!(
                            " If {name} was written over for a change that was then taken back, restore it \
                             instead: git checkout -- {name}."
                        )
                    } else {
                        String::new()
                    };
                    return Err(format!(
                        "{part} is no longer what {name} keeps: {why}. A build before this one would misread \
                         it.{revert} To raise the number: {}",
                        steps(numbered, value, true)
                    ));
                }
                Ok(()) if !write => {
                    return Err(format!(
                        "{part} only adds to what {name} keeps: a build before this one passes over what is new. \
                         Keep {number} at {value}: run {} with {WRITE}=1 to write {name} over, and put its new \
                         hash in {}",
                        at.test, at.hash
                    ));
                }
                Ok(()) => {
                    save()?;
                    "was written over, as the change only adds"
                }
            },
        };
        let hash = sha256(rendered.as_bytes());
        match (hash == at.sha256, written) {
            (true, _) => Ok(()),
            (false, "") => Err(format!(
                "{name} is not the file {} names: its SHA-256 is {hash}, {} says {}. It was written again under \
                 {number} {value}: put the file {} names back, and the guard tells whether the change only adds",
                at.hash, at.hash, at.sha256, at.hash
            )),
            (false, written) => Err(format!(
                "{name} {written}: put its SHA-256, {hash}, in {}",
                at.hash
            )),
        }
    }

    fn sha256(bytes: &[u8]) -> String {
        format!("{:x}", Sha256::digest(bytes))
    }

    /// The steps that raise `numbered` from `from`, the first (raising the constant) left out when it is done.
    fn steps(numbered: &Numbered, from: u32, raise: bool) -> String {
        let to = from + 1;
        let each =
            |say: &dyn Fn(&Part) -> String| numbered.parts.iter().map(say).collect::<Vec<_>>().join(" and ");
        let mut steps = Vec::new();
        if raise {
            steps.push(format!("raise {} in {} to {to}", numbered.number, numbered.file));
        }
        steps.push(format!(
            "empty {} in {}",
            each(&|part| part.hash.to_string()),
            numbered.file
        ));
        steps.push(format!(
            "delete {} (git keeps the old)",
            each(&|part| format!("{}/{}-{from}.txt", part.dir, part.name))
        ));
        steps.push(format!(
            "run {} with {WRITE}=1 to write {}",
            each(&|part| part.test.to_string()),
            each(&|part| format!("{}/{}-{to}.txt", part.dir, part.name))
        ));
        steps.push(format!(
            "put the hash each names in its constant, and run them again without {WRITE}"
        ));
        steps
            .iter()
            .enumerate()
            .map(|(at, step)| format!("{}) {step}", at + 1))
            .collect::<Vec<_>>()
            .join("; ")
    }

    /// The number of a file of `part` in `dir` under another number than `value`, if one is there.
    fn left_over(dir: &Path, part: &str, value: u32) -> Result<Option<u32>, String> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(format!("{}: {error}", dir.display())),
        };
        let mut left = None;
        for entry in entries {
            let entry = entry.map_err(|e| format!("{}: {e}", dir.display()))?;
            let file = entry.file_name();
            let other = file
                .to_str()
                .and_then(|file| file.strip_prefix(part)?.strip_prefix('-')?.strip_suffix(".txt"))
                .and_then(|number| number.parse::<u32>().ok())
                .filter(|other| *other != value);
            if let Some(other) = other {
                left = Some(left.map_or(other, |left: u32| left.min(other)));
            }
        }
        Ok(left)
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

    /// The enums the kinds `rest` of a field name, as `E` of `E::value`.
    fn enums(rest: &str) -> impl Iterator<Item = &str> {
        rest.split([' ', ','])
            .filter_map(|word| word.split_once("::").map(|(name, _)| name))
            .filter(|name| !name.is_empty())
    }

    /// Whether each enum a field names has its values on a line of its own.
    fn listed(lines: &[(&str, &str)]) -> Result<(), String> {
        for (key, rest) in lines.iter().filter(|(key, _)| key.contains(" field ")) {
            for name in enums(rest) {
                let values = format!("values {name}");
                if !lines.iter().any(|(known, _)| *known == values) {
                    return Err(format!(
                        "`{}` names the enum {name}, and no `{values}` line lists its values",
                        short(key)
                    ));
                }
            }
        }
        Ok(())
    }

    /// Whether `now` only adds to `kept`, or why not.
    fn adds_only(kept: &str, now: &str) -> Result<(), String> {
        let (kept, now) = (lines(kept)?, lines(now)?);
        fn rest_of<'a>(lines: &[(&str, &'a str)], key: &str) -> Option<&'a str> {
            lines
                .iter()
                .find(|(known, _)| *known == key)
                .map(|(_, rest)| *rest)
        }
        if let Some((key, _)) = kept.iter().find(|(key, _)| rest_of(&now, key).is_none()) {
            return Err(format!("`{}` is gone", short(key)));
        }
        let is_new = |key: &str| rest_of(&kept, key).is_none();
        let optional = |rest: &str| rest.ends_with(", may be left out");
        let names = |lines: &[(&str, &str)], name: &str| {
            lines
                .iter()
                .any(|(key, rest)| key.contains(" field ") && enums(rest).any(|known| known == name))
        };
        for &(key, rest) in now.iter().filter(|(key, _)| is_new(key)) {
            if let Some(name) = key.strip_prefix("values ") {
                // The values of an enum that only new fields name, which are checked as fields.
                if names(&now, name) && !names(&kept, name) {
                    continue;
                }
                return Err(format!("`{}` is new", short(key)));
            }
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
        for (key, old) in &kept {
            let new = rest_of(&now, key).unwrap_or_default();
            if *old != new {
                return Err(format!(
                    "`{}` changed: kept {}, now {}",
                    short(key),
                    short(old),
                    short(new)
                ));
            }
        }
        Ok(())
    }

    /// Whether field `path` is below field `parent`.
    fn below(path: &str, parent: &str) -> bool {
        path.strip_prefix(parent)
            .is_some_and(|rest| rest.starts_with(['.', '[', '{', ':']))
    }

    /// `text`, cut to [`SHOWN`] characters.
    fn short(text: &str) -> String {
        match text.char_indices().nth(SHOWN) {
            Some((at, _)) => format!("{}…", &text[..at]),
            None => text.to_string(),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const KEPT: &str = "# header, never edited by hand.\nx field .: struct X\nx field .a: u32, required\nx \
                            field .e: E::one, may be left out\nx field .p: optional struct P, may be left out\nx \
                            field .p.q: u32, required\nx least: {\"a\":1}\nvalues E: [\"one\",\"two\"]\npath: \
                            /state/run\n";

        const RAISE: &str = "1) raise N in n.rs to 4; 2) empty H and H2 in n.rs; 3) delete dir/part-3.txt and \
                             dir/other-3.txt (git keeps the old); 4) run TEST and TEST2 with CF_CONTRACT_WRITE=1 to \
                             write dir/part-4.txt and dir/other-4.txt; 5) put the hash each names in its \
                             constant, and run them again without CF_CONTRACT_WRITE";

        /// The guard of `part`, numbered `N` at `value` with `other` beside it, whose hash is `sha256`.
        fn check_at(dir: &Path, value: u32, now: &str, sha256: &str, write: bool) -> Result<(), String> {
            let parts = [
                Part {
                    name: "part",
                    dir: "dir",
                    hash: "H",
                    sha256,
                    test: "TEST",
                },
                Part {
                    name: "other",
                    dir: "dir",
                    hash: "H2",
                    sha256: "",
                    test: "TEST2",
                },
            ];
            let numbered = Numbered {
                number: "N",
                file: "n.rs",
                value,
                parts: &parts,
            };
            check(dir, &numbered, "part", now, write)
        }

        /// A guard over `kept` kept as `part-3.txt`, run on `now`: what it says, and the file after.
        fn guarded_over(kept: &str, now: &str, write: bool) -> (Result<(), String>, String) {
            let dir = tempfile::tempdir().expect("dir");
            let file = dir.path().join("part-3.txt");
            std::fs::write(&file, kept).expect("write");
            let said = check_at(dir.path(), 3, now, &sha256(kept.as_bytes()), write);
            (said, std::fs::read_to_string(&file).expect("read"))
        }

        fn guarded(now: &str, write: bool) -> (Result<(), String>, String) {
            guarded_over(KEPT, now, write)
        }

        /// A change that is more than an addition: the guard says only to raise the number, with every step, and
        /// never writes over the file, even when asked to.
        fn refused(now: &str, why: &str) {
            for write in [false, true] {
                let (said, file) = guarded(now, write);
                assert_eq!(
                    said,
                    Err(format!(
                        "part is no longer what dir/part-3.txt keeps: {why}. A build before this one would misread \
                         it. To raise the number: {RAISE}"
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
                    Err("part: `path` is said twice, in what the code writes".to_string()),
                    KEPT.to_string()
                )
            );
        }

        /// A field of an enum whose values are not written down could take a value no older build knows.
        #[test]
        fn an_enum_a_field_names_without_its_values_is_refused() {
            assert_eq!(
                guarded(&KEPT.replace("values E: [\"one\",\"two\"]\n", ""), true),
                (
                    Err("part: `x field .e` names the enum E, and no `values E` line lists its values, in what \
                         the code writes"
                        .to_string()),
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
                    .replace("{\"a\":1}", "{\"a\":\"1\"}")
                    .replace(".a: u32", ".a: str"),
                "`x field .a` changed: kept u32, required, now str, required",
            );
        }

        /// A default changed shows only in the least sample: a key it gained, or a value it holds.
        #[test]
        fn a_least_sample_that_changes_is_more_than_an_addition() {
            refused(
                &KEPT.replace("x least: {\"a\":1}", "x least: {\"a\":1,\"e\":\"one\"}"),
                "`x least` changed: kept {\"a\":1}, now {\"a\":1,\"e\":\"one\"}",
            );
            refused(
                &KEPT.replace("x least: {\"a\":1}", "x least: {\"a\":2}"),
                "`x least` changed: kept {\"a\":1}, now {\"a\":2}",
            );
        }

        #[test]
        fn an_enum_value_taken_away_or_added_is_more_than_an_addition() {
            refused(
                &KEPT.replace("[\"one\",\"two\"]", "[\"one\"]"),
                "`values E` changed: kept [\"one\",\"two\"], now [\"one\"]",
            );
            refused(
                &KEPT.replace("[\"one\",\"two\"]", "[\"one\",\"two\",\"three\"]"),
                "`values E` changed: kept [\"one\",\"two\"], now [\"one\",\"two\",\"three\"]",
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
                    .replace("x least: {\"a\":1}", "x least: {\"a\":1,\"n\":2}")
                    .replace("x least:", "x field .n: u32, required\nx least:"),
                "`x field .n` is new and may not be left out",
            );
            // Below a field that may be left out but is not new: a build before this one fills `.p` without it.
            refused(
                &KEPT.replace("x least:", "x field .p.r: u32, required\nx least:"),
                "`x field .p.r` is new and may not be left out",
            );
            refused(&KEPT.replace("path:", "extra: 1\npath:"), "`extra` is new");
            refused(
                &KEPT.replace("path:", "values F: [\"f\"]\npath:"),
                "`values F` is new",
            );
        }

        /// A field that may be left out, with fields of its own that must be there when it is and an enum no kept
        /// field names, only adds: the guard offers to keep the number, writes the file over only when asked, and
        /// then wants the new hash.
        #[test]
        fn a_new_field_that_may_be_left_out_only_adds_and_keeps_the_number() {
            let now = KEPT.replace(
                "x least:",
                "x field .s: optional struct S, may be left out\nx field .s.q: u32, required\nx field .s.k: \
                 K::a, required\nx least:",
            )
            .replace("path:", "values K: [\"a\"]\npath:");
            let (said, file) = guarded(&now, false);
            assert_eq!(
                said,
                Err("part only adds to what dir/part-3.txt keeps: a build before this one passes over what is new. \
                     Keep N at 3: run TEST with CF_CONTRACT_WRITE=1 to write dir/part-3.txt over, and put its new \
                     hash in H"
                    .to_string())
            );
            assert_eq!(file, KEPT);
            let (said, file) = guarded(&now, true);
            assert_eq!(
                said,
                Err(format!(
                    "dir/part-3.txt was written over, as the change only adds: put its SHA-256, {}, in H",
                    sha256(now.as_bytes())
                ))
            );
            assert_eq!(file, now);
            assert_eq!(guarded_over(&now, &now, false).0, Ok(()));
        }

        /// A file written over for a change that was then taken back holds lines the code no longer writes: the
        /// guard tells to restore it before it tells to raise the number.
        #[test]
        fn a_file_written_over_for_a_change_taken_back_is_restored_from_git() {
            let written = KEPT.replace("x least:", "x field .s: optional u32, may be left out\nx least:");
            let (said, file) = guarded_over(&written, KEPT, true);
            assert_eq!(
                said,
                Err(format!(
                    "part is no longer what dir/part-3.txt keeps: `x field .s` is gone. A build before this one \
                     would misread it. If dir/part-3.txt was written over for a change that was then taken back, \
                     restore it instead: git checkout -- dir/part-3.txt. To raise the number: {RAISE}"
                ))
            );
            assert_eq!(file, written);
        }

        /// Only the line endings differ, as on a checkout that writes `\r\n`: the guard says so, not more.
        #[test]
        fn a_file_whose_line_endings_differ_is_named_as_such() {
            let crlf = KEPT.replace('\n', "\r\n");
            let (said, file) = guarded_over(&crlf, KEPT, true);
            assert_eq!(
                said,
                Err("dir/part-3.txt holds what the code writes, but its line endings differ: each line must end in \
                     \\n alone, as .gitattributes keeps it in a checkout (git checkout -- dir/part-3.txt)"
                    .to_string())
            );
            assert_eq!(file, crlf);
        }

        /// The file written again under the same number, with what it holds or anything else, fails while the
        /// code names the hash it had.
        #[test]
        fn a_file_written_again_fails_until_the_one_the_code_names_is_back() {
            let dir = tempfile::tempdir().expect("dir");
            std::fs::write(dir.path().join("part-1.txt"), "b\n").expect("write");
            assert_eq!(
                check_at(dir.path(), 1, "b\n", &sha256(b"a\n"), true),
                Err(format!(
                    "dir/part-1.txt is not the file H names: its SHA-256 is {}, H says {}. It was written again \
                     under N 1: put the file H names back, and the guard tells whether the change only adds",
                    sha256(b"b\n"),
                    sha256(b"a\n")
                ))
            );
        }

        /// A missing file whose hash the code names is not written again; one of a new number is, when asked.
        #[test]
        fn a_missing_file_is_written_only_for_a_number_with_no_hash_yet() {
            let dir = tempfile::tempdir().expect("dir");
            assert_eq!(
                check_at(dir.path(), 1, "a\n", &sha256(b"a\n"), true),
                Err("dir/part-1.txt is not there, and H names its hash: put it back, and the guard tells whether \
                     the change only adds"
                    .to_string())
            );
            assert!(!dir.path().join("part-1.txt").exists());
            assert_eq!(
                check_at(dir.path(), 1, "a\n", "", false),
                Err("dir/part-1.txt is not there: run TEST with CF_CONTRACT_WRITE=1 to write it from this build"
                    .to_string())
            );
            assert_eq!(
                check_at(dir.path(), 1, "a\n", "", true),
                Err(format!(
                    "dir/part-1.txt was written from this build: put its SHA-256, {}, in H",
                    sha256(b"a\n")
                ))
            );
            assert_eq!(check_at(dir.path(), 1, "a\n", &sha256(b"a\n"), false), Ok(()));
        }

        /// The number raised and the rest not done: the hash still names the file of the number before, whose part
        /// the guard names with the steps left; and a file of another number left beside the new one.
        #[test]
        fn a_raise_half_done_names_the_steps_left() {
            let dir = tempfile::tempdir().expect("dir");
            std::fs::write(dir.path().join("part-3.txt"), KEPT).expect("write");
            assert_eq!(
                check_at(dir.path(), 4, KEPT, &sha256(KEPT.as_bytes()), true),
                Err("dir/part-4.txt is not there, and H still names the hash of dir/part-3.txt: N was raised to 4, \
                     the rest is not done: 1) empty H and H2 in n.rs; 2) delete dir/part-3.txt and \
                     dir/other-3.txt (git keeps the old); 3) run TEST and TEST2 with CF_CONTRACT_WRITE=1 to \
                     write dir/part-4.txt and dir/other-4.txt; 4) put the hash each names in its constant, and \
                     run them again without CF_CONTRACT_WRITE"
                    .to_string())
            );
            assert_eq!(
                check_at(dir.path(), 4, KEPT, "", true),
                Err("dir/part-3.txt is left from N 3: delete it (git keeps it)".to_string())
            );
            assert!(!dir.path().join("part-4.txt").exists());
        }
    }
}
