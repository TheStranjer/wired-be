//! The format of a received PDU, checked before its signatures are.
//!
//! The room version decides which keys an event needs: all of them but
//! `room_id` for the create event of a v12 room, whose room ID is its own
//! hash. The size and depth limits are the spec's: a PDU is at most 65,536
//! bytes of canonical JSON, and its `depth` is between 0 and 2^63 - 1.
//!
//! Spec: Server-Server API, "Checks performed on receipt of a PDU" (step 1)
//! and the room version's event format.

use ruma::UserId;
use serde_json::{Map, Value};

use crate::matrix::{
    events::builder::MAX_DEPTH, room_version::SupportedRoomVersion, signing::canonical_json,
};

/// The most bytes a PDU may take as canonical JSON.
pub(super) const MAX_PDU_BYTES: usize = 65_536;
/// The most bytes of an event type, state key, sender or room ID.
const MAX_FIELD_BYTES: usize = 255;
/// The most `prev_events` an event names.
const MAX_PREV_EVENTS: usize = 20;
/// The most `auth_events` an event names.
const MAX_AUTH_EVENTS: usize = 10;
/// The type of a room's creation event.
const CREATE: &str = "m.room.create";

/// The string `name` of `object`, no longer than [`MAX_FIELD_BYTES`].
fn text<'v>(object: &'v Map<String, Value>, name: &str) -> Result<&'v str, String> {
    let value = object
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("`{name}` is missing or not a string"))?;
    if value.len() > MAX_FIELD_BYTES {
        return Err(format!("`{name}` is over {MAX_FIELD_BYTES} bytes"));
    }
    Ok(value)
}

/// The integer `name` of `object`.
fn integer(object: &Map<String, Value>, name: &str) -> Result<i64, String> {
    object
        .get(name)
        .and_then(Value::as_i64)
        .ok_or_else(|| format!("`{name}` is missing or not an integer"))
}

/// Checks that `name` of `object` is a list of at most `max` strings.
fn string_list(object: &Map<String, Value>, name: &str, max: usize) -> Result<(), String> {
    let list = object
        .get(name)
        .and_then(Value::as_array)
        .ok_or_else(|| format!("`{name}` is missing or not a list"))?;
    if list.len() > max {
        return Err(format!("`{name}` has more than {max} entries"));
    }
    if list.iter().all(Value::is_string) {
        Ok(())
    } else {
        Err(format!("`{name}` holds something that is not a string"))
    }
}

/// Checks that `name` of `object` is an object.
fn object_field(object: &Map<String, Value>, name: &str) -> Result<(), String> {
    if object.get(name).is_some_and(Value::is_object) {
        Ok(())
    } else {
        Err(format!("`{name}` is missing or not an object"))
    }
}

/// Checks the `room_id` of an event of `kind`: required, except for a v12 create event.
fn check_room_id(
    object: &Map<String, Value>,
    kind: &str,
    version: SupportedRoomVersion,
) -> Result<(), String> {
    if object.contains_key("room_id") {
        return text(object, "room_id").map(drop);
    }
    if kind == CREATE && version.creates_room_id_from_hash() {
        Ok(())
    } else {
        Err("`room_id` is missing".to_owned())
    }
}

/// Checks the format of `pdu`, a room event of a room of `version`.
///
/// # Errors
///
/// What is wrong with it, for the answer to the sender.
pub(super) fn validate(pdu: &Value, version: SupportedRoomVersion) -> Result<(), String> {
    let object = pdu
        .as_object()
        .ok_or_else(|| "the PDU is not an object".to_owned())?;
    let size = canonical_json(pdu).map_err(|err| err.to_string())?.len();
    if size > MAX_PDU_BYTES {
        return Err(format!(
            "the PDU is {size} bytes, over the limit of {MAX_PDU_BYTES}"
        ));
    }
    let kind = text(object, "type")?;
    let sender = text(object, "sender")?;
    UserId::parse(sender)
        .map(drop)
        .map_err(|err| format!("`sender` is not a user ID: {err}"))?;
    check_room_id(object, kind, version)?;
    if object.contains_key("state_key") {
        text(object, "state_key").map(drop)?;
    }
    object_field(object, "content")?;
    let depth = integer(object, "depth")?;
    if !(0..=MAX_DEPTH).contains(&depth) {
        return Err(format!("`depth` {depth} is out of bounds"));
    }
    integer(object, "origin_server_ts").map(drop)?;
    string_list(object, "prev_events", MAX_PREV_EVENTS)?;
    string_list(object, "auth_events", MAX_AUTH_EVENTS)?;
    object_field(object, "hashes")?;
    object_field(object, "signatures")
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The room version of the test events.
    const V11: SupportedRoomVersion = SupportedRoomVersion::V11;

    /// A well-formed message.
    fn message() -> Value {
        json!({
            "room_id": "!r:a.test",
            "sender": "@a:a.test",
            "type": "m.room.message",
            "content": {"body": "hi"},
            "depth": 3,
            "origin_server_ts": 1_700_000_000_000_i64,
            "prev_events": ["$p"],
            "auth_events": ["$a"],
            "hashes": {"sha256": "x"},
            "signatures": {"a.test": {"ed25519:k": "y"}},
        })
    }

    /// `message` without `field`.
    fn without(field: &str) -> Value {
        let mut event = message();
        let _removed = event.as_object_mut().and_then(|map| map.remove(field));
        event
    }

    /// A well-formed event passes.
    #[test]
    fn a_well_formed_event_passes() {
        assert_eq!(validate(&message(), V11), Ok(()), "valid");
    }

    /// Each required key must be there.
    #[test]
    fn every_required_key_is_needed() {
        for field in [
            "room_id",
            "sender",
            "type",
            "content",
            "depth",
            "origin_server_ts",
            "prev_events",
            "auth_events",
            "hashes",
            "signatures",
        ] {
            assert!(
                validate(&without(field), V11).is_err(),
                "{field} is required"
            );
        }
    }

    /// A v12 create event has no `room_id`, and nothing else may lack one.
    #[test]
    fn only_a_v12_create_event_goes_without_a_room_id() {
        let mut create = without("room_id");
        create["type"] = json!(CREATE);
        create["state_key"] = json!("");
        assert_eq!(
            validate(&create, SupportedRoomVersion::V12),
            Ok(()),
            "v12 create"
        );
        assert!(validate(&create, V11).is_err(), "v11 create needs a room");
        assert!(
            validate(&without("room_id"), SupportedRoomVersion::V12).is_err(),
            "a v12 message needs a room"
        );
    }

    /// Depth is between 0 and 2^63 - 1.
    #[test]
    fn depth_is_bounded() {
        let mut event = message();
        event["depth"] = json!(-1);
        assert!(validate(&event, V11).is_err(), "negative");
        event["depth"] = json!(0);
        assert_eq!(validate(&event, V11), Ok(()), "zero");
        event["depth"] = json!("3");
        assert!(validate(&event, V11).is_err(), "not an integer");
    }

    /// A PDU over 65,536 bytes is refused, one just under passes.
    #[test]
    fn the_size_is_limited() {
        let mut event = message();
        event["content"] = json!({"body": "x".repeat(MAX_PDU_BYTES)});
        let error = validate(&event, V11).expect_err("too big");
        assert!(error.contains("bytes"), "{error}");
        event["content"] = json!({"body": "x".repeat(MAX_PDU_BYTES - 1_000)});
        assert_eq!(validate(&event, V11), Ok(()), "under the limit");
    }

    /// Other malformed fields are refused.
    #[test]
    fn malformed_fields_are_refused() {
        let refused = |field: &str, value: Value| {
            let mut event = message();
            event[field] = value;
            validate(&event, V11).is_err()
        };
        assert!(refused("sender", json!("alice")), "sender is no user ID");
        assert!(refused("prev_events", json!([1])), "prev is no string");
        assert!(
            refused("prev_events", json!(vec!["$p"; MAX_PREV_EVENTS + 1])),
            "too many prevs"
        );
        assert!(
            refused("auth_events", json!(vec!["$a"; MAX_AUTH_EVENTS + 1])),
            "too many auth events"
        );
        assert!(refused("state_key", json!(7)), "state key is no string");
        assert!(validate(&json!([]), V11).is_err(), "not an object");
    }
}
