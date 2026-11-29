//! Client API ephemeral event endpoints.
//!
//! Will hold typing notifications, read receipts, read markers and presence
//! (`/rooms/{roomId}/typing/{userId}`, `/receipt`, `/read_markers`,
//! `/presence/{userId}/status`).

use axum::Router;

use crate::state::AppState;

/// The ephemeral area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
