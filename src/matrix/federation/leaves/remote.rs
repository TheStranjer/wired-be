//! Leaving a room through another server: `make_leave`, then `send_leave`.
//!
//! A local user invited to a room this server is not in cannot build a leave
//! event itself: it lacks the room's state. [`leave_through`] asks a resident
//! server for a template (`GET /v1/make_leave`), checks it, fills in the
//! timestamp and origin, signs it and sends it back
//! (`PUT /v2/send_leave`). [`local_rejection`] builds the leave event for the
//! case where no resident server can be reached, which the spec allows: the
//! invite is then rejected on this server only.
//!
//! Spec: Server-Server API, "Leaving Rooms (Rejecting Invites)".

use std::{error::Error, fmt};

use serde_json::{Map, Value, json};

use crate::{
    matrix::{
        events::builder::Pdu,
        federation::{client::FederationError, fetch::encode},
        room_version::{SupportedRoomVersion, event_id_for},
        signing::{hash_and_sign_event, to_canonical_object},
        signing_key::ServerSigningKey,
        state_handle::MatrixState,
    },
    models::matrix_invite_room_state::RemoteInvite,
};

/// The path of the federation API's `v1` endpoints.
const V1: &str = "/_matrix/federation/v1";
/// The path of the federation API's `v2` endpoints.
const V2: &str = "/_matrix/federation/v2";
/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The `m.room.create` event type.
const CREATE: &str = "m.room.create";
/// The membership of a leave.
const LEAVE: &str = "leave";

/// Why a leave could not be made through another server.
#[derive(Debug)]
pub enum LeaveError {
    /// The request to the resident server failed.
    Federation(FederationError),
    /// The template or the event is unusable; the reason.
    Malformed(String),
}

impl fmt::Display for LeaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Federation(error) => write!(f, "{error}"),
            Self::Malformed(detail) => write!(f, "unusable leave event: {detail}"),
        }
    }
}

impl Error for LeaveError {}

impl From<FederationError> for LeaveError {
    fn from(error: FederationError) -> Self {
        Self::Federation(error)
    }
}

/// A [`LeaveError::Malformed`] saying `error`.
fn malformed<E: fmt::Display>(error: &E) -> LeaveError {
    LeaveError::Malformed(error.to_string())
}

/// Sets `key` of `event`, discarding what it replaced.
fn set(event: &mut Map<String, Value>, key: &str, value: Value) {
    let _previous = event.insert(key.to_owned(), value);
}

/// The strings of the list `name` of `event`; empty when it is not a list.
fn string_list(event: &Map<String, Value>, name: &str) -> Vec<String> {
    event
        .get(name)
        .and_then(Value::as_array)
        .map_or_default(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
}

/// Puts `reason`, if any, into the content of `event`.
fn set_reason(event: &mut Map<String, Value>, reason: Option<&str>) {
    let content = event.get_mut("content").and_then(Value::as_object_mut);
    if let Some((fields, text)) = content.zip(reason) {
        set(fields, "reason", json!(text));
    }
}

/// Checks that `event` is a template for `user_id` leaving `room_id`.
///
/// The spec has the leaving server discard a template whose `room_id`
/// differs, whose `sender` and `state_key` are not the user, which is not an
/// `m.room.member` event or whose membership is not `leave`.
fn check_template(
    event: &Map<String, Value>,
    room_id: &str,
    user_id: &str,
) -> Result<(), LeaveError> {
    let text = |name: &str| event.get(name).and_then(Value::as_str);
    let membership = event
        .get("content")
        .and_then(|content| content.get("membership"))
        .and_then(Value::as_str);
    let valid = text("type") == Some(MEMBER)
        && text("sender") == Some(user_id)
        && text("state_key") == Some(user_id)
        && membership == Some(LEAVE)
        && text("room_id").is_none_or(|id| id == room_id);
    if valid {
        Ok(())
    } else {
        Err(LeaveError::Malformed(
            "the template is not a leave of the user from the room".to_owned(),
        ))
    }
}

/// Hashes and signs the leave `event` as `key`'s server, and names it.
///
/// `event` must have a `room_id`; a missing `depth`, `prev_events` or
/// `auth_events` is filled in as `0` or empty. Any `event_id`, `hashes` or
/// `signatures` it came with are dropped first.
///
/// # Errors
///
/// [`LeaveError::Malformed`] when the event has no `room_id` or cannot be
/// canonicalised, hashed or signed.
pub fn sign_leave(
    key: &ServerSigningKey,
    version: SupportedRoomVersion,
    mut event: Map<String, Value>,
) -> Result<Pdu, LeaveError> {
    for stale in ["event_id", "hashes", "signatures"] {
        let _removed = event.remove(stale);
    }
    let room_id = event
        .get("room_id")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| LeaveError::Malformed("the event has no room_id".to_owned()))?;
    let depth = event.get("depth").and_then(Value::as_i64).unwrap_or(0);
    let prev_events = string_list(&event, "prev_events");
    let auth_events = string_list(&event, "auth_events");
    set(&mut event, "depth", json!(depth));
    set(&mut event, "prev_events", json!(prev_events));
    set(&mut event, "auth_events", json!(auth_events));
    let mut object = to_canonical_object(&Value::Object(event)).map_err(|err| malformed(&err))?;
    hash_and_sign_event(
        &key.server_name,
        &key.keypair,
        &mut object,
        &version.room_version_id(),
    )
    .map_err(|err| malformed(&err))?;
    let event_id = event_id_for(&object, version).map_err(|err| malformed(&err))?;
    Ok(Pdu {
        event_id,
        room_id,
        version,
        depth,
        prev_events,
        auth_events,
        json: object,
    })
}

/// The leave of `user_id` from `room_id` through the resident server `destination`.
///
/// Asks for a template, checks it, adds the `reason` to its content, signs it
/// as this server and sends it back. The signed event is returned once the
/// resident server accepted it.
///
/// # Errors
///
/// [`LeaveError::Federation`] when either request fails;
/// [`LeaveError::Malformed`] when the answer is not a usable template (it is
/// then discarded, as the spec says), or the event cannot be signed.
pub async fn leave_through(
    matrix: &MatrixState,
    destination: &str,
    room_id: &str,
    user_id: &str,
    reason: Option<&str>,
) -> Result<Pdu, LeaveError> {
    let path = format!("{V1}/make_leave/{}/{}", encode(room_id), encode(user_id));
    let answer = matrix.federation.get_json(destination, &path).await?;
    let version = answer
        .get("room_version")
        .and_then(Value::as_str)
        .ok_or_else(|| LeaveError::Malformed("the template names no room version".to_owned()))
        .and_then(|name| {
            SupportedRoomVersion::parse(name)
                .map_err(|_unsupported| LeaveError::Malformed(format!("room version {name}")))
        })?;
    let mut event = answer
        .get("event")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| LeaveError::Malformed("the answer has no event".to_owned()))?;
    check_template(&event, room_id, user_id)?;
    set(&mut event, "room_id", json!(room_id));
    set(&mut event, "origin", json!(matrix.signing_key.server_name));
    if !event.get("origin_server_ts").is_some_and(Value::is_i64) {
        set(
            &mut event,
            "origin_server_ts",
            json!(matrix.federation.now_ms()),
        );
    }
    set_reason(&mut event, reason);
    let pdu = sign_leave(&matrix.signing_key, version, event)?;
    let send_path = format!(
        "{V2}/send_leave/{}/{}",
        encode(room_id),
        encode(&pdu.event_id)
    );
    let body = serde_json::to_value(&pdu.json)
        .map_err(|err| LeaveError::Malformed(format!("the event is not JSON: {err}")))?;
    matrix
        .federation
        .put_json(destination, &send_path, &body)
        .await
        .map(drop)?;
    Ok(pdu)
}

/// The room version a stub's stripped `m.room.create` event names, or the default.
pub(in crate::matrix::federation) fn stub_room_version(stub: &Value) -> SupportedRoomVersion {
    stub.as_array()
        .into_iter()
        .flatten()
        .find(|event| event.get("type").and_then(Value::as_str) == Some(CREATE))
        .and_then(|event| event.pointer("/content/room_version"))
        .and_then(Value::as_str)
        .and_then(|name| SupportedRoomVersion::parse(name).ok())
        .unwrap_or(SupportedRoomVersion::DEFAULT)
}

/// A leave of the invited user, signed by this server, for rejecting `invite` here only.
///
/// It follows the invite event (both its `prev_events` and its
/// `auth_events`), as Synapse's local rejection does. The room version is
/// the one the invite's stripped create event names, else the default. The
/// content has the `reason`, if any.
///
/// # Errors
///
/// [`LeaveError::Malformed`] when the event cannot be signed.
pub fn local_rejection(
    key: &ServerSigningKey,
    invite: &RemoteInvite,
    now_ms: i64,
    reason: Option<&str>,
) -> Result<Pdu, LeaveError> {
    let Value::Object(mut event) = json!({
        "room_id": invite.room_id,
        "type": MEMBER,
        "state_key": invite.user_id,
        "sender": invite.user_id,
        "content": {"membership": LEAVE},
        "origin_server_ts": now_ms,
        "depth": 1,
        "prev_events": [invite.event_id],
        "auth_events": [invite.event_id],
    }) else {
        return Err(LeaveError::Malformed("not an object".to_owned()));
    };
    set_reason(&mut event, reason);
    sign_leave(key, stub_room_version(&invite.invite_room_state), event)
}

#[cfg(test)]
mod tests;
