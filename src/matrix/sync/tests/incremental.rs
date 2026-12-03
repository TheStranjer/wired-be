//! Tests of an incremental sync (with `since`).

use serde_json::{Value, json};

use super::support::{
    DEVICE, Room, World, filter_query, joined, next_batch, ok_sync, other_device, sorted,
    state_ids, timeline_ids, world,
};
use crate::{
    matrix::sync::token::TopologicalToken,
    models::{
        matrix_event,
        matrix_event_txn::{self, EventTxn},
    },
};

/// The event `event_id` of the timeline of `room` in `body`.
fn timeline_event<'a>(body: &'a Value, room: &Room, event_id: &str) -> &'a Value {
    joined(body, room)["timeline"]["events"]
        .as_array()
        .expect("timeline events")
        .iter()
        .find(|event| event["event_id"] == event_id)
        .expect("the event is in the timeline")
}

#[tokio::test]
async fn a_new_message_arrives_in_the_next_sync_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let initial = ok_sync(&world.state, &world.alice, None, "").await;
    let since = next_batch(&initial);

    let message = world.message(&room, &alice, "news").await;
    let body = ok_sync(&world.state, &world.alice, Some(&since), "").await;

    assert_eq!(
        timeline_ids(&body, &room),
        vec![message],
        "just the new event"
    );
    let entry = joined(&body, &room);
    assert_eq!(entry["timeline"]["limited"], json!(false), "it all fits");
    assert_eq!(entry["state"], json!({"events": []}), "no state changed");
    assert_ne!(next_batch(&body), since, "the position moved on");

    let again = ok_sync(&world.state, &world.alice, Some(&next_batch(&body)), "").await;
    assert_eq!(again["rooms"]["join"], json!({}), "nothing is new any more");
    assert_eq!(next_batch(&again), next_batch(&body), "the position holds");
}

#[tokio::test]
async fn a_limited_incremental_timeline_has_a_prev_batch() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let _one = world.message(&room, &alice, "one").await;
    let two = world.message(&room, &alice, "two").await;
    let three = world.message(&room, &alice, "three").await;
    let filter = filter_query(&json!({"room": {"timeline": {"limit": 2}}}));

    let body = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;

    assert_eq!(
        timeline_ids(&body, &room),
        vec![two.clone(), three],
        "the newest two events"
    );
    let entry = joined(&body, &room);
    assert_eq!(
        entry["timeline"]["limited"],
        json!(true),
        "one was left out"
    );
    let first = matrix_event::get(&world.state.db, &two)
        .await
        .expect("the event reads")
        .expect("the event is stored");
    let prev: TopologicalToken = entry["timeline"]["prev_batch"]
        .as_str()
        .expect("a prev_batch")
        .parse()
        .expect("a topological token");
    assert_eq!(
        (i64::try_from(prev.topological), i64::try_from(prev.stream)),
        (Ok(first.topological_ordering), Ok(first.stream_ordering)),
        "prev_batch precedes the first event of the timeline"
    );
    assert_eq!(
        entry["state"],
        json!({"events": []}),
        "messages are no state"
    );
}

#[tokio::test]
async fn a_state_change_before_the_timeline_appears_in_the_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let topic = world.topic(&room, "a new topic").await;
    let _one = world.message(&room, &alice, "one").await;
    let two = world.message(&room, &alice, "two").await;
    let filter = filter_query(&json!({"room": {"timeline": {"limit": 1}}}));

    let body = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;

    assert_eq!(
        timeline_ids(&body, &room),
        vec![two],
        "only the last message"
    );
    assert_eq!(
        state_ids(&body, &room),
        vec![topic],
        "the topic change is in the state, as the timeline starts after it"
    );
}

#[tokio::test]
async fn a_state_change_in_the_timeline_is_not_repeated_in_the_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let topic = world.topic(&room, "a new topic").await;
    let message = world.message(&room, &alice, "one").await;

    let body = ok_sync(&world.state, &world.alice, Some(&since), "").await;

    assert_eq!(
        timeline_ids(&body, &room),
        vec![topic, message],
        "the topic event is in the timeline"
    );
    assert!(
        state_ids(&body, &room).is_empty(),
        "so the state has no delta"
    );
}

#[tokio::test]
async fn a_state_value_the_timeline_replaces_is_in_the_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let old = world.topic(&room, "the first topic").await;
    let new = world.topic(&room, "the second topic").await;
    let filter = filter_query(&json!({"room": {"timeline": {"limit": 1}}}));

    let delta = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;
    let whole = ok_sync(&world.state, &world.alice, None, &filter).await;

    assert_eq!(
        timeline_ids(&delta, &room),
        vec![new.clone()],
        "the second topic only"
    );
    assert_eq!(
        state_ids(&delta, &room),
        vec![old.clone()],
        "the topic at the start of the timeline"
    );
    assert_eq!(timeline_ids(&whole, &room), vec![new], "the same timeline");
    let mut expected = room.setup.clone();
    expected.push(old);
    assert_eq!(
        state_ids(&whole, &room),
        sorted(expected),
        "the whole state at the start, without the timeline's event"
    );
}

#[tokio::test]
async fn full_state_sends_the_whole_state_of_every_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let busy = world.room().await;
    let quiet = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let message = world.message(&busy, &alice, "news").await;

    let body = ok_sync(&world.state, &world.alice, Some(&since), "full_state=true").await;

    assert_eq!(timeline_ids(&body, &busy), vec![message], "the new message");
    assert_eq!(
        state_ids(&body, &busy),
        sorted(busy.setup.clone()),
        "the room's whole state"
    );
    assert!(
        timeline_ids(&body, &quiet).is_empty(),
        "the quiet room is listed with an empty timeline"
    );
    assert_eq!(
        state_ids(&body, &quiet),
        sorted(quiet.setup.clone()),
        "and its whole state"
    );
}

#[tokio::test]
async fn a_room_joined_since_is_sent_whole() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _early = world.message(&room, &alice, "early").await;
    let since = next_batch(&ok_sync(&world.state, &world.bob, None, "").await);
    let late = world.message(&room, &alice, "late").await;
    let join = world.join(&room, &bob).await;
    let filter = filter_query(&json!({"room": {"timeline": {"limit": 2}}}));

    let body = ok_sync(&world.state, &world.bob, Some(&since), &filter).await;

    assert_eq!(
        timeline_ids(&body, &room),
        vec![late, join],
        "the newest events"
    );
    assert_eq!(
        joined(&body, &room)["timeline"]["limited"],
        json!(true),
        "older events exist"
    );
    assert_eq!(
        state_ids(&body, &room),
        sorted(room.setup.clone()),
        "Bob never had the room, so he gets its state"
    );
}

#[tokio::test]
async fn transaction_id_is_shown_to_the_sending_device_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let _join = world.join(&room, &bob).await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let mine = world.message(&room, &alice, "mine").await;
    matrix_event_txn::record(
        &world.state.db,
        &EventTxn {
            user: &alice,
            device: DEVICE,
            txn: "txn-1",
            event: &mine,
        },
    )
    .await
    .expect("the transaction records");
    let second_device = other_device(db.pool(), &world.alice, "DEVICE2").await;

    let sender = ok_sync(&world.state, &world.alice, Some(&since), "").await;
    let sibling = ok_sync(&world.state, &second_device, Some(&since), "").await;
    let other_user = ok_sync(&world.state, &world.bob, Some(&since), "").await;

    assert_eq!(
        timeline_event(&sender, &room, &mine)["unsigned"]["transaction_id"],
        "txn-1",
        "the sending device sees its transaction id"
    );
    for (who, body) in [("another device", &sibling), ("another user", &other_user)] {
        assert!(
            timeline_event(body, &room, &mine)["unsigned"]
                .get("transaction_id")
                .is_none(),
            "{who} does not see it"
        );
    }
}

/// Records that `event` follows `prev`, which this server does not have.
async fn follow_lost(world: &World, event: &str, prev: &str) {
    sqlx::query("INSERT INTO matrix_event_edges (event_id, prev_event_id) VALUES ($1, $2)")
        .bind(event)
        .bind(prev)
        .execute(&world.state.db)
        .await
        .map(drop)
        .expect("the edge inserts");
}

#[tokio::test]
async fn a_gap_in_the_range_limits_the_timeline_to_what_follows_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let _before = world.message(&room, &alice, "before the gap").await;
    let after = world.message(&room, &alice, "after the gap").await;
    let last = world.message(&room, &alice, "the end").await;
    follow_lost(&world, &after, "$lost").await;

    let body = ok_sync(&world.state, &world.alice, Some(&since), "").await;

    assert_eq!(
        timeline_ids(&body, &room),
        vec![after.clone(), last],
        "only the events from the gap on"
    );
    let entry = joined(&body, &room);
    assert_eq!(
        entry["timeline"]["limited"],
        json!(true),
        "the gap is reported as limited"
    );
    let first = matrix_event::get(&world.state.db, &after)
        .await
        .expect("the event reads")
        .expect("the event is stored");
    let prev: TopologicalToken = entry["timeline"]["prev_batch"]
        .as_str()
        .expect("a prev_batch")
        .parse()
        .expect("a topological token");
    assert_eq!(
        (i64::try_from(prev.topological), i64::try_from(prev.stream)),
        (Ok(first.topological_ordering), Ok(first.stream_ordering)),
        "prev_batch precedes the first event after the gap"
    );
}

/// A filter whose timeline lets only messages through, `limit` of them, and sends no state.
fn messages_only(limit: u32) -> String {
    filter_query(&json!({"room": {
        "timeline": {"limit": limit, "types": ["m.room.message"]},
        "state": {"types": []},
    }}))
}

#[tokio::test]
async fn a_newly_joined_room_is_limited_when_the_filter_left_earlier_events_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let filter = messages_only(10);
    let mut messages = Vec::new();
    for index in 0..4 {
        messages.push(world.message(&room, &alice, &format!("one {index}")).await);
    }
    let since = next_batch(&ok_sync(&world.state, &world.bob, None, &filter).await);
    for index in 0..4 {
        messages.push(world.message(&room, &alice, &format!("two {index}")).await);
    }
    let _join = world.join(&room, &bob).await;

    let body = ok_sync(&world.state, &world.bob, Some(&since), &filter).await;

    assert_eq!(
        timeline_ids(&body, &room),
        messages,
        "every message that passes the filter"
    );
    assert_eq!(
        joined(&body, &room)["timeline"]["limited"],
        json!(true),
        "the room's setup events exist before the first message"
    );
}

#[tokio::test]
async fn a_gap_before_the_client_position_is_not_reported_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let first = world.message(&room, &alice, "after the gap").await;
    follow_lost(&world, &first, "$lost").await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let next = world.message(&room, &alice, "news").await;

    let body = ok_sync(&world.state, &world.alice, Some(&since), "").await;

    assert_eq!(timeline_ids(&body, &room), vec![next], "just the new event");
    assert_eq!(
        joined(&body, &room)["timeline"]["limited"],
        json!(false),
        "the client has seen past the gap"
    );
}

#[tokio::test]
async fn a_newly_joined_room_is_limited_when_the_filtered_timeline_is_cut() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.bob, None, "").await);
    let mut messages = Vec::new();
    for index in 0..5 {
        messages.push(world.message(&room, &alice, &format!("m {index}")).await);
        let _topic = world.topic(&room, &format!("topic {index}")).await;
    }
    let _join = world.join(&room, &bob).await;

    let body = ok_sync(&world.state, &world.bob, Some(&since), &messages_only(3)).await;

    assert_eq!(
        timeline_ids(&body, &room),
        messages.split_off(2),
        "the newest three messages, not the newest three events"
    );
    assert_eq!(
        joined(&body, &room)["timeline"]["limited"],
        json!(true),
        "two earlier messages were left out"
    );
}

#[tokio::test]
async fn a_newly_joined_room_that_fits_whole_is_not_limited() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let since = next_batch(&ok_sync(&world.state, &world.bob, None, "").await);
    let room = world.room().await;
    let join = world.join(&room, &bob).await;

    let body = ok_sync(&world.state, &world.bob, Some(&since), "").await;

    let mut expected = room.setup.clone();
    expected.push(join);
    assert_eq!(
        timeline_ids(&body, &room),
        expected,
        "the room from its first event"
    );
    assert_eq!(
        joined(&body, &room)["timeline"]["limited"],
        json!(false),
        "nothing is left out"
    );
}
