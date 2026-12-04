//! Tests of the order of a timeline: topological for a room seen afresh, stream order otherwise.

use axum::http::StatusCode;
use serde_json::json;

use super::support::{
    Room, Slot, World, client_get, filter_query, ids, joined, next_batch, ok_sync, state_ids,
    timeline_ids, world,
};
use crate::{matrix::sync::token::TopologicalToken, models::matrix_event};

/// A room forked at E1, as in Complement's `TestSyncOmitsStateChangeOnFilteredEvents`.
#[derive(Debug)]
struct Fork {
    /// The room.
    room: Room,
    /// Alice's `next_batch` from just after E1.
    since: String,
    /// E3, Alice's message after E1.
    e3: String,
    /// S2, a name event on a fork at E1, persisted after E4.
    s2: String,
    /// E4, Alice's message after E3.
    e4: String,
}

/// Builds the [`Fork`]: E1, E3, E4, then S2 (prev E1), then E5 (`please_filter_me`) merging both.
async fn forked(world: &World) -> Fork {
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _e1 = world.message(&room, &alice, "E1").await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    // S2 forks at E1: it is built before E3 is stored and stored after E4.
    let name = world
        .build(
            &room,
            &alice,
            Slot::state("m.room.name", ""),
            &json!({"name": "S2"}),
        )
        .await;
    let e3 = world.message(&room, &alice, "E3").await;
    let e4 = world.message(&room, &alice, "E4").await;
    let s2 = world.accept(&name).await;
    let _e5 = world
        .send(
            &room,
            &alice,
            Slot::event("please_filter_me"),
            &json!({"body": "E5"}),
        )
        .await;
    Fork {
        room,
        since,
        e3,
        s2,
        e4,
    }
}

/// The inline filter that drops `please_filter_me`, with the timeline `limit` when given.
fn skip_merge(limit: Option<u32>) -> String {
    let mut timeline = json!({"not_types": ["please_filter_me"]});
    if let Some(limit) = limit {
        timeline["limit"] = json!(limit);
    }
    filter_query(&json!({"room": {"timeline": timeline}}))
}

#[tokio::test]
async fn an_initial_timeline_takes_the_newest_events_by_depth() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let fork = forked(&world).await;

    let one = ok_sync(&world.state, &world.alice, None, &skip_merge(Some(1))).await;
    let all = ok_sync(&world.state, &world.alice, None, &skip_merge(None)).await;

    assert_eq!(
        timeline_ids(&one, &fork.room),
        vec![fork.e4.clone()],
        "E4 is deeper than S2, which was persisted after it"
    );
    assert_eq!(
        joined(&one, &fork.room)["timeline"]["limited"],
        json!(true),
        "older events exist"
    );
    assert!(
        state_ids(&one, &fork.room).contains(&fork.s2),
        "S2 is not in the timeline, so it is in the state"
    );
    let whole = timeline_ids(&all, &fork.room);
    assert_eq!(
        whole.get(whole.len().saturating_sub(3)..),
        Some([fork.e3, fork.s2, fork.e4].as_slice()),
        "E3 and S2 share a depth, in the order they were persisted; E4 is below neither"
    );
}

#[tokio::test]
async fn an_incremental_timeline_keeps_the_stream_order() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let fork = forked(&world).await;

    let all = ok_sync(
        &world.state,
        &world.alice,
        Some(&fork.since),
        &skip_merge(None),
    )
    .await;
    let one = ok_sync(
        &world.state,
        &world.alice,
        Some(&fork.since),
        &skip_merge(Some(1)),
    )
    .await;

    assert_eq!(
        timeline_ids(&all, &fork.room),
        vec![fork.e3, fork.e4, fork.s2.clone()],
        "the events of the range as they were persisted, S2 after E4"
    );
    assert_eq!(
        timeline_ids(&one, &fork.room),
        vec![fork.s2],
        "the last one persisted that passes the filter"
    );
}

#[tokio::test]
async fn a_room_joined_since_gets_a_topological_timeline_and_prev_batch() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let (alice, bob) = (world.alice.mxid.clone(), world.bob.mxid.clone());
    let room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.bob, None, "").await);
    let one = world.message(&room, &alice, "one").await;
    // A message on a fork at "one", persisted after "three".
    let late_pdu = world
        .build(
            &room,
            &alice,
            Slot::event("m.room.message"),
            &json!({"msgtype": "m.text", "body": "late"}),
        )
        .await;
    let two = world.message(&room, &alice, "two").await;
    let three = world.message(&room, &alice, "three").await;
    let late = world.accept(&late_pdu).await;
    let join = world.join(&room, &bob).await;
    let filter = filter_query(&json!({"room": {"timeline": {"limit": 2}}}));

    let body = ok_sync(&world.state, &world.bob, Some(&since), &filter).await;

    assert_eq!(
        timeline_ids(&body, &room),
        vec![three.clone(), join.clone()],
        "the deepest events, not the late fork persisted just before the join"
    );
    let timeline = &joined(&body, &room)["timeline"];
    assert_eq!(timeline["limited"], json!(true), "older events exist");
    let first = matrix_event::get(&world.state.db, &three)
        .await
        .expect("the event reads")
        .expect("the event is stored");
    let prev_batch = timeline["prev_batch"].as_str().expect("a prev_batch");
    assert_eq!(
        prev_batch,
        TopologicalToken::before(&first).to_string(),
        "the topological token just before the first event"
    );

    let room_path: String = url::form_urlencoded::byte_serialize(room.id.as_bytes()).collect();
    let path = format!("/v3/rooms/{room_path}/messages?dir=b&limit=50&from={prev_batch}");
    let (status, page) = client_get(&world.state, &world.bob, &path).await;

    assert_eq!(status, StatusCode::OK, "{page}");
    let mut expected = vec![late, two, one];
    expected.extend(room.setup.iter().rev().cloned());
    assert_eq!(
        ids(&page["chunk"]),
        expected,
        "everything before the timeline's first event, which is not repeated"
    );
}
