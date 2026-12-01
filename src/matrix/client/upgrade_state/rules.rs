//! Rewriting a user's push rules of an old room for its replacement.
//!
//! Pure functions, as Synapse's `copy_push_rule_from_room_to_room`: a `room`
//! rule whose ID is the old room becomes one whose ID is the new room, and an
//! `override` or `underride` rule with a condition on `room_id` equal to the
//! old room gets a copy whose conditions name the new room. Disabled rules,
//! and rules of any other kind or room, are not copied.

use serde_json::Value;

use crate::models::matrix_push_rule::{Kind, StoredRule};

/// Whether `condition` is on the `room_id` of `old_room`.
fn names_room(condition: &Value, old_room: &str) -> bool {
    condition.get("key").and_then(Value::as_str) == Some("room_id")
        && condition.get("pattern").and_then(Value::as_str) == Some(old_room)
}

/// The conditions of `rule` with every `room_id` condition on `old_room` moved to `new_room`.
fn moved_conditions(conditions: &Value, old_room: &str, new_room: &str) -> Value {
    let Some(list) = conditions.as_array() else {
        return conditions.clone();
    };
    Value::Array(
        list.iter()
            .map(|condition| {
                let mut moved = condition.clone();
                if names_room(condition, old_room)
                    && let Some(object) = moved.as_object_mut()
                {
                    let _previous = object.insert("pattern".to_owned(), Value::from(new_room));
                }
                moved
            })
            .collect(),
    )
}

/// The ID of the copy of the `override` or `underride` rule `rule_id`.
///
/// The old room's ID inside it becomes the new room's; an ID without it is
/// replaced by the new room's ID, as Synapse names the copy.
fn copied_id(rule_id: &str, old_room: &str, new_room: &str) -> String {
    if rule_id.contains(old_room) {
        rule_id.replace(old_room, new_room)
    } else {
        new_room.to_owned()
    }
}

/// The copy of `rule` (of `kind`) for `new_room`, or `None` when it is not about `old_room`.
#[must_use]
pub fn copy_for_new_room(
    kind: Kind,
    rule: &StoredRule,
    old_room: &str,
    new_room: &str,
) -> Option<StoredRule> {
    if !rule.enabled || old_room == new_room {
        return None;
    }
    match kind {
        Kind::Room if rule.rule_id == old_room => Some(StoredRule {
            rule_id: new_room.to_owned(),
            ..rule.clone()
        }),
        Kind::Override | Kind::Underride => {
            let on_room = rule
                .conditions
                .as_array()
                .is_some_and(|list| list.iter().any(|condition| names_room(condition, old_room)));
            on_room.then(|| StoredRule {
                rule_id: copied_id(&rule.rule_id, old_room, new_room),
                conditions: moved_conditions(&rule.conditions, old_room, new_room),
                ..rule.clone()
            })
        }
        Kind::Room | Kind::Content | Kind::Sender => None,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// The room that was upgraded.
    const OLD: &str = "!old:example.test";
    /// Its replacement.
    const NEW: &str = "!new:example.test";

    /// A stored rule of `kind` with `rule_id` and `conditions`.
    fn rule(kind: Kind, rule_id: &str, conditions: &Value) -> StoredRule {
        StoredRule {
            kind: kind.as_str().to_owned(),
            rule_id: rule_id.to_owned(),
            ordering: 3,
            conditions: conditions.clone(),
            actions: json!(["dont_notify"]),
            pattern: None,
            enabled: true,
        }
    }

    #[test]
    fn a_room_rule_of_the_old_room_moves_to_the_new_id() {
        let copy = copy_for_new_room(Kind::Room, &rule(Kind::Room, OLD, &json!([])), OLD, NEW)
            .expect("copied");
        assert_eq!(copy.rule_id, NEW, "the new room's ID");
        assert_eq!(copy.actions, json!(["dont_notify"]), "the actions stay");
    }

    #[test]
    fn a_room_rule_of_another_room_is_not_copied() {
        let other = rule(Kind::Room, "!other:example.test", &json!([]));
        assert_eq!(copy_for_new_room(Kind::Room, &other, OLD, NEW), None);
    }

    #[test]
    fn an_override_on_the_old_room_gets_conditions_on_the_new_one() {
        let conditions = json!([
            {"kind": "event_match", "key": "room_id", "pattern": OLD},
            {"kind": "event_match", "key": "type", "pattern": "m.room.message"},
        ]);
        let copy = copy_for_new_room(
            Kind::Override,
            &rule(Kind::Override, OLD, &conditions),
            OLD,
            NEW,
        )
        .expect("copied");
        assert_eq!(copy.rule_id, NEW, "the old room's ID inside the rule ID");
        assert_eq!(
            copy.conditions,
            json!([
                {"kind": "event_match", "key": "room_id", "pattern": NEW},
                {"kind": "event_match", "key": "type", "pattern": "m.room.message"},
            ]),
            "only the room condition changes"
        );
    }

    #[test]
    fn an_underride_with_an_unrelated_id_is_named_for_the_new_room() {
        let conditions = json!([{"kind": "event_match", "key": "room_id", "pattern": OLD}]);
        let copy = copy_for_new_room(
            Kind::Underride,
            &rule(Kind::Underride, "mine", &conditions),
            OLD,
            NEW,
        )
        .expect("copied");
        assert_eq!(copy.rule_id, NEW, "named for the new room");
    }

    #[test]
    fn rules_about_other_rooms_or_other_keys_are_not_copied() {
        let other_room = json!([{"kind": "event_match", "key": "room_id", "pattern": "!x:y"}]);
        let other_key = json!([{"kind": "event_match", "key": "sender", "pattern": OLD}]);
        for conditions in [other_room, other_key, json!([])] {
            assert_eq!(
                copy_for_new_room(
                    Kind::Override,
                    &rule(Kind::Override, "r", &conditions),
                    OLD,
                    NEW
                ),
                None,
                "{conditions}"
            );
        }
    }

    #[test]
    fn disabled_rules_and_other_kinds_are_not_copied() {
        let conditions = json!([{"kind": "event_match", "key": "room_id", "pattern": OLD}]);
        let mut disabled = rule(Kind::Override, "r", &conditions);
        disabled.enabled = false;
        assert_eq!(copy_for_new_room(Kind::Override, &disabled, OLD, NEW), None);
        let content = rule(Kind::Content, OLD, &conditions);
        assert_eq!(copy_for_new_room(Kind::Content, &content, OLD, NEW), None);
        let sender = rule(Kind::Sender, OLD, &conditions);
        assert_eq!(copy_for_new_room(Kind::Sender, &sender, OLD, NEW), None);
    }

    #[test]
    fn the_same_room_is_never_copied_onto_itself() {
        assert_eq!(
            copy_for_new_room(Kind::Room, &rule(Kind::Room, OLD, &json!([])), OLD, OLD),
            None
        );
    }
}
