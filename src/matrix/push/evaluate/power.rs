//! The sender's power to notify, read from the room's power-levels state.
//!
//! The `sender_notification_permission` condition (the `@room` check) asks
//! whether the sender's power level reaches the room's `notifications` level
//! for a key, which is 50 for `room` unless the room says otherwise. Without
//! a power-levels event the room's creator has 100 and everyone else 0; from
//! room version 12 the creators have unlimited power and are not listed.

use std::collections::HashMap;

use serde_json::Value;
use sqlx::PgPool;

use crate::{error::AppResult, models::matrix_room_state};

/// The event type that holds a room's power levels.
const POWER_LEVELS_TYPE: &str = "m.room.power_levels";
/// The event type that creates a room.
const CREATE_TYPE: &str = "m.room.create";
/// The level a `notifications` key needs when the room does not set one.
const DEFAULT_NOTIFICATION_LEVEL: i64 = 50;
/// The level of the creator of a room that has no power-levels event.
const CREATOR_LEVEL: i64 = 100;
/// The first room version whose creators have unlimited power.
const UNLIMITED_CREATOR_VERSION: u32 = 12;

/// What the room state says about the sender's power to notify.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Power {
    /// The sender's power level; `i64::MAX` for an unlimited creator.
    pub sender_level: i64,
    /// The level each `notifications` key needs.
    pub notifications: HashMap<String, i64>,
}

impl Power {
    /// Whether the sender may trigger the `key` notification, such as `room`.
    #[must_use]
    pub fn can_notify(&self, key: &str) -> bool {
        let needed = self
            .notifications
            .get(key)
            .copied()
            .unwrap_or(DEFAULT_NOTIFICATION_LEVEL);
        self.sender_level >= needed
    }

    /// The power `sender` has under a room's `create` (sender, content) and power-levels content.
    #[must_use]
    pub fn from_state(
        sender: &str,
        create: Option<(&str, &Value)>,
        levels: Option<&Value>,
    ) -> Self {
        let notifications = levels
            .and_then(|content| content.get("notifications"))
            .and_then(Value::as_object)
            .map_or_default(|map| {
                map.iter()
                    .filter_map(|(key, value)| level_of(value).map(|level| (key.clone(), level)))
                    .collect()
            });
        Self {
            sender_level: sender_level(sender, create, levels),
            notifications,
        }
    }
}

/// A power level written as a number or as a numeric string.
///
/// Rooms of version 9 and below may hold string integers; later ones may not.
#[must_use]
pub fn level_of(value: &Value) -> Option<i64> {
    value
        .as_i64()
        .or_else(|| value.as_str().and_then(|text| text.trim().parse().ok()))
}

/// Whether the `create` content names a room version whose creators have unlimited power.
fn has_unlimited_creators(content: &Value) -> bool {
    content
        .get("room_version")
        .and_then(Value::as_str)
        .and_then(|version| version.parse::<u32>().ok())
        .is_some_and(|version| version >= UNLIMITED_CREATOR_VERSION)
}

/// Whether `sender` created the room: its `create` sender or an additional creator.
fn is_creator(sender: &str, creator: &str, content: &Value) -> bool {
    sender == creator
        || content
            .get("additional_creators")
            .and_then(Value::as_array)
            .is_some_and(|extra| extra.iter().any(|each| each.as_str() == Some(sender)))
}

/// `sender`'s level in the power-levels `content`.
fn user_level(content: &Value, sender: &str) -> i64 {
    content
        .get("users")
        .and_then(|users| users.get(sender))
        .and_then(level_of)
        .or_else(|| content.get("users_default").and_then(level_of))
        .unwrap_or(0)
}

/// The power level of `sender` in a room with this `create` event and power-levels content.
fn sender_level(sender: &str, create: Option<(&str, &Value)>, levels: Option<&Value>) -> i64 {
    let unlimited = create.is_some_and(|(creator, content)| {
        has_unlimited_creators(content) && is_creator(sender, creator, content)
    });
    if unlimited {
        return i64::MAX;
    }
    levels.map_or_else(
        || {
            create.map_or(
                0,
                |(creator, _)| {
                    if creator == sender { CREATOR_LEVEL } else { 0 }
                },
            )
        },
        |content| user_level(content, sender),
    )
}

/// The sender's power in `room_id`, read from its current state.
///
/// # Errors
///
/// A database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn load(db: &PgPool, room_id: &str, sender: &str) -> AppResult<Power> {
    let create = matrix_room_state::current_state_event(db, room_id, CREATE_TYPE, "").await?;
    let levels = matrix_room_state::current_state_event(db, room_id, POWER_LEVELS_TYPE, "").await?;
    let created = create.as_ref().and_then(|event| {
        event
            .json
            .get("content")
            .map(|content| (event.sender.as_str(), content))
    });
    let level_content = levels.as_ref().and_then(|event| event.json.get("content"));
    Ok(Power::from_state(sender, created, level_content))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// Without a power-levels event the creator has 100 and may `@room`; others may not.
    #[test]
    fn without_levels_the_creator_may_notify() {
        let content = json!({});
        let creator = Power::from_state("@a:x", Some(("@a:x", &content)), None);
        assert_eq!(creator.sender_level, 100, "the creator's level");
        assert!(creator.can_notify("room"), "the creator may");
        let other = Power::from_state("@b:x", Some(("@a:x", &content)), None);
        assert!(!other.can_notify("room"), "another member may not");
        assert!(
            !Power::from_state("@b:x", None, None).can_notify("room"),
            "no create event"
        );
    }

    /// Listed users, the default and numeric strings are all read; `notifications` overrides 50.
    #[test]
    fn levels_come_from_the_content() {
        let levels = json!({
            "users": {"@mod:x": 50, "@text:x": "60"},
            "users_default": 10,
            "notifications": {"room": 70, "other": "20"},
        });
        let moderator = Power::from_state("@mod:x", None, Some(&levels));
        assert_eq!(moderator.sender_level, 50, "listed");
        assert!(!moderator.can_notify("room"), "70 is needed");
        assert!(moderator.can_notify("other"), "20 is needed");
        let text = Power::from_state("@text:x", None, Some(&levels));
        assert_eq!(text.sender_level, 60, "a numeric string");
        let anyone = Power::from_state("@anyone:x", None, Some(&levels));
        assert_eq!(anyone.sender_level, 10, "the default");
        assert!(!anyone.can_notify("other"), "10 is below 20");
    }

    /// A room needs 50 for `room` when `notifications` does not say.
    #[test]
    fn room_needs_fifty_by_default() {
        let levels = json!({"users": {"@mod:x": 50}});
        assert!(
            Power::from_state("@mod:x", None, Some(&levels)).can_notify("room"),
            "50 reaches 50"
        );
        assert!(
            !Power::from_state("@low:x", None, Some(&levels)).can_notify("room"),
            "0 does not"
        );
    }

    /// Version 12 creators, including additional ones, have unlimited power.
    #[test]
    fn version_twelve_creators_are_unlimited() {
        let content = json!({"room_version": "12", "additional_creators": ["@co:x"]});
        let levels = json!({"users": {}});
        for creator in ["@a:x", "@co:x"] {
            let power = Power::from_state(creator, Some(("@a:x", &content)), Some(&levels));
            assert_eq!(power.sender_level, i64::MAX, "{creator} is unlimited");
        }
        let other = Power::from_state("@b:x", Some(("@a:x", &content)), Some(&levels));
        assert_eq!(other.sender_level, 0, "others are listed or 0");
    }
}
