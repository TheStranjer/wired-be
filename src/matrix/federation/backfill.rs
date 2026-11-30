//! Federation history gap-filling endpoints.
//!
//! Will hold `/v1/backfill/{roomId}` and `/v1/timestamp_to_event/{roomId}`
//! (`/v1/get_missing_events/{roomId}` lives with the events endpoints).

use axum::Router;

use crate::state::AppState;

/// The backfill area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
