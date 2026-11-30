//! Client API room membership endpoints.
//!
//! Holds `POST /v3/rooms/{roomId}/leave`, which also rejects invites to rooms
//! this server is not in. Will hold `/join`,
//! `/rooms/{roomId}/join`, `invite`, `forget`, `kick`, `ban`, `unban` and
//! `knock`.

mod leave;

use axum::{Router, routing::post};

use crate::state::AppState;

/// The membership area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v3/rooms/{room_id}/leave", post(leave::leave))
}
