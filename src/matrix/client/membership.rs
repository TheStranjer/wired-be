//! Client API room membership endpoints.
//!
//! Holds joining (`/rooms/{roomId}/join` and `/join/{roomIdOrAlias}`),
//! `/rooms/{roomId}/leave`, `/rooms/{roomId}/forget` and `/joined_rooms`.
//! Will hold `invite`, `kick`, `ban`, `unban` and `knock`.
//!
//! A membership change is an `m.room.member` state event whose state key is
//! the user, built with `build_event` and stored with `persist_event`, so the
//! auth rules (join rules, bans, invites) decide it; a refusal is 403
//! `M_FORBIDDEN` with the rule's reason. Joins count against the join bucket,
//! [`MATRIX_JOIN`]. Forgetting a room sets `forgotten` on the user's
//! membership row, which hides the room from the user's room lists until a
//! new member event for the user arrives.
//!
//! Spec: client-server API, "Joining rooms", "Leaving rooms" and
//! "Listing joined rooms".

mod join;
mod leave;
#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::{
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::{
            builder::{BuildRequest, build_event, room_version_of},
            check::Verdict,
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        rate_limit::{MATRIX_JOIN, matrix_rate_limit},
    },
    models::matrix_room_state,
    state::AppState,
};

/// The message of the 404 for a room the user has no membership record of.
const NOT_A_KNOWN_ROOM_MESSAGE: &str = "Not a known room";
/// The message of the 403 for forgetting a room the user has not left.
const NOT_LEFT_MESSAGE: &str = "You must leave the room before forgetting it";

/// The membership area's routes.
///
/// `state` is handed to the rate limiter of the join routes.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/v3/rooms/{room_id}/join",
            post(join::join_by_room_id).layer(matrix_rate_limit(state, MATRIX_JOIN)),
        )
        .route(
            "/v3/join/{room_id_or_alias}",
            post(join::join_by_id_or_alias).layer(matrix_rate_limit(state, MATRIX_JOIN)),
        )
        .route("/v3/rooms/{room_id}/leave", post(leave::leave))
        .route("/v3/rooms/{room_id}/forget", post(forget))
        .route("/v3/joined_rooms", get(joined_rooms))
}

/// Sends an `m.room.member` event for `user_id`, sent by `user_id`, and stores it.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` with the reason when the auth rules reject or soft-fail
/// the event; 404 `M_NOT_FOUND` for a room without a create event; 500
/// `M_UNKNOWN` for a server fault or an event that was stored already.
async fn send_membership(
    state: &AppState,
    room_id: &str,
    user_id: &str,
    content: &Value,
) -> Result<(), MatrixError> {
    let version = room_version_of(&state.db, room_id).await?;
    let pdu = build_event(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id,
            sender: user_id,
            event_type: "m.room.member",
            state_key: Some(user_id),
            content,
            redacts: None,
        },
    )
    .await?;
    match persist_event(state, version, &pdu, PersistOptions::default()).await? {
        PersistOutcome::Persisted {
            verdict: Verdict::Accepted,
            ..
        } => Ok(()),
        PersistOutcome::Persisted {
            verdict: Verdict::Rejected { reason } | Verdict::SoftFailed { reason },
            ..
        } => Err(MatrixError::forbidden(&reason)),
        PersistOutcome::AlreadyKnown => Err(MatrixError::unknown(
            "The membership event was stored already",
        )),
    }
}

/// `POST /v3/rooms/{roomId}/forget`: hides a room the caller has left.
///
/// 404 `M_NOT_FOUND` when the caller has no membership record of the room;
/// 403 `M_FORBIDDEN` when the caller has not left it (joined, invited or knocking).
async fn forget(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let user_id = caller.user_id.as_str();
    if matrix_room_state::membership_of(&state.db, &room_id, user_id)
        .await?
        .is_none()
    {
        return Err(MatrixError::not_found(NOT_A_KNOWN_ROOM_MESSAGE));
    }
    if !matrix_room_state::forget_room(&state.db, &room_id, user_id).await? {
        return Err(MatrixError::forbidden(NOT_LEFT_MESSAGE));
    }
    Ok(Json(json!({})))
}

/// `GET /v3/joined_rooms`: the IDs of the rooms the caller is joined to.
async fn joined_rooms(
    State(state): State<AppState>,
    caller: MatrixUser,
) -> Result<Json<Value>, MatrixError> {
    let rooms =
        matrix_room_state::rooms_for_user(&state.db, caller.user_id.as_str(), "join").await?;
    Ok(Json(json!({ "joined_rooms": rooms })))
}
