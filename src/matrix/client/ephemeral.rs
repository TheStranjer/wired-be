//! Client API ephemeral event endpoints.
//!
//! Holds presence (`/presence/{userId}/status`), typing notifications
//! (`PUT /rooms/{roomId}/typing/{userId}`), read receipts and read markers
//! (`/rooms/{roomId}/receipt/{receiptType}/{eventId}`, `/rooms/{roomId}/read_markers`).
//! The typing state is in [`crate::matrix::ephemeral::typing`] and the receipt logic
//! in [`crate::matrix::ephemeral::receipts`].
//!
//! Spec: `../matrix-spec/data/api/client-server/presence.yaml`,
//! `../matrix-spec/content/client-server-api/modules/presence.md`, the
//! "Typing Notifications" module, `receipts.yaml`, `read_markers.yaml` and
//! `modules/receipts.md`, `read_markers.md`. Reference: Synapse's
//! `synapse/rest/client/room.py` (`RoomTypingRestServlet`).

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post, put},
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        appservice,
        auth::MatrixUser,
        ephemeral::{
            presence::{Presence, PresenceState},
            receipts::{self, ReadMarkers, ReceiptRequest},
            typing::{self, DEFAULT_TIMEOUT},
        },
        error::MatrixError,
        json::MatrixJson,
        state_handle::MatrixState,
    },
    models::matrix_room_state,
    state::AppState,
};

#[cfg(test)]
mod tests;
#[cfg(test)]
mod typing_tests;

/// The message of the `M_FORBIDDEN` answer to reading presence one may not see.
const CANNOT_SEE_MESSAGE: &str = "You are not allowed to see their presence.";
/// The message of the `M_FORBIDDEN` answer to setting another user's presence.
const CANNOT_SET_MESSAGE: &str = "You are not allowed to set another user's presence state.";
/// The message of the `M_INVALID_PARAM` answer to a presence state that is not one.
const INVALID_STATE_MESSAGE: &str = "Invalid presence state";
/// The message of the 403 for setting another user's typing state.
const OTHER_USER_MESSAGE: &str = "Cannot set another user's typing state";
/// The message of the 403 for a user who is not in the room.
const NOT_IN_ROOM_MESSAGE: &str = "User is not in the room";

/// The body of `PUT /presence/{userId}/status`.
#[derive(Debug, Deserialize)]
struct SetPresenceBody {
    /// The new state: `online`, `unavailable` or `offline`.
    presence: String,
    /// The status message; absent keeps the old one and empty clears it.
    #[serde(default)]
    status_msg: Option<String>,
}

/// The body of `PUT /rooms/{roomId}/typing/{userId}`.
#[derive(Debug, Deserialize)]
struct TypingBody {
    /// Whether the user is typing.
    typing: bool,
    /// How long to mark the user typing, in milliseconds; 30 seconds when absent.
    ///
    /// Only read when `typing` is `true`, and capped at 30 seconds.
    timeout: Option<u64>,
}

/// The body of `POST /rooms/{roomId}/receipt/{receiptType}/{eventId}`.
#[derive(Debug, Default, Deserialize)]
struct ReceiptBody {
    /// The thread the receipt is for: `main` or a thread root's event ID.
    #[serde(default)]
    thread_id: Option<String>,
}

/// The ephemeral area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v3/presence/{user_id}/status",
            get(get_status).put(put_status),
        )
        .route("/v3/rooms/{roomId}/typing/{userId}", put(put_typing))
        .route(
            "/v3/rooms/{room_id}/receipt/{receipt_type}/{event_id}",
            post(post_receipt),
        )
        .route("/v3/rooms/{room_id}/read_markers", post(post_read_markers))
}

/// The presence component of `state`, which a mounted Matrix router always has.
fn presence_of(state: &AppState) -> Result<Presence<'_>, MatrixError> {
    Presence::from_state(state)
        .ok_or_else(|| MatrixError::unknown("Matrix is not enabled on this server"))
}

/// The Matrix state, which a mounted client router always has.
fn matrix_of(state: &AppState) -> Result<&MatrixState, MatrixError> {
    state
        .matrix
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Matrix is not enabled on this server"))
}

/// A database failure in a handler: a 500 `M_UNKNOWN` whose cause is only logged.
fn database_error(err: sqlx::Error) -> MatrixError {
    MatrixError::from(AppError::from(err))
}

/// `GET /presence/{userId}/status`: the presence of the caller or of a user they share a room with.
///
/// With presence off the answer is `offline` for everyone.
async fn get_status(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let presence = presence_of(&state)?;
    if !presence.enabled() {
        return Ok(Json(json!({ "presence": PresenceState::Offline.as_str() })));
    }
    if !presence.can_see(caller.user_id.as_str(), &user_id).await? {
        return Err(MatrixError::forbidden(CANNOT_SEE_MESSAGE));
    }
    Ok(Json(presence.content_of(&user_id, Utc::now()).await?))
}

/// `PUT /presence/{userId}/status`: sets the caller's own presence.
///
/// With presence off the request is accepted and ignored.
async fn put_status(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(user_id): Path<String>,
    MatrixJson(body): MatrixJson<SetPresenceBody>,
) -> Result<Json<Value>, MatrixError> {
    let presence = presence_of(&state)?;
    if user_id != caller.user_id.as_str() {
        return Err(MatrixError::forbidden(CANNOT_SET_MESSAGE));
    }
    if presence.enabled() {
        let wanted = PresenceState::from_name(&body.presence)
            .ok_or_else(|| MatrixError::invalid_param(INVALID_STATE_MESSAGE))?;
        presence
            .set_state(&user_id, wanted, body.status_msg.as_deref(), Utc::now())
            .await?;
    }
    Ok(Json(json!({})))
}

/// `PUT /rooms/{roomId}/typing/{userId}`: starts or stops the caller's typing.
///
/// A user may only set their own state (403 otherwise), and only in a room
/// they are joined to (403). The room's waiting `/sync` requests are woken
/// when the room's typers changed, and the other servers in the room are sent
/// an `m.typing` EDU.
async fn put_typing(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, user_id)): Path<(String, String)>,
    MatrixJson(body): MatrixJson<TypingBody>,
) -> Result<Json<Value>, MatrixError> {
    if user_id != caller.user_id.as_str() {
        return Err(MatrixError::forbidden(OTHER_USER_MESSAGE));
    }
    if !matrix_room_state::is_joined(&state.db, &room_id, &user_id).await? {
        return Err(MatrixError::forbidden(NOT_IN_ROOM_MESSAGE));
    }
    let notifier = &matrix_of(&state)?.notifier;
    let now = Utc::now();
    let outcome = if body.typing {
        let timeout = body.timeout.map_or(DEFAULT_TIMEOUT, Duration::from_millis);
        typing::start_typing(&state.db, &room_id, &user_id, timeout, now).await
    } else {
        typing::stop_typing(&state.db, &room_id, &user_id, now).await
    };
    let changed = outcome.map_err(database_error)?;
    if body.typing || changed {
        typing::on_typing_changed(&state, &room_id, &user_id, body.typing).await;
    }
    if changed {
        appservice::ephemeral::typing_changed(&state, &room_id).await;
        typing::wake_rooms(notifier, vec![room_id]);
    }
    Ok(Json(json!({})))
}

/// `POST /v3/rooms/{roomId}/receipt/{receiptType}/{eventId}`: sets one receipt.
async fn post_receipt(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, receipt_type, event_id)): Path<(String, String, String)>,
    MatrixJson(body): MatrixJson<ReceiptBody>,
) -> Result<Json<Value>, MatrixError> {
    let request = ReceiptRequest {
        room_id: &room_id,
        user_id: caller.user_id.as_str(),
        receipt_type: &receipt_type,
        event_id: &event_id,
        thread_id: body.thread_id.as_deref(),
    };
    receipts::set_receipt(&state, &request).await?;
    Ok(Json(json!({})))
}

/// `POST /v3/rooms/{roomId}/read_markers`: sets the fully-read marker and receipts.
async fn post_read_markers(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    MatrixJson(markers): MatrixJson<ReadMarkers>,
) -> Result<Json<Value>, MatrixError> {
    receipts::set_read_markers(&state, &room_id, caller.user_id.as_str(), &markers).await?;
    Ok(Json(json!({})))
}
