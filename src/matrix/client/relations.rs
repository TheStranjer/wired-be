//! Client API event relation endpoints.
//!
//! Will hold `/rooms/{roomId}/relations/{eventId}` and the thread listing
//! (`/rooms/{roomId}/threads`).

use axum::Router;

use crate::state::AppState;

/// The relations area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
