//! Matrix admin endpoints under the client API.
//!
//! Will hold the server operator's endpoints, such as the capabilities and
//! version listings and room or user administration.

use axum::Router;

use crate::state::AppState;

/// The admin area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
