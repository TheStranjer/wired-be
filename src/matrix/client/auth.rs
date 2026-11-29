//! Client API login and session endpoints.
//!
//! Will hold `/login`, `/register`, `/logout`, the `/login` flow listing and
//! the OAuth 2.0 scope handling that ties a token to a Matrix device.

use axum::Router;

use crate::state::AppState;

/// The auth area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
