//! Federation join endpoints.
//!
//! A user of another server joins a room hosted here in two steps:
//!
//! - `GET /v1/make_join/{roomId}/{userId}?ver=...`: the server of the user
//!   asks for a join template. Nothing is stored; the answer is the unsigned
//!   `m.room.member` event this server would build, with its `prev_events`,
//!   `auth_events` and `depth`, and the room version. A user who is banned,
//!   or whom the join rules keep out, is refused with 403. A restricted room
//!   names a local user with the power to invite as
//!   `join_authorised_via_users_server`.
//! - `PUT /v2/send_join/{roomId}/{eventId}?omit_members=`: the remote server
//!   sends the template back, signed. The event is verified (a restricted
//!   join gets this server's signature as the authorising server), persisted
//!   through the pipeline, and answered with the room state before the join
//!   and its auth chain, streamed a page of events at a time. With
//!   `omit_members=true` the member events the joiner does not need are left
//!   out.
//! - `PUT /v1/send_join/{roomId}/{eventId}`: the same, as older servers (and
//!   Synapse) still call it; the answer is the `v2` body wrapped as
//!   `[200, {...}]`, always with the full state.
//!
//! A room whose state is still partial here (this server joined it with
//! `omit_members=true` and the resync has not finished, see
//! [`partial_state`](super::partial_state)) answers both endpoints with 404
//! `M_NOT_FOUND` "Unable to handle /`make_join` right now; this server is not
//! fully joined.", as Synapse does, so the joiner falls back to another
//! server: the members this server lacks could make it vouch for a join it
//! should not.
//!
//! A restricted room need not have been created here: the authorising user
//! is the first local joined user who can invite under the room version's
//! rules (a creator of a v12 room, who is not in `users` and has infinite
//! power, or whoever the power levels give at least the `invite` level).
//!
//! Spec: Server-Server API, "Joining Rooms". Reference: Synapse
//! `on_make_join_request` and `on_send_join_request`.

pub(super) mod make;
pub mod restricted;
pub(super) mod send;
mod snapshot;
pub(super) mod verify;

use axum::{
    Router,
    routing::{get, put},
};
use ruma::RoomId;

use crate::{
    matrix::{
        error::MatrixError, events::builder::room_version_of, room_version::SupportedRoomVersion,
    },
    models::{matrix_partial_state, matrix_room_state},
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// The message of the 404 answered for a room this server is not in.
const NOT_RESIDENT_MESSAGE: &str = "Not an active room on this server";

/// The joins area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/make_join/{room_id}/{user_id}", get(make::make_join))
        .route(
            "/v1/send_join/{room_id}/{event_id}",
            put(send::send_join_v1),
        )
        .route("/v2/send_join/{room_id}/{event_id}", put(send::send_join))
}

/// The server part of a user ID.
pub(super) fn server_of(user_id: &str) -> Option<&str> {
    user_id.split_once(':').map(|(_, server)| server)
}

/// The version of the room `room_id`, which this server must be in.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` when this server has no joined member in the room.
pub(super) async fn resident_version(
    state: &AppState,
    room_id: &str,
) -> Result<SupportedRoomVersion, MatrixError> {
    let servers = matrix_room_state::joined_servers(&state.db, room_id).await?;
    if !servers
        .iter()
        .any(|server| server == &state.config.matrix.server_name)
    {
        return Err(MatrixError::not_found(NOT_RESIDENT_MESSAGE));
    }
    Ok(room_version_of(&state.db, room_id).await?)
}

/// Refuses `endpoint` for a room whose state is still partial here.
///
/// The members this server lacks could make it vouch for a join it should
/// not, so, like Synapse, it answers as if it were not in the room and the
/// joiner tries another server.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` while the room's state is partial.
async fn require_full_state(
    state: &AppState,
    room_id: &str,
    endpoint: &str,
) -> Result<(), MatrixError> {
    if matrix_partial_state::is_partial(&state.db, room_id).await? {
        return Err(MatrixError::not_found(&format!(
            "Unable to handle /{endpoint} right now; this server is not fully joined."
        )));
    }
    Ok(())
}

/// Checks that `room_id` is shaped like a room ID.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when it is not.
pub(super) fn check_room_id(room_id: &str) -> Result<(), MatrixError> {
    RoomId::parse(room_id)
        .map(drop)
        .map_err(|_invalid| MatrixError::invalid_param("The room ID is not valid"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server part is what follows the first colon.
    #[test]
    fn the_server_of_a_user_follows_the_first_colon() {
        assert_eq!(server_of("@a:b.test"), Some("b.test"), "a plain user");
        assert_eq!(
            server_of("@a:b.test:8448"),
            Some("b.test:8448"),
            "a port stays"
        );
        assert_eq!(server_of("nonsense"), None, "no colon, no server");
    }

    /// A room ID with and without a server part is accepted; text without a sigil is not.
    #[test]
    fn room_ids_are_checked() {
        assert!(check_room_id("!abc:example.test").is_ok(), "v10 shape");
        assert!(check_room_id("!hashhashhash").is_ok(), "v12 shape");
        assert!(check_room_id("abc").is_err(), "no sigil");
    }

    /// The router builds with its routes.
    #[test]
    fn the_router_builds() {
        let _router: Router<AppState> = router();
    }
}
