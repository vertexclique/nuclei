//! The origin's reading of the monotonic clock: known where std's instants are that clock's
//! readings, and the same as what std's own arithmetic gives.

#[cfg(any(target_os = "linux", target_os = "android"))]
use std::time::Duration;
use std::time::Instant;

#[cfg(any(target_os = "linux", target_os = "android"))]
use super::{monotonic, reading_of};
use super::{nanos, shown_reading, system_nanos};

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn an_instant_reads_as_the_monotonic_clock_between_two_readings() {
    let before = monotonic().unwrap();
    let at = Instant::now();
    let after = monotonic().unwrap();
    let reading = reading_of(at).expect("std's instants are the monotonic clock's readings here");
    assert!(
        before <= reading && reading <= after,
        "{before} <= {reading} <= {after}"
    );
    let earlier = at.checked_sub(Duration::from_millis(3)).unwrap();
    assert_eq!(
        reading_of(earlier),
        Some(reading - 3_000_000),
        "an earlier instant reads as the later one's reading less their difference"
    );
}

#[test]
fn the_clock_read_directly_agrees_with_std() {
    let low = nanos(Instant::now());
    let direct = system_nanos();
    let high = nanos(Instant::now());
    assert!(
        low <= direct && direct <= high,
        "{low} <= {direct} <= {high}"
    );
}

#[test]
fn an_instant_is_read_from_either_debug_form() {
    assert_eq!(
        shown_reading("Instant { tv_sec: 258496, tv_nsec: 881849390 }"),
        Some(258_496_881_849_390)
    );
    assert_eq!(
        shown_reading("Instant { secs: 258523, nanos: 622851887 }"),
        Some(258_523_622_851_887)
    );
    assert_eq!(
        shown_reading("Instant(Timespec { tv_sec: 7, tv_nsec: 5 })"),
        Some(7_000_000_005)
    );
    assert_eq!(shown_reading("Instant { t: 12 }"), None);
    assert_eq!(shown_reading("Instant { nanos: 1 }"), None);
    assert_eq!(shown_reading("Instant { secs: 1 }"), None);
}
