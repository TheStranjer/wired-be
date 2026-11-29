//! Client API push rule endpoints.
//!
//! Will hold `/pushrules` and `/notifications`; evaluation lives in
//! [`crate::matrix::push`]. Pushers are in [`super::pushers`].

use axum::Router;

use crate::state::AppState;

/// The push-rules area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
