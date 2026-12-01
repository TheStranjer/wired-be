//! A small in-memory cache whose entries expire after a fixed time.
//!
//! The time is passed in by the caller, read from the client's [`Clock`](crate::rate_limit::Clock),
//! so tests move it by hand instead of waiting.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

/// One cached value and when it stops being served.
#[derive(Debug)]
struct Entry<V> {
    /// The value.
    value: V,
    /// The instant from which the value is stale.
    expires: Instant,
}

/// Values by key, each served for `ttl` after it was stored, at most `max` of them.
#[derive(Debug)]
pub struct TtlCache<V> {
    /// How long a value is served.
    ttl: Duration,
    /// The most entries kept.
    max: usize,
    /// The entries.
    entries: Mutex<HashMap<String, Entry<V>>>,
}

impl<V: Clone> TtlCache<V> {
    /// An empty cache serving values for `ttl`, keeping at most `max` of them.
    #[must_use]
    pub fn new(ttl: Duration, max: usize) -> Self {
        Self {
            ttl,
            max,
            entries: Mutex::default(),
        }
    }

    /// The value stored under `key` that is still fresh at `now`.
    #[must_use]
    pub fn get(&self, key: &str, now: Instant) -> Option<V> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries
            .get(key)
            .filter(|entry| entry.expires > now)
            .map(|entry| entry.value.clone())
    }

    /// Stores `value` under `key` from `now`, dropping stale entries first.
    ///
    /// When the cache is still full, the entry closest to expiry makes room.
    pub fn insert(&self, key: &str, value: V, now: Instant) {
        let expires = now.checked_add(self.ttl).unwrap_or(now);
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries.retain(|_key, entry| entry.expires > now);
        if entries.len() >= self.max && !entries.contains_key(key) {
            let oldest = entries
                .iter()
                .min_by_key(|(_key, entry)| entry.expires)
                .map(|(name, _entry)| name.clone());
            if let Some(name) = oldest {
                let evicted = entries.remove(&name);
                drop(evicted);
            }
        }
        let _previous = entries.insert(key.to_owned(), Entry { value, expires });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The cache under test: served for a minute, at most two entries.
    fn cache() -> TtlCache<u32> {
        TtlCache::new(Duration::from_mins(1), 2)
    }

    /// A value is served until its time is up, and not after.
    #[test]
    fn a_value_is_served_until_it_expires() {
        let cache = cache();
        let start = Instant::now();
        cache.insert("a", 1, start);

        assert_eq!(cache.get("a", start), Some(1), "fresh");
        assert_eq!(
            cache.get("a", start + Duration::from_secs(59)),
            Some(1),
            "still fresh"
        );
        assert_eq!(
            cache.get("a", start + Duration::from_mins(1)),
            None,
            "expired"
        );
        assert_eq!(cache.get("b", start), None, "never stored");
    }

    /// Storing again replaces the value and restarts its time.
    #[test]
    fn storing_again_replaces_the_value_and_restarts_the_time() {
        let cache = cache();
        let start = Instant::now();
        cache.insert("a", 1, start);
        let later = start + Duration::from_secs(50);
        cache.insert("a", 2, later);

        assert_eq!(
            cache.get("a", later + Duration::from_secs(30)),
            Some(2),
            "the new value, with the new time"
        );
    }

    /// A full cache drops stale entries, then the one closest to expiry.
    #[test]
    fn a_full_cache_makes_room() {
        let cache = cache();
        let start = Instant::now();
        cache.insert("a", 1, start);
        cache.insert("b", 2, start + Duration::from_secs(10));
        cache.insert("c", 3, start + Duration::from_secs(20));

        assert_eq!(
            cache.get("a", start + Duration::from_secs(20)),
            None,
            "the oldest made room"
        );
        assert_eq!(
            cache.get("b", start + Duration::from_secs(20)),
            Some(2),
            "b"
        );
        assert_eq!(
            cache.get("c", start + Duration::from_secs(20)),
            Some(3),
            "c"
        );

        cache.insert("d", 4, start + Duration::from_secs(75));
        assert_eq!(
            cache.get("b", start + Duration::from_secs(75)),
            None,
            "stale entries went first"
        );
        assert_eq!(
            cache.get("c", start + Duration::from_secs(75)),
            Some(3),
            "a fresh entry stayed"
        );
    }
}
