//! Tests of placing, deleting and re-acting push rules.

use serde_json::json;

use super::*;
use crate::{
    models::matrix_push_rule::{RuleOverride, latest_stream_id, overrides_for, rules_for},
    test_fixtures::local_user,
};

/// A `room` rule of `rule_id` notifying, ordering still to be set.
fn rule(rule_id: &str) -> StoredRule {
    StoredRule {
        kind: Kind::Room.as_str().to_owned(),
        rule_id: rule_id.to_owned(),
        ordering: 0,
        conditions: json!([]),
        actions: json!(["notify"]),
        pattern: None,
        enabled: true,
    }
}

/// The IDs of the account's `room` rules, first to last.
async fn room_ids(db: &PgPool, user_id: Uuid) -> Vec<String> {
    rules_for(db, user_id)
        .await
        .unwrap()
        .into_iter()
        .filter(|stored| stored.kind == Kind::Room.as_str())
        .map(|stored| stored.rule_id)
        .collect()
}

/// New rules go first; `before` and `after` place relative to a rule; a missing anchor writes nothing.
#[tokio::test]
async fn placement_follows_before_and_after() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let user = local_user(db.pool(), "push_place").await;
    let pool = db.pool();

    for id in ["a", "b"] {
        let placed = place_rule(pool, user.id, Kind::Room, &rule(id), Position::Default)
            .await
            .unwrap();
        assert!(placed, "{id} placed");
    }
    assert_eq!(
        room_ids(pool, user.id).await,
        ["b", "a"],
        "new rules go first"
    );

    assert!(
        place_rule(pool, user.id, Kind::Room, &rule("c"), Position::After("b"))
            .await
            .unwrap()
    );
    assert!(
        place_rule(pool, user.id, Kind::Room, &rule("d"), Position::Before("a"))
            .await
            .unwrap()
    );
    assert_eq!(
        room_ids(pool, user.id).await,
        ["b", "c", "d", "a"],
        "after b, before a"
    );

    let before = latest_stream_id(pool, user.id).await.unwrap();
    let missing = place_rule(
        pool,
        user.id,
        Kind::Room,
        &rule("e"),
        Position::Before("zzz"),
    )
    .await
    .unwrap();
    assert!(!missing, "an absent anchor is refused");
    assert_eq!(room_ids(pool, user.id).await, ["b", "c", "d", "a"]);
    assert_eq!(
        latest_stream_id(pool, user.id).await.unwrap(),
        before,
        "nothing was written"
    );
}

/// A replace keeps its place and `enabled` flag; a replace with `before` moves it.
#[tokio::test]
async fn replacing_keeps_place_and_enabled() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let user = local_user(db.pool(), "push_replace").await;
    let pool = db.pool();
    for id in ["a", "b", "c"] {
        let placed = place_rule(pool, user.id, Kind::Room, &rule(id), Position::Default)
            .await
            .unwrap();
        assert!(placed, "{id} placed");
    }
    assert!(
        set_rule_enabled(pool, user.id, Kind::Room, "b", false)
            .await
            .unwrap()
    );

    let mut replacement = rule("b");
    replacement.actions = json!([]);
    let replaced = place_rule(pool, user.id, Kind::Room, &replacement, Position::Default)
        .await
        .unwrap();
    assert!(replaced, "replaced");
    let stored = rules_for(pool, user.id).await.unwrap();
    assert_eq!(room_ids(pool, user.id).await, ["c", "b", "a"], "same place");
    let second = stored.get(1).expect("three rules");
    assert_eq!(second.actions, json!([]), "new actions");
    assert!(!second.enabled, "still disabled");

    let moved = place_rule(
        pool,
        user.id,
        Kind::Room,
        &replacement,
        Position::Before("c"),
    )
    .await
    .unwrap();
    assert!(moved, "moved");
    assert_eq!(room_ids(pool, user.id).await, ["b", "c", "a"], "moved");
}

/// A delete hides the rule, advances the position, and the ID can be used again.
#[tokio::test]
async fn deleting_tombstones_and_advances() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let user = local_user(db.pool(), "push_delete").await;
    let pool = db.pool();
    let created = place_rule(pool, user.id, Kind::Room, &rule("a"), Position::Default)
        .await
        .unwrap();
    assert!(created, "created");
    let before = latest_stream_id(pool, user.id).await.unwrap();

    assert!(delete_rule(pool, user.id, Kind::Room, "a").await.unwrap());
    assert!(room_ids(pool, user.id).await.is_empty(), "hidden");
    assert!(
        latest_stream_id(pool, user.id).await.unwrap() > before,
        "the delete moved the position"
    );
    assert!(
        !delete_rule(pool, user.id, Kind::Room, "a").await.unwrap(),
        "already gone"
    );
    assert!(
        !set_rule_enabled(pool, user.id, Kind::Room, "a", false)
            .await
            .unwrap(),
        "a deleted rule cannot be edited"
    );

    let revived = place_rule(pool, user.id, Kind::Room, &rule("a"), Position::Default)
        .await
        .unwrap();
    assert!(revived, "revived");
    assert_eq!(room_ids(pool, user.id).await, ["a"], "revived");
}

/// Default-rule changes are separate and do not clobber each other.
#[tokio::test]
async fn default_changes_keep_each_other() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let user = local_user(db.pool(), "push_default").await;
    let pool = db.pool();

    set_default_enabled(pool, user.id, ".m.rule.master", true)
        .await
        .unwrap();
    set_default_actions(pool, user.id, ".m.rule.master", &json!([]))
        .await
        .unwrap();
    assert_eq!(
        overrides_for(pool, user.id).await.unwrap(),
        [RuleOverride {
            rule_id: ".m.rule.master".to_owned(),
            enabled: Some(true),
            actions: Some(json!([])),
        }],
        "both changes kept"
    );
}
