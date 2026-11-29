//! Federation join endpoints.
//!
//! Will hold `/v1/make_join/{roomId}/{userId}` and
//! `/v2/send_join/{roomId}/{eventId}`, including partial-state joins.

use axum::Router;

use crate::state::AppState;

/// The joins area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
