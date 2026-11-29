//! Client API account data and tag endpoints.
//!
//! Will hold `/user/{userId}/account_data/{type}`, the per-room variant and
//! `/user/{userId}/rooms/{roomId}/tags`.

use axum::Router;

use crate::state::AppState;

/// The account-data area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
