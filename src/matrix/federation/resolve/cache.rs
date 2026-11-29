//! The in-memory cache of `/.well-known/matrix/server` outcomes.
//!
//! Entries expire against an injected [`Clock`], so tests move time by hand.
//! The cache holds at most `capacity` entries: a full cache first drops the
//! entries already expired, then the one closest to expiring.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use super::name::ServerName;
use crate::rate_limit::Clock;

/// What a well-known lookup came to.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WellKnownEntry {
    /// A valid response delegating to this server name.
    Delegated(ServerName),
    /// An error or invalid response: discovery moves on to SRV records.
    Absent,
}

/// One cached outcome and the instant it stops being fresh.
#[derive(Debug)]
struct Slot {
    /// The outcome.
    entry: WellKnownEntry,
    /// Stale from this instant on.
    expires_at: Instant,
}

/// The well-known cache: server name to outcome, bounded in size.
#[derive(Debug)]
pub struct WellKnownCache {
    /// Where "now" comes from.
    clock: Arc<dyn Clock>,
    /// Most entries held at once.
    capacity: usize,
    /// The entries.
    slots: Mutex<HashMap<String, Slot>>,
}

impl WellKnownCache {
    /// An empty cache holding at most `capacity` entries.
    #[must_use]
    pub fn new(clock: Arc<dyn Clock>, capacity: usize) -> Self {
        Self {
            clock,
            capacity,
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// The slots, recovering them if a panic poisoned the lock: a slot is
    /// plain data no writer leaves half-updated.
    fn slots(&self) -> MutexGuard<'_, HashMap<String, Slot>> {
        self.slots.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The fresh outcome for `host`, if one is cached.
    #[must_use]
    pub fn get(&self, host: &str) -> Option<WellKnownEntry> {
        let now = self.clock.now();
        self.slots()
            .get(host)
            .filter(|slot| slot.expires_at > now)
            .map(|slot| slot.entry.clone())
    }

    /// Caches `entry` for `host` for `ttl`. A zero `ttl` caches nothing.
    pub fn insert(&self, host: &str, entry: WellKnownEntry, ttl: Duration) {
        let now = self.clock.now();
        let Some(expires_at) = now.checked_add(ttl).filter(|_| !ttl.is_zero()) else {
            return;
        };
        let mut slots = self.slots();
        if slots.len() >= self.capacity && !slots.contains_key(host) {
            slots.retain(|_, slot| slot.expires_at > now);
        }
        if slots.len() >= self.capacity && !slots.contains_key(host) {
            let soonest = slots
                .iter()
                .min_by_key(|(_, slot)| slot.expires_at)
                .map(|(key, _)| key.clone());
            if let Some(key) = soonest {
                drop(slots.remove(&key));
            }
        }
        drop(slots.insert(host.to_owned(), Slot { entry, expires_at }));
    }

    /// How many entries are held, stale ones included.
    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.slots().len()
    }

    /// Whether no entry is held.
    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.slots().is_empty()
    }
}

#[cfg(test)]
mod tests {
    use crate::rate_limit::ManualClock;

    use super::*;

    /// A cache of `capacity` entries on a manual clock.
    fn cache(capacity: usize) -> (Arc<ManualClock>, WellKnownCache) {
        let clock = Arc::new(ManualClock::new());
        let cache = WellKnownCache::new(Arc::<ManualClock>::clone(&clock), capacity);
        (clock, cache)
    }

    #[test]
    fn an_entry_is_fresh_until_its_ttl_elapses() {
        let (clock, cache) = cache(8);
        cache.insert("a.example", WellKnownEntry::Absent, Duration::from_mins(1));
        assert_eq!(
            cache.get("a.example"),
            Some(WellKnownEntry::Absent),
            "fresh at insert"
        );
        clock.advance(Duration::from_secs(59));
        assert!(cache.get("a.example").is_some(), "fresh a second early");
        clock.advance(Duration::from_secs(1));
        assert_eq!(cache.get("a.example"), None, "stale at the deadline");
    }

    #[test]
    fn a_zero_ttl_caches_nothing() {
        let (_clock, cache) = cache(8);
        cache.insert("a.example", WellKnownEntry::Absent, Duration::ZERO);
        assert!(cache.is_empty(), "nothing stored");
    }

    #[test]
    fn a_full_cache_drops_stale_entries_before_fresh_ones() {
        let (clock, cache) = cache(2);
        cache.insert(
            "old.example",
            WellKnownEntry::Absent,
            Duration::from_secs(10),
        );
        cache.insert(
            "kept.example",
            WellKnownEntry::Absent,
            Duration::from_secs(1000),
        );
        clock.advance(Duration::from_secs(10));
        cache.insert(
            "new.example",
            WellKnownEntry::Absent,
            Duration::from_secs(1000),
        );
        assert_eq!(cache.len(), 2, "still within capacity");
        assert!(cache.get("kept.example").is_some(), "fresh entry kept");
        assert!(cache.get("new.example").is_some(), "new entry stored");
    }

    #[test]
    fn a_full_cache_of_fresh_entries_evicts_the_soonest_to_expire() {
        let (_clock, cache) = cache(2);
        cache.insert(
            "short.example",
            WellKnownEntry::Absent,
            Duration::from_secs(10),
        );
        cache.insert(
            "long.example",
            WellKnownEntry::Absent,
            Duration::from_secs(1000),
        );
        cache.insert(
            "new.example",
            WellKnownEntry::Absent,
            Duration::from_secs(500),
        );
        assert_eq!(cache.len(), 2, "capacity is a hard cap");
        assert_eq!(cache.get("short.example"), None, "soonest evicted");
        assert!(cache.get("long.example").is_some(), "long kept");
        assert!(cache.get("new.example").is_some(), "new stored");
    }

    #[test]
    fn replacing_an_entry_in_a_full_cache_evicts_nothing() {
        let (_clock, cache) = cache(2);
        cache.insert("a.example", WellKnownEntry::Absent, Duration::from_secs(10));
        cache.insert("b.example", WellKnownEntry::Absent, Duration::from_secs(20));
        cache.insert("a.example", WellKnownEntry::Absent, Duration::from_secs(30));
        assert!(cache.get("a.example").is_some(), "a refreshed");
        assert!(cache.get("b.example").is_some(), "b untouched");
    }
}
