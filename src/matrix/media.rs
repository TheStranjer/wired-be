//! The Matrix content repository, served under `/_matrix/media`.
//!
//! Will hold upload, download, thumbnails and the cache of remote media, and
//! the legacy `/_matrix/media/v3` endpoints.

use axum::Router;

use crate::state::AppState;

/// The content repository's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
