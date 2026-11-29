//! Client API ephemeral event endpoints.
//!
//! Holds presence (`/presence/{userId}/status`). Typing notifications, read
//! receipts and read markers (`/rooms/{roomId}/typing/{userId}`, `/receipt`,
//! `/read_markers`) will join it.
//!
//! Spec: `../matrix-spec/data/api/client-server/presence.yaml` and
//! `../matrix-spec/content/client-server-api/modules/presence.md`.

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::get,
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{
        auth::MatrixUser,
        ephemeral::presence::{Presence, PresenceState},
        error::MatrixError,
        json::MatrixJson,
    },
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The message of the `M_FORBIDDEN` answer to reading presence one may not see.
const CANNOT_SEE_MESSAGE: &str = "You are not allowed to see their presence.";
/// The message of the `M_FORBIDDEN` answer to setting another user's presence.
const CANNOT_SET_MESSAGE: &str = "You are not allowed to set another user's presence state.";
/// The message of the `M_INVALID_PARAM` answer to a presence state that is not one.
const INVALID_STATE_MESSAGE: &str = "Invalid presence state";

/// The body of `PUT /presence/{userId}/status`.
#[derive(Debug, Deserialize)]
struct SetPresenceBody {
    /// The new state: `online`, `unavailable` or `offline`.
    presence: String,
    /// The status message; absent keeps the old one and empty clears it.
    #[serde(default)]
    status_msg: Option<String>,
}

/// The ephemeral area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route(
        "/v3/presence/{user_id}/status",
        get(get_status).put(put_status),
    )
}

/// The presence component of `state`, which a mounted Matrix router always has.
fn presence_of(state: &AppState) -> Result<Presence<'_>, MatrixError> {
    Presence::from_state(state)
        .ok_or_else(|| MatrixError::unknown("Matrix is not enabled on this server"))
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
