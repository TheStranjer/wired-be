//! Client API device management endpoints.
//!
//! Will hold `/devices`, `/devices/{deviceId}`, `delete_devices` and the
//! user-interactive authentication they require.

use axum::Router;

use crate::state::AppState;

/// The devices area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
