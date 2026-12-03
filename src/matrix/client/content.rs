//! Checks of the content a client sends, made by the request handlers before an event is built.
//!
//! Content the client got wrong answers 400 here, and not the 500 of a failed
//! signing or the 403 of the auth rules. Inbound federation events have their
//! own checks and do not come through here. Reference: Synapse's
//! `validate_canonicaljson` and `_check_power_levels`.
//!
//! - [`check_numbers`]: canonical JSON holds only integers within
//!   ±(2^53 − 1), so any other number is 400 `M_BAD_JSON`.
//! - [`check_power_levels`]: the content of an `m.room.power_levels`.

#[cfg(test)]
mod tests;

use ruma::OwnedUserId;
use serde_json::{Map, Value};

use crate::matrix::{
    error::MatrixError, push::evaluate::power::level_of, room_version::SupportedRoomVersion,
};

/// The largest integer canonical JSON holds: 2^53 − 1.
const MAX_CANONICAL_INT: i64 = (1 << 53) - 1;

/// The power-levels keys that hold one level.
const LEVEL_KEYS: [&str; 7] = [
    "ban",
    "events_default",
    "invite",
    "kick",
    "redact",
    "state_default",
    "users_default",
];

/// The power-levels keys that hold a map of levels.
const LEVEL_MAP_KEYS: [&str; 3] = ["events", "notifications", "users"];

/// Whether `number` is within the range of canonical JSON.
fn in_range(number: i64) -> bool {
    (-MAX_CANONICAL_INT..=MAX_CANONICAL_INT).contains(&number)
}

/// Refuses a value that holds a number canonical JSON cannot, at any depth.
///
/// # Errors
///
/// 400 `M_BAD_JSON` for an integer outside ±(2^53 − 1) or a float.
pub(in crate::matrix) fn check_numbers(value: &Value) -> Result<(), MatrixError> {
    match value {
        Value::Number(number) if number.as_i64().is_some_and(in_range) => Ok(()),
        Value::Number(number) => Err(MatrixError::bad_json(&format!(
            "JSON integer out of range or not an integer: {number}"
        ))),
        Value::Array(items) => items.iter().try_for_each(check_numbers),
        Value::Object(map) => check_object_numbers(map),
        Value::Null | Value::Bool(_) | Value::String(_) => Ok(()),
    }
}

/// [`check_numbers`] for every value of an object.
///
/// # Errors
///
/// As [`check_numbers`].
pub(in crate::matrix) fn check_object_numbers(map: &Map<String, Value>) -> Result<(), MatrixError> {
    map.values().try_for_each(check_numbers)
}

/// Refuses `value`, found at `key`, unless it is a power level in a room of `version`.
///
/// Before version 10 a level may also be written as a numeric string.
fn check_level(key: &str, value: &Value, version: SupportedRoomVersion) -> Result<(), MatrixError> {
    let level = if version.requires_integer_power_levels() {
        value.as_i64()
    } else {
        level_of(value)
    };
    if level.is_some_and(in_range) {
        return Ok(());
    }
    Err(MatrixError::bad_json(&format!(
        "Not a valid power level for {key}: {value}"
    )))
}

/// Refuses a `users`, `events` or `notifications` that is not a map of levels.
fn check_level_map(
    key: &str,
    value: &Value,
    version: SupportedRoomVersion,
) -> Result<(), MatrixError> {
    let map = value
        .as_object()
        .ok_or_else(|| MatrixError::bad_json(&format!("{key} must be an object")))?;
    map.iter()
        .try_for_each(|(name, level)| check_level(name, level, version))
}

/// Refuses a `users` key that is no user ID.
fn check_user_ids(users: &Map<String, Value>) -> Result<(), MatrixError> {
    users.keys().try_for_each(|user| {
        OwnedUserId::try_from(user.as_str())
            .map(drop)
            .map_err(|_invalid| MatrixError::bad_json(&format!("Not a valid user_id: {user}")))
    })
}

/// Refuses `m.room.power_levels` content a client may not send to a room of `version`.
///
/// `creators` are the room's creators. They matter in version 12 only, where
/// their power is infinite and `users` may not list them.
///
/// Who may change which level is left to the auth rules.
///
/// # Errors
///
/// 400 `M_BAD_JSON` for a level that is not an integer in range, a map of
/// levels that is no object, or a `users` key that is no user ID; 400
/// `M_INVALID_PARAM` for a version 12 creator in `users`.
pub(in crate::matrix::client) fn check_power_levels(
    content: &Map<String, Value>,
    version: SupportedRoomVersion,
    creators: &[String],
) -> Result<(), MatrixError> {
    for key in LEVEL_KEYS {
        if let Some(value) = content.get(key) {
            check_level(key, value, version)?;
        }
    }
    for key in LEVEL_MAP_KEYS {
        if let Some(value) = content.get(key) {
            check_level_map(key, value, version)?;
        }
    }
    let Some(users) = content.get("users").and_then(Value::as_object) else {
        return Ok(());
    };
    check_user_ids(users)?;
    if !version.creates_room_id_from_hash() {
        return Ok(());
    }
    if let Some(creator) = creators.iter().find(|creator| users.contains_key(*creator)) {
        return Err(MatrixError::invalid_param(&format!(
            "Room creator {creator} must not appear in content.users"
        )));
    }
    Ok(())
}
