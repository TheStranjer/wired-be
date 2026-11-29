//! Federation event and state retrieval endpoints.
//!
//! Will hold `/v1/event/{eventId}`, `/v1/state/{roomId}`,
//! `/v1/state_ids/{roomId}` and `/v1/event_auth/{roomId}/{eventId}`.

use axum::Router;

use crate::state::AppState;

/// The events area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
