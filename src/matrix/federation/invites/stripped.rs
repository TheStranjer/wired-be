//! Validating the `invite_room_state` of an invite.
//!
//! Since spec v1.16 (MSC4311) the list holds full PDUs of the room's version,
//! `m.room.create` among them. Every entry must verify and belong to the
//! room of the path. A list that fails is refused with 400 `M_MISSING_PARAM`
//! in a room version that must be validated (12). In versions 10 and 11 the
//! spec lets a server accept the older stripped shape, so such an invite is
//! accepted with a warning and the entries are kept as they came, reduced.
//!
//! Spec: Server-Server API, "Inviting to a room"; `invites-v2.yaml`.

use ruma::{CanonicalJsonObject, CanonicalJsonValue};
use serde_json::{Map, Value};
use tracing::warn;

use crate::matrix::{
    error::MatrixError,
    federation::fetch::{PduError, verify_pdu_batch},
    room_version::SupportedRoomVersion,
    state_handle::MatrixState,
};

/// The `m.room.create` event type.
const CREATE: &str = "m.room.create";

/// The fields of a stripped state event that are kept.
const STRIPPED_FIELDS: [&str; 4] = ["type", "state_key", "sender", "content"];

/// A 400 `M_MISSING_PARAM` saying what is wrong with the list.
fn refuse(detail: &str) -> MatrixError {
    MatrixError::missing_param(&format!("Invalid invite_room_state: {detail}"))
}

/// `event` reduced to the fields a client shows, or `None` when it is not a state event.
pub(super) fn strip(event: &Value) -> Option<Value> {
    let object = event.as_object()?;
    let has_text = |field: &str| object.get(field).is_some_and(Value::is_string);
    if !(has_text("type") && has_text("state_key")) {
        return None;
    }
    let mut kept = Map::new();
    for field in STRIPPED_FIELDS {
        if let Some(value) = object.get(field) {
            kept.extend([(field.to_owned(), value.clone())]);
        }
    }
    Some(Value::Object(kept))
}

/// The entries of the body's `invite_room_state`; none when the field is absent.
///
/// # Errors
///
/// 400 `M_BAD_JSON` when the field is present and is not a list.
fn entries(body: &Value) -> Result<&[Value], MatrixError> {
    let Some(list) = body.get("invite_room_state") else {
        return Ok(&[]);
    };
    list.as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| MatrixError::bad_json("invite_room_state is not a list"))
}

/// Whether a list that fails validation is refused in `version`.
const fn must_validate(version: SupportedRoomVersion) -> bool {
    match version {
        SupportedRoomVersion::V10 | SupportedRoomVersion::V11 => false,
        SupportedRoomVersion::V12 => true,
    }
}

/// The text of `field` in the canonical object `object`.
fn text<'o>(object: &'o CanonicalJsonObject, field: &str) -> Option<&'o str> {
    match object.get(field) {
        Some(CanonicalJsonValue::String(value)) => Some(value),
        _ => None,
    }
}

/// The reduced events of `events` once each is a verified state PDU of `room_id`.
///
/// # Errors
///
/// 400 `M_MISSING_PARAM` when an entry is not a PDU of the version, fails its
/// signature check, is not a state event or is in another room, or when the
/// `m.room.create` event is missing.
async fn validate(
    matrix: &MatrixState,
    events: &[Value],
    version: SupportedRoomVersion,
    room_id: &str,
) -> Result<Vec<Value>, MatrixError> {
    let verified = verify_pdu_batch(&matrix.key_ring, version, events)
        .await
        .map_err(|source| refuse(&source.to_string()))?;
    let mut kept = Vec::with_capacity(events.len());
    let mut has_create = false;
    for result in verified {
        let pdu = result.map_err(|source: PduError| refuse(&source.to_string()))?;
        if pdu.room_id != room_id {
            return Err(refuse(&format!("{} is not in the room", pdu.event_id)));
        }
        let (Some(kind), Some(key)) = (text(&pdu.json, "type"), text(&pdu.json, "state_key"))
        else {
            return Err(refuse(&format!("{} is not a state event", pdu.event_id)));
        };
        has_create |= kind == CREATE && key.is_empty();
        let json = serde_json::to_value(&pdu.json)
            .map_err(|source| refuse(&format!("{} is not JSON: {source}", pdu.event_id)))?;
        kept.extend(strip(&json));
    }
    if !has_create {
        return Err(refuse("the m.room.create event is missing"));
    }
    Ok(kept)
}

/// The stripped state to keep for the invite in `room_id`, from the body's `invite_room_state`.
///
/// # Errors
///
/// 400 `M_BAD_JSON` when the field is not a list; 400 `M_MISSING_PARAM` when
/// the list is invalid and `version` must have it validated.
pub(super) async fn stripped_state(
    matrix: &MatrixState,
    body: &Value,
    version: SupportedRoomVersion,
    room_id: &str,
) -> Result<Vec<Value>, MatrixError> {
    let events = entries(body)?;
    match validate(matrix, events, version, room_id).await {
        Ok(kept) => Ok(kept),
        Err(refusal) if must_validate(version) => Err(refusal),
        Err(refusal) => {
            warn!(
                room_id,
                version = version.as_str(),
                error = %refusal.error,
                "accepting an invite whose invite_room_state is not valid"
            );
            Ok(events.iter().filter_map(strip).collect())
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Stripped state keeps four fields of state events and drops anything else.
    #[test]
    fn stripped_events_are_reduced() {
        let event = json!({"type": "m.room.name", "state_key": "", "sender": "@a:b.test",
             "content": {"name": "x"}, "event_id": "$e", "signatures": {}});
        assert_eq!(
            strip(&event),
            Some(
                json!({"type": "m.room.name", "state_key": "", "sender": "@a:b.test",
                        "content": {"name": "x"}})
            ),
            "reduced"
        );
        assert_eq!(
            strip(&json!({"type": "m.room.message", "content": {}})),
            None,
            "not a state event"
        );
        assert_eq!(strip(&json!("junk")), None, "not an object");
    }

    /// An absent list is empty; a list that is not an array is bad JSON.
    #[test]
    fn the_list_must_be_a_list() {
        let none = json!({});
        let absent = entries(&none).expect("absent");
        assert!(absent.is_empty(), "no state sent, none kept");
        let number = json!({"invite_room_state": 1});
        let bad = entries(&number).expect_err("not a list");
        assert_eq!(bad.errcode, "M_BAD_JSON", "a number is refused");
        let one = json!({"invite_room_state": [{}]});
        let list = entries(&one).expect("a list");
        assert_eq!(list.len(), 1, "one entry");
    }

    /// Only version 12 refuses an invalid list.
    #[test]
    fn only_new_versions_must_validate() {
        assert!(!must_validate(SupportedRoomVersion::V10), "10");
        assert!(!must_validate(SupportedRoomVersion::V11), "11");
        assert!(must_validate(SupportedRoomVersion::V12), "12");
    }
}
