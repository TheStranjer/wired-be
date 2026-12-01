//! Tests of the member listings of a room whose state is partial: they wait for the resync.

use std::time::Duration;

use axum::http::StatusCode;
use serde_json::{Value, json};
use tokio::time::timeout;

use super::{ROOM, World};
use crate::models::{
    matrix_event::{self, NewMatrixEvent},
    matrix_partial_state,
    matrix_room_state::{StateChange, apply_current_state_delta},
};

/// A member the resync brings in.
const LATE: &str = "@late:remote.test";

/// How long a request is watched to see that it does not answer: it is never waited for.
const WATCH: Duration = Duration::from_millis(400);

/// The longest the answer is waited for once the resync is done: a failsafe, never a delay.
const PATIENT: Duration = Duration::from_secs(30);

/// Does what the resync does to the lists: a member arrives and the state is complete.
async fn finish_resync(world: &World) {
    let mut conn = world.state.db.acquire().await.expect("a connection");
    let pdu = json!({
        "type": "m.room.member",
        "room_id": ROOM,
        "sender": LATE,
        "state_key": LATE,
        "origin_server_ts": 5_000,
        "content": {"membership": "join"},
    });
    let new = NewMatrixEvent {
        event_id: "$late",
        room_id: ROOM,
        kind: "m.room.member",
        state_key: Some(LATE),
        sender: LATE,
        origin_server_ts: 5_000,
        depth: 5_000,
        topological_ordering: 5_000,
        json: &pdu,
        outlier: true,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let _stored = matrix_event::insert(&mut conn, &new)
        .await
        .expect("the member event is stored");
    let slot = [StateChange {
        kind: "m.room.member",
        state_key: LATE,
        event_id: Some("$late"),
    }];
    apply_current_state_delta(&mut conn, ROOM, &slot)
        .await
        .expect("the member is current");
    matrix_partial_state::finish(&mut conn, ROOM)
        .await
        .expect("the flag clears");
}

/// Asks for `path` as Bob while the room is partial, and returns the answer given after the resync.
///
/// Fails when the request answers before the resync is done.
async fn asked_during_the_resync(world: &World, path: &str) -> Value {
    matrix_partial_state::mark(&world.state.db, ROOM, &["remote.test".to_owned()])
        .await
        .expect("the room is marked partial");
    let mut request = Box::pin(world.get(&world.bob, path));

    let early = timeout(WATCH, &mut request).await;

    assert!(early.is_err(), "{path} waits while the state is partial");
    finish_resync(world).await;
    let (status, body) = timeout(PATIENT, request)
        .await
        .expect("the request answers once the state is complete");
    assert_eq!(status, StatusCode::OK, "{body}");
    body
}

#[tokio::test]
async fn joined_members_waits_for_the_resync() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    let body = asked_during_the_resync(&world, "joined_members").await;

    assert!(
        body["joined"].get(LATE).is_some(),
        "the member the resync brought is listed: {body}"
    );
}

#[tokio::test]
async fn members_waits_for_the_resync() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = World::build(db.pool(), None).await;

    let body = asked_during_the_resync(&world, "members").await;

    let users: Vec<&str> = body["chunk"]
        .as_array()
        .expect("a chunk")
        .iter()
        .filter_map(|event| event["state_key"].as_str())
        .collect();
    assert!(
        users.contains(&LATE),
        "the member the resync brought is listed: {users:?}"
    );
}
