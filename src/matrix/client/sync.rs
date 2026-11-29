//! Client API sync endpoints.
//!
//! Will hold `GET /sync` and the filter endpoints (`/user/{userId}/filter`);
//! the assembly logic itself lives in [`crate::matrix::sync`].

use axum::Router;

use crate::state::AppState;

/// The sync area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
