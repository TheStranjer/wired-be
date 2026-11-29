//! Client API reporting endpoints.
//!
//! Will hold `/rooms/{roomId}/report/{eventId}` and `/rooms/{roomId}/report`.

use axum::Router;

use crate::state::AppState;

/// The reports area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
