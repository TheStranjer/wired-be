//! Federation history gap-filling endpoints.
//!
//! Will hold `/v1/backfill/{roomId}`, `/v1/get_missing_events/{roomId}` and
//! `/v1/timestamp_to_event/{roomId}`.

use axum::Router;

use crate::state::AppState;

/// The backfill area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
