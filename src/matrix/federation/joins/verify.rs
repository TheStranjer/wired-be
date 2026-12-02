//! Checking the signed join (or knock) a remote server sends back, and vouching for it.
//!
//! The event must be the `m.room.member` join of a user of the sending
//! server, named by the ID in the path, with a content hash and signatures
//! that verify. A knock is checked the same way, minus the vouching. When a local user authorises it (a restricted join), this
//! server adds its own signature after checking the hash, and the signatures
//! are then verified with both servers' keys.
//!
//! Spec: Server-Server API, "Joining Rooms" and "Validating hashes and
//! signatures on received events".

use ruma::{
    CanonicalJsonObject, CanonicalJsonValue,
    room_version_rules::RoomVersionRules,
    signatures::{PublicKeyMap, PublicKeySet, required_server_signatures_to_verify_event},
};
use serde_json::Value;
use tracing::warn;

use super::{MEMBER, server_of};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::builder::Pdu,
        federation::keyring::PublicKey,
        room_version::{SupportedRoomVersion, event_id_for},
        signing::{self, Outcome, to_canonical_object},
        state_handle::MatrixState,
    },
};

/// The prefix of the key ids this server can check.
const ED25519_PREFIX: &str = "ed25519:";

/// What the join event must be: the room, the ID and the server it came from.
#[derive(Clone, Copy, Debug)]
pub(in crate::matrix::federation) struct Expected<'a> {
    /// The room of the path.
    pub(in crate::matrix::federation) room_id: &'a str,
    /// The event ID of the path.
    pub(in crate::matrix::federation) event_id: &'a str,
    /// The server that sent the request.
    pub(in crate::matrix::federation) origin: &'a str,
    /// The room's version.
    pub(in crate::matrix::federation) version: SupportedRoomVersion,
}

/// The string `field` of `raw`.
fn text<'v>(raw: &'v Value, field: &str) -> Option<&'v str> {
    raw.get(field).and_then(Value::as_str)
}

/// A 400 `M_INVALID_PARAM` saying what is wrong with the event.
fn invalid(detail: &str) -> MatrixError {
    MatrixError::invalid_param(detail)
}

/// A 500 for a failure that is the server's.
fn internal(detail: String) -> MatrixError {
    MatrixError::from(AppError::Internal(detail))
}

/// The local user who authorises the join, which the event may name.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when the field is not a user of this server.
fn authorising_user<'v>(raw: &'v Value, own: &str) -> Result<Option<&'v str>, MatrixError> {
    let Some(named) = raw
        .get("content")
        .and_then(|content| content.get("join_authorised_via_users_server"))
    else {
        return Ok(None);
    };
    match named.as_str() {
        Some(user) if server_of(user) == Some(own) => Ok(Some(user)),
        Some(_) | None => Err(invalid(
            "join_authorised_via_users_server is not a user of this server",
        )),
    }
}

/// Checks that `raw` is a `membership` event of a user of the origin, in the room.
fn check_member_shape(
    raw: &Value,
    expected: &Expected<'_>,
    membership: &str,
) -> Result<(), MatrixError> {
    if text(raw, "type") != Some(MEMBER) {
        return Err(invalid("The event is not an m.room.member event"));
    }
    if text(raw, "room_id") != Some(expected.room_id) {
        return Err(invalid("The event is not in the room of the path"));
    }
    let carried = raw
        .get("content")
        .and_then(|content| content.get("membership"))
        .and_then(Value::as_str);
    if carried != Some(membership) {
        return Err(invalid(&format!(
            "The membership of the event is not {membership}"
        )));
    }
    let sender = text(raw, "sender").ok_or_else(|| invalid("The event has no sender"))?;
    if server_of(sender) != Some(expected.origin) {
        return Err(invalid(
            "The sender of the event is not a user of the origin",
        ));
    }
    if text(raw, "state_key") != Some(sender) {
        return Err(invalid("The state_key of the event is not its sender"));
    }
    Ok(())
}

/// Checks that `raw` is a join of a user of the origin, in the room, with the ID, and returns the voucher.
fn check_shape<'v>(
    raw: &'v Value,
    expected: &Expected<'_>,
    own: &str,
) -> Result<Option<&'v str>, MatrixError> {
    check_member_shape(raw, expected, "join")?;
    authorising_user(raw, own)
}

/// The `sha256` content hash `object` carries in `hashes`.
fn carried_hash(object: &CanonicalJsonObject) -> Option<&String> {
    let CanonicalJsonValue::Object(hashes) = object.get("hashes")? else {
        return None;
    };
    let CanonicalJsonValue::String(hash) = hashes.get("sha256")? else {
        return None;
    };
    Some(hash)
}

/// Whether the content hash of `object` is the one it carries.
fn hash_matches(object: &CanonicalJsonObject) -> bool {
    let carried = carried_hash(object);
    signing::content_hash(object).is_ok_and(|computed| carried == Some(&computed))
}

/// The ed25519 key ids `object` carries a signature of `server` for.
fn signature_key_ids(object: &CanonicalJsonObject, server: &str) -> Vec<String> {
    let Some(CanonicalJsonValue::Object(all)) = object.get("signatures") else {
        return Vec::new();
    };
    let Some(CanonicalJsonValue::Object(signed)) = all.get(server) else {
        return Vec::new();
    };
    signed
        .keys()
        .filter(|key_id| key_id.starts_with(ED25519_PREFIX))
        .cloned()
        .collect()
}

/// The keys of `server` that signed `object`: this server's own, or the ring's.
async fn server_keys(
    matrix: &MatrixState,
    server: &str,
    object: &CanonicalJsonObject,
    valid_at: i64,
) -> PublicKeySet {
    let own = &matrix.signing_key;
    let mut keys = PublicKeySet::new();
    for key_id in signature_key_ids(object, server) {
        if server == own.server_name && key_id == own.key_id {
            let public = PublicKey::new(own.keypair.public_key().to_vec());
            let _old: Option<PublicKey> = keys.insert(key_id, public);
            continue;
        }
        match matrix.key_ring.get(server, &key_id, valid_at).await {
            Ok(key) => drop(keys.insert(key_id, key)),
            Err(err) => warn!(server, key_id, error = %err, "no signing key to verify a join"),
        }
    }
    keys
}

/// The keys needed to verify `object`, for every server that must have signed it.
async fn keys_for(
    matrix: &MatrixState,
    object: &CanonicalJsonObject,
    rules: &RoomVersionRules,
    valid_at: i64,
) -> PublicKeyMap {
    let mut keys = PublicKeyMap::new();
    let Ok(servers) = required_server_signatures_to_verify_event(object, &rules.signatures) else {
        return keys;
    };
    for server in servers {
        let set = server_keys(matrix, server.as_str(), object, valid_at).await;
        let _old: Option<PublicKeySet> = keys.insert(server.to_string(), set);
    }
    keys
}

/// The integer `field` of `object`.
fn integer(object: &CanonicalJsonObject, field: &str) -> Result<i64, MatrixError> {
    if let Some(CanonicalJsonValue::Integer(value)) = object.get(field) {
        Ok(i64::from(*value))
    } else {
        Err(invalid(&format!("The event's {field} is not an integer")))
    }
}

/// The list of strings `field` of `object`.
fn string_list(object: &CanonicalJsonObject, field: &str) -> Result<Vec<String>, MatrixError> {
    let Some(CanonicalJsonValue::Array(items)) = object.get(field) else {
        return Err(invalid(&format!("The event's {field} is not a list")));
    };
    items
        .iter()
        .map(|item| match item {
            CanonicalJsonValue::String(entry) => Ok(entry.clone()),
            CanonicalJsonValue::Null
            | CanonicalJsonValue::Bool(_)
            | CanonicalJsonValue::Integer(_)
            | CanonicalJsonValue::Array(_)
            | CanonicalJsonValue::Object(_) => {
                Err(invalid(&format!("The event's {field} holds a non-string")))
            }
        })
        .collect()
}

/// Adds this server's signature to `object`, once its content hash is known to be right.
fn countersign(
    matrix: &MatrixState,
    version: SupportedRoomVersion,
    object: &mut CanonicalJsonObject,
) -> Result<(), MatrixError> {
    let own = &matrix.signing_key;
    signing::hash_and_sign_event(
        &own.server_name,
        &own.keypair,
        object,
        &version.room_version_id(),
    )
    .map_err(|source| internal(format!("could not sign the join: {source}")))
}

/// Hashes, names and verifies `raw`, countersigning it first when `vouch` is set.
async fn verified(
    matrix: &MatrixState,
    raw: &Value,
    expected: &Expected<'_>,
    vouch: bool,
) -> Result<Pdu, MatrixError> {
    let mut object = to_canonical_object(raw).map_err(|source| {
        MatrixError::bad_json(&format!("The event is not canonical: {source}"))
    })?;
    let event_id = event_id_for(&object, expected.version)
        .map_err(|source| invalid(&format!("The event cannot be named: {source}")))?;
    if event_id != expected.event_id {
        return Err(invalid("The event ID of the path is not the event's"));
    }
    if !hash_matches(&object) {
        return Err(invalid("The content hash of the event is wrong"));
    }
    let _unsigned: Option<CanonicalJsonValue> = object.remove("unsigned");
    if vouch {
        countersign(matrix, expected.version, &mut object)?;
    }
    let rules = expected.version.rules()?;
    let valid_at = integer(&object, "origin_server_ts")?;
    let keys = keys_for(matrix, &object, &rules, valid_at).await;
    let checked = signing::verify_event(&object, &expected.version.room_version_id(), &keys);
    if checked != Outcome::Verified {
        return Err(invalid("The signatures of the event do not verify"));
    }
    Ok(Pdu {
        depth: integer(&object, "depth")?,
        prev_events: string_list(&object, "prev_events")?,
        auth_events: string_list(&object, "auth_events")?,
        event_id,
        room_id: expected.room_id.to_owned(),
        version: expected.version,
        json: object,
    })
}

/// Verifies the join `raw` the caller sent, and signs it if a local user authorises it.
///
/// The returned [`Pdu`] is the event to persist: without `unsigned`, and with
/// this server's signature when one is needed.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when the event is not the join the path names, its
/// hash is wrong or a signature does not verify.
pub(super) async fn check_join(
    matrix: &MatrixState,
    raw: &Value,
    expected: &Expected<'_>,
) -> Result<Pdu, MatrixError> {
    let own = matrix.signing_key.server_name.as_str();
    let voucher = check_shape(raw, expected, own)?;
    verified(matrix, raw, expected, voucher.is_some()).await
}

/// Verifies the knock `raw` the caller sent.
///
/// The returned [`Pdu`] is the event to persist, without `unsigned`.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when the event is not the knock the path names, its
/// hash is wrong or a signature does not verify.
pub(in crate::matrix::federation) async fn check_knock(
    matrix: &MatrixState,
    raw: &Value,
    expected: &Expected<'_>,
) -> Result<Pdu, MatrixError> {
    check_member_shape(raw, expected, "knock")?;
    verified(matrix, raw, expected, false).await
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// What a join in `!r:x.test` from `remote.test` is expected to be.
    fn expected() -> Expected<'static> {
        Expected {
            room_id: "!r:x.test",
            event_id: "$e",
            origin: "remote.test",
            version: SupportedRoomVersion::V11,
        }
    }

    /// A well-formed join of `@bob:remote.test`.
    fn join() -> Value {
        json!({
            "type": "m.room.member",
            "room_id": "!r:x.test",
            "sender": "@bob:remote.test",
            "state_key": "@bob:remote.test",
            "content": {"membership": "join"},
        })
    }

    /// The error code of a refused event.
    fn refused(raw: &Value) -> &'static str {
        check_shape(raw, &expected(), "x.test")
            .expect_err("the event is refused")
            .errcode
    }

    /// A proper join passes and names no voucher.
    #[test]
    fn a_proper_join_passes() {
        let proper = join();
        let voucher = check_shape(&proper, &expected(), "x.test").expect("a proper join");
        assert_eq!(voucher, None, "no authorising user");
    }

    /// Anything but a join of the origin's user in the room is refused.
    #[test]
    fn other_events_are_refused() {
        let mut other_type = join();
        other_type["type"] = json!("m.room.message");
        assert_eq!(
            refused(&other_type),
            "M_INVALID_PARAM",
            "not a member event"
        );
        let mut other_room = join();
        other_room["room_id"] = json!("!other:x.test");
        assert_eq!(refused(&other_room), "M_INVALID_PARAM", "another room");
        let mut leave = join();
        leave["content"] = json!({"membership": "leave"});
        assert_eq!(refused(&leave), "M_INVALID_PARAM", "a leave");
        let mut forged = join();
        forged["sender"] = json!("@mallory:other.test");
        forged["state_key"] = json!("@mallory:other.test");
        assert_eq!(refused(&forged), "M_INVALID_PARAM", "another server's user");
        let mut other_target = join();
        other_target["state_key"] = json!("@carol:remote.test");
        assert_eq!(
            refused(&other_target),
            "M_INVALID_PARAM",
            "joining someone else"
        );
    }

    /// Only a knock of the origin's user in the room passes the knock check.
    #[test]
    fn a_knock_is_checked_for_its_membership() {
        let mut knock = join();
        knock["content"] = json!({"membership": "knock"});
        check_member_shape(&knock, &expected(), "knock").expect("a proper knock");
        let wrong =
            check_member_shape(&join(), &expected(), "knock").expect_err("a join is not a knock");
        assert_eq!(wrong.errcode, "M_INVALID_PARAM", "refused");
        let mut stateless = knock.clone();
        let _gone = stateless.as_object_mut().map(|map| map.remove("state_key"));
        let missing =
            check_member_shape(&stateless, &expected(), "knock").expect_err("no state_key");
        assert_eq!(missing.errcode, "M_INVALID_PARAM", "not a state event");
        let mut other = knock;
        other["sender"] = json!("@mallory:other.test");
        other["state_key"] = json!("@mallory:other.test");
        let forged =
            check_member_shape(&other, &expected(), "knock").expect_err("another server's user");
        assert_eq!(forged.errcode, "M_INVALID_PARAM", "forged");
    }

    /// The authorising user must be one of ours.
    #[test]
    fn the_voucher_must_be_local() {
        let mut local = join();
        local["content"]["join_authorised_via_users_server"] = json!("@alice:x.test");
        let voucher = check_shape(&local, &expected(), "x.test").expect("a local voucher");
        assert_eq!(voucher, Some("@alice:x.test"), "named");
        let mut foreign = join();
        foreign["content"]["join_authorised_via_users_server"] = json!("@alice:y.test");
        assert_eq!(refused(&foreign), "M_INVALID_PARAM", "another server");
        let mut number = join();
        number["content"]["join_authorised_via_users_server"] = json!(1);
        assert_eq!(refused(&number), "M_INVALID_PARAM", "not a string");
    }

    /// A tampered event fails the content hash check.
    #[test]
    fn the_content_hash_is_checked() {
        let mut object = to_canonical_object(&join()).expect("canonical");
        let hash = signing::content_hash(&object).expect("hashes");
        let hashes = to_canonical_object(&json!({"sha256": hash})).expect("canonical");
        let _none = object.insert("hashes".to_owned(), CanonicalJsonValue::Object(hashes));
        assert!(hash_matches(&object), "the carried hash is right");
        let tampered = to_canonical_object(&json!({"sha256": "AAAA"})).expect("canonical");
        let _right = object.insert("hashes".to_owned(), CanonicalJsonValue::Object(tampered));
        assert!(!hash_matches(&object), "a wrong hash is refused");
        let _removed = object.remove("hashes");
        assert!(!hash_matches(&object), "no hash is refused");
    }
}
