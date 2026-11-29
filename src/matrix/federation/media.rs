//! Federation media endpoints.
//!
//! Will hold `/v1/media/download/{mediaId}` and `/v1/media/thumbnail/{mediaId}`,
//! which remote servers use to fetch this server's media.

use axum::Router;

use crate::state::AppState;

/// The media area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
