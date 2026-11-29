//! Client API media endpoints.
//!
//! Will hold the authenticated `/_matrix/client/v1/media` download,
//! thumbnail, config and preview endpoints; the storage is in
//! [`crate::matrix::media`].

use axum::Router;

use crate::state::AppState;

/// The media area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
