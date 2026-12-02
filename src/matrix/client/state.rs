//! Client API room state endpoints.
//!
//! Holds `GET /v3/rooms/{roomId}/state`, `GET` and `PUT`
//! `/v3/rooms/{roomId}/state/{eventType}/{stateKey}` (client-server spec,
//! "Room state"). The state key may be empty: `/state/{eventType}` and
//! `/state/{eventType}/` name the slot with the empty key. `/members` is in
//! [`super::rooms::members`].
//!
//! Reading: a joined caller sees the current state. A caller who
//! left, or was banned, after having been joined sees the state as it was
//! after their leave event. Anyone else gets 403 `M_FORBIDDEN`, unless the
//! room's history visibility is `world_readable`, which opens the current
//! state to everyone. One slot is its content, or with `?format=event` the
//! whole client event; a slot with no event is 404 `M_NOT_FOUND`.
//!
//! Writing: the event is built and persisted like any other, so
//! the room's auth rules decide, and a rejected event is 403 `M_FORBIDDEN`.
//! Content equal to the slot's current content sends nothing and answers the
//! current event's ID. An `m.room.canonical_alias` naming a malformed alias is
//! 400 `M_INVALID_PARAM`, and one naming a local alias that is missing or
//! points at another room is 400 `M_BAD_ALIAS` (see `guard`). `m.room.member` for the caller's own join with only
//! profile fields (`displayname`, `avatar_url`) changed is written as given;
//! any other `m.room.member` is a membership change that goes through the
//! membership endpoints' code, picked by its `membership` (see the `member` submodule),
//! and answers `{event_id}` too.

mod guard;
mod member;
mod read;
#[cfg(test)]
mod tests;
mod write;

use axum::{Router, routing::get};

use crate::state::AppState;

/// The type of the event that holds a member's membership.
const MEMBER: &str = "m.room.member";
/// The message of the 403 for a caller who may not read or write the room's state.
const NOT_IN_ROOM_MESSAGE: &str = "You aren't a member of the room";

/// The slot of a room's state a request names.
#[derive(Clone, Copy, Debug)]
struct Slot<'a> {
    /// The room.
    room_id: &'a str,
    /// The event type.
    kind: &'a str,
    /// The state key; empty for most events.
    state_key: &'a str,
}

/// The state area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/rooms/{room_id}/state", get(read::get_all))
        .route(
            "/v3/rooms/{room_id}/state/{event_type}",
            get(read::get_empty_key).put(write::put_empty_key),
        )
        .route(
            "/v3/rooms/{room_id}/state/{event_type}/",
            get(read::get_empty_key).put(write::put_empty_key),
        )
        .route(
            "/v3/rooms/{room_id}/state/{event_type}/{state_key}",
            get(read::get_keyed).put(write::put_keyed),
        )
}
