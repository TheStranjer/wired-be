//! Tests of the ignore list and what it hides.

use chrono::Utc;
use serde_json::{Value, json};

use super::*;
use crate::{matrix::sync::account_data::set_account_data, test_support::app_state};

/// The viewer.
const ALICE: &str = "@alice:test";
/// A user the viewer ignores.
const BOB: &str = "@bob:test";
/// A user the viewer does not ignore.
const CAROL: &str = "@carol:test";

/// The set naming `users`.
fn list(users: &[&str]) -> HashSet<OwnedUserId> {
    users
        .iter()
        .map(|user| UserId::parse(*user).expect("a valid user ID"))
        .collect()
}

/// A stored event from `sender`; `state_key` makes it a state event.
fn event(sender: &str, state_key: Option<&str>, content: &Value) -> MatrixEvent {
    MatrixEvent {
        event_id: "$e".to_owned(),
        room_id: "!r:test".to_owned(),
        kind: "m.room.message".to_owned(),
        state_key: state_key.map(str::to_owned),
        sender: sender.to_owned(),
        origin_server_ts: 0,
        depth: 1,
        stream_ordering: 1,
        topological_ordering: 1,
        json: json!({"content": content}),
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        redacted_by: None,
        inserted_at: Utc::now(),
    }
}

/// The content of a plain text message.
fn text() -> Value {
    json!({"msgtype": "m.text", "body": "hi"})
}

/// The key of the viewer's ignore list.
const fn list_key() -> AccountDataKey<'static> {
    AccountDataKey {
        user_id: ALICE,
        room_id: None,
        event_type: IGNORED_USER_LIST,
    }
}

#[tokio::test]
async fn the_list_is_read_from_account_data() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    assert!(
        ignored_users(&state.db, ALICE)
            .await
            .expect("the read works")
            .is_empty(),
        "no list, nobody ignored"
    );

    let content = json!({"ignored_users": {BOB: {}, "not a user id": {}}});
    set_account_data(&state, &list_key(), &content)
        .await
        .expect("the list stores");

    let found = ignored_users(&state.db, ALICE)
        .await
        .expect("the read works");
    assert_eq!(
        found,
        list(&[BOB]),
        "Bob is ignored; the malformed ID is skipped"
    );
    assert!(
        ignored_users(&state.db, CAROL)
            .await
            .expect("the read works")
            .is_empty(),
        "another user's list is their own"
    );
}

#[tokio::test]
async fn a_list_without_users_ignores_nobody() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    set_account_data(&state, &list_key(), &json!({"ignored_users": "nope"}))
        .await
        .expect("the list stores");

    let found = ignored_users(&state.db, ALICE)
        .await
        .expect("the read works");

    assert!(found.is_empty(), "a malformed list ignores nobody");
}

#[tokio::test]
async fn a_change_is_seen_only_within_its_window() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    assert!(
        !list_changed(&state.db, ALICE, 0, u64::MAX)
            .await
            .expect("the query works"),
        "no list yet"
    );
    set_account_data(&state, &list_key(), &json!({"ignored_users": {BOB: {}}}))
        .await
        .expect("the list stores");
    let position = sqlx::query_scalar::<_, i64>(
        "SELECT stream_id FROM matrix_account_data WHERE user_id = $1 AND type = $2",
    )
    .bind(ALICE)
    .bind(IGNORED_USER_LIST)
    .fetch_one(&state.db)
    .await
    .map(|id| u64::try_from(id).expect("a position"))
    .expect("the entry exists");

    assert!(
        list_changed(&state.db, ALICE, position.saturating_sub(1), position)
            .await
            .expect("the query works"),
        "written inside the window"
    );
    assert!(
        !list_changed(&state.db, ALICE, position, position.saturating_add(5))
            .await
            .expect("the query works"),
        "written before the window"
    );
    assert!(
        !list_changed(&state.db, ALICE, 0, position.saturating_sub(1))
            .await
            .expect("the query works"),
        "written after the window"
    );
    assert!(
        !list_changed(&state.db, CAROL, 0, u64::MAX)
            .await
            .expect("the query works"),
        "another user's list"
    );
}

#[test]
fn an_ignored_sender_is_hidden_but_not_the_viewer_or_others() {
    let ignored = list(&[BOB, ALICE]);

    assert!(sender_ignored(&ignored, ALICE, BOB), "Bob is ignored");
    assert!(!sender_ignored(&ignored, ALICE, CAROL), "Carol is not");
    assert!(
        !sender_ignored(&ignored, ALICE, ALICE),
        "the viewer never ignores themselves"
    );
    assert!(
        !sender_ignored(&HashSet::new(), ALICE, BOB),
        "an empty list ignores nobody"
    );
    assert!(
        !sender_ignored(&ignored, ALICE, "not a user id"),
        "a malformed sender is not on the list"
    );
}

#[test]
fn events_of_ignored_senders_are_hidden_except_state_and_notices() {
    let ignored = list(&[BOB]);
    let message = event(BOB, None, &text());
    let state = event(BOB, Some(BOB), &json!({"membership": "join"}));
    let notice = event(
        BOB,
        None,
        &json!({"msgtype": "m.server_notice", "body": "x"}),
    );
    let own = event(ALICE, None, &text());
    let other = event(CAROL, None, &text());

    assert!(
        hides_event(&ignored, ALICE, &message),
        "a message is hidden"
    );
    assert!(!hides_event(&ignored, ALICE, &state), "state is kept");
    assert!(!hides_event(&ignored, ALICE, &notice), "a notice is kept");
    assert!(!hides_event(&ignored, ALICE, &own), "own events are kept");
    assert!(!hides_event(&ignored, ALICE, &other), "others are kept");

    let kept = retain_visible(&ignored, ALICE, vec![message, state, notice, own, other]);
    let senders: Vec<&str> = kept.iter().map(|event| event.sender.as_str()).collect();
    assert_eq!(
        senders,
        vec![BOB, BOB, ALICE, CAROL],
        "only the message is gone"
    );
}

#[test]
fn typing_drops_the_ignored_users() {
    let ignored = list(&[BOB]);
    let content = json!({"user_ids": [BOB, CAROL, ALICE]});

    let pruned = typing_content(&ignored, ALICE, content);

    assert_eq!(pruned, json!({"user_ids": [CAROL, ALICE]}), "Bob is gone");
    assert_eq!(
        typing_content(&ignored, ALICE, json!({})),
        json!({}),
        "content without a list is untouched"
    );
}

#[test]
fn receipts_drop_the_ignored_users_and_what_they_leave_empty() {
    let ignored = list(&[BOB]);
    let content = json!({
        "$one": {"m.read": {BOB: {"ts": 1}, CAROL: {"ts": 2}}},
        "$two": {"m.read": {BOB: {"ts": 3}}},
        "$three": {"m.read": {BOB: {"ts": 4}}, "m.read.private": {ALICE: {"ts": 5}}},
    });

    let pruned = receipts_content(&ignored, ALICE, content);

    assert_eq!(
        pruned,
        json!({
            "$one": {"m.read": {CAROL: {"ts": 2}}},
            "$three": {"m.read.private": {ALICE: {"ts": 5}}},
        }),
        "Bob's receipts are gone, and the events left with none"
    );
    assert_eq!(
        receipts_content(&ignored, ALICE, json!("odd")),
        json!("odd"),
        "content that is not an object is untouched"
    );
}
