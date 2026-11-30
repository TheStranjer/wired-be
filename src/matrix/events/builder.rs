//! The event builder: "user X sends an event of type T with content C in room R".
//!
//! [`build_event`] turns that into a complete, signed [`Pdu`]: it picks the
//! `prev_events` (the room's forward extremities, newest first, at most
//! [`MAX_PREV_EVENTS`]), the `depth`, the `auth_events` (see
//! [`auth_select`](super::auth_select)) and the timestamp from an injected
//! clock, then hashes and signs the event with the server key and names it
//! with its reference hash. [`build_create_event`] does the same for the very
//! first event of a room, which has no `prev_events` and no `auth_events`.
//!
//! The builder only builds. It does not persist the event, move the
//! extremities, update the state or check the auth rules; the persist
//! pipeline does that. Reference: Synapse's `EventBuilder.build` and
//! `EventCreationHandler.create_event`.

use ruma::{CanonicalJsonObject, CanonicalJsonValue};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{
    auth_select::{AuthSelection, select_auth_events},
    clock::EventClock,
};
use crate::{
    error::{AppError, AppResult},
    matrix::{
        room_version::{SupportedRoomVersion, event_id_for, random_room_id},
        signing::{self, SigningError},
        signing_key::ServerSigningKey,
    },
    models::{matrix_event, matrix_room_state},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The most `prev_events` an event names.
pub const MAX_PREV_EVENTS: usize = 10;

/// The largest `depth` an event gets: 2^63 − 1.
pub const MAX_DEPTH: i64 = i64::MAX;

/// The `m.room.create` event type.
const CREATE: &str = "m.room.create";

/// A complete, signed event, ready to persist.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Pdu {
    /// The event ID: `$` and the unpadded URL-safe base64 reference hash.
    pub event_id: String,
    /// The room the event belongs to. A v12 create event has no `room_id`
    /// field, but this is still the room it creates.
    pub room_id: String,
    /// The room version the event was built for.
    pub version: SupportedRoomVersion,
    /// The event's `depth`.
    pub depth: i64,
    /// The event's `prev_events`.
    pub prev_events: Vec<String>,
    /// The event's `auth_events`.
    pub auth_events: Vec<String>,
    /// The whole PDU as canonical JSON, hashes and signature included.
    pub json: CanonicalJsonObject,
}

/// What [`build_event`] needs to know about the event to send.
#[derive(Clone, Copy, Debug)]
pub struct BuildRequest<'a> {
    /// The room to send the event in.
    pub room_id: &'a str,
    /// The user ID that sends the event.
    pub sender: &'a str,
    /// The event type.
    pub event_type: &'a str,
    /// The state key; `None` for a non-state event.
    pub state_key: Option<&'a str>,
    /// The event content, a JSON object.
    pub content: &'a Value,
    /// For `m.room.redaction`: the ID of the event to redact.
    pub redacts: Option<&'a str>,
}

/// The fields of an event before it is hashed and signed.
struct Draft<'a> {
    /// The `room_id` field; `None` for a v12 create event.
    room_id: Option<&'a str>,
    /// The sender.
    sender: &'a str,
    /// The event type.
    event_type: &'a str,
    /// The state key.
    state_key: Option<&'a str>,
    /// The content.
    content: Value,
    /// The top-level `redacts` field, which only room version 10 has.
    redacts: Option<&'a str>,
    /// The `prev_events`.
    prev_events: &'a [String],
    /// The `auth_events`.
    auth_events: &'a [String],
    /// The `depth`.
    depth: i64,
    /// The `origin_server_ts`.
    origin_server_ts: i64,
}

/// The `prev_events` chosen for a new event and the depth they imply.
#[derive(Debug)]
pub struct Prevs {
    /// The IDs, newest first.
    pub ids: Vec<String>,
    /// The new event's depth.
    pub depth: i64,
}

/// A failure of hashing or signing is a server fault.
fn signing_failed(err: &SigningError) -> AppError {
    AppError::Internal(format!("could not build the Matrix event: {err}"))
}

/// The depth of an event whose prevs have the depths `prev_depths`.
///
/// One more than the deepest prev (1 with no prevs), capped at [`MAX_DEPTH`].
///
/// [`MAX_DEPTH`] is `i64::MAX`, so the saturating add is the cap.
fn next_depth(prev_depths: &[i64]) -> i64 {
    prev_depths
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .saturating_add(1)
}

/// Where `redacts` goes: the content from v11 on, a top-level field in v10.
///
/// Returns the content to use and the top-level `redacts`.
fn place_redacts<'a>(
    version: SupportedRoomVersion,
    content: &Value,
    redacts: Option<&'a str>,
) -> (Value, Option<&'a str>) {
    let mut placed = content.clone();
    match (version, redacts) {
        (SupportedRoomVersion::V10, top_level) => (placed, top_level),
        (SupportedRoomVersion::V11 | SupportedRoomVersion::V12, Some(target)) => {
            if let Some(object) = placed.as_object_mut() {
                let _previous = object.insert("redacts".to_owned(), json!(target));
            }
            (placed, None)
        }
        (SupportedRoomVersion::V11 | SupportedRoomVersion::V12, None) => (placed, None),
    }
}

/// Sets `key` of `object`, discarding what it replaced.
fn set(object: &mut CanonicalJsonObject, key: &str, value: CanonicalJsonValue) {
    let _previous = object.insert(key.to_owned(), value);
}

/// Hashes and signs `draft` as the server, and names it.
///
/// Returns the signed PDU and its event ID.
fn sign_draft(
    key: &ServerSigningKey,
    version: SupportedRoomVersion,
    draft: &Draft<'_>,
) -> AppResult<(CanonicalJsonObject, String)> {
    let mut pdu = signing::to_canonical_object(&json!({
        "auth_events": draft.auth_events,
        "content": draft.content,
        "depth": draft.depth,
        "origin_server_ts": draft.origin_server_ts,
        "prev_events": draft.prev_events,
        "sender": draft.sender,
        "type": draft.event_type,
    }))
    .map_err(|err| signing_failed(&err))?;
    for (field, value) in [
        ("room_id", draft.room_id),
        ("state_key", draft.state_key),
        ("redacts", draft.redacts),
    ] {
        if let Some(text) = value {
            set(&mut pdu, field, CanonicalJsonValue::String(text.to_owned()));
        }
    }
    signing::hash_and_sign_event(
        &key.server_name,
        &key.keypair,
        &mut pdu,
        &version.room_version_id(),
    )
    .map_err(|err| signing_failed(&err))?;
    let event_id = event_id_for(&pdu, version).map_err(|err| signing_failed(&err))?;
    Ok((pdu, event_id))
}

/// The version of a room this server holds, or `None` when it has no create event of it.
///
/// A stub of a remote invite has none, so this is how "is this room known
/// here?" is asked.
///
/// # Errors
///
/// [`AppError::Internal`] when the room's version is not supported; any
/// database failure arrives as [`AppError::Database`].
pub async fn local_room_version(
    pool: &PgPool,
    room_id: &str,
) -> AppResult<Option<SupportedRoomVersion>> {
    match room_version_of(pool, room_id).await {
        Ok(version) => Ok(Some(version)),
        Err(AppError::NotFoundMessage(_)) => Ok(None),
        Err(other) => Err(other),
    }
}

/// The room's version, from its current `m.room.create` event.
///
/// # Errors
///
/// [`AppError::NotFoundMessage`] when the room has no create event;
/// [`AppError::Internal`] when its version is not supported; any database
/// failure arrives as [`AppError::Database`].
pub async fn room_version_of(pool: &PgPool, room_id: &str) -> AppResult<SupportedRoomVersion> {
    let create = matrix_room_state::current_state_event(pool, room_id, CREATE, "")
        .await?
        .ok_or_else(|| AppError::NotFoundMessage(format!("{room_id} has no create event")))?;
    let version = create
        .json
        .pointer("/content/room_version")
        .and_then(Value::as_str)
        .unwrap_or("1");
    SupportedRoomVersion::parse(version).map_err(|err| {
        AppError::Internal(format!(
            "{room_id} has an unsupported version: {}",
            err.error
        ))
    })
}

/// The `prev_events` for a new event in the room, and the depth they imply.
///
/// These are the forward extremities, newest first, at most
/// [`MAX_PREV_EVENTS`]. Newest is the deepest, then the most recently
/// persisted. An extremity this server has not stored counts as depth 0.
///
/// # Errors
///
/// [`AppError::Internal`] when the room has no forward extremities; any
/// database failure arrives as [`AppError::Database`].
pub async fn choose_prevs(pool: &PgPool, room_id: &str) -> AppResult<Prevs> {
    let extremities = matrix_event::forward_extremities(pool, room_id).await?;
    if extremities.is_empty() {
        return Err(AppError::Internal(format!(
            "{room_id} has no forward extremities"
        )));
    }
    let stored = matrix_event::get_many(pool, &extremities).await?;
    let mut ranked: Vec<(i64, i64, String)> = extremities
        .into_iter()
        .map(|id| {
            let found = stored.iter().find(|event| event.event_id == id);
            (
                found.map_or(0, |event| event.depth),
                found.map_or(0, |event| event.stream_ordering),
                id,
            )
        })
        .collect();
    ranked.sort();
    ranked.reverse();
    ranked.truncate(MAX_PREV_EVENTS);
    let depths: Vec<i64> = ranked.iter().map(|(depth, _, _)| *depth).collect();
    Ok(Prevs {
        ids: ranked.into_iter().map(|(_, _, id)| id).collect(),
        depth: next_depth(&depths),
    })
}

/// Builds the event `request` describes: a complete, signed [`Pdu`].
///
/// The room version comes from the room's current `m.room.create` event.
/// Nothing is stored and no auth rule is checked.
///
/// # Errors
///
/// [`AppError::Internal`] when Matrix is not enabled, the room has no
/// forward extremities, or hashing or signing fails;
/// [`AppError::NotFoundMessage`] when the room has no create event;
/// [`AppError::BadRequest`] when the content is not a JSON object; any
/// database failure arrives as [`AppError::Database`].
pub async fn build_event(
    state: &AppState,
    clock: &dyn EventClock,
    request: &BuildRequest<'_>,
) -> AppResult<Pdu> {
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| AppError::Internal("Matrix is not enabled".to_owned()))?;
    if !request.content.is_object() {
        return Err(AppError::BadRequest(
            "the event content must be a JSON object".to_owned(),
        ));
    }
    let version = room_version_of(&state.db, request.room_id).await?;
    let prevs = choose_prevs(&state.db, request.room_id).await?;
    let auth_events = select_auth_events(
        &state.db,
        request.room_id,
        &AuthSelection {
            version,
            event_type: request.event_type,
            state_key: request.state_key,
            sender: request.sender,
            content: request.content,
        },
    )
    .await?;
    let (content, redacts) = place_redacts(version, request.content, request.redacts);
    let draft = Draft {
        room_id: Some(request.room_id),
        sender: request.sender,
        event_type: request.event_type,
        state_key: request.state_key,
        content,
        redacts,
        prev_events: &prevs.ids,
        auth_events: &auth_events,
        depth: prevs.depth,
        origin_server_ts: clock.now_ms(),
    };
    let (json, event_id) = sign_draft(&matrix.signing_key, version, &draft)?;
    Ok(Pdu {
        event_id,
        room_id: request.room_id.to_owned(),
        version,
        depth: prevs.depth,
        prev_events: prevs.ids,
        auth_events,
        json,
    })
}

/// The content of a create event: `content` with `room_version` set.
///
/// Room version 10 also needs `creator`, which later versions dropped.
fn create_content(
    version: SupportedRoomVersion,
    creator: &str,
    content: &Value,
) -> AppResult<Value> {
    let mut object = content.as_object().cloned().ok_or_else(|| {
        AppError::BadRequest("the create content must be a JSON object".to_owned())
    })?;
    let _replaced_version = object.insert("room_version".to_owned(), json!(version.as_str()));
    if version == SupportedRoomVersion::V10 && !object.contains_key("creator") {
        let _replaced_creator = object.insert("creator".to_owned(), json!(creator));
    }
    Ok(Value::Object(object))
}

/// What [`build_create_event_in`] needs to know about the room to create.
#[derive(Clone, Copy, Debug)]
pub struct CreateRequest<'a> {
    /// The room version.
    pub version: SupportedRoomVersion,
    /// The user ID of the creator, the sender of the event.
    pub creator: &'a str,
    /// The create content, a JSON object, before `room_version` is set.
    pub content: &'a Value,
    /// The room ID to use in v10 and v11; `None` picks a random one.
    ///
    /// v12 ignores it: its room ID is the event's own reference hash.
    pub room_id: Option<&'a str>,
}

/// Builds the `m.room.create` event that starts a new room.
///
/// It has no `prev_events` and no `auth_events`, depth 1 and the state key
/// `""`. `content` gets `room_version` set (and `creator` in v10). In v10 and
/// v11 the room gets a random ID and the event carries it as `room_id`; in v12
/// the event has no `room_id` and the room ID is `!` and the event's own
/// reference hash.
///
/// # Errors
///
/// [`AppError::BadRequest`] when `content` is not a JSON object;
/// [`AppError::Internal`] when hashing or signing fails.
pub fn build_create_event(
    key: &ServerSigningKey,
    clock: &dyn EventClock,
    version: SupportedRoomVersion,
    creator: &str,
    content: &Value,
) -> AppResult<Pdu> {
    build_create_event_in(
        key,
        clock,
        &CreateRequest {
            version,
            creator,
            content,
            room_id: None,
        },
    )
}

/// Builds the `m.room.create` event of a room whose v10 or v11 ID is already chosen.
///
/// Like [`build_create_event`], but the room ID comes from
/// [`CreateRequest::room_id`] when it is set.
///
/// # Errors
///
/// [`AppError::BadRequest`] when the content is not a JSON object;
/// [`AppError::Internal`] when hashing or signing fails.
pub fn build_create_event_in(
    key: &ServerSigningKey,
    clock: &dyn EventClock,
    request: &CreateRequest<'_>,
) -> AppResult<Pdu> {
    let version = request.version;
    let depth = next_depth(&[]);
    let room_id = (!version.creates_room_id_from_hash()).then(|| {
        request
            .room_id
            .map_or_else(|| random_room_id(&key.server_name), str::to_owned)
    });
    let draft = Draft {
        room_id: room_id.as_deref(),
        sender: request.creator,
        event_type: CREATE,
        state_key: Some(""),
        content: create_content(version, request.creator, request.content)?,
        redacts: None,
        prev_events: &[],
        auth_events: &[],
        depth,
        origin_server_ts: clock.now_ms(),
    };
    let (json, event_id) = sign_draft(key, version, &draft)?;
    let room_id = room_id
        .map_or_else(|| version.room_id_for(&key.server_name, &json), Ok)
        .map_err(|err| signing_failed(&err))?;
    Ok(Pdu {
        event_id,
        room_id,
        version,
        depth,
        prev_events: Vec::new(),
        auth_events: Vec::new(),
        json,
    })
}
