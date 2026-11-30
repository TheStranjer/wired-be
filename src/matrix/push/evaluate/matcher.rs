//! Walks a user's ruleset against one event: the spec's "Conditions".
//!
//! The ruleset is read in its JSON form (see
//! [`ruleset_json`](crate::matrix::push::rules::ruleset_json)), the rules in
//! priority order: override, content, room, sender, underride. The first
//! enabled rule whose conditions all hold decides the [`Actions`]. A condition
//! of an unknown kind never holds, as the spec says. Compiled globs are kept
//! for the life of the [`Matcher`], so a pattern shared by many users' rules
//! compiles once.

use std::collections::HashMap;

use regex::Regex;
use serde_json::Value;

use super::{
    Actions,
    glob::{self, Mode},
    power::Power,
};

/// The rule kinds in the order they are evaluated.
const KINDS: [&str; 5] = ["override", "content", "room", "sender", "underride"];
/// The default rules the mention rules replace: they stay silent for an event with `m.mentions`.
const LEGACY_MENTION_RULES: [&str; 3] = [
    ".m.rule.contains_display_name",
    ".m.rule.contains_user_name",
    ".m.rule.roomnotif",
];
/// The property whose value a pattern matches by words.
const BODY_KEY: &str = "content.body";

/// What is true of the room for every user the event is evaluated for.
#[derive(Clone, Debug)]
pub struct RoomContext {
    /// The room's ID.
    pub room_id: String,
    /// How many members are joined to the room, local and remote.
    pub member_count: i64,
    /// The sender's power to notify.
    pub power: Power,
}

/// What differs per user: their ID and their display name in the room.
#[derive(Clone, Copy, Debug)]
pub struct UserContext<'a> {
    /// The user's Matrix ID.
    pub user_id: &'a str,
    /// The user's display name in the room, if they have one.
    pub display_name: Option<&'a str>,
}

/// Evaluates rulesets against one event.
#[derive(Debug)]
pub struct Matcher<'a> {
    /// The event's PDU.
    event: &'a Value,
    /// The event's sender.
    sender: &'a str,
    /// What is true of the room.
    room: &'a RoomContext,
    /// The globs compiled so far; `None` for one that could not compile.
    globs: HashMap<(String, Mode), Option<Regex>>,
}

impl<'a> Matcher<'a> {
    /// A matcher for `event`, sent by `sender` in `room`.
    #[must_use]
    pub fn new(event: &'a Value, sender: &'a str, room: &'a RoomContext) -> Self {
        Self {
            event,
            sender,
            room,
            globs: HashMap::new(),
        }
    }

    /// The actions of the first rule in `ruleset` that matches the event for `user`.
    ///
    /// No matching rule gives no actions: the event does not notify.
    #[must_use]
    pub fn actions(&mut self, ruleset: &Value, user: &UserContext<'_>) -> Actions {
        let has_mentions = self
            .event
            .pointer("/content/m.mentions")
            .is_some_and(Value::is_object);
        KINDS
            .into_iter()
            .find_map(|kind| self.first_match(kind, ruleset, user, has_mentions))
            .map_or_else(Actions::default, Actions::from_rule)
    }

    /// The first enabled rule of `kind` in `ruleset` that matches the event for `user`.
    ///
    /// `has_mentions` silences the legacy mention rules.
    fn first_match<'r>(
        &mut self,
        kind: &str,
        ruleset: &'r Value,
        user: &UserContext<'_>,
        has_mentions: bool,
    ) -> Option<&'r Value> {
        ruleset
            .get(kind)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|rule| {
                let silenced = has_mentions && is_legacy_mention_rule(rule);
                is_enabled(rule) && !silenced && self.rule_matches(kind, rule, user)
            })
    }

    /// Whether `rule` of `kind` matches the event for `user`.
    fn rule_matches(&mut self, kind: &str, rule: &Value, user: &UserContext<'_>) -> bool {
        match kind {
            "room" => rule_id(rule) == Some(self.room.room_id.as_str()),
            "sender" => rule_id(rule) == Some(self.sender),
            "content" => rule
                .get("pattern")
                .and_then(Value::as_str)
                .is_some_and(|pattern| self.body_matches(pattern)),
            _ => rule
                .get("conditions")
                .and_then(Value::as_array)
                .is_none_or(|conditions| {
                    conditions
                        .iter()
                        .all(|condition| self.condition_matches(condition, user))
                }),
        }
    }

    /// Whether `condition` holds for the event and `user`.
    fn condition_matches(&mut self, condition: &Value, user: &UserContext<'_>) -> bool {
        let Some(kind) = str_field(condition, "kind") else {
            return false;
        };
        match kind {
            "event_match" => self.event_match(condition),
            "event_property_is" => property_is(self.event, condition),
            "event_property_contains" => property_contains(self.event, condition),
            "contains_display_name" => self.contains_display_name(user),
            "room_member_count" => member_count_holds(condition, self.room.member_count),
            "sender_notification_permission" => {
                str_field(condition, "key").is_some_and(|key| self.room.power.can_notify(key))
            }
            "is_user_mention" => mentions_user(self.event, user.user_id),
            "is_room_mention" => mentions_room(self.event) && self.room.power.can_notify("room"),
            _ => false,
        }
    }

    /// The `event_match` condition: a glob against a string property.
    fn event_match(&mut self, condition: &Value) -> bool {
        let (Some(key), Some(pattern)) =
            (str_field(condition, "key"), str_field(condition, "pattern"))
        else {
            return false;
        };
        let event = self.event;
        let Some(text) = lookup(event, key).and_then(Value::as_str) else {
            return false;
        };
        let mode = if key == BODY_KEY {
            Mode::Words
        } else {
            Mode::Whole
        };
        self.glob_matches(pattern, text, mode)
    }

    /// The deprecated `contains_display_name` condition: the user's name as a word in the body.
    fn contains_display_name(&mut self, user: &UserContext<'_>) -> bool {
        let event = self.event;
        let Some(body) = lookup(event, BODY_KEY).and_then(Value::as_str) else {
            return false;
        };
        user.display_name
            .filter(|name| !name.is_empty())
            .is_some_and(|name| self.glob_matches(name, body, Mode::Literal))
    }

    /// Whether `pattern` matches the event's `content.body` by words.
    fn body_matches(&mut self, pattern: &str) -> bool {
        let event = self.event;
        lookup(event, BODY_KEY)
            .and_then(Value::as_str)
            .is_some_and(|body| self.glob_matches(pattern, body, Mode::Words))
    }

    /// Whether `pattern` matches `text` in `mode`, compiling the glob once.
    fn glob_matches(&mut self, pattern: &str, text: &str, mode: Mode) -> bool {
        let key = (pattern.to_owned(), mode);
        if !self.globs.contains_key(&key) {
            let compiled = glob::compile(pattern, mode);
            self.globs.extend([(key.clone(), compiled)]);
        }
        self.globs
            .get(&key)
            .and_then(Option::as_ref)
            .is_some_and(|regex| regex.is_match(text))
    }
}

/// A rule's `rule_id`.
fn rule_id(rule: &Value) -> Option<&str> {
    str_field(rule, "rule_id")
}

/// The string at `name` in `object`.
fn str_field<'v>(object: &'v Value, name: &str) -> Option<&'v str> {
    object.get(name).and_then(Value::as_str)
}

/// Whether the rule is enabled; a rule that does not say is.
fn is_enabled(rule: &Value) -> bool {
    rule.get("enabled").and_then(Value::as_bool).unwrap_or(true)
}

/// Whether the rule is one of the default rules that intentional mentions replace.
fn is_legacy_mention_rule(rule: &Value) -> bool {
    rule_id(rule).is_some_and(|id| LEGACY_MENTION_RULES.contains(&id))
}

/// The property of `event` at the dot-separated `key`.
///
/// A backslash escapes a dot or a backslash in a key part, as the spec's
/// "dot-separated property paths" say.
fn lookup<'v>(event: &'v Value, key: &str) -> Option<&'v Value> {
    split_key(key)
        .iter()
        .try_fold(event, |current, part| current.get(part.as_str()))
}

/// The parts of the dot-separated `key`, with escapes resolved.
fn split_key(key: &str) -> Vec<String> {
    let mut parts = vec![String::new()];
    let mut chars = key.chars().peekable();
    while let Some(next) = chars.next() {
        let escaped = next == '\\' && matches!(chars.peek(), Some('.' | '\\'));
        let literal = if escaped { chars.next() } else { Some(next) };
        match literal {
            Some('.') if !escaped => parts.push(String::new()),
            Some(character) => {
                if let Some(last) = parts.last_mut() {
                    last.push(character);
                }
            }
            None => {}
        }
    }
    parts
}

/// The `event_property_is` condition: the property equals `value` exactly.
fn property_is(event: &Value, condition: &Value) -> bool {
    let (Some(key), Some(value)) = (str_field(condition, "key"), condition.get("value")) else {
        return false;
    };
    lookup(event, key) == Some(value)
}

/// The `event_property_contains` condition: the array property has `value` as an element.
fn property_contains(event: &Value, condition: &Value) -> bool {
    let (Some(key), Some(value)) = (str_field(condition, "key"), condition.get("value")) else {
        return false;
    };
    lookup(event, key)
        .and_then(Value::as_array)
        .is_some_and(|elements| elements.contains(value))
}

/// The `room_member_count` condition: `count` fits the `is` comparison, `==` by default.
fn member_count_holds(condition: &Value, count: i64) -> bool {
    const OPERATORS: [&str; 5] = ["==", "<=", ">=", "<", ">"];
    let Some(spec) = condition.get("is").and_then(|value| {
        value
            .as_str()
            .map(str::to_owned)
            .or_else(|| value.as_i64().map(|number| number.to_string()))
    }) else {
        return false;
    };
    let (operator, digits) = OPERATORS
        .iter()
        .find_map(|operator| spec.strip_prefix(operator).map(|rest| (*operator, rest)))
        .unwrap_or(("==", spec.as_str()));
    let Ok(wanted) = digits.trim().parse::<i64>() else {
        return false;
    };
    match operator {
        "<" => count < wanted,
        ">" => count > wanted,
        "<=" => count <= wanted,
        ">=" => count >= wanted,
        _ => count == wanted,
    }
}

/// Whether the event's `m.mentions.user_ids` lists `user_id`.
fn mentions_user(event: &Value, user_id: &str) -> bool {
    event
        .pointer("/content/m.mentions/user_ids")
        .and_then(Value::as_array)
        .is_some_and(|ids| ids.iter().any(|each| each.as_str() == Some(user_id)))
}

/// Whether the event's `m.mentions.room` is `true`.
fn mentions_room(event: &Value) -> bool {
    event
        .pointer("/content/m.mentions/room")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// `split_key` resolves escaped dots and backslashes.
    #[test]
    fn keys_split_on_unescaped_dots() {
        assert_eq!(split_key("content.body"), ["content", "body"], "plain");
        assert_eq!(
            split_key(r"content.m\.mentions"),
            ["content", "m.mentions"],
            "escaped dot"
        );
        assert_eq!(split_key(r"a\\b.c"), [r"a\b", "c"], "escaped backslash");
        assert_eq!(split_key(r"a\b"), [r"a\b"], "a lone backslash");
    }

    /// `lookup` follows the path through objects and misses on anything else.
    #[test]
    fn lookup_walks_objects() {
        let event = json!({"content": {"m.mentions": {"room": true}, "body": "hi"}});
        assert_eq!(
            lookup(&event, "content.body"),
            Some(&json!("hi")),
            "a property"
        );
        assert_eq!(
            lookup(&event, r"content.m\.mentions.room"),
            Some(&json!(true)),
            "an escaped key"
        );
        assert_eq!(lookup(&event, "content.body.deeper"), None, "past a string");
        assert_eq!(lookup(&event, "content.absent"), None, "absent");
    }

    /// `room_member_count` reads its operator, `==` when there is none.
    #[test]
    fn member_counts_compare() {
        let holds = |spec: &str, count| member_count_holds(&json!({"is": spec}), count);
        assert!(holds("2", 2), "bare is ==");
        assert!(!holds("2", 3), "bare is ==, not it");
        assert!(holds("==2", 2), "==");
        assert!(holds(">2", 3), ">");
        assert!(!holds(">2", 2), "> is strict");
        assert!(holds(">=2", 2), ">=");
        assert!(holds("<3", 2), "<");
        assert!(holds("<=3", 3), "<=");
        assert!(!holds("x", 3), "not a number");
        assert!(!member_count_holds(&json!({}), 3), "no `is`");
    }

    /// The property conditions compare JSON values and array elements.
    #[test]
    fn property_conditions_compare_values() {
        let event = json!({"content": {"flag": true, "ids": ["@a:x", "@b:x"], "n": 3}});
        let is = |key: &str, value: Value| {
            property_is(
                &event,
                &json!({"kind": "event_property_is", "key": key, "value": value}),
            )
        };
        assert!(is("content.flag", json!(true)), "equal bool");
        assert!(!is("content.flag", json!(false)), "different bool");
        assert!(is("content.n", json!(3)), "equal number");
        assert!(!is("content.absent", json!(null)), "absent is not null");
        let contains = |key: &str, value: Value| {
            property_contains(
                &event,
                &json!({"kind": "event_property_contains", "key": key, "value": value}),
            )
        };
        assert!(contains("content.ids", json!("@b:x")), "an element");
        assert!(!contains("content.ids", json!("@c:x")), "not an element");
        assert!(!contains("content.flag", json!(true)), "not an array");
    }
}
