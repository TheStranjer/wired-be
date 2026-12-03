//! Client API room creation and lookup endpoints.
//!
//! Holds `/createRoom` ([`create`]), `/rooms/{roomId}/upgrade` ([`upgrade`]),
//! the member listings (`/rooms/{roomId}/members` and `joined_members`),
//! the space hierarchy (`/rooms/{roomId}/hierarchy`, [`hierarchy`]) and the
//! room preview (`/room_summary/{roomIdOrAlias}`, [`room_summary`]).
//! Will hold the room alias resolution that is not part of the directory.

pub mod create;
pub mod hierarchy;
pub mod members;
pub mod room_summary;
pub mod upgrade;

use axum::Router;

use crate::state::AppState;

/// The rooms area's routes.
///
/// `state` is handed to the areas whose routes carry a rate limiter.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .merge(create::router(state))
        .merge(hierarchy::router())
        .merge(members::router())
        .merge(room_summary::router())
        .merge(upgrade::router(state))
}
