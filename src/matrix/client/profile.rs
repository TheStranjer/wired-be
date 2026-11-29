//! Client API profile endpoints.
//!
//! Will hold `/profile/{userId}` and its `displayname` and `avatar_url`
//! fields, local and remote.

use axum::Router;

use crate::state::AppState;

/// The profile area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
