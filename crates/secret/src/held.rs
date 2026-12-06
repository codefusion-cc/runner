//! Every value this process wrapped in a [`Secret`](crate::Secret), for a filter that must remove them from text
//! that leaves the host (the daemon's `log-tail`).
//!
//! A value is written down when it is wrapped, so a secret added later is collected by the same path: there is no
//! list of secrets to keep up to date. A value stays while any [`Secret`](crate::Secret) holding it lives, and for a
//! while after: the newest [`HISTORY`] values no longer held are kept too, at most [`HISTORY_BYTES`] of them, so a
//! token that expired an hour ago is still removed from the log that names it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};

/// How many values no longer held are kept, newest first.
pub const HISTORY: usize = 256;
/// The most bytes the values no longer held take together.
pub const HISTORY_BYTES: usize = 1 << 20;

/// What a [`Secret`](crate::Secret) holds to say its value is still held.
#[derive(Debug)]
pub(crate) struct Mark;

#[derive(Default)]
struct Held {
    /// Each value and the mark its holders share; dead once no holder is left.
    by_value: HashMap<Box<[u8]>, Weak<Mark>>,
    /// The values in the order they were first wrapped, oldest first.
    order: VecDeque<Box<[u8]>>,
}

static HELD: Mutex<Option<Held>> = Mutex::new(None);

/// A value a [`Secret`](crate::Secret) may hold. Each kind of value says what of it a filter must look for; a
/// `Secret` of a type that does not implement this does not compile, so no kind of secret is left out by mistake.
pub trait Remember {
    /// The value's bytes as they would be written out, or none for an empty value.
    fn bytes(&self) -> &[u8];
}

impl Remember for String {
    fn bytes(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl Remember for Vec<u8> {
    fn bytes(&self) -> &[u8] {
        self
    }
}

/// Writes the value down, and returns the mark that keeps it held. An empty value is not written down.
pub(crate) fn remember(value: &[u8]) -> Option<Arc<Mark>> {
    if value.is_empty() {
        return None;
    }
    // A poisoned lock still holds a whole map: every change below is one step.
    let mut guard = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let held = guard.get_or_insert_with(Held::default);
    if let Some(mark) = held.by_value.get(value).and_then(Weak::upgrade) {
        return Some(mark);
    }
    let mark = Arc::new(Mark);
    if held
        .by_value
        .insert(value.into(), Arc::downgrade(&mark))
        .is_none()
    {
        held.order.push_back(value.into());
    }
    forget_oldest(held);
    Some(mark)
}

/// Drops the oldest values no longer held past [`HISTORY`] of them or [`HISTORY_BYTES`]. A value still held is never
/// dropped, however many there are.
fn forget_oldest(held: &mut Held) {
    let dead = |held: &Held, value: &[u8]| {
        held.by_value
            .get(value)
            .is_none_or(|mark| mark.strong_count() == 0)
    };
    let (mut count, mut bytes) = (0usize, 0usize);
    for value in &held.order {
        if dead(held, value) {
            count += 1;
            bytes += value.len();
        }
    }
    let mut index = 0;
    while (count > HISTORY || bytes > HISTORY_BYTES) && index < held.order.len() {
        if dead(held, &held.order[index]) {
            let value = held.order.remove(index).expect("in range");
            held.by_value.remove(&value);
            count -= 1;
            bytes -= value.len();
        } else {
            index += 1;
        }
    }
}

/// Every value held now and the newest of those held before, oldest first. Each is a copy: whoever calls this is
/// responsible for where it goes, as with [`Secret::expose`](crate::Secret::expose).
pub fn held() -> Vec<Vec<u8>> {
    let mut guard = HELD.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(held) = guard.as_mut() else {
        return Vec::new();
    };
    forget_oldest(held);
    held.order.iter().map(|value| value.to_vec()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Secret;

    /// The registry is one for the process: tests that fill its history run one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn serial() -> std::sync::MutexGuard<'static, ()> {
        SERIAL.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn has(value: &str) -> bool {
        held().iter().any(|held| held == value.as_bytes())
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
    fn an_empty_value_is_not_held() {
        let _serial = serial();
        let before = held().len();
        let empty = Secret::new(String::new());
        assert!(held().iter().all(|value| !value.is_empty()));
        assert!(held().len() <= before + 1);
        drop(empty);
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
            .map(Vec::len)
            .sum();
        assert!(dead_bytes <= HISTORY_BYTES, "{dead_bytes}");
        assert!(held().iter().any(|value| value.starts_with(b"7x")));
    }
}
