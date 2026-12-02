//! What an upgrade copies and how it changes the power levels.
//!
//! Pure functions over event content; the handler reads the old room and
//! sends the events. Reference: Synapse's `RoomCreationHandler`
//! (`clone_existing_room`, `_update_upgraded_room_pls`,
//! `_calculate_upgraded_room_creation_content`).

use serde_json::{Map, Value, json};

use crate::matrix::{push::evaluate::power::level_of, room_version::SupportedRoomVersion};

/// The `m.room.tombstone` event type.
pub(super) const TOMBSTONE: &str = "m.room.tombstone";
/// The `m.room.power_levels` event type.
pub(super) const POWER_LEVELS: &str = "m.room.power_levels";
/// The state types copied to the new room, in the order they are sent.
///
/// The power levels are copied separately: they are sent first, raised for
/// the upgrading user, and put back last.
pub(super) const COPIED_TYPES: [&str; 9] = [
    "m.room.name",
    "m.room.topic",
    "m.room.avatar",
    "m.room.encryption",
    "m.room.server_acl",
    "m.room.join_rules",
    "m.room.guest_access",
    "m.room.history_visibility",
    "m.room.canonical_alias",
];
/// The level to send state with when the power levels do not say.
const DEFAULT_STATE_LEVEL: i64 = 50;
/// The level the room's creator has when the room has no power levels event.
const CREATOR_LEVEL: i64 = 100;
/// The lowest level the old room is restricted to.
const RESTRICTED_FLOOR: i64 = 50;

/// An integer entry of `levels` (a numeric string counts), or `default`.
fn level(levels: &Map<String, Value>, key: &str, default: i64) -> i64 {
    levels.get(key).and_then(level_of).unwrap_or(default)
}

/// The power level of `user` under `levels`.
fn user_level(levels: &Map<String, Value>, user: &str) -> i64 {
    let default = level(levels, "users_default", 0);
    levels
        .get("users")
        .and_then(Value::as_object)
        .map_or(default, |users| level(users, user, default))
}

/// The level `user` has in a room whose power levels event content is `levels`.
///
/// A creator of a v12 room has infinite power. In older rooms the creator
/// has 100 until the room has a power levels event; `levels` is `None` then.
pub(super) fn sender_level(
    levels: Option<&Map<String, Value>>,
    version: SupportedRoomVersion,
    creators: &[String],
    user: &str,
) -> i64 {
    let is_creator = creators.iter().any(|creator| creator == user);
    if version.creates_room_id_from_hash() && is_creator {
        return i64::MAX;
    }
    match levels {
        Some(content) => user_level(content, user),
        None if is_creator => CREATOR_LEVEL,
        None => 0,
    }
}

/// The level needed to send a state event of type `kind`.
pub(super) fn required_level(levels: Option<&Map<String, Value>>, kind: &str) -> i64 {
    let Some(content) = levels else {
        return DEFAULT_STATE_LEVEL;
    };
    content
        .get("events")
        .and_then(Value::as_object)
        .and_then(|events| events.get(kind))
        .and_then(level_of)
        .unwrap_or_else(|| level(content, "state_default", DEFAULT_STATE_LEVEL))
}

/// The level that lets a user send every state event and ban: the highest of them.
fn level_to_clone(levels: &Map<String, Value>) -> i64 {
    let highest_event = levels
        .get("events")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::values)
        .filter_map(level_of)
        .max()
        .unwrap_or(0);
    level(levels, "state_default", DEFAULT_STATE_LEVEL)
        .max(level(levels, "ban", DEFAULT_STATE_LEVEL))
        .max(highest_event)
}

/// `levels` without the room's creators in `users`: v12 creators are implicit.
fn without_creators(levels: &Map<String, Value>, creators: &[String]) -> Map<String, Value> {
    let mut content = levels.clone();
    if let Some(Value::Object(users)) = content.get_mut("users") {
        users.retain(|user, _| !creators.iter().any(|creator| creator == user));
    }
    content
}

/// `value` with a numeric string turned into an integer; anything else as it is.
fn integer_of(value: &Value) -> Value {
    if value.is_string() {
        level_of(value).map_or_else(|| value.clone(), |number| json!(number))
    } else {
        value.clone()
    }
}

/// `map` with every entry's numeric string turned into an integer.
fn integer_entries(map: &Map<String, Value>) -> Map<String, Value> {
    map.iter()
        .map(|(key, value)| (key.clone(), integer_of(value)))
        .collect()
}

/// `levels` as a room of `version` can hold them.
///
/// Rooms of version 9 and below may carry string integers; from version 10
/// on the levels must be integers, so a copy into such a room converts them.
fn integer_levels(
    levels: &Map<String, Value>,
    version: SupportedRoomVersion,
) -> Map<String, Value> {
    if !version.requires_integer_power_levels() {
        return levels.clone();
    }
    levels
        .iter()
        .map(|(key, value)| {
            let converted = match (key.as_str(), value) {
                ("users" | "events" | "notifications", Value::Object(inner)) => {
                    Value::Object(integer_entries(inner))
                }
                _ => integer_of(value),
            };
            (key.clone(), converted)
        })
        .collect()
}

/// The power levels the new room gets, as copied from the old room's `levels`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct NewLevels {
    /// The levels sent first: `user` raised to send every copied event.
    pub(super) initial: Map<String, Value>,
    /// The levels the room keeps: the old room's own.
    pub(super) kept: Map<String, Value>,
}

/// The power levels for the new room, from the old room's levels `old`.
///
/// `creators` are the new room's creators: in v12 they are left out of
/// `users` because their power is implicit. Elsewhere `user` is raised to
/// the level needed to copy every state event, if they are below it.
pub(super) fn new_levels(
    old: &Map<String, Value>,
    version: SupportedRoomVersion,
    creators: &[String],
    user: &str,
) -> NewLevels {
    let normalized = integer_levels(old, version);
    let levels = &normalized;
    if version.creates_room_id_from_hash() {
        let kept = without_creators(levels, creators);
        return NewLevels {
            initial: kept.clone(),
            kept,
        };
    }
    let mut initial = levels.clone();
    let needed = level_to_clone(levels);
    if user_level(levels, user) < needed {
        let mut users = levels
            .get("users")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        let _previous = users.insert(user.to_owned(), json!(needed));
        let _replaced = initial.insert("users".to_owned(), Value::Object(users));
    }
    NewLevels {
        initial,
        kept: levels.clone(),
    }
}

/// The level the old room's `invite` and `events_default` are raised to.
///
/// 50, or one above `users_default` if that is higher, so ordinary users can
/// no longer speak or invite.
pub(super) fn restricted_level(levels: &Map<String, Value>) -> i64 {
    level(levels, "users_default", 0)
        .saturating_add(1)
        .max(RESTRICTED_FLOOR)
}

/// The old room's power levels with `invite` and `events_default` raised.
///
/// `None` when both are at [`restricted_level`] or above already.
pub(super) fn restricted(levels: &Map<String, Value>) -> Option<Map<String, Value>> {
    let target = restricted_level(levels);
    let mut content = levels.clone();
    let mut changed = false;
    for key in ["invite", "events_default"] {
        if level(levels, key, 0) < target {
            let _previous = content.insert(key.to_owned(), json!(target));
            changed = true;
        }
    }
    changed.then_some(content)
}

/// The content of the new room's `m.room.create` event.
///
/// `predecessor` names the old room, and the tombstone for versions that
/// keep the event ID. The room type and a `m.federate` of `false` carry
/// over; `additional_creators` only count in v12.
pub(super) fn create_content(
    old_create: &Value,
    old_room_id: &str,
    tombstone_id: Option<&str>,
    additional_creators: &[String],
) -> Value {
    let mut predecessor = json!({"room_id": old_room_id});
    if let (Some(id), Some(object)) = (tombstone_id, predecessor.as_object_mut()) {
        let _previous = object.insert("event_id".to_owned(), json!(id));
    }
    let mut content = Map::new();
    let _predecessor = content.insert("predecessor".to_owned(), predecessor);
    if let Some(room_type) = old_create.pointer("/content/type") {
        let _previous = content.insert("type".to_owned(), room_type.clone());
    }
    if old_create.pointer("/content/m.federate") == Some(&Value::Bool(false)) {
        let _previous = content.insert("m.federate".to_owned(), Value::Bool(false));
    }
    if !additional_creators.is_empty() {
        let _previous =
            content.insert("additional_creators".to_owned(), json!(additional_creators));
    }
    Value::Object(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The upgrading user.
    const ALICE: &str = "@alice:example.test";
    /// Another user.
    const BOB: &str = "@bob:example.test";

    /// `value` as a levels map.
    fn levels(value: &Value) -> Map<String, Value> {
        value.as_object().cloned().expect("an object")
    }

    #[test]
    fn sender_level_follows_users_then_the_default() {
        let content = levels(&json!({"users": {ALICE: 100}, "users_default": 10}));
        let v11 = SupportedRoomVersion::V11;

        assert_eq!(sender_level(Some(&content), v11, &[], ALICE), 100, "listed");
        assert_eq!(sender_level(Some(&content), v11, &[], BOB), 10, "default");
    }

    #[test]
    fn sender_level_without_power_levels_makes_the_creator_100() {
        let creators = [ALICE.to_owned()];
        let v11 = SupportedRoomVersion::V11;

        assert_eq!(sender_level(None, v11, &creators, ALICE), 100, "creator");
        assert_eq!(sender_level(None, v11, &creators, BOB), 0, "anyone else");
    }

    #[test]
    fn v12_creators_have_infinite_power_even_when_listed_low() {
        let content = levels(&json!({"users": {ALICE: 1}}));
        let creators = [ALICE.to_owned()];

        assert_eq!(
            sender_level(Some(&content), SupportedRoomVersion::V12, &creators, ALICE),
            i64::MAX,
            "infinite"
        );
        assert_eq!(
            sender_level(Some(&content), SupportedRoomVersion::V11, &creators, ALICE),
            1,
            "the list rules before v12"
        );
    }

    #[test]
    fn required_level_prefers_the_event_then_state_default() {
        let content = levels(&json!({"events": {TOMBSTONE: 75}, "state_default": 60}));

        assert_eq!(required_level(Some(&content), TOMBSTONE), 75, "the event");
        assert_eq!(required_level(Some(&content), "m.room.name"), 60, "default");
        assert_eq!(required_level(None, TOMBSTONE), 50, "no power levels");
    }

    #[test]
    fn a_user_below_the_clone_level_is_raised_and_the_old_levels_are_kept() {
        let content = levels(&json!({
            "users": {ALICE: 100},
            "events": {"m.room.name": 120},
            "state_default": 50,
        }));

        let result = new_levels(&content, SupportedRoomVersion::V10, &[], ALICE);

        assert_eq!(
            result.initial["users"][ALICE], 120,
            "raised to send the name"
        );
        assert_eq!(result.kept, content, "the old levels come back");
    }

    #[test]
    fn a_user_at_the_clone_level_is_left_alone() {
        let content = levels(&json!({"users": {ALICE: 100}, "events": {"m.room.name": 100}}));

        let result = new_levels(&content, SupportedRoomVersion::V11, &[], ALICE);

        assert_eq!(result.initial, content, "nothing to raise");
        assert_eq!(result.kept, content, "nothing to restore");
    }

    #[test]
    fn a_user_missing_from_users_is_added_when_raised() {
        let content = levels(&json!({"state_default": 50}));

        let result = new_levels(&content, SupportedRoomVersion::V11, &[], ALICE);

        assert_eq!(
            result.initial["users"][ALICE], 50,
            "added at the state level"
        );
        assert!(!result.kept.contains_key("users"), "not kept");
    }

    #[test]
    fn v12_leaves_the_creators_out_of_users() {
        let content = levels(&json!({"users": {ALICE: 100, BOB: 50}}));
        let creators = [ALICE.to_owned()];

        let result = new_levels(&content, SupportedRoomVersion::V12, &creators, ALICE);

        assert_eq!(result.initial, result.kept, "no raise in v12");
        assert_eq!(result.kept["users"], json!({BOB: 50}), "only the others");
    }

    #[test]
    fn restriction_raises_invite_and_events_default_to_50() {
        let content = levels(&json!({"events_default": 0, "invite": 0, "ban": 50}));

        let result = restricted(&content).expect("it changes");

        assert_eq!(result["events_default"], 50, "events_default");
        assert_eq!(result["invite"], 50, "invite");
        assert_eq!(result["ban"], 50, "the rest stays");
    }

    #[test]
    fn restriction_goes_above_users_default_and_never_lowers() {
        let content = levels(&json!({"users_default": 60, "events_default": 90, "invite": 0}));

        let result = restricted(&content).expect("it changes");

        assert_eq!(result["events_default"], 90, "already higher");
        assert_eq!(result["invite"], 61, "one above users_default");
        assert_eq!(restricted_level(&content), 61, "the level aimed for");
    }

    #[test]
    fn restriction_of_a_restricted_room_is_none() {
        let content = levels(&json!({"events_default": 50, "invite": 50}));

        assert_eq!(restricted(&content), None, "nothing to do");
    }

    #[test]
    fn create_content_links_the_old_room_and_copies_type_and_federate() {
        let old = json!({"content": {"type": "m.space", "m.federate": false}});

        let content = create_content(&old, "!old:example.test", Some("$tomb"), &[]);

        assert_eq!(
            content,
            json!({
                "predecessor": {"room_id": "!old:example.test", "event_id": "$tomb"},
                "type": "m.space",
                "m.federate": false,
            }),
            "predecessor, type and federate"
        );
    }

    #[test]
    fn create_content_without_event_id_or_extras_is_just_the_predecessor() {
        let old = json!({"content": {"m.federate": true}});

        let content = create_content(&old, "!old:example.test", None, &[]);

        assert_eq!(
            content,
            json!({"predecessor": {"room_id": "!old:example.test"}}),
            "only the room"
        );
    }

    #[test]
    fn create_content_carries_additional_creators() {
        let content = create_content(&json!({}), "!old:example.test", None, &[BOB.to_owned()]);

        assert_eq!(content["additional_creators"], json!([BOB]), "the creators");
    }

    #[test]
    fn string_levels_are_read_in_old_rooms() {
        let content = levels(&json!({
            "users": {ALICE: "100"},
            "users_default": "60",
            "events": {TOMBSTONE: "75"},
            "state_default": "60",
        }));
        let v8 = SupportedRoomVersion::V8;

        assert_eq!(sender_level(Some(&content), v8, &[], ALICE), 100, "listed");
        assert_eq!(sender_level(Some(&content), v8, &[], BOB), 60, "default");
        assert_eq!(required_level(Some(&content), TOMBSTONE), 75, "the event");
        assert_eq!(restricted_level(&content), 61, "one above \"60\"");
    }

    #[test]
    fn a_copy_into_v10_or_later_turns_string_levels_into_integers() {
        let content = levels(&json!({
            "users": {ALICE: "100", BOB: 10},
            "events": {"m.room.name": "50"},
            "notifications": {"room": "20"},
            "ban": "70",
            "state_default": "not a number",
        }));

        let result = new_levels(&content, SupportedRoomVersion::V10, &[], ALICE);

        assert_eq!(
            Value::Object(result.kept),
            json!({
                "users": {ALICE: 100, BOB: 10},
                "events": {"m.room.name": 50},
                "notifications": {"room": 20},
                "ban": 70,
                "state_default": "not a number",
            }),
            "numeric strings became integers, the rest stayed"
        );
    }

    #[test]
    fn a_copy_into_an_old_room_keeps_string_levels() {
        let content = levels(&json!({"users": {ALICE: "100"}, "ban": "70"}));

        let result = new_levels(&content, SupportedRoomVersion::V9, &[], ALICE);

        assert_eq!(result.kept, content, "version 9 may hold strings");
    }
}
