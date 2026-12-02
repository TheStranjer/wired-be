//! Federation knock endpoints.
//!
//! A user of another server asks to join a room hosted here that takes
//! knocks (join rule `knock` or `knock_restricted`) in two steps:
//!
//! - `GET /v1/make_knock/{roomId}/{userId}?ver=...`: the server of the user
//!   asks for a knock template. Nothing is stored; the answer is the unsigned
//!   `m.room.member` event with `membership: knock` this server would build,
//!   and the room version. A room that takes no knocks, and a user who is
//!   banned, joined or invited already, are refused with 403.
//! - `PUT /v1/send_knock/{roomId}/{eventId}`: the remote server sends the
//!   template back, signed. The event is verified, persisted through the
//!   pipeline, sent on behalf of its origin to the room's other servers, and
//!   answered with `{"knock_room_state": [...]}`: the room's stripped state as
//!   full PDUs, `m.room.create` among them. The persisted knock wakes the
//!   room's local members, as any member event does.
//!
//! [`remote`] is the other direction: it knocks for a local user on a room
//! this server is not in.
//!
//! Spec: Server-Server API, "Knocking upon a room". Reference: Synapse
//! `on_make_knock_request` and `on_send_knock_request`.

mod make;
pub mod remote;
mod send;

use axum::{
    Router,
    routing::{get, put},
};

use crate::state::AppState;

/// The knocks area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/make_knock/{room_id}/{user_id}", get(make::make_knock))
        .route("/v1/send_knock/{room_id}/{event_id}", put(send::send_knock))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The router builds with its routes.
    #[test]
    fn the_router_builds() {
        let _router: Router<AppState> = router();
    }
}
