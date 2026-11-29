//! Client API room creation and lookup endpoints.
//!
//! Will hold `/createRoom`, `/rooms/{roomId}/upgrade`, `/joined_rooms` and
//! the room alias resolution that is not part of the directory.

use axum::Router;

use crate::state::AppState;

/// The rooms area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
