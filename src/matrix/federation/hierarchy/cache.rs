//! What other servers told us of rooms in a space tree, kept for five minutes.
//!
//! A client walking a space asks for the same remote rooms page after page,
//! and many clients walk the same spaces. The answers (and the fact that a
//! room could not be had, see `outbound`) are kept by room ID until [`TTL_MS`]
//! has passed.

use std::{
    collections::HashMap,
    sync::{Mutex, PoisonError},
};

use serde_json::Value;

/// How long an answer is kept: five minutes, in milliseconds.
pub const TTL_MS: i64 = 5 * 60 * 1000;
/// The most rooms the cache holds; past it, the stale ones go and then the oldest.
const MAX_ENTRIES: usize = 4096;

/// What the cache knows of one room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Known {
    /// A server gave this summary of the room, with its `children_state`.
    Room(Value),
    /// No server gave the room, or it was said to be inaccessible.
    Nothing,
}

/// One kept answer and when it was stored.
#[derive(Debug)]
struct Entry {
    /// The client's clock, in Unix milliseconds, when the answer was stored.
    stored_ms: i64,
    /// The answer.
    known: Known,
}

/// The answers kept, by room ID.
#[derive(Debug, Default)]
pub struct HierarchyCache {
    /// The entries, stale ones included until the next store drops them.
    entries: Mutex<HashMap<String, Entry>>,
}

impl HierarchyCache {
    /// What is known of `room_id` at `now_ms`, or `None` when nothing fresh is kept.
    #[must_use]
    pub fn get(&self, room_id: &str, now_ms: i64) -> Option<Known> {
        let entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        entries
            .get(room_id)
            .filter(|entry| now_ms.saturating_sub(entry.stored_ms) < TTL_MS)
            .map(|entry| entry.known.clone())
    }

    /// Keeps `known` for `room_id` from `now_ms`, replacing what was there.
    pub fn put(&self, room_id: &str, now_ms: i64, known: Known) {
        let mut entries = self.entries.lock().unwrap_or_else(PoisonError::into_inner);
        if entries.len() >= MAX_ENTRIES {
            entries.retain(|_, entry| now_ms.saturating_sub(entry.stored_ms) < TTL_MS);
        }
        if entries.len() >= MAX_ENTRIES {
            entries.clear();
        }
        let _previous: Option<Entry> = entries.insert(
            room_id.to_owned(),
            Entry {
                stored_ms: now_ms,
                known,
            },
        );
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_answer_is_kept_for_five_minutes() {
        let cache = HierarchyCache::default();
        let known = Known::Room(json!({"room_id": "!a:x.test"}));
        cache.put("!a:x.test", 1_000, known.clone());

        assert_eq!(
            cache.get("!a:x.test", 1_000),
            Some(known.clone()),
            "at once"
        );
        assert_eq!(
            cache.get("!a:x.test", 1_000 + TTL_MS - 1),
            Some(known),
            "just before it goes stale"
        );
        assert_eq!(cache.get("!a:x.test", 1_000 + TTL_MS), None, "stale");
        assert_eq!(cache.get("!other:x.test", 1_000), None, "another room");
    }

    #[test]
    fn storing_again_replaces_the_answer_and_restarts_the_clock() {
        let cache = HierarchyCache::default();
        cache.put("!a:x.test", 0, Known::Nothing);
        cache.put("!a:x.test", TTL_MS, Known::Room(json!({})));

        assert_eq!(
            cache.get("!a:x.test", TTL_MS + 1),
            Some(Known::Room(json!({}))),
            "the newer answer"
        );
    }

    #[test]
    fn a_full_cache_drops_stale_entries_then_everything() {
        let cache = HierarchyCache::default();
        for index in 0..MAX_ENTRIES {
            cache.put(&format!("!r{index}:x.test"), 0, Known::Nothing);
        }
        cache.put("!fresh:x.test", TTL_MS, Known::Nothing);
        assert_eq!(cache.get("!r0:x.test", TTL_MS), None, "stale ones went");
        assert_eq!(
            cache.get("!fresh:x.test", TTL_MS),
            Some(Known::Nothing),
            "the new one stays"
        );

        for index in 0..MAX_ENTRIES {
            cache.put(&format!("!f{index}:x.test"), TTL_MS, Known::Nothing);
        }
        assert_eq!(
            cache.get(&format!("!f{}:x.test", MAX_ENTRIES - 1), TTL_MS),
            Some(Known::Nothing),
            "the latest is kept after the clear"
        );
        let held = cache
            .entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len();
        assert!(held <= MAX_ENTRIES, "never past the cap: {held}");
    }
}
