//! The once-per-window throttle on unknown-mention fetches.
//!
//! A dead or unreachable actor mentioned by a busy thread would otherwise be
//! refetched once per inbound note, each wait holding a job worker. The
//! throttle stamps an href when its lookup starts and refuses another lookup
//! of it until [`MENTION_LOOKUP_WINDOW`] has passed, the way the signature-key
//! refetch is limited per actor.

use std::{
    collections::BTreeMap,
    sync::{Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

/// How long an href that was looked up is not looked up again: five minutes.
///
/// Longer than [`crate::util::budget::DETACHED_LOOKUP_CAP`], so a fetch still
/// running in the background is never duplicated, and short enough that a
/// peer that comes back is retried soon.
const MENTION_LOOKUP_WINDOW: Duration = Duration::from_secs(300);

/// Mention hrefs whose lookup started within [`MENTION_LOOKUP_WINDOW`].
///
/// Process-wide by nature: the throttle protects the remote actor from every
/// worker's notes, not one job's state. A lost map after a restart costs one
/// more lookup. A poisoned lock keeps its map (entries are plain data), the
/// same recovery as the key-refetch throttle.
static MENTION_LOOKUP_STAMPS: Mutex<BTreeMap<String, Instant>> = Mutex::new(BTreeMap::new());

/// Whether `href` may be looked up now: records the lookup and answers
/// `false` while an earlier one is inside the window.
pub(super) fn mention_lookup_allowed(href: &str) -> bool {
    mention_lookup_allowed_at(href, Instant::now())
}

/// [`mention_lookup_allowed`] with the clock given as `now`.
///
/// Stale stamps are pruned on every call, which bounds the map to the hrefs
/// looked up in the last [`MENTION_LOOKUP_WINDOW`].
fn mention_lookup_allowed_at(href: &str, now: Instant) -> bool {
    let mut stamps = lookup_stamps();
    stamps.retain(|_href, then| now.saturating_duration_since(*then) < MENTION_LOOKUP_WINDOW);
    if stamps.contains_key(href) {
        return false;
    }
    let _previous: Option<Instant> = stamps.insert(href.to_owned(), now);
    true
}

/// The shared stamp map; a poisoned lock keeps its intact entries.
fn lookup_stamps() -> MutexGuard<'static, BTreeMap<String, Instant>> {
    MENTION_LOOKUP_STAMPS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    /// A href no other test shares, so the global map never collides.
    fn fresh_href() -> String {
        format!("https://throttle.test/users/{}", Uuid::new_v4())
    }

    /// `base` moved `by` later.
    fn later(base: Instant, by: Duration) -> Instant {
        base.checked_add(by).expect("the instant fits")
    }

    #[test]
    fn the_first_lookup_is_allowed() {
        assert!(mention_lookup_allowed_at(&fresh_href(), Instant::now()));
    }

    #[test]
    fn a_repeat_inside_the_window_is_refused() {
        let href = fresh_href();
        let now = Instant::now();
        assert!(mention_lookup_allowed_at(&href, now));
        assert!(
            !mention_lookup_allowed_at(&href, later(now, Duration::from_secs(1))),
            "a second lookup a second later is throttled"
        );
    }

    #[test]
    fn the_window_boundary_allows_the_href_again() {
        let href = fresh_href();
        let now = Instant::now();
        assert!(mention_lookup_allowed_at(&href, now));
        assert!(
            mention_lookup_allowed_at(&href, later(now, MENTION_LOOKUP_WINDOW)),
            "exactly one window later the href is looked up again"
        );
    }

    #[test]
    fn another_href_is_not_throttled() {
        let now = Instant::now();
        assert!(mention_lookup_allowed_at(&fresh_href(), now));
        assert!(mention_lookup_allowed_at(&fresh_href(), now));
    }

    #[test]
    fn the_untimed_form_throttles_a_repeat() {
        let href = fresh_href();
        assert!(mention_lookup_allowed(&href));
        assert!(!mention_lookup_allowed(&href));
    }
}
