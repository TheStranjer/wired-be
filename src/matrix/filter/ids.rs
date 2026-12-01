//! The ID checks of an uploaded filter: its room and sender lists must hold real IDs.
//!
//! Synapse validates `rooms`, `not_rooms`, `senders` and `not_senders` against
//! the `matrix_room_id` and `matrix_user_id` formats when a filter is
//! uploaded; [`validate`] does the same on the raw JSON.

use serde_json::Value;

use crate::matrix::error::MatrixError;

/// The keys of a filter that hold a list of room IDs.
const ROOM_LISTS: [&str; 2] = ["rooms", "not_rooms"];

/// The keys of a filter that hold a list of user IDs.
const SENDER_LISTS: [&str; 2] = ["senders", "not_senders"];

/// The event lists of a room filter, each an event filter of its own.
const ROOM_EVENT_FILTERS: [&str; 4] = ["ephemeral", "state", "timeline", "account_data"];

/// Refuses a filter whose room or sender lists hold a value that is not an ID.
///
/// Lists of the wrong shape are not this function's concern: they are refused
/// when the filter is read.
///
/// # Errors
///
/// `M_INVALID_PARAM` naming the offending entry.
pub fn validate(filter: &Value) -> Result<(), MatrixError> {
    for key in ["presence", "account_data"] {
        if let Some(list) = filter.get(key) {
            check_event_filter(list, false)?;
        }
    }
    if let Some(room) = filter.get("room") {
        check_lists(room, &ROOM_LISTS, is_room_id, "room ID")?;
        for key in ROOM_EVENT_FILTERS {
            if let Some(list) = room.get(key) {
                check_event_filter(list, true)?;
            }
        }
    }
    Ok(())
}

/// Checks the sender lists of an event filter, and its room lists if `with_rooms`.
fn check_event_filter(filter: &Value, with_rooms: bool) -> Result<(), MatrixError> {
    check_lists(filter, &SENDER_LISTS, is_user_id, "user ID")?;
    if with_rooms {
        check_lists(filter, &ROOM_LISTS, is_room_id, "room ID")?;
    }
    Ok(())
}

/// Checks that every string in the lists at `keys` of `object` passes `valid`.
fn check_lists(
    object: &Value,
    keys: &[&str],
    valid: fn(&str) -> bool,
    what: &str,
) -> Result<(), MatrixError> {
    for key in keys {
        let entries = object.get(key).and_then(Value::as_array);
        for entry in entries.into_iter().flatten().filter_map(Value::as_str) {
            if !valid(entry) {
                return Err(MatrixError::invalid_param(&format!(
                    "`{key}` entry `{entry}` is not a valid {what}"
                )));
            }
        }
    }
    Ok(())
}

/// Whether `id` is `!localpart:domain` or a domainless `!opaque` room ID.
fn is_room_id(id: &str) -> bool {
    id.strip_prefix('!')
        .is_some_and(|rest| match rest.split_once(':') {
            Some((local, domain)) => !local.is_empty() && !domain.is_empty(),
            None => !rest.is_empty(),
        })
}

/// Whether `id` is `@localpart:domain`.
fn is_user_id(id: &str) -> bool {
    id.strip_prefix('@')
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(local, domain)| !local.is_empty() && !domain.is_empty())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Room and user IDs of the right shape pass; others do not.
    #[test]
    fn ids_are_checked_by_shape() {
        assert!(is_room_id("!a:x"), "room with domain");
        assert!(is_room_id("!opaque"), "domainless room");
        assert!(!is_room_id("not_a_room_id"), "no sigil");
        assert!(!is_room_id("!:x"), "empty localpart");
        assert!(!is_room_id("!"), "empty");
        assert!(is_user_id("@a:x"), "user");
        assert!(!is_user_id("not_a_sender_id"), "no sigil");
        assert!(!is_user_id("@a"), "no domain");
        assert!(!is_user_id("@:x"), "empty localpart");
    }

    /// A bad entry in any room or sender list, at any level, is refused.
    #[test]
    fn a_bad_entry_at_any_level_is_refused() {
        for bad in [
            json!({"room": {"rooms": ["nope"]}}),
            json!({"room": {"not_rooms": ["nope"]}}),
            json!({"room": {"timeline": {"rooms": ["not_a_room_id"]}}}),
            json!({"room": {"state": {"not_rooms": ["nope"]}}}),
            json!({"room": {"ephemeral": {"rooms": ["nope"]}}}),
            json!({"room": {"account_data": {"not_rooms": ["nope"]}}}),
            json!({"room": {"timeline": {"senders": ["not_a_sender_id"]}}}),
            json!({"room": {"timeline": {"not_senders": ["nope"]}}}),
            json!({"presence": {"senders": ["nope"]}}),
            json!({"account_data": {"not_senders": ["nope"]}}),
        ] {
            let err = validate(&bad).expect_err("refused");
            assert_eq!(err.errcode(), "M_INVALID_PARAM", "{bad}");
        }
    }

    /// Valid IDs, empty lists and absent lists pass.
    #[test]
    fn valid_filters_pass() {
        let good = json!({
            "presence": {"senders": ["@a:x"]},
            "room": {
                "rooms": ["!a:x"],
                "not_rooms": [],
                "timeline": {"rooms": ["!a:x"], "not_senders": ["@b:x"]},
                "state": {},
            },
        });
        assert!(validate(&good).is_ok(), "valid IDs");
        assert!(validate(&json!({})).is_ok(), "empty filter");
    }
}
