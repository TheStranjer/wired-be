//! Federation history gap-filling: backfill, in both directions.
//!
//! Inbound, `GET /v1/backfill/{roomId}` serves older events of a room to a
//! server that has a member in it: the events are walked back from the ones
//! the server names and answered newest first, through the history
//! visibility filter. The module will also hold `/v1/timestamp_to_event/{roomId}`
//! (`/v1/get_missing_events/{roomId}` lives with the events endpoints).
//!
//! Outbound, [`backfill_room`] fetches older events from the room's other
//! servers, verifies them and persists them as backfilled. [`Backfills`]
//! keeps it to one backfill per room at a time and bounds how many run at once.
//!
//! Spec: Server-Server API, "Backfilling and retrieving missing events".

mod gate;
mod inbound;
mod outbound;
#[cfg(test)]
pub mod rig;
#[cfg(test)]
mod tests;

use axum::{Router, routing::get};

pub use self::{
    gate::{Backfills, Claim},
    outbound::{Outcome, backfill_room},
};
use crate::state::AppState;

/// The backfill area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v1/backfill/{room_id}", get(inbound::backfill))
}
