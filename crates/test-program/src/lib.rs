//! Stand-in programs for tests, put in place so that the test's own process never holds them open for writing.
//!
//! Linux refuses to start a program while any process holds it open for writing (`ETXTBSY`, "Text file busy").
//! A test that writes a program with [`std::fs::write`] holds it open for a moment, and a process another test
//! thread starts in that moment is a copy of this one that holds the same descriptor until its own `exec` closes
//! it. Started then, the program is refused. [`program`] has `/bin/sh` write the bytes, so no descriptor of the
//! file is ever in this process to be copied. macOS starts a program held open for writing, so there the race
//! does not show.

use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

/// Puts a program with the text `text` at `path`, runnable by everyone (`0o755`), and answers `path`. The bytes are
/// written by a shell of its own: this process never holds the file open for writing, so a process another
/// thread starts meanwhile cannot hold it either. A file at `path` is replaced. Panics when it cannot be written:
/// it is for tests.
pub fn program(path: impl AsRef<Path>, text: &str) -> PathBuf {
    let path = path.as_ref();
    let mut writer = Command::new("/bin/sh")
        .args(["-c", "cat > \"$1\"", "sh"])
        .arg(path)
        .stdin(Stdio::piped())
        .spawn()
        .expect("/bin/sh starts");
    let fed = writer.stdin.take().expect("its input").write_all(text.as_bytes());
    let status = writer.wait().expect("/bin/sh ends");
    // A shell that could not open the file ends before it read all: its status says why, the broken pipe does not.
    assert!(
        status.success(),
        "{} could not be written: {status}",
        path.display()
    );
    fed.unwrap_or_else(|error| panic!("{} could not be written: {error}", path.display()));
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))
        .unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    path.to_path_buf()
}

/// Threads that start short processes, one after another, until dropped: what other tests do meanwhile. A thread
/// that could not start one fails the test when they are dropped.
pub struct Spawners {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl Spawners {
    /// `threads` threads, each starting `/usr/bin/true` again as soon as the one before ended.
    pub fn start(threads: usize) -> Self {
        Self::running("/usr/bin/true", threads)
    }

    fn running(program: &'static str, threads: usize) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let threads = (0..threads)
            .map(|_| {
                let stop = stop.clone();
                std::thread::spawn(move || {
                    // At least one start, even when dropped before this thread ran: a program that cannot start
                    // fails the test however soon it ends.
                    loop {
                        // A start that fails would leave no load at all and a test that proves nothing.
                        if let Err(error) = Command::new(program).status() {
                            panic!("{program} does not start: {error}");
                        }
                        if stop.load(Ordering::Relaxed) {
                            break;
                        }
                    }
                })
            })
            .collect();
        Spawners { stop, threads }
    }
}

impl Drop for Spawners {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        for thread in self.threads.drain(..) {
            if let Err(failed) = thread.join()
                && !std::thread::panicking()
            {
                std::panic::resume_unwind(failed);
            }
        }
    }
}

/// Whether `started` failed with "Text file busy".
pub fn text_busy(started: &std::io::Result<Child>) -> bool {
    started
        .as_ref()
        .is_err_and(|error| error.raw_os_error() == Some(ETXTBSY))
}

/// `ETXTBSY` on Linux and macOS alike.
pub const ETXTBSY: i32 = 26;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[should_panic(expected = "/nonexistent-program-of-cf-test-program")]
    fn spawners_that_cannot_start_their_program_fail_the_test() {
        drop(Spawners::running("/nonexistent-program-of-cf-test-program", 1));
    }
}
