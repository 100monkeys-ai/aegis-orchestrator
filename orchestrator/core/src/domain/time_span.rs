// Copyright (c) 2026 100monkeys.ai
// SPDX-License-Identifier: AGPL-3.0
//! Lengths of time that somebody else wrote: a manifest's author, or a server
//! that answers. Adding to a date, to a clock or to another length panics when
//! the sum is past what its type holds, so such a length is held to
//! [`LONGEST`] where it is read, or where it is first counted with.

use std::time::Duration;

/// The longest time that is counted with: 100 years of 365 days. Whoever asks
/// for more waits no differently.
pub const LONGEST: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// `time`, at most [`LONGEST`].
pub fn held(time: Duration) -> Duration {
    time.min(LONGEST)
}

/// The seconds of `count` units of `unit` seconds each, at most [`LONGEST`].
pub fn seconds_of(count: u64, unit: u64) -> u64 {
    count.saturating_mul(unit).min(LONGEST.as_secs())
}

/// `seconds`, at most [`LONGEST`], as a length that is added to a date.
pub fn delta(seconds: u64) -> chrono::Duration {
    chrono::Duration::seconds(seconds_of(seconds, 1) as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_up_to_the_longest_is_kept_as_it_is() {
        assert_eq!(held(Duration::from_millis(1500)).as_millis(), 1500);
        assert_eq!(held(LONGEST), LONGEST);
        assert_eq!(seconds_of(2, 3600), 7200);
        assert_eq!(delta(90), chrono::Duration::seconds(90));
    }

    #[test]
    fn the_longest_numbers_can_be_counted_with() {
        assert_eq!(held(Duration::MAX), LONGEST);
        assert_eq!(seconds_of(u64::MAX, 3600), LONGEST.as_secs());
        let now = chrono::Utc::now();
        assert!(now + delta(u64::MAX) > now);
        let clock = std::time::Instant::now();
        assert!(clock + held(Duration::MAX) > clock);
    }
}
