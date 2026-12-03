//! Tests of how the request's filter shapes a sync answer.

use serde_json::json;

use super::support::{
    Slot, filter_query, joined, next_batch, ok_sync, sorted, state_ids, timeline_ids, world,
};
use crate::matrix::ephemeral::presence::PresenceState;

#[tokio::test]
async fn not_rooms_leaves_a_room_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let hidden = world.room().await;
    let shown = world.room().await;
    let filter = filter_query(&json!({"room": {"not_rooms": [hidden.id]}}));

    let body = ok_sync(&world.state, &world.alice, None, &filter).await;

    let rooms = body["rooms"]["join"].as_object().expect("joined rooms");
    assert_eq!(rooms.len(), 1, "one room is left");
    assert!(rooms.contains_key(&shown.id), "the other room is listed");
}

#[tokio::test]
async fn lazy_loading_sends_the_members_of_the_senders_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let carol = format!("@sync_carol:{}", world.state.config.matrix.server_name);
    let room = world.room().await;
    let bob_join = world.join(&room, &bob).await;
    let _carol_join = world.join(&room, &carol).await;
    let name = world
        .send(
            &room,
            &world.alice.mxid,
            Slot::state("m.room.name", ""),
            &json!({"name": "The Room"}),
        )
        .await;
    let _message = world.message(&room, &bob, "hi").await;
    let filter = filter_query(&json!({
        "room": {"state": {"lazy_load_members": true}, "timeline": {"limit": 1}}
    }));

    let body = ok_sync(&world.state, &world.alice, None, &filter).await;

    let mut expected = room.setup.clone();
    expected.extend([bob_join, name]);
    assert_eq!(
        state_ids(&body, &room),
        sorted(expected),
        "Alice's own and the sender's member events, not Carol's"
    );
}

#[tokio::test]
async fn the_timeline_filter_hides_types_but_not_their_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let topic = world.topic(&room, "a topic").await;
    let message = world.message(&room, &alice, "hello").await;
    let filter = filter_query(&json!({"room": {"timeline": {"types": ["m.room.message"]}}}));

    let body = ok_sync(&world.state, &world.alice, None, &filter).await;

    assert_eq!(timeline_ids(&body, &room), vec![message], "messages only");
    let mut expected = room.setup.clone();
    expected.push(topic);
    assert_eq!(
        state_ids(&body, &room),
        sorted(expected),
        "the state before the first message includes the topic"
    );
}

#[tokio::test]
async fn event_fields_trims_the_events() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _message = world.message(&room, &alice, "hello").await;
    let filter = filter_query(&json!({"event_fields": ["type", "content.body"]}));

    let body = ok_sync(&world.state, &world.alice, None, &filter).await;

    let events = joined(&body, &room)["timeline"]["events"]
        .as_array()
        .expect("timeline events");
    let last = events.last().expect("a message");
    assert_eq!(
        last,
        &json!({"type": "m.room.message", "content": {"body": "hello"}}),
        "only the named fields remain"
    );
}

#[tokio::test]
async fn set_presence_is_recorded_for_the_syncing_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;

    let _body = ok_sync(
        &world.state,
        &world.alice,
        None,
        &format!("set_presence={}", PresenceState::Unavailable.as_str()),
    )
    .await;

    let stored = crate::models::matrix_presence::get(&world.state.db, &world.alice.mxid)
        .await
        .expect("the presence reads")
        .expect("a presence row");
    assert_eq!(stored.state, "unavailable", "the state the client set");
}

#[tokio::test]
async fn state_changed_by_a_skipped_event_after_the_timeline_start_is_sent() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let message = world.message(&room, &alice, "hello").await;
    let topic = world.topic(&room, "a later topic").await;
    let filter = filter_query(&json!({"room": {"timeline": {"types": ["m.room.message"]}}}));

    let body = ok_sync(&world.state, &world.alice, None, &filter).await;

    assert_eq!(timeline_ids(&body, &room), vec![message], "messages only");
    let mut expected = room.setup.clone();
    expected.push(topic);
    assert_eq!(
        state_ids(&body, &room),
        sorted(expected),
        "the topic set after the message is not in the timeline, so it is in the state"
    );
}

#[tokio::test]
async fn a_forked_branchs_state_change_is_sent_when_the_filter_skips_the_merge() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let _first = world.message(&room, &alice, "E1").await;
    let initial = ok_sync(&world.state, &world.alice, None, "").await;
    // S2 forks at E1: it is built before E3 is stored and stored after it.
    let name = world
        .build(
            &room,
            &alice,
            Slot::state("m.room.name", ""),
            &json!({"name": "S2"}),
        )
        .await;
    let _third = world.message(&room, &alice, "E3").await;
    // E4 follows E3 only: it is built before S2 is stored.
    let side = world
        .build(
            &room,
            &alice,
            Slot::event("m.room.message"),
            &json!({"msgtype": "m.text", "body": "E4"}),
        )
        .await;
    let name_id = world.accept(&name).await;
    let side_id = world.accept(&side).await;
    let _merge = world
        .send(
            &room,
            &alice,
            Slot::event("please_filter_me"),
            &json!({"body": "E5"}),
        )
        .await;
    let filter = filter_query(&json!({
        "room": {"timeline": {"not_types": ["please_filter_me"], "limit": 1}}
    }));

    let whole = ok_sync(&world.state, &world.alice, None, &filter).await;
    let since = next_batch(&initial);
    let delta = ok_sync(&world.state, &world.alice, Some(&since), &filter).await;

    assert_eq!(
        timeline_ids(&whole, &room),
        vec![side_id.clone()],
        "the newest event that passes the filter"
    );
    assert!(
        state_ids(&whole, &room).contains(&name_id),
        "the other branch's name is in the initial state"
    );
    assert_eq!(
        timeline_ids(&delta, &room),
        vec![side_id],
        "the same timeline"
    );
    assert_eq!(
        state_ids(&delta, &room),
        vec![name_id],
        "and the name is the state delta since the first sync"
    );
}
