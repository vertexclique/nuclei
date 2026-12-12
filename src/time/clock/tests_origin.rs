//! The origin's reading of the monotonic clock: known where std's instants are that clock's
//! readings, and the same as what std's own arithmetic gives.

#[cfg(any(target_os = "linux", target_os = "android"))]
use std::time::Duration;
use std::time::Instant;

use super::{field_of, nanos, shown_parts, system_nanos};
#[cfg(any(target_os = "linux", target_os = "android"))]
use super::{monotonic, reading_of};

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
fn the_old_naming_reads_its_seconds_and_nanoseconds() {
    let shown = "Instant { tv_sec: 12, tv_nsec: 345 }";
    assert_eq!(shown_parts(shown), Some((12, 345)));
}

#[test]
fn the_new_naming_reads_the_same() {
    assert_eq!(
        shown_parts("Instant { secs: 12, nanos: 345 }"),
        Some((12, 345))
    );
}

#[test]
fn a_wrapped_nanoseconds_value_reads_its_number() {
    assert_eq!(
        shown_parts("Instant { secs: 12, nanos: Nanoseconds(345) }"),
        Some((12, 345))
    );
}

#[test]
fn the_pretty_form_over_several_lines_reads_the_same() {
    let shown = "Instant {\n    secs: 12,\n    nanos: Nanoseconds(\n        345,\n    ),\n}";
    assert_eq!(shown_parts(shown), Some((12, 345)));
    let shown = "Instant {\n    tv_sec: 12,\n    tv_nsec: 345,\n}";
    assert_eq!(shown_parts(shown), Some((12, 345)));
}

#[test]
fn a_name_is_matched_as_a_whole_field_name() {
    assert_eq!(field_of("Instant { tv_secs: 12 }", "secs:"), None);
    assert_eq!(field_of("Instant { xsecs: 12 }", "secs:"), None);
    assert_eq!(field_of("Instant { xnanos: 5 }", "nanos:"), None);
    assert_eq!(shown_parts("Instant { tv_secs: 12, nanos: 5 }"), None);
    assert_eq!(
        field_of("Instant { xsecs: 1, secs: 12 }", "secs:"),
        Some(12)
    );
}

#[test]
fn a_negative_value_is_not_read() {
    assert_eq!(shown_parts("Instant { secs: -12, nanos: 345 }"), None);
    assert_eq!(shown_parts("Instant { secs: 12, nanos: -345 }"), None);
    assert_eq!(shown_parts("Instant { tv_sec: -1, tv_nsec: 5 }"), None);
}

#[test]
fn a_field_with_no_digit_does_not_take_the_next_fields_digits() {
    assert_eq!(shown_parts("Instant { secs: x, nanos: 345 }"), None);
    assert_eq!(
        shown_parts("Instant { secs: 12, nanos: Nanoseconds() }"),
        None
    );
    assert_eq!(field_of("Instant { secs: , nanos: 345 }", "secs:"), None);
}

#[test]
fn nanoseconds_of_a_whole_second_or_more_are_not_read() {
    assert_eq!(
        shown_parts("Instant { secs: 12, nanos: 999999999 }"),
        Some((12, 999_999_999))
    );
    assert_eq!(shown_parts("Instant { secs: 12, nanos: 1000000000 }"), None);
}

#[test]
fn a_value_past_sixty_four_bits_is_not_read() {
    let shown = "Instant { secs: 18446744073709551616, nanos: 5 }";
    assert_eq!(shown_parts(shown), None);
}

#[test]
fn an_unknown_form_is_not_read() {
    assert_eq!(shown_parts("Instant(12345)"), None);
    assert_eq!(shown_parts(""), None);
    assert_eq!(shown_parts("Instant { secs: 12 }"), None);
}
