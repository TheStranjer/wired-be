//! `POST /v3/rooms/{roomId}/leave`: leaving a room, rejecting an invite or rescinding a knock.
//!
//! A room this server holds is left with an `m.room.member` event built and
//! persisted like any other. An invite to, or a knock on, a room this server
//! is not in has no state to build an event from, so it is ended through the
//! inviting (or knock-taking) server, or here alone when that server cannot
//! be reached (see [`reject_remote_invite`] and [`rescind_remote_knock`]).
//! An invite another server sent is rejected that way too when this server's
//! copy of the room cannot be trusted: no local user is joined, the state is
//! partial or the invite is still an outlier (see the `residency` submodule).
//!
//! Either way the call is idempotent: leaving a room already left answers `{}`.

use axum::{
    Json,
    extract::{Path, State},
};
use serde_json::{Map, Value, json};

use super::{Change, reason_of, residency::invite_to_reject_remotely};
use crate::{
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::{
            builder::{BuildRequest, build_event, local_room_version},
            check::Verdict,
            clock::{EventClock, SystemEventClock},
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        federation::leaves::reject::{reject_remote_invite, rescind_remote_knock},
        json::MatrixJsonOrEmpty,
        server_notices::cannot_leave,
    },
    models::{
        matrix_invite_room_state,
        matrix_knock_room_state::{self, RemoteKnock},
        matrix_room_state, matrix_server_notice_room,
    },
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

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
    let change = Change {
        room_id: &room_id,
        sender: caller.user_id.as_str(),
        target: caller.user_id.as_str(),
        reason: reason.as_deref(),
    };
    leave_room(&state, &SystemEventClock, &caller, &change, Map::new()).await?;
    Ok(Json(json!({})))
}

/// Has the caller leave `change.room_id`, or reject its invite.
///
/// The `extra` fields go into the leave event's content, and `clock` stamps the
/// event this server builds.
///
/// # Errors
///
/// As [`leave`].
pub(in crate::matrix::client) async fn leave_room(
    state: &AppState,
    clock: &dyn EventClock,
    caller: &MatrixUser,
    change: &Change<'_>,
    extra: Map<String, Value>,
) -> Result<(), MatrixError> {
    let user_id = caller.user_id.as_str();
    let room_id = change.room_id;
    if let Some(invite) = invite_to_reject_remotely(state, room_id, user_id).await? {
        reject_remote_invite(state, &invite, change.reason).await?;
    } else if local_room_version(&state.db, room_id).await?.is_some() {
        refuse_notice_invite_reject(state, caller, room_id).await?;
        leave_known_room(state, clock, change, extra).await?;
    } else if let Some(knock) = current_remote_knock(state, room_id, user_id).await? {
        rescind_remote_knock(state, &knock, change.reason).await?;
    } else {
        let membership = matrix_room_state::membership_of(&state.db, room_id, user_id).await?;
        if membership.is_none_or(|row| row.membership != "leave") {
            return Err(MatrixError::not_found("Not a known room"));
        }
    }
    Ok(())
}

/// The stored knock on a room on another server, while the user's membership is still `knock`.
pub(super) async fn current_remote_knock(
    state: &AppState,
    room_id: &str,
    user_id: &str,
) -> Result<Option<RemoteKnock>, MatrixError> {
    let membership = matrix_room_state::membership_of(&state.db, room_id, user_id).await?;
    if membership.is_none_or(|row| row.membership != "knock") {
        return Ok(None);
    }
    Ok(matrix_knock_room_state::get(&state.db, room_id, user_id).await?)
}

/// The content of a leave event: the `extra` fields, the membership and the reason.
fn leave_content(reason: Option<&str>, mut extra: Map<String, Value>) -> Value {
    let _membership = extra.insert("membership".to_owned(), json!("leave"));
    if let Some(text) = reason {
        let _reason = extra.insert("reason".to_owned(), json!(text));
    }
    Value::Object(extra)
}

/// Leaves a room this server holds, with a leave event of its own.
async fn leave_known_room(
    state: &AppState,
    clock: &dyn EventClock,
    change: &Change<'_>,
    extra: Map<String, Value>,
) -> Result<(), MatrixError> {
    let (room_id, user_id) = (change.room_id, change.sender);
    let membership = matrix_room_state::membership_of(&state.db, room_id, user_id).await?;
    match membership.as_ref().map(|row| row.membership.as_str()) {
        Some("join" | "invite" | "knock") => {}
        Some("leave") => return Ok(()),
        Some(_) => return Err(MatrixError::forbidden("You are banned from this room")),
        None => return Err(MatrixError::not_found("You are not in this room")),
    }
    let content = leave_content(change.reason, extra);
    let pdu = build_event(
        state,
        clock,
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
    matrix_knock_room_state::delete(&state.db, room_id, user_id)
        .await
        .map(drop)?;
    Ok(())
}
