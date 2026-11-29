//! Federation query endpoints.
//!
//! Will hold `/v1/query/profile`, `/v1/query/directory`, `/v1/user/devices/{userId}`,
//! `/v1/user/keys/query` and `/v1/user/keys/claim`.

use axum::Router;

use crate::state::AppState;

/// The queries area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
