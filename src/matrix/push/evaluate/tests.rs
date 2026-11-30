//! Tests of push rule evaluation: the conditions, the rule order and the room walk.

mod room;

use std::collections::HashMap;

use ruma::{OwnedUserId, UserId};
use serde_json::{Value, json};

use super::{
    Actions,
    matcher::{Matcher, RoomContext, UserContext},
    power::Power,
};
use crate::{
    matrix::push::rules::{assemble, ruleset_json},
    models::matrix_push_rule::{Kind, RuleOverride, StoredRule},
};

/// The room the pure tests evaluate in.
const ROOM: &str = "!room:example.org";

/// The user the pure tests evaluate for.
fn alice() -> OwnedUserId {
    UserId::parse("@alice:example.org").expect("a valid user id")
}

/// Alice's ruleset in JSON, with her `rules` and `overrides`.
fn ruleset_of(rules: &[StoredRule], overrides: &[RuleOverride]) -> Value {
    let ruleset = assemble(&alice(), rules, overrides).expect("the ruleset assembles");
    ruleset_json(&ruleset).expect("the ruleset writes as JSON")
}

/// The plain default ruleset.
fn defaults() -> Value {
    ruleset_of(&[], &[])
}

/// A room of `member_count` joined members whose event sender has `sender_level`.
fn room_of(member_count: i64, sender_level: i64) -> RoomContext {
    RoomContext {
        room_id: ROOM.to_owned(),
        member_count,
        power: Power {
            sender_level,
            notifications: HashMap::new(),
        },
    }
}

/// An event of `kind` sent by Bob with `content`.
fn event_of(kind: &str, content: &Value) -> Value {
    json!({
        "event_id": "$event",
        "type": kind,
        "sender": "@bob:example.org",
        "room_id": ROOM,
        "content": content,
    })
}

/// A text message from Bob with `body`.
fn message(body: &str) -> Value {
    event_of(
        "m.room.message",
        &json!({"msgtype": "m.text", "body": body}),
    )
}

/// The actions `ruleset` gives Alice (called `name` in the room) for `event`.
fn run(event: &Value, room: &RoomContext, ruleset: &Value, name: Option<&str>) -> Actions {
    let sender = event["sender"].as_str().expect("the event has a sender");
    let user = UserContext {
        user_id: "@alice:example.org",
        display_name: name,
    };
    Matcher::new(event, sender, room).actions(ruleset, &user)
}

/// A user rule of `kind` notifying or not by `actions`, matching `body` words.
fn user_rule(kind: Kind, rule_id: &str, actions: &Value) -> StoredRule {
    StoredRule {
        kind: kind.as_str().to_owned(),
        rule_id: rule_id.to_owned(),
        ordering: 0,
        conditions: json!([{"kind": "event_match", "key": "content.body", "pattern": "lunch"}]),
        actions: actions.clone(),
        pattern: Some("lunch".to_owned()),
        enabled: true,
    }
}

/// An override that turns `.m.rule.master` on.
fn master_on() -> RuleOverride {
    RuleOverride {
        rule_id: ".m.rule.master".to_owned(),
        enabled: Some(true),
        actions: None,
    }
}

/// A message in a group room notifies without a highlight.
#[test]
fn a_plain_message_notifies_without_highlight() {
    let actions = run(&message("hello"), &room_of(3, 0), &defaults(), None);
    assert!(actions.notify, "notifies");
    assert!(!actions.highlight, "no highlight");
    assert_eq!(actions.sound, None, "no sound");
}

/// An `m.mentions` entry for the user's ID notifies and highlights.
#[test]
fn a_mention_by_user_id_highlights() {
    let mentioned = event_of(
        "m.room.message",
        &json!({"msgtype": "m.text", "body": "hi", "m.mentions": {"user_ids": ["@alice:example.org"]}}),
    );
    let actions = run(&mentioned, &room_of(3, 0), &defaults(), None);
    assert!(actions.notify, "notifies");
    assert!(actions.highlight, "highlights");
    let other = event_of(
        "m.room.message",
        &json!({"msgtype": "m.text", "body": "hi", "m.mentions": {"user_ids": ["@carol:example.org"]}}),
    );
    let not_me = run(&other, &room_of(3, 0), &defaults(), None);
    assert!(!not_me.highlight, "another user's mention is not mine");
}

/// The display name as a word of the body highlights, unless the event has `m.mentions`.
#[test]
fn the_legacy_display_name_match_highlights() {
    let actions = run(
        &message("Hello, ALLY!"),
        &room_of(3, 0),
        &defaults(),
        Some("Ally"),
    );
    assert!(actions.notify && actions.highlight, "highlights");
    let longer = run(
        &message("hello allys"),
        &room_of(3, 0),
        &defaults(),
        Some("Ally"),
    );
    assert!(!longer.highlight, "only a whole word");
    let nameless = run(&message("hello ally"), &room_of(3, 0), &defaults(), None);
    assert!(!nameless.highlight, "no display name, no match");
    let intentional = event_of(
        "m.room.message",
        &json!({"msgtype": "m.text", "body": "hello ally", "m.mentions": {}}),
    );
    let silenced = run(&intentional, &room_of(3, 0), &defaults(), Some("Ally"));
    assert!(!silenced.highlight, "m.mentions replaces the legacy rule");
}

/// `@room` highlights when the sender may notify the room, and not otherwise.
#[test]
fn room_mentions_need_the_power_to_notify() {
    let at_room = event_of(
        "m.room.message",
        &json!({"msgtype": "m.text", "body": "all", "m.mentions": {"room": true}}),
    );
    let allowed = run(&at_room, &room_of(5, 50), &defaults(), None);
    assert!(allowed.notify && allowed.highlight, "with power");
    let denied = run(&at_room, &room_of(5, 49), &defaults(), None);
    assert!(denied.notify, "still a message");
    assert!(!denied.highlight, "without power it is no room mention");

    let legacy = StoredRule {
        conditions: json!([
            {"kind": "event_match", "key": "content.body", "pattern": "@room"},
            {"kind": "sender_notification_permission", "key": "room"},
        ]),
        actions: json!(["notify", {"set_tweak": "highlight"}]),
        ..user_rule(Kind::Override, "legacy_room", &json!([]))
    };
    let ruleset = ruleset_of(&[legacy], &[]);
    let shout = message("@room wake up");
    assert!(
        run(&shout, &room_of(5, 50), &ruleset, None).highlight,
        "with power"
    );
    assert!(
        !run(&shout, &room_of(5, 0), &ruleset, None).highlight,
        "without power"
    );
}

/// A room of two members matches `.m.rule.room_one_to_one`, with its sound.
#[test]
fn a_one_to_one_room_rule_matches() {
    let chat = run(&message("hello"), &room_of(2, 0), &defaults(), None);
    assert!(chat.notify, "notifies");
    assert_eq!(
        chat.sound.as_deref(),
        Some("default"),
        "the one-to-one sound"
    );
    let group = run(&message("hello"), &room_of(3, 0), &defaults(), None);
    assert_eq!(group.sound, None, "a group room has no sound");
}

/// An encrypted event matches the encrypted rules, one-to-one or not.
#[test]
fn an_encrypted_event_matches_the_encrypted_rules() {
    let sealed = event_of(
        "m.room.encrypted",
        &json!({"algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "Alice"}),
    );
    let group = run(&sealed, &room_of(3, 0), &defaults(), Some("Alice"));
    assert!(group.notify, "notifies");
    assert!(!group.highlight, "the opaque content has no body to read");
    let chat = run(&sealed, &room_of(2, 0), &defaults(), None);
    assert_eq!(
        chat.sound.as_deref(),
        Some("default"),
        "one-to-one encrypted"
    );

    let quiet = RuleOverride {
        rule_id: ".m.rule.encrypted".to_owned(),
        enabled: None,
        actions: Some(json!(["dont_notify"])),
    };
    let ruleset = ruleset_of(&[], &[quiet]);
    assert!(
        !run(&sealed, &room_of(3, 0), &ruleset, None).notify,
        ".m.rule.encrypted decided it"
    );
    assert!(
        run(&message("hello"), &room_of(3, 0), &ruleset, None).notify,
        "other events are untouched"
    );
}

/// The master rule, once enabled, silences everything, mentions included.
#[test]
fn the_master_rule_disables_all() {
    let ruleset = ruleset_of(&[], &[master_on()]);
    let mentioned = event_of(
        "m.room.message",
        &json!({"body": "hi", "m.mentions": {"user_ids": ["@alice:example.org"]}}),
    );
    for (event, count) in [(message("hello"), 3), (mentioned, 2)] {
        assert_eq!(
            run(&event, &room_of(count, 100), &ruleset, Some("Alice")),
            Actions::default(),
            "nothing notifies"
        );
    }
}

/// A user's rule is read before the defaults, and a disabled one is skipped.
#[test]
fn a_user_rule_overrides_the_defaults() {
    let mute = user_rule(Kind::Override, "mute_lunch", &json!(["dont_notify"]));
    let ruleset = ruleset_of(std::slice::from_ref(&mute), &[]);
    assert!(
        !run(&message("lunch?"), &room_of(3, 0), &ruleset, None).notify,
        "muted"
    );
    assert!(
        run(&message("dinner?"), &room_of(3, 0), &ruleset, None).notify,
        "others notify"
    );

    let off = StoredRule {
        enabled: false,
        ..mute
    };
    let skipped = ruleset_of(&[off], &[]);
    assert!(
        run(&message("lunch?"), &room_of(3, 0), &skipped, None).notify,
        "disabled rule"
    );

    let keyword = user_rule(
        Kind::Content,
        "keyword",
        &json!(["notify", {"set_tweak": "highlight"}, {"set_tweak": "sound", "value": "ping"}]),
    );
    let loud = run(
        &message("Lunch time"),
        &room_of(3, 0),
        &ruleset_of(&[keyword], &[]),
        None,
    );
    assert!(loud.notify && loud.highlight, "content rule");
    assert_eq!(loud.sound.as_deref(), Some("ping"), "its sound");
}

/// Room and sender rules match by rule ID.
#[test]
fn room_and_sender_rules_match_by_id() {
    let quiet_room = user_rule(Kind::Room, ROOM, &json!(["dont_notify"]));
    let quiet_sender = user_rule(Kind::Sender, "@bob:example.org", &json!(["dont_notify"]));
    let other = user_rule(Kind::Room, "!other:example.org", &json!(["dont_notify"]));
    assert!(
        !run(
            &message("hi"),
            &room_of(3, 0),
            &ruleset_of(&[quiet_room], &[]),
            None
        )
        .notify,
        "the room rule"
    );
    assert!(
        !run(
            &message("hi"),
            &room_of(3, 0),
            &ruleset_of(&[quiet_sender], &[]),
            None
        )
        .notify,
        "the sender rule"
    );
    assert!(
        run(
            &message("hi"),
            &room_of(3, 0),
            &ruleset_of(&[other], &[]),
            None
        )
        .notify,
        "another room's rule"
    );
}

/// `Actions` reads notify, the highlight tweak (absent value means true) and the sound.
#[test]
fn actions_are_read_from_a_rule() {
    let rule = json!({"actions": ["notify", {"set_tweak": "highlight"}, {"set_tweak": "sound", "value": "s"}]});
    let read = Actions::from_rule(&rule);
    assert_eq!(
        read,
        Actions {
            notify: true,
            highlight: true,
            sound: Some("s".to_owned())
        },
        "all three"
    );
    let off = Actions::from_rule(
        &json!({"actions": ["dont_notify", {"set_tweak": "highlight", "value": false}]}),
    );
    assert_eq!(off, Actions::default(), "nothing");
    assert_eq!(
        Actions::from_rule(&json!({})),
        Actions::default(),
        "no actions"
    );
}
