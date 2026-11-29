//! Federation leave and knock endpoints.
//!
//! Will hold `/v1/make_leave/{roomId}/{userId}`,
//! `/v2/send_leave/{roomId}/{eventId}` and the knock pair.

use axum::Router;

use crate::state::AppState;

/// The leaves area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
