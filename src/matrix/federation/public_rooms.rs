//! Federation public room directory endpoints.
//!
//! Will hold `GET` and `POST /v1/publicRooms`, the room list this server
//! publishes to others.

use axum::Router;

use crate::state::AppState;

/// The public-rooms area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
