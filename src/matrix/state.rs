//! Matrix room state.
//!
//! Holds the [`StateMap`] type that state groups store and resolve to, the
//! auth chain computation, the event authorisation rules and state resolution
//! (all through `ruma::state_res`).

pub mod auth_chain;
pub mod authorize;
pub mod resolve;

use std::collections::BTreeMap;

use ruma::{OwnedEventId, events::StateEventType};

/// A room's state: `(event type, state key) -> event id`.
pub type StateMap = BTreeMap<(StateEventType, String), OwnedEventId>;

/// The entries of `to` that are missing from `from` or name another event.
///
/// This is what changes going from `from` to `to`. Matrix state never loses a
/// key, so keys only in `from` are not reported.
#[must_use]
pub fn diff_maps(from: &StateMap, to: &StateMap) -> StateMap {
    to.iter()
        .filter(|(key, event_id)| from.get(*key) != Some(*event_id))
        .map(|(key, event_id)| (key.clone(), event_id.clone()))
        .collect()
}

#[cfg(test)]
mod tests {
    use ruma::EventId;

    use super::*;

    /// An event ID from a number.
    fn event(n: u32) -> OwnedEventId {
        EventId::parse(format!("$event{n}:example.test")).expect("a valid event id")
    }

    /// A state map from `(type, state key, event number)` triples.
    fn map(entries: &[(&str, &str, u32)]) -> StateMap {
        entries
            .iter()
            .map(|(kind, key, n)| ((StateEventType::from(*kind), (*key).to_owned()), event(*n)))
            .collect()
    }

    #[test]
    fn diff_reports_added_and_changed_keys() {
        let from = map(&[("m.room.create", "", 1), ("m.room.name", "", 2)]);
        let to = map(&[
            ("m.room.create", "", 1),
            ("m.room.name", "", 3),
            ("m.room.topic", "", 4),
        ]);
        assert_eq!(
            diff_maps(&from, &to),
            map(&[("m.room.name", "", 3), ("m.room.topic", "", 4)]),
            "the changed and the added key"
        );
    }

    #[test]
    fn diff_ignores_removed_keys_and_equal_maps() {
        let from = map(&[("m.room.create", "", 1), ("m.room.name", "", 2)]);
        let to = map(&[("m.room.create", "", 1)]);
        assert!(
            diff_maps(&from, &to).is_empty(),
            "a dropped key is not a change"
        );
        assert!(
            diff_maps(&from, &from).is_empty(),
            "equal maps differ in nothing"
        );
        assert_eq!(
            diff_maps(&StateMap::new(), &to),
            to,
            "everything is added to an empty map"
        );
    }
}
