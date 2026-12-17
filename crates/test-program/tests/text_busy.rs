//! A program put in place by [`cf_test_program::program`] starts at once, however many processes other threads of
//! the test start meanwhile. Written with `std::fs::write` instead, Linux refuses some of these starts with "Text
//! file busy" (main's CI, 2026-12-05); macOS never does.

use std::process::Command;

use cf_test_program::program;

/// Linux only: macOS never refuses these starts, and there the rounds would only take time.
#[cfg(target_os = "linux")]
#[test]
fn a_program_put_in_place_starts_while_other_threads_start_processes() {
    use cf_test_program::{Spawners, text_busy};
    use std::process::Stdio;
    const ROUNDS: usize = 200;
    let folder = tempfile::tempdir().expect("a folder");
    let _others = Spawners::start(3);
    let mut refused = Vec::new();
    for round in 0..ROUNDS {
        let path = program(
            folder.path().join(format!("program-{round}")),
            "#!/bin/sh\nexit 7\n",
        );
        let started = Command::new(&path).stdin(Stdio::null()).spawn();
        if text_busy(&started) {
            refused.push(round);
            continue;
        }
        let status = started.expect("it starts").wait().expect("it ends");
        assert_eq!(
            status.code(),
            Some(7),
            "round {round}: the program written is the one that ran"
        );
    }
    assert!(
        refused.is_empty(),
        "Text file busy in {} of {ROUNDS} rounds: {refused:?}",
        refused.len()
    );
}

#[test]
fn a_program_is_replaced_whole_and_runnable_by_everyone() {
    use std::os::unix::fs::PermissionsExt as _;
    let folder = tempfile::tempdir().expect("a folder");
    let path = folder.path().join("says");
    std::fs::write(
        &path,
        "a longer text that was there before and must not show through",
    )
    .expect("before");
    let text = "#!/bin/sh\necho \"$@\" 'ünïcode'\n";
    assert_eq!(program(&path, text), path);
    assert_eq!(std::fs::read_to_string(&path).expect("read"), text);
    assert_eq!(
        std::fs::metadata(&path).expect("mode").permissions().mode() & 0o777,
        0o755
    );
    let said = Command::new(&path).args(["a", "b"]).output().expect("it runs");
    assert_eq!(String::from_utf8_lossy(&said.stdout), "a b ünïcode\n");
}

#[test]
fn texts_empty_without_a_last_newline_or_larger_than_a_pipe_holds_are_written_whole() {
    let folder = tempfile::tempdir().expect("a folder");
    let large = format!("#!/bin/sh\nexit 3\n#{}", "ü".repeat(2 << 20));
    for (name, text) in [
        ("empty", ""),
        ("no last newline", "#!/bin/sh\nexit 3"),
        ("-a name with spaces and a dash", "#!/bin/sh\nexit 3\n"),
        ("large", large.as_str()),
    ] {
        let path = program(folder.path().join(name), text);
        assert_eq!(std::fs::read(&path).expect("read"), text.as_bytes(), "{name}");
        if !text.is_empty() {
            let status = Command::new(&path).status().expect("it runs");
            assert_eq!(status.code(), Some(3), "{name}");
        }
    }
}

#[test]
#[should_panic(expected = "/nonexistent-folder-of-cf-test-program/program could not be written")]
fn a_program_that_cannot_be_written_is_a_panic_that_names_it() {
    program("/nonexistent-folder-of-cf-test-program/program", "#!/bin/sh\n");
}

/// The shell ends before it read a text larger than a pipe holds: the panic still names the file, not the pipe.
#[test]
#[should_panic(expected = "/nonexistent-folder-of-cf-test-program/program could not be written")]
fn a_large_program_that_cannot_be_written_is_a_panic_that_names_it() {
    program(
        "/nonexistent-folder-of-cf-test-program/program",
        &"#".repeat(1 << 20),
    );
}
