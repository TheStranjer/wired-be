//! Tests of rendering stored events as client events.

use serde_json::json;
use sqlx::PgPool;

use super::*;
use crate::models::matrix_event::NewMatrixEvent;

/// The room of every test event; stored with version 11.
const ROOM: &str = "!render:example.test";
/// The clock the tests inject.
const NOW: i64 = 1_700_000_005_000;

/// Stores the room `room` with `version`.
async fn room(pool: &PgPool, room: &str, version: &str) {
    sqlx::query("INSERT INTO matrix_rooms (room_id, room_version, creator) VALUES ($1, $2, $3)")
        .bind(room)
        .bind(version)
        .bind("@alice:example.test")
        .execute(pool)
        .await
        .map(drop)
        .expect("the room inserts");
}

/// Stores a message `id` of `room` and returns its row.
async fn message(pool: &PgPool, room: &str, id: &str, body: &str) -> MatrixEvent {
    let pdu = json!({
        "type": "m.room.message",
        "room_id": room,
        "sender": "@alice:example.test",
        "origin_server_ts": 1_700_000_000_000_i64,
        "content": {"msgtype": "m.text", "body": body},
    });
    let new = NewMatrixEvent {
        event_id: id,
        room_id: room,
        kind: "m.room.message",
        state_key: None,
        sender: "@alice:example.test",
        origin_server_ts: 1_700_000_000_000,
        depth: 1,
        topological_ordering: 1,
        json: &pdu,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut conn = pool.acquire().await.expect("a connection");
    matrix_event::insert(&mut conn, &new)
        .await
        .expect("the event inserts")
        .expect("the event is new")
}

/// Stores a redaction `id` of `room` and returns its row.
async fn redaction(pool: &PgPool, room: &str, id: &str) -> MatrixEvent {
    let pdu = json!({
        "type": "m.room.redaction",
        "room_id": room,
        "sender": "@alice:example.test",
        "origin_server_ts": 1_700_000_001_000_i64,
        "redacts": "$plain",
        "content": {"redacts": "$plain", "reason": "spam"},
    });
    let new = NewMatrixEvent {
        event_id: id,
        room_id: room,
        kind: "m.room.redaction",
        state_key: None,
        sender: "@alice:example.test",
        origin_server_ts: 1_700_000_001_000,
        depth: 2,
        topological_ordering: 2,
        json: &pdu,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut conn = pool.acquire().await.expect("a connection");
    matrix_event::insert(&mut conn, &new)
        .await
        .expect("the event inserts")
        .expect("the event is new")
}

#[tokio::test]
async fn no_events_render_to_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut conn = db.pool().acquire().await.expect("a connection");
    let rendered = render_events(&mut conn, None, &[], NOW).await;
    assert_eq!(rendered.expect("renders"), Vec::<Value>::new(), "no events");
}

#[tokio::test]
async fn an_event_renders_as_a_client_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    room(db.pool(), ROOM, "11").await;
    let stored = message(db.pool(), ROOM, "$plain", "hello").await;
    let mut conn = db.pool().acquire().await.expect("a connection");

    let rendered = render_events(&mut conn, Some("DEVICE"), &[stored], NOW)
        .await
        .expect("renders");

    let event = rendered.first().expect("one event");
    assert_eq!(event["event_id"], "$plain", "the stored id");
    assert_eq!(event["room_id"], ROOM, "the room");
    assert_eq!(event["content"]["body"], "hello", "the content");
    assert_eq!(event["unsigned"]["age"], 5_000, "the age from the clock");
}

#[tokio::test]
async fn a_redacted_event_carries_its_redaction() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    room(db.pool(), ROOM, "11").await;
    let mut stored = message(db.pool(), ROOM, "$plain", "secret").await;
    let _redaction = redaction(db.pool(), ROOM, "$redaction").await;
    stored.redacted_by = Some("$redaction".to_owned());
    let mut conn = db.pool().acquire().await.expect("a connection");

    let rendered = render_events(&mut conn, None, &[stored], NOW)
        .await
        .expect("renders");

    let event = rendered.first().expect("one event");
    assert_eq!(event["content"], json!({}), "the body is pruned");
    assert_eq!(
        event["unsigned"]["redacted_because"]["event_id"], "$redaction",
        "the redaction rides in unsigned"
    );
}

#[tokio::test]
async fn an_event_of_an_unknown_room_is_an_internal_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let stored = message(db.pool(), "!norecord:example.test", "$plain", "hello").await;
    let mut conn = db.pool().acquire().await.expect("a connection");

    let rendered = render_events(&mut conn, None, &[stored], NOW).await;

    assert!(
        matches!(rendered, Err(AppError::Internal(_))),
        "no room row, no version"
    );
}

#[tokio::test]
async fn an_event_of_an_unsupported_version_is_an_internal_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    room(db.pool(), ROOM, "1").await;
    let stored = message(db.pool(), ROOM, "$plain", "hello").await;
    let mut conn = db.pool().acquire().await.expect("a connection");

    let rendered = render_events(&mut conn, None, &[stored], NOW).await;

    assert!(
        matches!(rendered, Err(AppError::Internal(_))),
        "room version 1 is unsupported"
    );
}
