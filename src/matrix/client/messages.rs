//! Client API room history endpoints.
//!
//! Will hold `/rooms/{roomId}/messages`, `/rooms/{roomId}/event/{eventId}`,
//! `/rooms/{roomId}/context/{eventId}` and `/timestamp_to_event`.

use axum::Router;

use crate::state::AppState;

/// The messages area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
