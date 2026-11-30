//! Client API directory endpoints.
//!
//! Will hold room alias management (`/directory/room/{roomAlias}`) and the
//! public room list (`/publicRooms`). The user directory search is in
//! [`user_directory`](super::user_directory).

use axum::Router;

use crate::state::AppState;

/// The directory area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
