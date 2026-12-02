//! `PUT /v3/rooms/{roomId}/redact/{eventId}/{txnId}`: redact an event.
//!
//! The handler builds an `m.room.redaction` event naming the target (in
//! `content.redacts` in room versions 11 and up, top-level `redacts` in 10;
//! the builder places it), with the optional `reason` in the content, and
//! persists it. The persist pipeline then marks the target `redacted_by`, or
//! holds the redaction until the target arrives (see
//! [`crate::matrix::events::redaction`]). The answer is `{"event_id"}` of the
//! redaction.
//!
//! A retry with the same transaction ID, by the same device, answers with the
//! first request's event and sends nothing.
//!
//! Refused before anything is built, as Synapse does: a caller not in the room
//! (403), a target in another room (400), the create event (403), and, for a
//! caller without the room's `redact` power level, anyone's event but their
//! own (403, or 404 when the target is not known). A redaction the pipeline
//! rejects is 403 with its reason. A suspended caller may redact only their
//! own events; any other target is 403 `M_USER_SUSPENDED`. Counts against the
//! message bucket.

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    routing::put,
};
use chrono::Utc;
use ruma::OwnedEventId;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{
        auth::{MatrixUser, deny_if_suspended},
        error::MatrixError,
        events::{
            builder::{BuildRequest, build_event},
            check::Verdict,
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
            redaction::{self as rules, REDACTION},
        },
        rate_limit::{MATRIX_MESSAGE, matrix_rate_limit},
    },
    models::{
        matrix_event,
        matrix_event_txn::{self, NewTxn, redact_scope},
        matrix_room_state,
    },
    state::AppState,
};

/// The request body: everything is optional.
#[derive(Debug, Default, Deserialize)]
struct RedactBody {
    /// Why the event is redacted.
    reason: Option<String>,
}

/// The redaction endpoint's routes.
///
/// `state` is handed to the rate limiter.
pub(super) fn router(state: &AppState) -> Router<AppState> {
    Router::new().route(
        "/v3/rooms/{room_id}/redact/{event_id}/{txn_id}",
        put(redact).layer(matrix_rate_limit(state, MATRIX_MESSAGE)),
    )
}

/// The body of the request; an empty body is `{}`.
fn parse_body(bytes: &Bytes) -> Result<RedactBody, MatrixError> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(RedactBody::default());
    }
    let value: Value = serde_json::from_slice(bytes)
        .map_err(|err| MatrixError::not_json(&format!("Content not JSON: {err}")))?;
    serde_json::from_value(value)
        .map_err(|err| MatrixError::bad_json(&format!("Invalid JSON body: {err}")))
}

/// The response body for the redaction event `event_id`.
fn answer(event_id: &str) -> Json<Value> {
    Json(json!({ "event_id": event_id }))
}

/// Refuses a request the caller may not make, before an event is built.
async fn check_allowed(
    state: &AppState,
    room_id: &str,
    user_id: &str,
    target_id: &str,
) -> Result<(), MatrixError> {
    if !matrix_room_state::is_joined(&state.db, room_id, user_id).await? {
        return Err(MatrixError::forbidden("You are not in this room"));
    }
    let target = matrix_event::get(&state.db, target_id).await?;
    if let Some(known) = &target {
        if known.room_id != room_id {
            return Err(MatrixError::invalid_param(
                "Cannot redact event from a different room",
            ));
        }
        if rules::is_protected(&known.kind) {
            return Err(MatrixError::forbidden(
                "Redacting create events is not permitted",
            ));
        }
    }
    let levels =
        matrix_room_state::current_state_event(&state.db, room_id, rules::POWER_LEVELS, "").await?;
    let content = levels.as_ref().and_then(|event| event.json.get("content"));
    if rules::can_redact_others(&state.db, room_id, user_id, content).await? {
        return Ok(());
    }
    match target {
        None => Err(MatrixError::not_found(&format!(
            "Could not find event {target_id}"
        ))),
        Some(known) if known.sender == user_id => Ok(()),
        Some(_) => Err(MatrixError::forbidden(
            "You don't have permission to redact events",
        )),
    }
}

/// Refuses a suspended caller's redaction of anyone's event but their own.
async fn check_suspended(
    state: &AppState,
    caller: &MatrixUser,
    target_id: &str,
) -> Result<(), MatrixError> {
    if !caller.suspended {
        return Ok(());
    }
    let target = matrix_event::get(&state.db, target_id).await?;
    if target.is_some_and(|known| known.sender == caller.user_id.as_str()) {
        return Ok(());
    }
    deny_if_suspended(caller)
}

/// Builds and persists the redaction of `target_id`; returns its event ID.
async fn send_redaction(
    state: &AppState,
    caller: &MatrixUser,
    room_id: &str,
    target_id: &str,
    body: &RedactBody,
) -> Result<String, MatrixError> {
    let content = body
        .reason
        .as_ref()
        .map_or_else(|| json!({}), |reason| json!({ "reason": reason }));
    let pdu = build_event(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id,
            sender: caller.user_id.as_str(),
            event_type: REDACTION,
            state_key: None,
            content: &content,
            redacts: Some(target_id),
        },
    )
    .await?;
    let outcome = persist_event(state, pdu.version, &pdu, PersistOptions::default()).await?;
    match outcome {
        PersistOutcome::Persisted {
            event_id,
            verdict: Verdict::Accepted,
            ..
        } => Ok(event_id),
        PersistOutcome::Persisted {
            verdict: Verdict::Rejected { reason } | Verdict::SoftFailed { reason },
            ..
        } => Err(MatrixError::forbidden(&format!(
            "You don't have permission to redact events: {reason}"
        ))),
        PersistOutcome::AlreadyKnown => Ok(pdu.event_id),
    }
}

/// `PUT /v3/rooms/{roomId}/redact/{eventId}/{txnId}`.
async fn redact(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, target_id, txn_id)): Path<(String, String, String)>,
    bytes: Bytes,
) -> Result<Json<Value>, MatrixError> {
    let body = parse_body(&bytes)?;
    let user = caller.user_id.as_str();
    let device = caller.device_id.as_str();
    let scope = redact_scope(&room_id, &target_id);
    if let Some(first) = matrix_event_txn::get(&state.db, user, device, &scope, &txn_id).await? {
        return Ok(answer(&first));
    }
    if OwnedEventId::try_from(target_id.as_str()).is_err() {
        return Err(MatrixError::invalid_param(&format!(
            "Invalid event ID {target_id}"
        )));
    }
    check_suspended(&state, &caller, &target_id).await?;
    check_allowed(&state, &room_id, user, &target_id).await?;
    let sent = send_redaction(&state, &caller, &room_id, &target_id, &body).await?;
    let txn = NewTxn {
        user_id: user,
        device_id: device,
        txn_id: &txn_id,
        event_id: &sent,
        inserted_at: Utc::now(),
        scope: &scope,
    };
    if matrix_event_txn::insert(&state.db, &txn).await? {
        return Ok(answer(&sent));
    }
    let first = matrix_event_txn::get(&state.db, user, device, &scope, &txn_id).await?;
    Ok(answer(first.as_deref().unwrap_or(&sent)))
}

#[cfg(test)]
mod tests;
