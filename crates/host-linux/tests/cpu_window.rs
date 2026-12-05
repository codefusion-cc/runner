//! How busy the cores were over the last few seconds (`CpuWindow`), from counts of `/proc/stat` taken at each reading:
//! what the CPU overcommit decides by, so an unknown never reads as idle.

use cf_budget::{CPU_WINDOW, Millis};
use cf_host_linux::CpuWindow;
use cf_host_linux::parse::CpuTicks;

fn ticks(busy: u64, idle: u64) -> Option<CpuTicks> {
    Some(CpuTicks { busy, idle })
}

/// A window fed a count a second from `from` to `to` seconds, `busy` of every 100 ticks busy.
fn fed(window: &mut CpuWindow, from: u64, to: u64, busy: u64) -> Option<u32> {
    let mut last = None;
    for second in from..=to {
        last = window.see(Millis::secs(second), ticks(second * busy, second * (100 - busy)));
    }
    last
}

#[test]
fn the_window_is_ten_seconds() {
    assert_eq!(CPU_WINDOW, Millis::secs(10));
}

#[test]
fn nothing_is_known_until_the_counts_span_half_the_window() {
    let mut window = CpuWindow::default();
    assert_eq!(fed(&mut window, 1, 5, 30), None, "4 s of counts");
    assert_eq!(window.see(Millis::secs(6), ticks(180, 420)), Some(30), "5 s");
}

#[test]
fn the_share_is_over_the_last_ten_seconds_and_not_since_the_start() {
    let mut window = CpuWindow::default();
    // Idle for a minute, then all busy: ten seconds later the window is all busy, not a sixth of it.
    fed(&mut window, 0, 60, 0);
    let mut busy = 0;
    let mut last = None;
    for second in 61..=70 {
        busy += 100;
        last = window.see(Millis::secs(second), ticks(busy, 6000));
    }
    assert_eq!(last, Some(100));
    // Five seconds into it, half of the window was busy.
    let mut window = CpuWindow::default();
    fed(&mut window, 0, 60, 0);
    let mut last = None;
    for (n, second) in (61..=65).enumerate() {
        last = window.see(Millis::secs(second), ticks(100 * (n as u64 + 1), 6000));
    }
    assert_eq!(last, Some(50));
}

#[test]
fn a_share_is_rounded_up_so_a_busy_host_never_looks_idler() {
    let mut window = CpuWindow::default();
    window.see(Millis::secs(0), ticks(0, 0));
    assert_eq!(window.see(Millis::secs(6), ticks(1, 999)), Some(1), "0.1%");
    let mut window = CpuWindow::default();
    window.see(Millis::secs(0), ticks(0, 0));
    assert_eq!(window.see(Millis::secs(6), ticks(0, 1000)), Some(0));
    // An exact share is not rounded past itself: 7 of 100 is 7%, though 7 / 100 * 100 is 7.000000000000001.
    let mut window = CpuWindow::default();
    window.see(Millis::secs(0), ticks(0, 0));
    assert_eq!(window.see(Millis::secs(6), ticks(7, 93)), Some(7));
    let mut window = CpuWindow::default();
    window.see(Millis::secs(0), ticks(0, 0));
    assert_eq!(window.see(Millis::secs(6), ticks(57, 43)), Some(57));
}

#[test]
fn a_gap_longer_than_the_window_starts_it_again() {
    let mut window = CpuWindow::default();
    assert_eq!(fed(&mut window, 0, 20, 40), Some(40));
    // No count for 11 s: the next one stands alone, the one after that spans a second.
    assert_eq!(window.see(Millis::secs(31), ticks(3100, 3100)), None);
    assert_eq!(window.see(Millis::secs(32), ticks(3200, 3100)), None);
    // A gap of exactly the window keeps the count at its start.
    let mut window = CpuWindow::default();
    fed(&mut window, 0, 20, 40);
    assert_eq!(window.see(Millis::secs(30), ticks(800 + 1000, 1200)), Some(100));
}

#[test]
fn a_missing_count_or_one_that_goes_back_is_no_answer() {
    let mut window = CpuWindow::default();
    fed(&mut window, 0, 20, 40);
    assert_eq!(
        window.see(Millis::secs(21), None),
        None,
        "/proc/stat would not say"
    );
    assert_eq!(
        window.see(Millis::secs(22), ticks(10, 10)),
        None,
        "counts went back"
    );
    // A clock that went back drops the counts after it.
    let mut window = CpuWindow::default();
    fed(&mut window, 10, 20, 40);
    assert_eq!(window.see(Millis::secs(5), ticks(5000, 5000)), None);
}
