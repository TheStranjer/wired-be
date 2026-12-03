//! `PUT /v3/rooms/{roomId}/state/{eventType}/{stateKey}`: set one state event.

use axum::{
    Json,
    extract::{Path, RawQuery, State},
};
use serde_json::{Map, Value, json};

use super::{MEMBER, NOT_IN_ROOM_MESSAGE, Slot, guard, member};
use crate::{
    matrix::{
        auth::{MatrixUser, deny_if_suspended},
        client::{
            content::check_object_numbers,
            send::{build_checked, request_clock},
        },
        error::MatrixError,
        events::{
            builder::BuildRequest,
            check::Verdict,
            clock::EventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        json::MatrixJson,
    },
    models::{matrix_event::MatrixEvent, matrix_room_state},
    state::AppState,
};

/// The member content fields that make up a profile.
const PROFILE_FIELDS: [&str; 2] = ["displayname", "avatar_url"];

/// The `membership` of a member event's `content`.
fn membership_in(content: &Value) -> Option<&str> {
    content.get("membership").and_then(Value::as_str)
}

/// The fields of a member event's `content` that are not profile fields.
fn without_profile(content: &Value) -> Map<String, Value> {
    content
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(key, _)| !PROFILE_FIELDS.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

/// Whether setting `content` as `slot`'s event is a user changing only their own profile.
///
/// The slot must be the sender's own, and the content must keep the current
/// `join` membership and every other field unchanged.
fn is_own_profile_change(
    sender: &str,
    slot: &Slot<'_>,
    content: &Value,
    current: Option<&MatrixEvent>,
) -> bool {
    let Some(existing) = current.and_then(|event| event.json.get("content")) else {
        return false;
    };
    slot.state_key == sender
        && membership_in(content) == Some("join")
        && membership_in(existing) == Some("join")
        && without_profile(content) == without_profile(existing)
}

/// Whether `event` is `sender`'s state event with exactly `content`.
fn is_duplicate(event: &MatrixEvent, sender: &str, content: &Value) -> bool {
    event.sender == sender && event.json.get("content") == Some(content)
}

/// The answer `{event_id}`.
fn answer(event_id: &str) -> Json<Value> {
    Json(json!({ "event_id": event_id }))
}

/// Sets the state event of `slot` to `content` as the caller, stamped by `clock`.
async fn send_state(
    state: &AppState,
    clock: &dyn EventClock,
    caller: &MatrixUser,
    slot: &Slot<'_>,
    content: Map<String, Value>,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(caller)?;
    check_object_numbers(&content)?;
    let sender = caller.user_id.as_str();
    let content = Value::Object(content);
    let current =
        matrix_room_state::current_state_event(&state.db, slot.room_id, slot.kind, slot.state_key)
            .await?;
    if slot.kind == MEMBER && !is_own_profile_change(sender, slot, &content, current.as_ref()) {
        let body = content.as_object().cloned().unwrap_or_default();
        let event_id = member::change_membership(state, clock, caller, slot, &body).await?;
        return Ok(answer(&event_id));
    }
    if !matrix_room_state::is_joined(&state.db, slot.room_id, sender).await? {
        return Err(MatrixError::forbidden(NOT_IN_ROOM_MESSAGE));
    }
    guard::check_content(state, slot, &content).await?;
    let unchanged = current
        .as_ref()
        .filter(|event| is_duplicate(event, sender, &content));
    if let Some(event) = unchanged {
        return Ok(answer(&event.event_id));
    }
    let pdu = build_checked(
        state,
        clock,
        &BuildRequest {
            room_id: slot.room_id,
            sender,
            event_type: slot.kind,
            state_key: Some(slot.state_key),
            content: &content,
            redacts: None,
        },
    )
    .await?;
    let outcome = persist_event(state, pdu.version, &pdu, PersistOptions::default()).await?;
    match outcome {
        PersistOutcome::AlreadyKnown
        | PersistOutcome::Persisted {
            verdict: Verdict::Accepted,
            ..
        } => Ok(answer(&pdu.event_id)),
        PersistOutcome::Persisted {
            verdict: Verdict::Rejected { reason } | Verdict::SoftFailed { reason },
            ..
        } => Err(MatrixError::forbidden(&format!(
            "You are not allowed to send this event: {reason}"
        ))),
    }
}

/// `PUT /v3/rooms/{roomId}/state/{eventType}/{stateKey}`: sets a state event.
pub(super) async fn put_keyed(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, kind, state_key)): Path<(String, String, String)>,
    RawQuery(query): RawQuery,
    MatrixJson(content): MatrixJson<Map<String, Value>>,
) -> Result<Json<Value>, MatrixError> {
    let slot = Slot {
        room_id: &room_id,
        kind: &kind,
        state_key: &state_key,
    };
    let clock = request_clock(&caller, query.as_deref())?;
    send_state(&state, &clock, &caller, &slot, content).await
}

/// `PUT /v3/rooms/{roomId}/state/{eventType}`: sets the state event with the empty key.
pub(super) async fn put_empty_key(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, kind)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    MatrixJson(content): MatrixJson<Map<String, Value>>,
) -> Result<Json<Value>, MatrixError> {
    let slot = Slot {
        room_id: &room_id,
        kind: &kind,
        state_key: "",
    };
    let clock = request_clock(&caller, query.as_deref())?;
    send_state(&state, &clock, &caller, &slot, content).await
}
