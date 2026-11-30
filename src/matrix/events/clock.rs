//! The wall clock that stamps `origin_server_ts` on events this server builds.
//!
//! The builder takes the clock as an argument, so a test fixes the time
//! instead of reading it.

use std::fmt;

/// Where the event builder reads the time, in milliseconds since the epoch.
pub trait EventClock: fmt::Debug + Send + Sync {
    /// The current time, in milliseconds since the Unix epoch.
    fn now_ms(&self) -> i64;
}

/// The production [`EventClock`]: the system's wall clock.
#[derive(Clone, Copy, Debug)]
pub struct SystemEventClock;

impl EventClock for SystemEventClock {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// An [`EventClock`] that always reads the same instant.
#[derive(Clone, Copy, Debug)]
pub struct FixedEventClock(pub i64);

impl EventClock for FixedEventClock {
    fn now_ms(&self) -> i64 {
        self.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fixed_clock_reads_its_instant() {
        assert_eq!(
            FixedEventClock(1_700_000_000_000).now_ms(),
            1_700_000_000_000,
            "the fixed clock does not move"
        );
    }

    #[test]
    fn system_clock_is_after_2023() {
        assert!(
            SystemEventClock.now_ms() > 1_700_000_000_000,
            "the system clock reads a current time"
        );
    }
}
