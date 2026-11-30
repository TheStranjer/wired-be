//! Client API ephemeral event endpoints.
//!
//! Holds typing notifications (`PUT /rooms/{roomId}/typing/{userId}`); read
//! receipts, read markers and presence (`/receipt`, `/read_markers`,
//! `/presence/{userId}/status`) will join it. The typing state is in
//! [`crate::matrix::ephemeral::typing`].
//!
//! Spec: client-server API, "Typing Notifications". Reference: Synapse's
//! `synapse/rest/client/room.py` (`RoomTypingRestServlet`).

use std::time::Duration;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::put,
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser,
        ephemeral::typing::{self, DEFAULT_TIMEOUT},
        error::MatrixError,
        json::MatrixJson,
        state_handle::MatrixState,
    },
    models::matrix_room_state,
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The message of the 403 for setting another user's typing state.
const OTHER_USER_MESSAGE: &str = "Cannot set another user's typing state";
/// The message of the 403 for a user who is not in the room.
const NOT_IN_ROOM_MESSAGE: &str = "User is not in the room";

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

/// The ephemeral area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v3/rooms/{roomId}/typing/{userId}", put(put_typing))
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

/// `PUT /rooms/{roomId}/typing/{userId}`: starts or stops the caller's typing.
///
/// A user may only set their own state (403 otherwise), and only in a room
/// they are joined to (403). The room's waiting `/sync` requests are woken
/// when the room's typers changed.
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
    if changed {
        typing::wake_rooms(notifier, vec![room_id]);
    }
    Ok(Json(json!({})))
}
