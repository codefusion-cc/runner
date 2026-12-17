//! Every value this process wrapped in a [`Secret`](crate::Secret), for a filter that must remove them from text
//! that leaves the host (the daemon's `log-tail`).
//!
//! A value is written down when it is wrapped, so a secret added later is collected by the same path: there is no
//! list of secrets to keep up to date. A value stays while any [`Secret`](crate::Secret) holding it lives, and for a
//! while after: one no longer held is kept for [`HISTORY_FOR`] after it was last held, and only the newest
//! [`HISTORY`] of those, at most [`HISTORY_BYTES`] together, so a token that expired an hour ago is still removed from
//! the log that names it.
//!
//! Each value is kept once, and zeroed when it leaves the record: dropped from the history, or all at once by
//! [`forget_held`] when the process ends in order. Nothing here prints a value: no `Debug`, `Display` or `Serialize`.

use std::sync::{Arc, Mutex, PoisonError, RwLock, Weak};
use std::time::{Duration, SystemTime};

use zeroize::Zeroize as _;

use crate::Wiped;

/// How many values no longer held are kept, newest first.
pub const HISTORY: usize = 256;
/// The most bytes the values no longer held take together.
pub const HISTORY_BYTES: usize = 1 << 20;
/// How long a value is kept after it was last held.
pub const HISTORY_FOR: Duration = Duration::from_secs(24 * 60 * 60);

/// What a [`Secret`](crate::Secret) holds to say its value is still held. When the last holder goes, the time is
/// written down: the value is kept for [`HISTORY_FOR`] from then.
pub(crate) struct Mark {
    id: u64,
}

impl Drop for Mark {
    fn drop(&mut self) {
        let now = now();
        let mut held = lock();
        if let Some(entry) = held.entries.iter_mut().find(|entry| entry.id == self.id) {
            entry.let_go = Some(now);
        }
        held.forget(now);
    }
}

/// One value, its only copy in the record.
struct Entry {
    /// Exactly as long as the value: zeroing it zeroes all of it.
    value: Box<[u8]>,
    /// The mark its holders share, or a dead one.
    mark: Weak<Mark>,
    /// The mark's id: a mark that ends after the value was wrapped again names an id that is gone.
    id: u64,
    /// When its last holder went; none while it is held.
    let_go: Option<SystemTime>,
}

impl Drop for Entry {
    fn drop(&mut self) {
        self.value.zeroize();
        #[cfg(test)]
        tests::wiped(&self.value);
    }
}

struct Held {
    /// Oldest first.
    entries: Vec<Entry>,
    next_id: u64,
}

impl Held {
    /// Drops the values no longer held for [`HISTORY_FOR`], then the ones let go of longest ago past [`HISTORY`] of
    /// them or [`HISTORY_BYTES`]. A value still held is never dropped, however many there are.
    fn forget(&mut self, now: SystemTime) {
        self.entries.retain(|entry| {
            entry
                .let_go
                .is_none_or(|at| now.duration_since(at).map_or(true, |gone| gone < HISTORY_FOR))
        });
        let mut dead: Vec<(SystemTime, u64, usize)> = self
            .entries
            .iter()
            .filter_map(|entry| entry.let_go.map(|at| (at, entry.id, entry.value.len())))
            .collect();
        let (mut count, mut bytes) = (dead.len(), dead.iter().map(|(_, _, len)| len).sum::<usize>());
        if count <= HISTORY && bytes <= HISTORY_BYTES {
            return;
        }
        dead.sort_unstable();
        let mut gone = Vec::new();
        for (_, id, len) in dead {
            if count <= HISTORY && bytes <= HISTORY_BYTES {
                break;
            }
            gone.push(id);
            count -= 1;
            bytes -= len;
        }
        self.entries.retain(|entry| !gone.contains(&entry.id));
    }
}

static HELD: Mutex<Held> = Mutex::new(Held {
    entries: Vec::new(),
    next_id: 0,
});

type Clock = Box<dyn Fn() -> SystemTime + Send + Sync>;

static CLOCK: RwLock<Option<Clock>> = RwLock::new(None);

fn lock() -> std::sync::MutexGuard<'static, Held> {
    // A poisoned lock still holds a whole record: every change is one step.
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

fn now() -> SystemTime {
    CLOCK
        .read()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .map_or_else(SystemTime::now, |clock| clock())
}

/// The clock the record counts [`HISTORY_FOR`] by, instead of the machine's: for a test that moves time on.
pub fn keep_time_by(clock: impl Fn() -> SystemTime + Send + Sync + 'static) {
    *CLOCK.write().unwrap_or_else(PoisonError::into_inner) = Some(Box::new(clock));
}

/// A value a [`Secret`](crate::Secret) may hold. Each kind of value says what of it a filter must look for; a
/// `Secret` of a type that does not implement this does not compile, so no kind of secret is left out by mistake.
pub trait Remember {
    /// The value's bytes as they would be written out, or none for an empty value.
    fn bytes(&self) -> &[u8];

    /// Zeroes the value, all the room it has: what a [`Secret`](crate::Secret) does when it goes.
    fn wipe(&mut self);
}

impl Remember for String {
    fn bytes(&self) -> &[u8] {
        self.as_bytes()
    }

    fn wipe(&mut self) {
        self.zeroize();
    }
}

impl Remember for Vec<u8> {
    fn bytes(&self) -> &[u8] {
        self
    }

    fn wipe(&mut self) {
        self.zeroize();
    }
}

/// Writes the value down, and returns the mark that keeps it held. An empty value is not written down. A value
/// wrapped again is the same entry, held again from now.
pub(crate) fn remember(value: &[u8]) -> Option<Arc<Mark>> {
    if value.is_empty() {
        return None;
    }
    let now = now();
    let mut held = lock();
    let id = held.next_id;
    held.next_id += 1;
    if let Some(entry) = held.entries.iter_mut().find(|entry| *entry.value == *value) {
        if let Some(mark) = entry.mark.upgrade() {
            return Some(mark);
        }
        let mark = Arc::new(Mark { id });
        entry.mark = Arc::downgrade(&mark);
        entry.id = id;
        entry.let_go = None;
        return Some(mark);
    }
    let mark = Arc::new(Mark { id });
    held.entries.push(Entry {
        value: value.into(),
        mark: Arc::downgrade(&mark),
        id,
        let_go: None,
    });
    held.forget(now);
    Some(mark)
}

/// Every value held now and those held within [`HISTORY_FOR`], oldest first. Each is a copy that is zeroed when it
/// is dropped; whoever calls this is responsible for where it goes, as with [`Secret::expose`](crate::Secret::expose).
pub fn held() -> Vec<Wiped<Vec<u8>>> {
    let now = now();
    let mut held = lock();
    held.forget(now);
    held.entries
        .iter()
        .map(|entry| Wiped::new(entry.value.to_vec()))
        .collect()
}

/// Zeroes and drops every value in the record, held or not: for the end of the process, when nothing is filtered any
/// more. A value wrapped after it is written down again.
pub fn forget_held() {
    let mut held = lock();
    held.entries.clear();
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::Secret;

    /// The registry is one for the process: tests that fill its history or move its clock run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The values as they were when they left the record, and whether every byte of each was zero then.
    static WIPED: Mutex<Vec<(usize, bool)>> = Mutex::new(Vec::new());

    pub(crate) fn wiped(value: &[u8]) {
        if let Ok(mut wiped) = WIPED.lock() {
            wiped.push((value.len(), value.iter().all(|byte| *byte == 0)));
        }
    }

    fn has(value: &str) -> bool {
        held().iter().any(|held| held.as_slice() == value.as_bytes())
    }

    /// The test clock: seconds since the epoch, moved by the tests, never back but in the test of that.
    static SECONDS: AtomicU64 = AtomicU64::new(1_900_000_000);

    /// The test clock in place, a month on from wherever the tests before left it: what they let go of goes first.
    fn fake_clock() {
        SECONDS.fetch_add(30 * 24 * 3600, Ordering::SeqCst);
        keep_time_by(|| SystemTime::UNIX_EPOCH + Duration::from_secs(SECONDS.load(Ordering::SeqCst)));
    }

    fn later(by: Duration) {
        SECONDS.fetch_add(by.as_secs(), Ordering::SeqCst);
    }

    #[test]
    fn a_wrapped_value_is_held_by_every_way_in() {
        let _serial = serial();
        let new = Secret::new("held-by-new-0001".to_string());
        let from: Secret<String> = Secret::from("held-by-from-0001".to_string());
        let into: Secret<String> = "held-by-into-0001".to_string().into();
        let bytes = Secret::new(b"held-as-bytes-0001".to_vec());
        assert!(has("held-by-new-0001"));
        assert!(has("held-by-from-0001"));
        assert!(has("held-by-into-0001"));
        assert!(has("held-as-bytes-0001"));
        drop((new, from, into, bytes));
    }

    #[test]
    fn a_value_wrapped_unheld_is_not_written_down_and_is_zeroed_all_the_same() {
        let _serial = serial();
        let watch = crate::watch::look_for(b"wrapped-unheld-0001");
        let unheld = Secret::unheld("wrapped-unheld-0001".to_string());
        assert!(!has("wrapped-unheld-0001"));
        assert_eq!(unheld.expose(), "wrapped-unheld-0001");
        drop(unheld);
        assert_eq!(watch.found(), 0, "let go of unzeroed");
    }

    #[test]
    fn an_empty_value_is_not_held() {
        let _serial = serial();
        let before = held().len();
        let empty = Secret::new(String::new());
        assert!(held().iter().all(|value| !value.is_empty()));
        assert!(held().len() <= before + 1);
        drop(empty);
    }

    #[test]
    fn a_value_is_kept_once_however_often_it_is_wrapped() {
        let _serial = serial();
        let first = Secret::new("kept-once-0001".to_string());
        let second = Secret::new("kept-once-0001".to_string());
        drop(first);
        drop(Secret::new("kept-once-0001".to_string()));
        assert_eq!(
            held()
                .iter()
                .filter(|value| value.as_slice() == b"kept-once-0001")
                .count(),
            1
        );
        drop(second);
    }

    #[test]
    fn a_value_still_held_outlives_any_number_of_newer_ones_and_a_dead_one_goes_in_time() {
        let _serial = serial();
        let kept = Secret::new("held-while-alive-0001".to_string());
        let clone = kept.clone();
        drop(kept);
        drop(Secret::new("dropped-early-0001".to_string()));
        for n in 0..(HISTORY * 2) {
            drop(Secret::new(format!("filler-{n:06}-0001")));
        }
        assert!(has("held-while-alive-0001"), "a clone still holds it");
        assert!(!has("dropped-early-0001"), "past the history");
        assert!(
            has(&format!("filler-{:06}-0001", HISTORY * 2 - 1)),
            "the newest dead one stays"
        );
        drop(clone);
    }

    #[test]
    fn the_history_keeps_no_more_than_its_bytes() {
        let _serial = serial();
        let big = "x".repeat(HISTORY_BYTES / 4);
        for n in 0..8 {
            drop(Secret::new(format!("{n}{big}")));
        }
        let dead_bytes: usize = held()
            .iter()
            .filter(|value| value.len() > HISTORY_BYTES / 8)
            .map(|value| value.len())
            .sum();
        assert!(dead_bytes <= HISTORY_BYTES, "{dead_bytes}");
        assert!(held().iter().any(|value| value.starts_with(b"7x")));
    }

    #[test]
    fn a_dropped_value_is_kept_until_a_day_after_it_was_last_held() {
        let _serial = serial();
        fake_clock();
        let secret = Secret::new("a-day-after-0001".to_string());
        later(HISTORY_FOR * 2);
        assert!(has("a-day-after-0001"), "held, however long");
        drop(secret);
        later(HISTORY_FOR - Duration::from_secs(1));
        assert!(has("a-day-after-0001"), "a second short of a day");
        later(Duration::from_secs(1));
        assert!(!has("a-day-after-0001"), "a day after");
    }

    #[test]
    fn a_value_wrapped_again_counts_its_day_from_its_last_holder() {
        let _serial = serial();
        fake_clock();
        drop(Secret::new("wrapped-again-0001".to_string()));
        later(HISTORY_FOR - Duration::from_secs(10));
        let again = Secret::new("wrapped-again-0001".to_string());
        later(Duration::from_secs(20));
        assert!(has("wrapped-again-0001"), "held again");
        drop(again);
        later(HISTORY_FOR - Duration::from_secs(1));
        assert!(has("wrapped-again-0001"));
        later(Duration::from_secs(1));
        assert!(!has("wrapped-again-0001"));
    }

    #[test]
    fn a_clock_that_goes_back_drops_nothing() {
        let _serial = serial();
        fake_clock();
        drop(Secret::new("clock-back-0001".to_string()));
        SECONDS.fetch_sub(3600, Ordering::SeqCst);
        assert!(has("clock-back-0001"));
        SECONDS.fetch_add(3600, Ordering::SeqCst);
    }

    fn wiped_since(before: usize, len: usize) -> Vec<bool> {
        WIPED.lock().expect("wiped")[before..]
            .iter()
            .filter(|(wiped_len, _)| *wiped_len == len)
            .map(|(_, zero)| *zero)
            .collect()
    }

    #[test]
    fn a_value_is_zeroed_when_it_expires_is_pushed_out_or_forgotten() {
        let _serial = serial();
        fake_clock();
        // Lengths no other value of these tests has, so each one's wiping is told apart.
        let before = WIPED.lock().expect("wiped").len();
        drop(Secret::new("e".repeat(1001)));
        later(HISTORY_FOR);
        held();
        assert_eq!(wiped_since(before, 1001), [true], "expired");

        let before = WIPED.lock().expect("wiped").len();
        drop(Secret::new("p".repeat(1002)));
        for n in 0..HISTORY {
            drop(Secret::new(format!("push-out-{n:06}-0001")));
        }
        assert_eq!(wiped_since(before, 1002), [true], "pushed out");

        let before = WIPED.lock().expect("wiped").len();
        let held_now = Secret::new("f".repeat(1003));
        forget_held();
        assert_eq!(wiped_since(before, 1003), [true], "forgotten at the end");
        assert!(held().is_empty());
        drop(held_now);
        assert!(held().is_empty(), "its holder's end puts nothing back");
    }

    #[test]
    fn a_copy_handed_out_is_zeroed_when_dropped() {
        let _serial = serial();
        let secret = Secret::new("copy-handed-out-0001".to_string());
        let watch = crate::watch::look_for(b"copy-handed-out-0001");
        drop(held());
        assert_eq!(watch.found(), 0, "a copy was let go unzeroed");
        drop(watch);
        drop(secret);
    }

    #[test]
    fn the_record_lets_go_of_no_copy_unzeroed() {
        let _serial = serial();
        fake_clock();
        let watch = crate::watch::look_for(b"never-unzeroed-0001");
        let secret = Secret::new("never-unzeroed-0001".to_string());
        let again = Secret::new("never-unzeroed-0001".to_string());
        drop((secret, again));
        later(HISTORY_FOR);
        held();
        assert_eq!(watch.found(), 0);
    }
}
