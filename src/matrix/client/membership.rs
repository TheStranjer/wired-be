//! Client API room membership endpoints.
//!
//! Will hold `/join`, `/rooms/{roomId}/join`, `invite`, `leave`, `forget`,
//! `kick`, `ban`, `unban` and `knock`.

use axum::Router;

use crate::state::AppState;

/// The membership area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
