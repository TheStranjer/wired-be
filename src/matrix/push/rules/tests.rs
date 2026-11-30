//! Tests of the default ruleset, overrides, user rules and change detection.

use ruma::{OwnedUserId, UserId};
use serde_json::{Value, json};

use super::{assemble, changed_since, find_rule, rule_id_of, ruleset_for_account, ruleset_json};
use crate::{
    models::matrix_push_rule::{self, Kind, RuleOverride, StoredRule},
    test_fixtures::local_user,
};

/// The Matrix ID the pure tests build rulesets for.
fn alice() -> OwnedUserId {
    UserId::parse("@alice:example.org").expect("a valid user id")
}

/// A stored rule of `kind` with `rule_id` at `ordering`, notifying.
fn stored(kind: Kind, rule_id: &str, ordering: i32) -> StoredRule {
    StoredRule {
        kind: kind.as_str().to_owned(),
        rule_id: rule_id.to_owned(),
        ordering,
        conditions: json!([{"kind": "event_match", "key": "content.body", "pattern": "foo"}]),
        actions: json!(["notify"]),
        pattern: Some("foo".to_owned()),
        enabled: true,
    }
}

/// The IDs of `kind`'s rules in `rules`, in order.
fn ids(rules: &ruma::push::Ruleset, kind: Kind) -> Vec<String> {
    let json = ruleset_json(rules).expect("the ruleset writes as JSON");
    json[kind.as_str()]
        .as_array()
        .expect("every kind is listed")
        .iter()
        .filter_map(|rule| rule_id_of(rule).map(str::to_owned))
        .collect()
}

/// The default rule `rule_id` of `kind` for [`alice`], as JSON.
fn default_rule(kind: Kind, rule_id: &str) -> Value {
    let ruleset = assemble(&alice(), &[], &[]).expect("the defaults assemble");
    find_rule(&ruleset, kind, rule_id)
        .expect("the ruleset writes as JSON")
        .expect("the rule is a default of its kind")
}

/// The default set holds the spec's predefined rules, in their kinds.
#[test]
fn the_defaults_hold_the_predefined_rules() {
    let ruleset = assemble(&alice(), &[], &[]).unwrap();
    let json = ruleset_json(&ruleset).unwrap();
    for kind in Kind::ALL {
        assert!(
            json[kind.as_str()].is_array(),
            "{} is listed",
            kind.as_str()
        );
    }
    assert_eq!(
        ids(&ruleset, Kind::Override).first().map(String::as_str),
        Some(".m.rule.master"),
        "master leads the override rules"
    );
    for rule_id in [
        ".m.rule.suppress_notices",
        ".m.rule.invite_for_me",
        ".m.rule.contains_display_name",
    ] {
        assert!(
            ids(&ruleset, Kind::Override).contains(&rule_id.to_owned()),
            "{rule_id} is a default override rule"
        );
    }
    assert!(
        ids(&ruleset, Kind::Underride).contains(&".m.rule.encrypted".to_owned()),
        "encrypted is a default underride rule"
    );
}

/// `.m.rule.master` is a disabled default with no actions.
#[test]
fn master_is_a_disabled_default() {
    let master = default_rule(Kind::Override, ".m.rule.master");
    assert_eq!(master["default"], true, "default");
    assert_eq!(
        master["enabled"], false,
        "disabled until the user turns it on"
    );
    assert_eq!(master["actions"], json!([]), "no actions");
}

/// `.m.rule.contains_display_name` notifies and highlights on the display-name condition.
#[test]
fn contains_display_name_highlights() {
    let rule = default_rule(Kind::Override, ".m.rule.contains_display_name");
    assert_eq!(rule["enabled"], true, "enabled");
    let conditions = rule["conditions"].to_string();
    assert!(conditions.contains("contains_display_name"), "{conditions}");
    let actions = rule["actions"].to_string();
    assert!(actions.contains("notify"), "{actions}");
    assert!(actions.contains("highlight"), "{actions}");
}

/// `.m.rule.room_one_to_one` matches rooms of two members.
#[test]
fn room_one_to_one_matches_two_members() {
    let rule = default_rule(Kind::Underride, ".m.rule.room_one_to_one");
    let conditions = rule["conditions"].to_string();
    assert!(conditions.contains("room_member_count"), "{conditions}");
    assert!(conditions.contains('2'), "{conditions}");
    assert!(rule["actions"].to_string().contains("notify"), "notifies");
}

/// `.m.rule.encrypted` matches encrypted events.
#[test]
fn encrypted_matches_encrypted_events() {
    let rule = default_rule(Kind::Underride, ".m.rule.encrypted");
    assert!(
        rule["conditions"].to_string().contains("m.room.encrypted"),
        "{rule}"
    );
}

/// The user's localpart is the pattern of `.m.rule.contains_user_name`.
#[test]
fn the_localpart_is_substituted() {
    let rule = default_rule(Kind::Content, ".m.rule.contains_user_name");
    assert_eq!(rule["pattern"], "alice", "the localpart");
}

/// An override changes `enabled` and `actions` of a default and nothing else.
#[test]
fn an_override_is_applied_to_its_default() {
    let overrides = [
        RuleOverride {
            rule_id: ".m.rule.master".to_owned(),
            enabled: Some(true),
            actions: None,
        },
        RuleOverride {
            rule_id: ".m.rule.room_one_to_one".to_owned(),
            enabled: None,
            actions: Some(json!(["dont_notify"])),
        },
        RuleOverride {
            rule_id: ".m.rule.encrypted".to_owned(),
            enabled: Some(false),
            actions: Some(json!([])),
        },
    ];
    let ruleset = assemble(&alice(), &[], &overrides).unwrap();

    let find = |kind, rule_id| find_rule(&ruleset, kind, rule_id).unwrap().unwrap();
    let master = find(Kind::Override, ".m.rule.master");
    assert_eq!(master["enabled"], true, "master enabled");
    assert_eq!(master["actions"], json!([]), "master actions kept");
    let one_to_one = find(Kind::Underride, ".m.rule.room_one_to_one");
    assert_eq!(
        one_to_one["actions"],
        json!(["dont_notify"]),
        "actions changed"
    );
    assert_eq!(one_to_one["enabled"], true, "enabled kept");
    let encrypted = find(Kind::Underride, ".m.rule.encrypted");
    assert_eq!(encrypted["enabled"], false, "encrypted disabled");
    assert_eq!(encrypted["default"], true, "still a default rule");
    let untouched = find(Kind::Override, ".m.rule.contains_display_name");
    assert_eq!(
        untouched,
        default_rule(Kind::Override, ".m.rule.contains_display_name")
    );
}

/// User rules sit ahead of the defaults of their kind, by `ordering`; master stays first.
#[test]
fn user_rules_are_placed_by_kind_and_ordering() {
    let rules = [
        stored(Kind::Override, "mine_b", 1),
        stored(Kind::Override, "mine_a", 0),
        stored(Kind::Content, "keyword", 0),
        stored(Kind::Underride, "last_resort", 0),
        stored(Kind::Room, "!room:example.org", 0),
        stored(Kind::Sender, "@bob:example.org", 0),
    ];
    let ruleset = assemble(&alice(), &rules, &[]).unwrap();

    let overrides = ids(&ruleset, Kind::Override);
    assert_eq!(
        overrides
            .iter()
            .take(3)
            .map(String::as_str)
            .collect::<Vec<_>>(),
        [".m.rule.master", "mine_a", "mine_b"],
        "master, then the user's by ordering"
    );
    assert!(
        overrides.iter().any(|id| id == ".m.rule.suppress_notices"),
        "the other defaults follow"
    );
    assert_eq!(
        ids(&ruleset, Kind::Content).first().map(String::as_str),
        Some("keyword"),
        "a content rule precedes the defaults"
    );
    assert_eq!(
        ids(&ruleset, Kind::Underride).first().map(String::as_str),
        Some("last_resort"),
        "an underride rule precedes the defaults"
    );
    assert_eq!(
        ids(&ruleset, Kind::Room),
        ["!room:example.org"],
        "room rule"
    );
    assert_eq!(
        ids(&ruleset, Kind::Sender),
        ["@bob:example.org"],
        "sender rule"
    );
    let placed = find_rule(&ruleset, Kind::Content, "keyword")
        .unwrap()
        .unwrap();
    assert_eq!(placed["default"], false, "not a default");
    assert_eq!(placed["pattern"], "foo", "pattern kept");
}

/// A stored rule ruma cannot read is left out and the rest still assemble.
#[test]
fn an_unreadable_user_rule_is_skipped() {
    let rules = [
        stored(Kind::Room, "not-a-room-id", 0),
        stored(Kind::Override, "fine", 0),
    ];
    let ruleset = assemble(&alice(), &rules, &[]).unwrap();
    assert!(
        ids(&ruleset, Kind::Room).is_empty(),
        "the bad room rule is gone"
    );
    assert!(
        ids(&ruleset, Kind::Override).contains(&"fine".to_owned()),
        "the good rule stays"
    );
}

/// A user without rows gets the plain defaults from the database.
#[tokio::test]
async fn an_account_without_rows_gets_the_defaults() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let user = local_user(db.pool(), "push_defaults").await;
    let from_db = ruleset_for_account(db.pool(), user.id, &alice())
        .await
        .unwrap();
    let plain = assemble(&alice(), &[], &[]).unwrap();
    assert_eq!(
        ruleset_json(&from_db).unwrap(),
        ruleset_json(&plain).unwrap(),
        "the defaults"
    );
}

/// Stored rows and overrides reach the ruleset.
#[tokio::test]
async fn stored_rows_reach_the_ruleset() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let user = local_user(db.pool(), "push_rows").await;
    matrix_push_rule::upsert_rule(
        db.pool(),
        user.id,
        Kind::Content,
        &stored(Kind::Content, "kw", 0),
    )
    .await
    .unwrap();
    let change = RuleOverride {
        rule_id: ".m.rule.encrypted".to_owned(),
        enabled: Some(false),
        actions: None,
    };
    matrix_push_rule::upsert_override(db.pool(), user.id, &change)
        .await
        .unwrap();

    let ruleset = ruleset_for_account(db.pool(), user.id, &alice())
        .await
        .unwrap();

    assert_eq!(
        ids(&ruleset, Kind::Content).first().map(String::as_str),
        Some("kw"),
        "the stored rule is placed"
    );
    let encrypted = find_rule(&ruleset, Kind::Underride, ".m.rule.encrypted")
        .unwrap()
        .unwrap();
    assert_eq!(encrypted["enabled"], false, "the override is applied");
}

/// The ruleset is returned only when a row is newer than the client's position.
#[tokio::test]
async fn changes_are_detected_by_stream_position() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let user = local_user(db.pool(), "push_changes").await;
    let other = local_user(db.pool(), "push_changes_other").await;
    let id = alice();

    assert!(
        changed_since(db.pool(), user.id, &id, 0)
            .await
            .unwrap()
            .is_none(),
        "no rows, nothing changed"
    );

    let change = RuleOverride {
        rule_id: ".m.rule.master".to_owned(),
        enabled: Some(true),
        actions: None,
    };
    matrix_push_rule::upsert_override(db.pool(), user.id, &change)
        .await
        .unwrap();
    let position = u64::try_from(
        matrix_push_rule::latest_stream_id(db.pool(), user.id)
            .await
            .unwrap(),
    )
    .unwrap();
    assert!(position > 0, "the write has a position");

    let changed = changed_since(db.pool(), user.id, &id, position - 1)
        .await
        .unwrap();
    let ruleset = changed.expect("a change after the old position");
    let master = find_rule(&ruleset, Kind::Override, ".m.rule.master")
        .unwrap()
        .unwrap();
    assert_eq!(master["enabled"], true, "the full, current ruleset");
    assert!(
        changed_since(db.pool(), user.id, &id, position)
            .await
            .unwrap()
            .is_none(),
        "nothing newer than the position the client holds"
    );
    assert!(
        changed_since(db.pool(), other.id, &id, 0)
            .await
            .unwrap()
            .is_none(),
        "another user's change is not this user's"
    );

    matrix_push_rule::upsert_rule(
        db.pool(),
        user.id,
        Kind::Content,
        &stored(Kind::Content, "kw", 0),
    )
    .await
    .unwrap();
    assert!(
        changed_since(db.pool(), user.id, &id, position)
            .await
            .unwrap()
            .is_some(),
        "a later rule write is a change"
    );
}
