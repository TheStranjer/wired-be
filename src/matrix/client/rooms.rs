//! Client API room creation and lookup endpoints.
//!
//! Holds the member listings (`/rooms/{roomId}/members` and `joined_members`).
//! Will hold `/createRoom`, `/rooms/{roomId}/upgrade`, `/joined_rooms` and
//! the room alias resolution that is not part of the directory.

pub mod members;

use axum::Router;

use crate::state::AppState;

/// The rooms area's routes.
pub fn router() -> Router<AppState> {
    Router::new().merge(members::router())
}
