//! Client API directory endpoints.
//!
//! Will hold room alias management (`/directory/room/{roomAlias}`), the
//! public room list (`/publicRooms`) and the user directory search.

use axum::Router;

use crate::state::AppState;

/// The directory area's routes; empty until they land.
pub fn router() -> Router<AppState> {
    Router::new()
}
