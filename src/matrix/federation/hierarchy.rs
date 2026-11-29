//! Federation space hierarchy endpoints.
//!
//! Will hold `GET /v1/hierarchy/{roomId}`, the space tree other servers walk.

use axum::Router;

use crate::state::AppState;

/// The hierarchy area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
