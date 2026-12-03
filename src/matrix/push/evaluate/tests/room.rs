//! Tests of [`evaluate_for_room`] against the database: who is evaluated, and with what room.

use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::super::{Actions, MAX_LOCAL_MEMBERS};
use crate::{
    matrix::error::MatrixError,
    models::{
        matrix_account,
        matrix_event::{self, MatrixEvent, NewMatrixEvent},
        matrix_push_rule::{self, RuleOverride},
        matrix_room_state::{StateChange, apply_current_state_delta},
    },
    test_fixtures::local_user,
};

/// The room under test.
const ROOM: &str = "!room:example.test";
/// This server's name.
const SERVER: &str = "example.test";
/// The sender of every event.
const ALICE: &str = "@alice:example.test";
/// A local member.
const BOB: &str = "@bob:example.test";
/// Another local member.
const CAROL: &str = "@carol:example.test";
/// A member of another server.
const DAVE: &str = "@dave:remote.test";

/// An event Alice sent to [`ROOM`] with `content`.
fn event_with(content: &Value) -> MatrixEvent {
    let json = json!({
        "event_id": "$event",
        "type": "m.room.message",
        "sender": ALICE,
        "room_id": ROOM,
        "content": content,
    });
    MatrixEvent {
        event_id: "$event".to_owned(),
        room_id: ROOM.to_owned(),
        kind: "m.room.message".to_owned(),
        state_key: None,
        sender: ALICE.to_owned(),
        origin_server_ts: 0,
        depth: 1,
        stream_ordering: 1,
        topological_ordering: 1,
        json,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        redacted_by: None,
        inserted_at: Utc::now(),
    }
}

/// The evaluation of the stored event `event` in `room_id`.
async fn evaluate_for_room(
    pool: &PgPool,
    server_name: &str,
    event: &MatrixEvent,
    room_id: &str,
) -> Result<Vec<(ruma::OwnedUserId, Actions)>, MatrixError> {
    super::super::evaluate_for_room(pool, server_name, event.into(), room_id).await
}

/// A text message from Alice.
fn text(body: &str) -> MatrixEvent {
    event_with(&json!({"msgtype": "m.text", "body": body}))
}

/// Joins `user_id` to [`ROOM`] with `display_name`.
async fn join(pool: &PgPool, user_id: &str, display_name: Option<&str>) {
    sqlx::query(
        "INSERT INTO matrix_memberships
           (room_id, user_id, membership, event_id, stream_ordering, sender, display_name)
         VALUES ($1, $2, 'join', $3, 1, $2, $4)",
    )
    .bind(ROOM)
    .bind(user_id)
    .bind(format!("$join{user_id}"))
    .bind(display_name)
    .execute(pool)
    .await
    .map(drop)
    .expect("the membership inserts");
}

/// Gives the local account `localpart` a Matrix identity, joins it, and returns its account ID.
async fn local_member(pool: &PgPool, localpart: &str, display_name: Option<&str>) -> uuid::Uuid {
    let user = local_user(pool, localpart).await;
    let claimed = matrix_account::insert_new(pool, user.id, localpart)
        .await
        .expect("the claim writes");
    assert!(claimed, "the localpart was free");
    join(pool, &format!("@{localpart}:{SERVER}"), display_name).await;
    user.id
}

/// Stores a state event in [`ROOM`] and makes it the current state.
async fn set_state(pool: &PgPool, kind: &str, event_id: &str, content: &Value) {
    let pdu = json!({"type": kind, "state_key": "", "sender": ALICE, "content": content});
    let new = NewMatrixEvent {
        event_id,
        room_id: ROOM,
        kind,
        state_key: Some(""),
        sender: ALICE,
        origin_server_ts: 1,
        depth: 1,
        topological_ordering: 1,
        json: &pdu,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut tx = pool.begin().await.expect("a transaction begins");
    let stored = matrix_event::insert(&mut tx, &new)
        .await
        .expect("the event inserts");
    assert!(stored.is_some(), "the event was new");
    let change = StateChange {
        kind,
        state_key: "",
        event_id: Some(event_id),
    };
    apply_current_state_delta(&mut tx, ROOM, &[change])
        .await
        .expect("the delta applies");
    tx.commit().await.expect("the transaction commits");
}

/// The actions the evaluation gave `user`, if it evaluated them.
fn for_user<'a>(results: &'a [(ruma::OwnedUserId, Actions)], user: &str) -> Option<&'a Actions> {
    results
        .iter()
        .find(|(id, _)| id.as_str() == user)
        .map(|(_, actions)| actions)
}

/// Every local joined member but the sender is evaluated, each with their own display name.
#[tokio::test]
async fn local_members_but_the_sender_are_evaluated() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let _alice = local_member(pool, "alice", Some("Alice")).await;
    let _bob = local_member(pool, "bob", Some("Bobby")).await;
    let _carol = local_member(pool, "carol", None).await;
    join(pool, DAVE, Some("Dave")).await;

    let results = evaluate_for_room(pool, SERVER, &text("hello bobby"), ROOM)
        .await
        .expect("the room evaluates");

    let users: Vec<&str> = results.iter().map(|(id, _)| id.as_str()).collect();
    assert_eq!(users, [BOB, CAROL], "no sender, no remote member");
    let bob = for_user(&results, BOB).expect("Bob is evaluated");
    assert!(bob.notify && bob.highlight, "Bob's name is in the body");
    let carol = for_user(&results, CAROL).expect("Carol is evaluated");
    assert!(carol.notify, "Carol is notified");
    assert!(!carol.highlight, "Carol's name is not");
}

/// The member count is the joined members of the room, remote ones too.
#[tokio::test]
async fn the_member_count_includes_remote_members() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let _alice = local_member(pool, "alice", None).await;
    let _bob = local_member(pool, "bob", None).await;

    let chat = evaluate_for_room(pool, SERVER, &text("hi"), ROOM)
        .await
        .expect("the room evaluates");
    let bob = for_user(&chat, BOB).expect("Bob is evaluated");
    assert_eq!(
        bob.sound.as_deref(),
        Some("default"),
        "two members: one-to-one"
    );

    join(pool, DAVE, None).await;
    let group = evaluate_for_room(pool, SERVER, &text("hi"), ROOM)
        .await
        .expect("the room evaluates");
    let bob_again = for_user(&group, BOB).expect("Bob is evaluated");
    assert_eq!(bob_again.sound, None, "three members: a group room");
}

/// `@room` highlights once the room's power levels let the sender notify it.
#[tokio::test]
async fn room_mentions_read_the_rooms_power_levels() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let _alice = local_member(pool, "alice", None).await;
    let _bob = local_member(pool, "bob", None).await;
    let _carol = local_member(pool, "carol", None).await;
    let at_room = || event_with(&json!({"body": "all", "m.mentions": {"room": true}}));

    let without = evaluate_for_room(pool, SERVER, &at_room(), ROOM)
        .await
        .expect("the room evaluates");
    let bob = for_user(&without, BOB).expect("Bob is evaluated");
    assert!(bob.notify && !bob.highlight, "Alice has no power yet");

    set_state(
        pool,
        "m.room.power_levels",
        "$levels",
        &json!({"users": {ALICE: 100}}),
    )
    .await;
    let with = evaluate_for_room(pool, SERVER, &at_room(), ROOM)
        .await
        .expect("the room evaluates");
    let bob_now = for_user(&with, BOB).expect("Bob is evaluated");
    assert!(
        bob_now.notify && bob_now.highlight,
        "Alice may notify the room"
    );

    set_state(
        pool,
        "m.room.power_levels",
        "$levels2",
        &json!({"users": {ALICE: 100}, "notifications": {"room": 101}}),
    )
    .await;
    let raised = evaluate_for_room(pool, SERVER, &at_room(), ROOM)
        .await
        .expect("the room evaluates");
    let bob_raised = for_user(&raised, BOB).expect("Bob is evaluated");
    assert!(!bob_raised.highlight, "the room raised the bar above Alice");
}

/// Each user's own rules decide: Bob turned everything off, Carol did not.
#[tokio::test]
async fn each_members_rules_apply() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let _alice = local_member(pool, "alice", None).await;
    let bob_account = local_member(pool, "bob", None).await;
    let _carol = local_member(pool, "carol", None).await;
    let master = RuleOverride {
        rule_id: ".m.rule.master".to_owned(),
        enabled: Some(true),
        actions: None,
    };
    matrix_push_rule::upsert_override(pool, bob_account, &master)
        .await
        .expect("the override writes");

    let results = evaluate_for_room(pool, SERVER, &text("hello"), ROOM)
        .await
        .expect("the room evaluates");
    assert_eq!(
        for_user(&results, BOB),
        Some(&Actions::default()),
        "Bob's master rule silences the room"
    );
    assert!(
        for_user(&results, CAROL).is_some_and(|actions| actions.notify),
        "Carol is notified"
    );
}

/// A room above the member cap is skipped, not evaluated.
#[tokio::test]
async fn a_room_above_the_cap_is_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let _alice = local_member(pool, "alice", None).await;
    let _bob = local_member(pool, "bob", None).await;
    sqlx::query(
        "INSERT INTO matrix_memberships
           (room_id, user_id, membership, event_id, stream_ordering, sender)
         SELECT $1, '@member' || n || ':' || $2, 'join', '$join' || n, 1,
                '@member' || n || ':' || $2
           FROM generate_series(1, $3::bigint) AS n",
    )
    .bind(ROOM)
    .bind(SERVER)
    .bind(MAX_LOCAL_MEMBERS)
    .execute(pool)
    .await
    .map(drop)
    .expect("the members insert");

    let results = evaluate_for_room(pool, SERVER, &text("hello"), ROOM)
        .await
        .expect("the room evaluates");
    assert!(
        results.is_empty(),
        "over the cap: {} results",
        results.len()
    );
}
