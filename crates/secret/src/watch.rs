//! An allocator for tests: it says whether memory given back still held a secret's bytes, which is how a test proves
//! that every copy of a secret was zeroed before it was let go.
//!
//! A test binary makes it its allocator (`#[global_allocator] static WATCH: cf_secret::watch::Watch =
//! cf_secret::watch::Watch;`), and a test looks for a value with [`look_for`]: while the answer lives, every block
//! this thread frees, and every block it moves to grow, is searched for any 8 bytes in a row of the value. Only one
//! test looks at a time.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The longest value looked for.
pub const LONGEST: usize = 64;
const PIECE: usize = 8;

static NEEDLE: [AtomicU8; LONGEST] = [const { AtomicU8::new(0) }; LONGEST];
static NEEDLE_LEN: AtomicUsize = AtomicUsize::new(0);
static FOUND: AtomicUsize = AtomicUsize::new(0);
static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

thread_local! {
    static LOOKING: Cell<bool> = const { Cell::new(false) };
}

/// The system's allocator, searching what this thread gives back while a test looks.
pub struct Watch;

/// A look under way: see [`look_for`].
pub struct Looking {
    _one: MutexGuard<'static, ()>,
}

impl Looking {
    /// How many blocks given back or moved so far held a piece of the value.
    pub fn found(&self) -> usize {
        FOUND.load(Ordering::SeqCst)
    }
}

impl Drop for Looking {
    fn drop(&mut self) {
        LOOKING.with(|looking| looking.set(false));
    }
}

/// Starts looking, on this thread, for any 8 bytes in a row of `value` (8 to [`LONGEST`] bytes) in memory given back.
pub fn look_for(value: &[u8]) -> Looking {
    assert!((PIECE..=LONGEST).contains(&value.len()), "8 to {LONGEST} bytes");
    let one = ONE_AT_A_TIME.lock().unwrap_or_else(PoisonError::into_inner);
    for (slot, byte) in NEEDLE.iter().zip(value) {
        slot.store(*byte, Ordering::SeqCst);
    }
    NEEDLE_LEN.store(value.len(), Ordering::SeqCst);
    FOUND.store(0, Ordering::SeqCst);
    LOOKING.with(|looking| looking.set(true));
    Looking { _one: one }
}

/// Whether the `size` bytes at `ptr` hold a piece of the value.
///
/// # Safety
/// `ptr` must point to `size` readable bytes.
unsafe fn holds_a_piece(ptr: *const u8, size: usize) -> bool {
    let len = NEEDLE_LEN.load(Ordering::SeqCst);
    if size < PIECE || len < PIECE {
        return false;
    }
    let mut needle = [0u8; LONGEST];
    for (byte, slot) in needle.iter_mut().zip(&NEEDLE).take(len) {
        *byte = slot.load(Ordering::SeqCst);
    }
    // SAFETY: the caller's promise.
    let block = unsafe { std::slice::from_raw_parts(ptr, size) };
    block
        .windows(PIECE)
        .any(|window| needle[..len].windows(PIECE).any(|piece| piece == window))
}

fn looking() -> bool {
    LOOKING.try_with(Cell::get).unwrap_or(false)
}

// SAFETY: every call goes to the system's allocator with the arguments it was given; the search only reads a block
// that is still the caller's.
unsafe impl GlobalAlloc for Watch {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as the caller promised.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: as the caller promised.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: the block is the caller's until it is given back below.
        if looking() && unsafe { holds_a_piece(ptr, layout.size()) } {
            FOUND.fetch_add(1, Ordering::SeqCst);
        }
        // SAFETY: as the caller promised.
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // A block that grows may move, leaving its bytes behind where they were.
        // SAFETY: the block is the caller's until it is moved below.
        if looking() && unsafe { holds_a_piece(ptr, layout.size()) } {
            FOUND.fetch_add(1, Ordering::SeqCst);
        }
        // SAFETY: as the caller promised.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[cfg(test)]
#[global_allocator]
static WATCH: Watch = Watch;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_block_let_go_with_the_value_is_found_and_one_zeroed_first_is_not() {
        let looking = look_for(b"needle-in-a-heap");
        drop(String::from("xx needle-in-a-heap xx"));
        assert_eq!(looking.found(), 1);
        let mut zeroed = String::from("xx needle-in-a-heap xx");
        zeroize::Zeroize::zeroize(&mut zeroed);
        drop(zeroed);
        assert_eq!(looking.found(), 1);
        // A piece of eight is enough, and growing moves the bytes.
        let mut grown = Vec::with_capacity(9);
        grown.extend_from_slice(b"in-a-hea");
        grown.extend_from_slice(&[0u8; 4096]);
        assert!(looking.found() >= 2);
        zeroize::Zeroize::zeroize(&mut grown);
    }
}
