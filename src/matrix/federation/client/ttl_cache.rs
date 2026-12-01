//! A small map whose entries stop being served after a lifetime.
//!
//! Remote public room directories are kept in one for a minute, so a client
//! paging through or refreshing a directory does not cost a federation request
//! each time. Time is passed in, never read, so tests move it by hand.

use std::{
    collections::HashMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// The most entries held; the cache is thinned when it fills.
const MAX_ENTRIES: usize = 512;

/// The entries by key: when each stops being served, and its value.
type Entries<T> = HashMap<String, (Instant, T)>;

/// Values by key, each served until its lifetime ends.
#[derive(Debug)]
pub struct TtlCache<T> {
    /// What is held.
    entries: Mutex<Entries<T>>,
}

impl<T> Default for TtlCache<T> {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
        }
    }
}

impl<T: Clone> TtlCache<T> {
    /// The entries, locked.
    fn lock(&self) -> MutexGuard<'_, Entries<T>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The value held under `key` that is still good at `now`.
    pub fn get(&self, key: &str, now: Instant) -> Option<T> {
        self.lock()
            .get(key)
            .filter(|(expires, _value)| *expires > now)
            .map(|(_expires, value)| value.clone())
    }

    /// Holds `value` under `key` for `ttl` from `now`, replacing what was there.
    ///
    /// When the cache is full the entries that ran out are dropped first, and
    /// all of them if that is not enough.
    pub fn insert(&self, key: String, value: T, now: Instant, ttl: Duration) {
        let mut entries = self.lock();
        if entries.len() >= MAX_ENTRIES {
            entries.retain(|_key, (expires, _value)| *expires > now);
        }
        if entries.len() >= MAX_ENTRIES {
            entries.clear();
        }
        let _replaced = entries.insert(key, (now + ttl, value));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A value is served until its lifetime ends, and not after.
    #[test]
    fn an_entry_is_served_until_it_expires() {
        let cache = TtlCache::default();
        let start = Instant::now();
        cache.insert("a".to_owned(), 1, start, Duration::from_secs(60));

        assert_eq!(cache.get("a", start), Some(1), "fresh");
        assert_eq!(
            cache.get("a", start + Duration::from_secs(59)),
            Some(1),
            "just before the end"
        );
        assert_eq!(
            cache.get("a", start + Duration::from_secs(60)),
            None,
            "at the end"
        );
        assert_eq!(cache.get("b", start), None, "another key");
    }

    /// Inserting again replaces the value and restarts the lifetime.
    #[test]
    fn inserting_again_replaces_the_entry() {
        let cache = TtlCache::default();
        let start = Instant::now();
        let later = start + Duration::from_secs(50);
        cache.insert("a".to_owned(), 1, start, Duration::from_secs(60));
        cache.insert("a".to_owned(), 2, later, Duration::from_secs(60));

        assert_eq!(
            cache.get("a", start + Duration::from_secs(70)),
            Some(2),
            "the new value, with a new lifetime"
        );
    }

    /// A full cache drops what ran out, and keeps what is still good.
    #[test]
    fn a_full_cache_drops_the_expired_first() {
        let cache = TtlCache::default();
        let start = Instant::now();
        for number in 0..MAX_ENTRIES {
            cache.insert(
                format!("old{number}"),
                number,
                start,
                Duration::from_secs(1),
            );
        }
        let later = start + Duration::from_secs(10);
        cache.insert("new".to_owned(), 0, later, Duration::from_secs(60));

        assert_eq!(cache.get("new", later), Some(0), "the new entry is held");
        assert_eq!(cache.get("old1", start), None, "the expired are gone");
        assert!(cache.lock().len() < MAX_ENTRIES, "room was made");
    }

    /// A cache full of good entries is emptied rather than grown without bound.
    #[test]
    fn a_full_cache_of_good_entries_is_cleared() {
        let cache = TtlCache::default();
        let start = Instant::now();
        for number in 0..MAX_ENTRIES {
            cache.insert(
                format!("key{number}"),
                number,
                start,
                Duration::from_secs(60),
            );
        }
        cache.insert("extra".to_owned(), 0, start, Duration::from_secs(60));

        assert_eq!(cache.get("extra", start), Some(0), "the new entry is held");
        assert_eq!(cache.get("key1", start), None, "the old ones were cleared");
        assert!(cache.lock().len() <= MAX_ENTRIES, "bounded");
    }
}
