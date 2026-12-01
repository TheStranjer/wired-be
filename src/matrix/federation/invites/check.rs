//! Checking the invite a remote server sends, and countersigning it.
//!
//! The event must be the `m.room.member` invite of a local user, sent by a
//! user of the calling server, with the ID in the path, a content hash that
//! matches and signatures that verify. [`countersign`] then adds this
//! server's signature, which is what the inviting server is waiting for.
//!
//! Spec: Server-Server API, "Inviting to a room".

use ruma::{CanonicalJsonObject, CanonicalJsonValue, UserId};
use serde_json::Value;

use super::server_of;
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::builder::Pdu,
        federation::fetch::verify_pdu,
        room_version::SupportedRoomVersion,
        signing::{self, to_canonical_object},
        state_handle::MatrixState,
    },
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The membership of an invite.
const INVITE: &str = "invite";

/// What the invite event must be: the room, the ID and the server it came from.
#[derive(Clone, Copy, Debug)]
pub(super) struct Expected<'a> {
    /// The room of the path.
    pub(super) room_id: &'a str,
    /// The event ID of the path.
    pub(super) event_id: &'a str,
    /// The server that sent the request.
    pub(super) origin: &'a str,
    /// The name of this server, which the invited user must belong to.
    pub(super) own: &'a str,
    /// The room version the request declares.
    pub(super) version: SupportedRoomVersion,
}

/// The string `field` of `raw`.
fn text<'v>(raw: &'v Value, field: &str) -> Option<&'v str> {
    raw.get(field).and_then(Value::as_str)
}

/// A 400 `M_INVALID_PARAM` saying what is wrong with the event.
fn invalid(detail: &str) -> MatrixError {
    MatrixError::invalid_param(detail)
}

/// Checks that `raw` is an invite of a local user, in the room, by a user of the origin.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when it is anything else.
pub(super) fn check_shape(raw: &Value, expected: &Expected<'_>) -> Result<(), MatrixError> {
    if text(raw, "type") != Some(MEMBER) {
        return Err(invalid("The event is not an m.room.member event"));
    }
    if text(raw, "room_id") != Some(expected.room_id) {
        return Err(invalid("The event is not in the room of the path"));
    }
    let membership = raw
        .get("content")
        .and_then(|content| content.get("membership"))
        .and_then(Value::as_str);
    if membership != Some(INVITE) {
        return Err(invalid("The membership of the event is not invite"));
    }
    let sender = text(raw, "sender").ok_or_else(|| invalid("The event has no sender"))?;
    if server_of(sender) != Some(expected.origin) {
        return Err(invalid(
            "The sender of the event is not a user of the origin",
        ));
    }
    let invitee = text(raw, "state_key").ok_or_else(|| invalid("The event has no state_key"))?;
    if UserId::parse(invitee).is_err() {
        return Err(invalid("The state_key of the event is not a user ID"));
    }
    if server_of(invitee) != Some(expected.own) {
        return Err(invalid("The invited user is not a user of this server"));
    }
    Ok(())
}

/// Whether the content hash of `object` is the one it carries.
fn hash_matches(object: &CanonicalJsonObject) -> bool {
    let Some(CanonicalJsonValue::Object(hashes)) = object.get("hashes") else {
        return false;
    };
    let Some(CanonicalJsonValue::String(carried)) = hashes.get("sha256") else {
        return false;
    };
    signing::content_hash(object).is_ok_and(|computed| computed == *carried)
}

/// Checks the invite `raw` and returns it as a [`Pdu`], without `unsigned`.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when the event is not the invite the path names, its
/// hash is wrong or the origin's signature does not verify.
pub(super) async fn check_invite(
    matrix: &MatrixState,
    raw: &Value,
    expected: &Expected<'_>,
) -> Result<Pdu, MatrixError> {
    check_shape(raw, expected)?;
    let mut object = to_canonical_object(raw).map_err(|source| {
        MatrixError::bad_json(&format!("The event is not canonical: {source}"))
    })?;
    let _unsigned: Option<CanonicalJsonValue> = object.remove("unsigned");
    if !hash_matches(&object) {
        return Err(invalid("The content hash of the event is wrong"));
    }
    let clean = serde_json::to_value(&object)
        .map_err(|source| MatrixError::from(AppError::Internal(format!("not JSON: {source}"))))?;
    verify_pdu(
        &matrix.key_ring,
        expected.version,
        &clean,
        expected.event_id,
    )
    .await
    .map_err(|source| invalid(&source.to_string()))
}

/// `pdu` with this server's signature added.
///
/// # Errors
///
/// 500 `M_UNKNOWN` when the event cannot be signed.
pub(super) fn countersign(matrix: &MatrixState, pdu: Pdu) -> Result<Pdu, MatrixError> {
    let own = &matrix.signing_key;
    let mut signed = pdu;
    signing::hash_and_sign_event(
        &own.server_name,
        &own.keypair,
        &mut signed.json,
        &signed.version.room_version_id(),
    )
    .map_err(|source| {
        MatrixError::from(AppError::Internal(format!(
            "could not sign the invite: {source}"
        )))
    })?;
    Ok(signed)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// What an invite in `!r:x.test` from `remote.test` to a user of `x.test` is expected to be.
    fn expected() -> Expected<'static> {
        Expected {
            room_id: "!r:x.test",
            event_id: "$e",
            origin: "remote.test",
            own: "x.test",
            version: SupportedRoomVersion::V11,
        }
    }

    /// A well-formed invite of `@alice:x.test` by `@bob:remote.test`.
    fn invite() -> Value {
        json!({
            "type": "m.room.member",
            "room_id": "!r:x.test",
            "sender": "@bob:remote.test",
            "state_key": "@alice:x.test",
            "content": {"membership": "invite"},
        })
    }

    /// The error code of a refused event.
    fn refused(raw: &Value) -> &'static str {
        check_shape(raw, &expected())
            .expect_err("the event is refused")
            .errcode
    }

    /// A proper invite passes.
    #[test]
    fn a_proper_invite_passes() {
        assert!(check_shape(&invite(), &expected()).is_ok(), "accepted");
    }

    /// Anything but an invite of a local user by a user of the origin is refused.
    #[test]
    fn other_events_are_refused() {
        let mut other_type = invite();
        other_type["type"] = json!("m.room.message");
        assert_eq!(refused(&other_type), "M_INVALID_PARAM", "not a member");
        let mut other_room = invite();
        other_room["room_id"] = json!("!other:x.test");
        assert_eq!(refused(&other_room), "M_INVALID_PARAM", "another room");
        let mut join = invite();
        join["content"] = json!({"membership": "join"});
        assert_eq!(refused(&join), "M_INVALID_PARAM", "a join");
        let mut forged = invite();
        forged["sender"] = json!("@mallory:other.test");
        assert_eq!(refused(&forged), "M_INVALID_PARAM", "not the origin's user");
        let mut remote_target = invite();
        remote_target["state_key"] = json!("@carol:remote.test");
        assert_eq!(refused(&remote_target), "M_INVALID_PARAM", "not local");
        let mut garbled = invite();
        garbled["state_key"] = json!("alice");
        assert_eq!(refused(&garbled), "M_INVALID_PARAM", "not a user ID");
        let mut anonymous = invite();
        let _removed = anonymous
            .as_object_mut()
            .and_then(|object| object.remove("sender"));
        assert_eq!(refused(&anonymous), "M_INVALID_PARAM", "no sender");
    }

    /// A wrong or missing content hash is detected.
    #[test]
    fn the_content_hash_is_checked() {
        let mut object = to_canonical_object(&invite()).expect("canonical");
        assert!(!hash_matches(&object), "no hash is refused");
        let hash = signing::content_hash(&object).expect("hashes");
        let right = to_canonical_object(&json!({"sha256": hash})).expect("canonical");
        let _first = object.insert("hashes".to_owned(), CanonicalJsonValue::Object(right));
        assert!(hash_matches(&object), "the carried hash is right");
        let wrong = to_canonical_object(&json!({"sha256": "AAAA"})).expect("canonical");
        let _second = object.insert("hashes".to_owned(), CanonicalJsonValue::Object(wrong));
        assert!(!hash_matches(&object), "a wrong hash is refused");
    }
}
