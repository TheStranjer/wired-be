//! Content checks the state endpoint makes before it builds an event.
//!
//! Two requests are the client's mistake rather than a missing permission, so
//! they answer 400 `M_BAD_JSON` and not the 403 of the auth rules: an
//! `m.room.create` set through this endpoint (a room's create event is written
//! once, when the room is made), and, in a room version where creators have
//! infinite power (v12), an `m.room.power_levels` that lists a creator in
//! `users`.

use serde_json::Value;

use super::Slot;
use crate::{
    matrix::{
        error::MatrixError, room_version::SupportedRoomVersion, signing::to_canonical_object,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The type of a room's create event.
const CREATE: &str = "m.room.create";
/// The type of the event that holds the room's power levels.
const POWER_LEVELS: &str = "m.room.power_levels";

/// The users of the room that have infinite power, from the room's create event.
///
/// Empty before room version 12, or when the room has no readable create event.
async fn creators(state: &AppState, room_id: &str) -> Result<Vec<String>, MatrixError> {
    let create = matrix_room_state::current_state_event(&state.db, room_id, CREATE, "").await?;
    let Some(event) = create else {
        return Ok(Vec::new());
    };
    let version = event
        .json
        .get("content")
        .and_then(|content| content.get("room_version"))
        .and_then(Value::as_str)
        .and_then(|version| SupportedRoomVersion::parse(version).ok());
    let Some(version) = version.filter(|version| version.creates_room_id_from_hash()) else {
        return Ok(Vec::new());
    };
    Ok(to_canonical_object(&event.json)
        .ok()
        .map_or_default(|object| version.creators(&object)))
}

/// Refuses the content of a state event that is the client's mistake: 400 `M_BAD_JSON`.
///
/// # Errors
///
/// 400 for an `m.room.create`, or for a power-levels `content.users` that
/// names a room creator; any database failure.
pub(super) async fn check_content(
    state: &AppState,
    slot: &Slot<'_>,
    content: &Value,
) -> Result<(), MatrixError> {
    if slot.kind == CREATE {
        return Err(MatrixError::bad_json(
            "m.room.create cannot be sent through the state API",
        ));
    }
    if slot.kind != POWER_LEVELS {
        return Ok(());
    }
    let Some(users) = content.get("users").and_then(Value::as_object) else {
        return Ok(());
    };
    let named = creators(state, slot.room_id)
        .await?
        .into_iter()
        .find(|creator| users.contains_key(creator));
    if let Some(creator) = named {
        return Err(MatrixError::bad_json(&format!(
            "Room creator {creator} must not appear in content.users"
        )));
    }
    Ok(())
}
