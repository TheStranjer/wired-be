//! Client API room creation and lookup endpoints.
//!
//! Holds `/createRoom` ([`create`]), `/rooms/{roomId}/upgrade` ([`upgrade`])
//! and the member listings (`/rooms/{roomId}/members` and `joined_members`).
//! Will hold `/joined_rooms` and the room alias resolution that is not part
//! of the directory.

pub mod create;
pub mod members;
pub mod upgrade;

use axum::Router;

use crate::state::AppState;

/// The rooms area's routes.
///
/// `state` is handed to the areas whose routes carry a rate limiter.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .merge(create::router(state))
        .merge(members::router())
        .merge(upgrade::router(state))
}
