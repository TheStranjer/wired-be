//! How long a failing destination is left alone.
//!
//! The first failure leaves it alone for 10 minutes. While failures go on
//! the interval doubles, with jitter, up to 24 hours. Reference: Synapse
//! `synapse/util/retryutils.py`.
//!
//! Before a transaction's failure counts, it is tried again within the same
//! call after each of [`SEND_RETRY_DELAYS`], as Synapse's `long_retries` do.

use std::time::Duration;

use rand::{Rng as _, rngs::OsRng};

/// The pauses between the attempts of one transaction: 2, 4, 8, 16 and 32 seconds.
///
/// They add up to 62 seconds, so a destination that restarts is sent to again
/// as soon as it is back, and one that stays down is backed off after six
/// attempts. Each attempt may take up to the call's 60-second timeout, which
/// keeps the whole send inside the job worker's 8-minute limit.
pub const SEND_RETRY_DELAYS: [Duration; 5] = [
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
    Duration::from_secs(16),
    Duration::from_secs(32),
];

/// The interval after a destination's first failure: 10 minutes.
pub const MIN_INTERVAL_MS: i64 = 10 * 60 * 1000;
/// The longest a destination is left alone: 24 hours.
pub const MAX_INTERVAL_MS: i64 = 24 * 60 * 60 * 1000;
/// The lowest jitter factor, in thousandths.
pub const JITTER_MIN_PERMILLE: i64 = 800;
/// The jitter factor below which every draw falls, in thousandths.
pub const JITTER_MAX_PERMILLE: i64 = 1400;
/// How many thousandths make one.
const PERMILLE: i64 = 1000;

/// The interval that follows `previous_ms`, scaled by `jitter_permille`.
///
/// `previous_ms` is the interval of the failure before, `0` for a first
/// failure. The result doubles it, is multiplied by the jitter factor (1000
/// is exactly one) and stays within [`MIN_INTERVAL_MS`] and
/// [`MAX_INTERVAL_MS`].
#[must_use]
pub fn next_interval(previous_ms: i64, jitter_permille: i64) -> i64 {
    let doubled = if previous_ms <= 0 {
        MIN_INTERVAL_MS
    } else {
        previous_ms.saturating_mul(2)
    };
    doubled
        .saturating_mul(jitter_permille)
        .checked_div(PERMILLE)
        .unwrap_or(doubled)
        .clamp(MIN_INTERVAL_MS, MAX_INTERVAL_MS)
}

/// A jitter factor, in thousandths, drawn between
/// [`JITTER_MIN_PERMILLE`] and [`JITTER_MAX_PERMILLE`].
#[must_use]
pub fn random_jitter() -> i64 {
    OsRng.gen_range(JITTER_MIN_PERMILLE..JITTER_MAX_PERMILLE)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A first failure is left alone for the minimum, whatever the jitter.
    #[test]
    fn first_failure_waits_the_minimum() {
        assert_eq!(next_interval(0, PERMILLE), MIN_INTERVAL_MS, "no jitter");
        assert_eq!(
            next_interval(0, JITTER_MIN_PERMILLE),
            MIN_INTERVAL_MS,
            "low jitter never goes below the minimum"
        );
        assert_eq!(
            next_interval(0, 1200),
            720_000,
            "high jitter stretches ten minutes to twelve"
        );
    }

    /// Without jitter the interval doubles.
    #[test]
    fn the_interval_doubles() {
        let second = next_interval(MIN_INTERVAL_MS, PERMILLE);
        assert_eq!(second, 2 * MIN_INTERVAL_MS, "10 min then 20 min");
        assert_eq!(
            next_interval(second, PERMILLE),
            4 * MIN_INTERVAL_MS,
            "40 min"
        );
    }

    /// Every jitter draw still grows the interval, and the cap holds.
    #[test]
    fn jitter_keeps_growth_and_the_cap() {
        for jitter in [JITTER_MIN_PERMILLE, PERMILLE, JITTER_MAX_PERMILLE - 1] {
            let grown = next_interval(MIN_INTERVAL_MS, jitter);
            assert!(grown > MIN_INTERVAL_MS, "jitter {jitter} still grows");
            assert!(grown <= MAX_INTERVAL_MS, "jitter {jitter} stays capped");
        }
        assert_eq!(
            next_interval(MAX_INTERVAL_MS, JITTER_MAX_PERMILLE - 1),
            MAX_INTERVAL_MS,
            "24 hours is the ceiling"
        );
        assert_eq!(
            next_interval(i64::MAX, JITTER_MAX_PERMILLE - 1),
            MAX_INTERVAL_MS,
            "an absurd interval saturates"
        );
    }

    /// The retry pauses double, stay within a minute and add up to under two minutes.
    #[test]
    fn send_retry_delays_grow_and_stay_short() {
        let pairs = SEND_RETRY_DELAYS
            .iter()
            .zip(SEND_RETRY_DELAYS.iter().skip(1));
        for (earlier, later) in pairs {
            assert_eq!(*later, earlier.saturating_mul(2), "each pause doubles");
        }
        assert!(
            SEND_RETRY_DELAYS
                .iter()
                .all(|delay| *delay <= Duration::from_mins(1)),
            "no pause is over a minute"
        );
        assert_eq!(
            SEND_RETRY_DELAYS.first(),
            Some(&Duration::from_secs(2)),
            "the first pause is two seconds"
        );
        assert!(
            SEND_RETRY_DELAYS.iter().sum::<Duration>() < Duration::from_mins(2),
            "all the pauses are under two minutes"
        );
    }

    /// Drawn jitter stays in range.
    #[test]
    fn random_jitter_is_in_range() {
        for _ in 0..200 {
            let jitter = random_jitter();
            assert!(
                (JITTER_MIN_PERMILLE..JITTER_MAX_PERMILLE).contains(&jitter),
                "{jitter} is out of range"
            );
        }
    }
}
