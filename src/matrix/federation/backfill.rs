//! Federation history gap-filling: backfill, in both directions.
//!
//! Inbound, `GET /v1/backfill/{roomId}` serves older events of a room to a
//! server that has a member in it: the events are walked back from the ones
//! the server names and answered newest first, through the history
//! visibility filter. `GET /v1/timestamp_to_event/{roomId}` names the event
//! nearest a timestamp that the asking server may see (the `timestamp`
//! module). `/v1/get_missing_events/{roomId}` lives with the events endpoints.
//!
//! Outbound, [`backfill_room`] fetches older events from the room's other
//! servers, verifies them and persists them as backfilled. [`Backfills`]
//! keeps it to one backfill per room at a time and bounds how many run at once.
//! [`pull_event_for_timestamp`] asks the room's other servers which event is
//! nearest a timestamp and persists that one event the same way.
//!
//! Spec: Server-Server API, "Backfilling and retrieving missing events".

mod gate;
mod inbound;
mod lookup;
mod outbound;
#[cfg(test)]
pub mod rig;
#[cfg(test)]
mod tests;
mod timestamp;
#[cfg(test)]
mod timestamp_tests;

use axum::{Router, routing::get};

pub use self::{
    gate::{Backfills, Claim},
    lookup::pull_event_for_timestamp,
    outbound::{Outcome, backfill_room, depth_at_stream, hole_within_reach},
};
use crate::state::AppState;

/// The backfill area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/backfill/{room_id}", get(inbound::backfill))
        .route(
            "/v1/timestamp_to_event/{room_id}",
            get(timestamp::timestamp_to_event),
        )
}
