//! The `rooms.invite` section of a sync response.
//!
//! Empty until it is built; the other sections do not depend on it.

use serde_json::{Map, Value};

use super::context::SyncContext;

/// The `rooms.invite` section: room ID to room.
///
/// Empty until its rooms are synced.
#[must_use]
pub fn build_invited_rooms(_ctx: &SyncContext<'_>) -> Map<String, Value> {
    Map::new()
}
