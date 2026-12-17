//! The console's `log-tail`: the newest lines of the Runner's own log, `<state>/logs/runner.log` and no other file,
//! with every secret removed on the host before anything leaves it ([`filter`]).
//!
//! The order is the point: the last [`WINDOW`] of the file is read, its first partial line dropped, and the whole
//! of it filtered before it is split into lines; each line is then cut to [`LINE_MAX`] characters, `contains` is
//! matched against what is left (never against what was removed, or the console could find a secret a character at
//! a time by asking which lines match), and the newest lines that fit in [`LOG_MAX`] bytes are kept.

pub mod filter;
mod shapes;

use std::fs::File;
use std::io::{Read as _, Seek as _, SeekFrom};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};

use cf_secret::Wiped;
use serde_json::Value;

use crate::service::cut;

pub use filter::{HELD_MIN, Held, REMOVED, filter};

/// The command's kind.
pub const KIND: &str = "log-tail";
/// The most lines one command asks for.
pub const MAX_LINES: usize = 500;
/// The longest `contains`, in UTF-16 units as the console counts.
pub const CONTAINS_MAX: usize = 100;
/// How much of the end of the file is read.
pub const WINDOW: u64 = 1 << 20;
/// The most bytes of lines one answer carries.
pub const LOG_MAX: usize = cf_console_client::LOG_MAX;
/// The most characters of one line, after the filter.
pub const LINE_MAX: usize = 2000;
/// The endings of the names of environment variables whose values are removed as held ones are.
pub const SECRET_ENV_ENDINGS: [&str; 4] = ["_TOKEN", "_KEY", "_SECRET", "_PASSWORD"];

/// The Runner's own log in its state folder.
pub fn log_file(state: &Path) -> PathBuf {
    state.join("logs").join("runner.log")
}

/// What the console asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Args {
    /// How many lines, 1 to [`MAX_LINES`].
    pub lines: usize,
    /// Only lines that hold this, after the filter.
    pub contains: Option<String>,
}

impl Args {
    /// Reads the command's arguments, or says in a sentence for the console what is wrong with them. Other arguments
    /// are not read: no path, no file, nothing but these two.
    pub fn from_args(args: Option<&Value>) -> Result<Args, String> {
        let args = args
            .and_then(Value::as_object)
            .ok_or("the command has no arguments")?;
        let lines = args
            .get("lines")
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| (1..=MAX_LINES).contains(n))
            .ok_or_else(|| format!("`lines` is not a whole number from 1 to {MAX_LINES}"))?;
        let contains = match args.get("contains") {
            None | Some(Value::Null) => None,
            Some(Value::String(text)) if text.encode_utf16().count() <= CONTAINS_MAX => {
                Some(text.clone()).filter(|text| !text.is_empty())
            }
            Some(_) => {
                return Err(format!(
                    "`contains` is not a text of at most {CONTAINS_MAX} characters"
                ));
            }
        };
        Ok(Args { lines, contains })
    }
}

/// The lines that go back.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tail {
    /// The lines joined by `\n`, filtered, at most [`LOG_MAX`] bytes.
    pub log: String,
    /// How many lines.
    pub lines: usize,
    /// Whether older lines that matched were left out to keep within [`LOG_MAX`].
    pub cut: bool,
}

impl Tail {
    /// What the console's page says of it. Nothing of the arguments or the lines is in it: it is logged.
    pub fn message(&self) -> String {
        let count = match self.lines {
            1 => "1 line".to_string(),
            n => format!("{n} lines"),
        };
        if self.cut {
            format!("{count}, the newest that fit in {} KiB", LOG_MAX / 1024)
        } else {
            count
        }
    }
}

/// The held values the filter removes now: every secret this process wrapped ([`held_values`]) and the values of its
/// environment variables whose names end in one of [`SECRET_ENV_ENDINGS`], in any case ([`secret_env`]).
pub fn held_now() -> Held {
    Held::new(held_values().chain(secret_env(std::env::vars_os())))
}

/// Every secret this process wrapped, held now or lately ([`cf_secret::held`]), moved out of the record's copies
/// without another copy. One that is not UTF-8 cannot be in the log as it is, and is zeroed.
pub fn held_values() -> impl Iterator<Item = String> {
    cf_secret::held().into_iter().filter_map(|mut value| {
        String::from_utf8(std::mem::take(&mut *value))
            .map_err(|not| drop(Wiped::new(not.into_bytes())))
            .ok()
    })
}

/// The values of the variables among `vars` whose names end in one of [`SECRET_ENV_ENDINGS`], in any case: each
/// moved, not copied; one that is not UTF-8 is read as well as it can be and zeroed.
pub fn secret_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> impl Iterator<Item = String> {
    vars.into_iter().filter_map(|(name, value)| {
        let name = name.to_string_lossy().to_ascii_uppercase();
        SECRET_ENV_ENDINGS
            .iter()
            .any(|ending| name.ends_with(ending))
            .then(|| {
                value.into_string().unwrap_or_else(|value| {
                    let bytes = Wiped::new(value.into_encoded_bytes());
                    String::from_utf8_lossy(&bytes).into_owned()
                })
            })
    })
}

/// The answer to a `log-tail` with `args` of the log at `path`: whether the lines came, what to tell the owner, and
/// the lines. Neither the arguments nor the lines are logged. A failure carries no lines.
pub async fn answer(path: PathBuf, args: Option<&Value>) -> (bool, String, Option<String>) {
    let args = match Args::from_args(args) {
        Ok(args) => args,
        Err(why) => return (false, why, None),
    };
    // Reading up to a megabyte and searching it is blocking work.
    let read = tokio::task::spawn_blocking(move || run(&path, &held_now(), &args)).await;
    match read {
        Ok(Ok(tail)) => (true, tail.message(), Some(tail.log)),
        Ok(Err(why)) => (false, why, None),
        Err(_) => (false, "the log could not be read".into(), None),
    }
}

/// Reads the end of the log at `path` and returns the lines asked for. Blocking: the daemon runs it off its executor.
pub fn run(path: &Path, held: &Held, args: &Args) -> Result<Tail, String> {
    let (window, whole) = read_window(path)?;
    // The window holds what the filter removes: it is zeroed when it is done with.
    let window = Wiped::new(window);
    Ok(tail(&window, whole, held, args))
}

/// The last [`WINDOW`] bytes of the log at `path`, and whether they start at the start of a line (the file's own,
/// or right after a line's end). Refused: a file that is not there or not a plain file, and one reached through a
/// link that leads out of the folder `path` is in.
pub fn read_window(path: &Path) -> Result<(Vec<u8>, bool), String> {
    let name = path
        .file_name()
        .map_or_else(|| "the log".into(), |name| name.to_string_lossy().into_owned());
    let folder = path.parent().ok_or("the log has no folder")?;
    let not_there = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::NotFound => format!("{name} is not there"),
        _ => format!("{name} could not be read: {error}"),
    };
    let folder = std::fs::canonicalize(folder).map_err(not_there)?;
    let real = std::fs::canonicalize(path).map_err(not_there)?;
    if !real.starts_with(&folder) {
        return Err(format!("{name} leads out of its folder; it is not read"));
    }
    // The real path has no link in it; one put there since is not followed, and a pipe does not hold the read up.
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&real)
        .map_err(not_there)?;
    let meta = file.metadata().map_err(not_there)?;
    if !meta.is_file() {
        return Err(format!("{name} is not a plain file; it is not read"));
    }
    let start = meta.len().saturating_sub(WINDOW);
    // One byte before the window says whether it starts a line.
    let from = start.saturating_sub(1);
    file.seek(SeekFrom::Start(from)).map_err(not_there)?;
    let mut bytes = Vec::with_capacity(usize::try_from(meta.len() - from).unwrap_or(0));
    read_up_to(&mut file, &mut bytes, (meta.len() - from).min(WINDOW + 1)).map_err(not_there)?;
    if start == 0 {
        return Ok((bytes, true));
    }
    let whole = bytes.first() == Some(&b'\n');
    if !bytes.is_empty() {
        bytes.remove(0);
    }
    Ok((bytes, whole))
}

fn read_up_to(file: &mut File, into: &mut Vec<u8>, most: u64) -> std::io::Result<()> {
    file.take(most).read_to_end(into).map(|_| ())
}

/// The lines asked for from `window`, the end of the log: when it does not start a line (`whole` false), its first,
/// partial line is dropped first.
pub fn tail(window: &[u8], whole: bool, held: &Held, args: &Args) -> Tail {
    let window = if whole {
        window
    } else {
        window
            .iter()
            .position(|b| *b == b'\n')
            .map_or(&[][..], |at| &window[at + 1..])
    };
    let filtered = match std::str::from_utf8(window) {
        Ok(text) => filter(text, held),
        Err(_) => filter(&lossy(window), held),
    };
    let mut lines: Vec<String> = split_lines(&filtered)
        .map(|line| cut(printable(line), LINE_MAX))
        .filter(|line| {
            args.contains
                .as_ref()
                .is_none_or(|wanted| line.contains(wanted.as_str()))
        })
        .collect();
    let keep_from = lines.len().saturating_sub(args.lines);
    lines.drain(..keep_from);
    // The newest lines that fit, whole: the oldest go first.
    let mut bytes = lines.iter().map(String::len).sum::<usize>() + lines.len().saturating_sub(1);
    let mut dropped = 0;
    while bytes > LOG_MAX && dropped < lines.len() {
        bytes -= lines[dropped].len() + usize::from(dropped + 1 < lines.len());
        dropped += 1;
    }
    lines.drain(..dropped);
    Tail {
        log: lines.join("\n"),
        lines: lines.len(),
        cut: dropped > 0,
    }
}

/// `bytes` with each byte that is no part of UTF-8 as U+FFFD, in a copy made with the room it needs (three bytes for
/// each one), so that no copy of what it holds is left behind by a buffer that grew; zeroed when it is dropped.
fn lossy(bytes: &[u8]) -> Wiped<String> {
    let mut text = Wiped::new(String::with_capacity(bytes.len() * 3));
    for chunk in bytes.utf8_chunks() {
        text.push_str(chunk.valid());
        if !chunk.invalid().is_empty() {
            text.push('\u{fffd}');
        }
    }
    text
}

/// The lines of `text`: split at `\n`, each without a `\r` that ended it, none after a final `\n`.
fn split_lines(text: &str) -> impl Iterator<Item = &str> {
    let empty = text.is_empty();
    let text = text.strip_suffix('\n').unwrap_or(text);
    text.split('\n')
        .filter(move |_| !empty)
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

/// `line` with each control character but a tab as U+FFFD: a terminal's escapes do not reach the console's page, and
/// the answer's JSON grows by at most twice its bytes.
fn printable(line: &str) -> String {
    line.chars()
        .map(|c| {
            if c.is_control() && c != '\t' {
                '\u{fffd}'
            } else {
                c
            }
        })
        .collect()
}
