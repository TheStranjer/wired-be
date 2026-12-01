//! Tests of the unread notification counts in `/sync`.
//!
//! Each test sends events through the persist pipeline, runs the push
//! evaluation job's body directly (the job queue is not running in tests) and
//! then syncs as Bob, who is joined to Alice's room.

use serde_json::json;

use super::support::{
    Room, Slot, World, counts, filter_query, joined, next_batch, ok_sync, push, read_thread_to,
    read_to, shared_room, unread, world,
};

/// Alice sends a text message that mentions Bob; returns the event ID.
async fn mention(world: &World, room: &Room) -> String {
    world
        .send(
            room,
            &world.alice.mxid,
            Slot::event("m.room.message"),
            &json!({
                "msgtype": "m.text",
                "body": "look, Bob",
                "m.mentions": {"user_ids": [world.bob.mxid]},
            }),
        )
        .await
}

#[tokio::test]
async fn an_initial_sync_counts_the_unread_notifications() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = shared_room(&world).await;
    let first = world.message(&room, &alice, "one").await;
    let second = mention(&world, &room).await;
    let _stored = (push(&world, &first).await, push(&world, &second).await);

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    assert_eq!(
        unread(&body, &room),
        &counts(2, 1),
        "two notify, the mention highlights"
    );
    let alices = ok_sync(&world.state, &world.alice, None, "").await;
    assert_eq!(
        unread(&alices, &room),
        &counts(0, 0),
        "the sender's own messages never count for them"
    );
}

#[tokio::test]
async fn a_room_nobody_wrote_in_has_zero_counts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = shared_room(&world).await;

    let body = ok_sync(&world.state, &world.bob, None, "").await;

    assert_eq!(unread(&body, &room), &counts(0, 0));
}

#[tokio::test]
async fn a_read_receipt_counts_only_what_comes_after_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = shared_room(&world).await;
    let first = world.message(&room, &alice, "one").await;
    let second = mention(&world, &room).await;
    let third = world.message(&room, &alice, "three").await;
    for event in [&first, &second, &third] {
        assert_eq!(push(&world, event).await, 1, "Bob is notified of {event}");
    }
    let before = ok_sync(&world.state, &world.bob, None, "").await;
    assert_eq!(unread(&before, &room), &counts(3, 1), "all three unread");

    read_to(&world, &room, &world.bob, "m.read", &first).await;
    let after_first = ok_sync(&world.state, &world.bob, None, "").await;
    assert_eq!(unread(&after_first, &room), &counts(2, 1), "past the first");

    read_to(&world, &room, &world.bob, "m.read.private", &second).await;
    let after_second = ok_sync(&world.state, &world.bob, None, "").await;
    assert_eq!(
        unread(&after_second, &room),
        &counts(1, 0),
        "a private receipt counts, and the highlight is read"
    );

    read_to(&world, &room, &world.bob, "m.read", &third).await;
    let after_all = ok_sync(&world.state, &world.bob, None, "").await;
    assert_eq!(unread(&after_all, &room), &counts(0, 0), "all read");
}

#[tokio::test]
async fn threads_count_apart_when_the_filter_asks_and_together_otherwise() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = shared_room(&world).await;
    let opener = world.message(&room, &alice, "root").await;
    let relation = json!({"rel_type": "m.thread", "event_id": opener});
    let mut replies = Vec::new();
    for body in ["reply one", "reply two"] {
        let reply = world
            .send(
                &room,
                &alice,
                Slot::event("m.room.message"),
                &json!({"msgtype": "m.text", "body": body, "m.relates_to": relation}),
            )
            .await;
        replies.push(reply);
    }
    for event in std::iter::once(&opener).chain(&replies) {
        assert_eq!(push(&world, event).await, 1, "Bob is notified of {event}");
    }
    let threaded =
        filter_query(&json!({"room": {"timeline": {"unread_thread_notifications": true}}}));

    let together = ok_sync(&world.state, &world.bob, None, "").await;
    assert_eq!(
        unread(&together, &room),
        &counts(3, 0),
        "every thread together"
    );
    assert!(
        joined(&together, &room)
            .get("unread_thread_notifications")
            .is_none(),
        "no per-thread counts without the filter"
    );

    let apart = ok_sync(&world.state, &world.bob, None, &threaded).await;
    assert_eq!(
        unread(&apart, &room),
        &counts(1, 0),
        "the main timeline only"
    );
    assert_eq!(
        joined(&apart, &room)["unread_thread_notifications"],
        json!({(opener.clone()): counts(2, 0)}),
        "the thread by its root"
    );

    let last = replies.last().expect("two replies");
    read_thread_to(&world, &room, &world.bob, &opener, last).await;
    let read = ok_sync(&world.state, &world.bob, None, &threaded).await;
    assert_eq!(unread(&read, &room), &counts(1, 0), "main is still unread");
    assert!(
        joined(&read, &room)
            .get("unread_thread_notifications")
            .is_none(),
        "the thread was read by its own receipt"
    );
}

#[tokio::test]
async fn an_unthreaded_receipt_reads_every_thread() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = shared_room(&world).await;
    let opener = world.message(&room, &alice, "root").await;
    let reply = world
        .send(
            &room,
            &alice,
            Slot::event("m.room.message"),
            &json!({"msgtype": "m.text", "body": "reply",
                    "m.relates_to": {"rel_type": "m.thread", "event_id": opener}}),
        )
        .await;
    let _stored = (push(&world, &opener).await, push(&world, &reply).await);

    read_to(&world, &room, &world.bob, "m.read", &reply).await;
    let threaded =
        filter_query(&json!({"room": {"timeline": {"unread_thread_notifications": true}}}));
    let body = ok_sync(&world.state, &world.bob, None, &threaded).await;

    assert_eq!(unread(&body, &room), &counts(0, 0));
    assert!(
        joined(&body, &room)
            .get("unread_thread_notifications")
            .is_none()
    );
}

#[tokio::test]
async fn an_incremental_sync_carries_the_counts_of_a_room_with_new_events() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = shared_room(&world).await;
    let since = next_batch(&ok_sync(&world.state, &world.bob, None, "").await);

    let message = mention(&world, &room).await;
    let _stored = push(&world, &message).await;
    let body = ok_sync(&world.state, &world.bob, Some(&since), "").await;

    assert_eq!(unread(&body, &room), &counts(1, 1), "the new mention");
    let _quiet = world.message(&room, &alice, "not evaluated yet").await;
    let later = ok_sync(&world.state, &world.bob, Some(&next_batch(&body)), "").await;
    assert_eq!(
        unread(&later, &room),
        &counts(1, 1),
        "an event the job has not reached yet is not counted"
    );
}

#[tokio::test]
async fn a_moved_read_receipt_sends_the_room_with_its_new_counts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = shared_room(&world).await;
    let other = shared_room(&world).await;
    let message = world.message(&room, &alice, "read me").await;
    let _stored = push(&world, &message).await;
    let since = next_batch(&ok_sync(&world.state, &world.bob, None, "").await);

    read_to(&world, &room, &world.bob, "m.read", &message).await;
    let body = ok_sync(&world.state, &world.bob, Some(&since), "").await;

    assert_eq!(unread(&body, &room), &counts(0, 0), "now read");
    assert_eq!(
        joined(&body, &room)["timeline"]["events"],
        json!([]),
        "no events came with it"
    );
    assert_eq!(
        body["rooms"]["join"].as_object().map(serde_json::Map::len),
        Some(1),
        "only the room the receipt moved in: {}",
        joined(&body, &other)
    );

    let again = ok_sync(&world.state, &world.bob, Some(&next_batch(&body)), "").await;
    assert_eq!(again["rooms"]["join"], json!({}), "nothing moved since");
}

#[tokio::test]
async fn another_users_receipt_arrives_as_a_receipt_and_leaves_the_counts_alone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = shared_room(&world).await;
    let message = world.message(&room, &alice, "hello").await;
    let since = next_batch(&ok_sync(&world.state, &world.bob, None, "").await);

    read_to(&world, &room, &world.alice, "m.read", &message).await;
    let body = ok_sync(&world.state, &world.bob, Some(&since), "").await;

    let entry = joined(&body, &room);
    assert_eq!(entry["timeline"]["events"], json!([]), "no new events");
    assert_eq!(
        entry["ephemeral"]["events"][0]["type"],
        json!("m.receipt"),
        "the room is sent for the receipt itself"
    );
    assert_eq!(
        unread(&body, &room),
        &counts(0, 0),
        "Bob's counts are his own"
    );
}
