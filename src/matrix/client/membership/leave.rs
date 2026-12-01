//! `POST /v3/rooms/{roomId}/leave`: leaving a room, or rejecting an invite.
//!
//! A room this server holds is left with an `m.room.member` event built and
//! persisted like any other. An invite to a room this server is not in has no
//! state to build an event from, so it is rejected through the inviting
//! server, or here alone when that server cannot be reached (see
//! [`reject_remote_invite`]).
//!
//! Either way the call is idempotent: leaving a room already left answers `{}`.

use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Map, Value, json};

use crate::{
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::{
            builder::{BuildRequest, build_event, local_room_version},
            check::Verdict,
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        federation::leaves::reject::reject_remote_invite,
        json::MatrixJsonOrEmpty,
        server_notices::cannot_leave,
    },
    models::{matrix_invite_room_state, matrix_room_state, matrix_server_notice_room},
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// The optional `reason` of a leave request body.
///
/// An empty body is a leave without a reason.
fn reason_of(body: &Map<String, Value>) -> Result<Option<String>, MatrixError> {
    match body.get("reason") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(MatrixError::bad_json("`reason` must be a string")),
    }
}

/// Refuses the rejection of an invite to the caller's server-notices room.
///
/// Leaving that room after joining it is allowed, and so is leaving any other.
///
/// # Errors
///
/// 403 `M_CANNOT_LEAVE_SERVER_NOTICE_ROOM` while the caller is invited to their notices room.
async fn refuse_notice_invite_reject(
    state: &AppState,
    caller: &MatrixUser,
    room_id: &str,
) -> Result<(), MatrixError> {
    if !matrix_server_notice_room::is_notice_room(&state.db, caller.user.id, room_id).await? {
        return Ok(());
    }
    let membership =
        matrix_room_state::membership_of(&state.db, room_id, caller.user_id.as_str()).await?;
    if membership.is_some_and(|row| row.membership == "invite") {
        return Err(cannot_leave());
    }
    Ok(())
}

/// `POST /v3/rooms/{roomId}/leave`: the caller leaves the room or rejects its invite.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` for a room the caller has no part in, 403
/// `M_FORBIDDEN` when the caller is banned or the room's rules refuse the leave.
pub(super) async fn leave(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    MatrixJsonOrEmpty(body): MatrixJsonOrEmpty<Map<String, Value>>,
) -> Result<Json<Value>, MatrixError> {
    let reason = reason_of(&body)?;
    let user_id = caller.user_id.as_str();
    if local_room_version(&state.db, &room_id).await?.is_some() {
        refuse_notice_invite_reject(&state, &caller, &room_id).await?;
        leave_known_room(&state, &room_id, user_id, reason.as_deref()).await?;
    } else if let Some(invite) = matrix_invite_room_state::get(&state.db, &room_id, user_id).await?
    {
        reject_remote_invite(&state, &invite).await?;
    } else {
        let membership = matrix_room_state::membership_of(&state.db, &room_id, user_id).await?;
        if membership.is_none_or(|row| row.membership != "leave") {
            return Err(MatrixError::not_found("Not a known room"));
        }
    }
    Ok(Json(json!({})))
}

/// Leaves a room this server holds, with a leave event of its own.
async fn leave_known_room(
    state: &AppState,
    room_id: &str,
    user_id: &str,
    reason: Option<&str>,
) -> Result<(), MatrixError> {
    let membership = matrix_room_state::membership_of(&state.db, room_id, user_id).await?;
    match membership.as_ref().map(|row| row.membership.as_str()) {
        Some("join" | "invite" | "knock") => {}
        Some("leave") => return Ok(()),
        Some(_) => return Err(MatrixError::forbidden("You are banned from this room")),
        None => return Err(MatrixError::not_found("You are not in this room")),
    }
    let content = reason.map_or_else(
        || json!({"membership": "leave"}),
        |text| json!({"membership": "leave", "reason": text}),
    );
    let pdu = build_event(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id,
            sender: user_id,
            event_type: MEMBER,
            state_key: Some(user_id),
            content: &content,
            redacts: None,
        },
    )
    .await?;
    let outcome = persist_event(state, pdu.version, &pdu, PersistOptions::default()).await?;
    if let PersistOutcome::Persisted {
        verdict: Verdict::Rejected { reason: refusal },
        ..
    } = outcome
    {
        return Err(MatrixError::forbidden(&refusal));
    }
    matrix_invite_room_state::delete(&state.db, room_id, user_id)
        .await
        .map(drop)?;
    Ok(())
}
