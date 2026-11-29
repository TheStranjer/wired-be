//! Client API server-side key backup endpoints.
//!
//! Will hold `/room_keys/version` and `/room_keys/keys`, the encrypted
//! session backup the server stores and never reads.

use axum::Router;

use crate::state::AppState;

/// The room-keys area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
