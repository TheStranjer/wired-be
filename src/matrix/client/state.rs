//! Client API room state endpoints.
//!
//! Will hold `GET /rooms/{roomId}/state`, `…/state/{eventType}/{stateKey}`,
//! `PUT` of state events, and `/rooms/{roomId}/members`.

use axum::Router;

use crate::state::AppState;

/// The state area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
