//! Client API push rule and pusher endpoints.
//!
//! Will hold `/pushrules`, `/pushers` and `/notifications`; evaluation lives
//! in [`crate::matrix::push`].

use axum::Router;

use crate::state::AppState;

/// The push-rules area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
