//! Content checks the state endpoint makes before it builds an event.
//!
//! Some requests are the client's mistake rather than a missing permission, so
//! they answer 400 and not the 403 of the auth rules: an `m.room.create` set
//! through this endpoint (a room's create event is written once, when the
//! room is made, `M_BAD_JSON`); an `m.room.power_levels` that is malformed
//! (`M_BAD_JSON`) or, in a room version where creators have infinite power
//! (v12), lists a creator in `users` (`M_INVALID_PARAM`; see
//! [`check_power_levels`]); and an `m.room.canonical_alias` that names a malformed alias
//! (`M_INVALID_PARAM`) or a local alias that does not exist or names another
//! room (`M_BAD_ALIAS`). Aliases of other servers are accepted unasked.

use serde_json::Value;

use super::Slot;
use crate::{
    matrix::{
        client::{content::check_power_levels, directory::alias},
        error::MatrixError,
        events::builder::room_version_of,
        room_version::SupportedRoomVersion,
        signing::to_canonical_object,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The type of a room's create event.
const CREATE: &str = "m.room.create";
/// The type of the event that holds the room's power levels.
const POWER_LEVELS: &str = "m.room.power_levels";

/// The room's creators, from its create event.
///
/// Empty when the room has no readable create event.
async fn creators(
    state: &AppState,
    room_id: &str,
    version: SupportedRoomVersion,
) -> Result<Vec<String>, MatrixError> {
    let create = matrix_room_state::current_state_event(&state.db, room_id, CREATE, "").await?;
    Ok(create
        .and_then(|event| to_canonical_object(&event.json).ok())
        .map_or_default(|object| version.creators(&object)))
}

/// Refuses `m.room.power_levels` content the room may not be given (see [`check_power_levels`]).
async fn check_levels(state: &AppState, room_id: &str, content: &Value) -> Result<(), MatrixError> {
    let Some(levels) = content.as_object() else {
        return Ok(());
    };
    let version = room_version_of(&state.db, room_id).await?;
    let named = creators(state, room_id, version).await?;
    check_power_levels(levels, version, &named)
}

/// The aliases an `m.room.canonical_alias` content names: `alias`, then `alt_aliases`.
///
/// Empty or absent names are left out.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for an `alias` that is not a string or an
/// `alt_aliases` that is not a list of strings.
fn named_aliases(content: &Value) -> Result<Vec<&str>, MatrixError> {
    let mut named = Vec::new();
    if let Some(alias) = content.get("alias").filter(|value| !value.is_null()) {
        let text = alias
            .as_str()
            .ok_or_else(|| MatrixError::invalid_param("The alias must be of type string."))?;
        if !text.is_empty() {
            named.push(text);
        }
    }
    if let Some(alts) = content.get("alt_aliases") {
        let list = alts.as_array().ok_or_else(|| {
            MatrixError::invalid_param("The alt_aliases property must be a list.")
        })?;
        for alt in list {
            let text = alt.as_str().ok_or_else(|| {
                MatrixError::invalid_param("Each alt_alias must be of type string.")
            })?;
            named.push(text);
        }
    }
    Ok(named)
}

/// Refuses an `m.room.canonical_alias` that names an alias the room may not publish.
///
/// Aliases the room's current event names already are not looked at again.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for an alias that is malformed, 400 `M_BAD_ALIAS`
/// for a local alias that does not exist or names another room.
async fn check_canonical_alias(
    state: &AppState,
    slot: &Slot<'_>,
    content: &Value,
) -> Result<(), MatrixError> {
    let wanted = named_aliases(content)?;
    let current =
        matrix_room_state::current_state_event(&state.db, slot.room_id, slot.kind, slot.state_key)
            .await?;
    let before = current
        .as_ref()
        .and_then(|event| event.json.get("content"))
        .map_or_default(|old| named_aliases(old).unwrap_or_default());
    for name in wanted {
        if !before.contains(&name) {
            alias::require_names_room(state, name, slot.room_id).await?;
        }
    }
    Ok(())
}

/// Refuses the content of a state event that is the client's mistake.
///
/// # Errors
///
/// 400 `M_BAD_JSON` for an `m.room.create` or malformed power levels; 400
/// `M_INVALID_PARAM` for a v12 creator in the power levels' `users`; 400
/// `M_INVALID_PARAM` or `M_BAD_ALIAS` for a bad `m.room.canonical_alias` (see
/// [`check_canonical_alias`]); any database failure.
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
    if slot.kind == alias::CANONICAL_ALIAS {
        return check_canonical_alias(state, slot, content).await;
    }
    if slot.kind == POWER_LEVELS {
        return check_levels(state, slot.room_id, content).await;
    }
    Ok(())
}
