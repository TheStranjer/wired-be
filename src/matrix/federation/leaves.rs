//! Federation leave endpoints, and leaving a room through another server.
//!
//! The inbound side serves `/v1/make_leave/{roomId}/{userId}` and
//! `/v2/send_leave/{roomId}/{eventId}`, so remote users can leave our rooms
//! and reject our invites. [`remote`] is the other direction: it makes and
//! sends the leave of a local user from a room this server is not in, and
//! [`reject`] uses it to reject an invite to such a room.
//!
//! The knock pair will be added here too.

mod inbound;
#[cfg(test)]
pub(super) mod mock;
pub mod reject;
pub mod remote;

use axum::Router;

use crate::state::AppState;

/// The leaves area's routes.
pub fn router() -> Router<AppState> {
    inbound::router()
}
