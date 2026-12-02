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

/// Has Alice send `body` in `room` with the `m.relates_to` of `relation`, plus a mention of Bob if asked.
async fn related(
    world: &World,
    room: &Room,
    body: &str,
    relation: Option<(&str, &str)>,
    mention_bob: bool,
) -> String {
    let mut content = json!({"msgtype": "m.text", "body": body});
    if let Some((rel_type, parent)) = relation {
        content["m.relates_to"] = json!({"rel_type": rel_type, "event_id": parent});
    }
    if mention_bob {
        content["m.mentions"] = json!({"user_ids": [world.bob.mxid]});
    }
    world
        .send(
            room,
            &world.alice.mxid,
            Slot::event("m.room.message"),
            &content,
        )
        .await
}

/// A thread root and its `(notification_count, highlight_count)`.
type ThreadCount<'a> = (&'a str, (i64, i64));

/// Asserts Bob's counts without and with the thread filter, and the thread entry of the latter.
async fn assert_counts(
    world: &World,
    room: &Room,
    combined: (i64, i64),
    main: (i64, i64),
    thread: Option<ThreadCount<'_>>,
) {
    let threaded =
        filter_query(&json!({"room": {"timeline": {"unread_thread_notifications": true}}}));
    let together = ok_sync(&world.state, &world.bob, None, "").await;
    assert_eq!(
        unread(&together, room),
        &counts(combined.0, combined.1),
        "combined"
    );
    let apart = ok_sync(&world.state, &world.bob, None, &threaded).await;
    assert_eq!(unread(&apart, room), &counts(main.0, main.1), "main");
    let expected = thread
        .map(|(root, (notified, highlighted))| json!({(root): counts(notified, highlighted)}));
    assert_eq!(
        joined(&apart, room).get("unread_thread_notifications"),
        expected.as_ref(),
        "threads"
    );
}

/// Mirrors Complement's `TestThreadedReceipts`.
#[tokio::test]
async fn threaded_receipts_clear_only_their_own_part() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = shared_room(&world).await;
    let origin = related(&world, &room, "Hello world!", None, false).await;
    let thread = Some(("m.thread", origin.as_str()));
    let opener = related(&world, &room, "Start thread!", thread, false).await;
    let hot_reply = related(&world, &room, "Thread response", thread, true).await;
    let hot_main = related(&world, &room, "Hello Bob", None, true).await;
    let last_reply = related(&world, &room, "End thread", thread, false).await;
    let reference = related(
        &world,
        &room,
        "Reference!",
        Some(("m.reference", origin.as_str())),
        false,
    )
    .await;
    let reaction = world
        .send(
            &room,
            &world.alice.mxid,
            Slot::event("m.reaction"),
            &json!({"m.relates_to": {
                "rel_type": "m.annotation", "event_id": reference, "key": "test"}}),
        )
        .await;
    let all = [
        &origin,
        &opener,
        &hot_reply,
        &hot_main,
        &last_reply,
        &reference,
        &reaction,
    ];
    for event in all {
        let _stored = push(&world, event).await;
    }
    let tree = origin.as_str();
    assert_counts(&world, &room, (6, 2), (3, 1), Some((tree, (3, 1)))).await;

    read_thread_to(&world, &room, &world.bob, "main", &origin).await;
    assert_counts(&world, &room, (5, 2), (2, 1), Some((tree, (3, 1)))).await;

    read_thread_to(&world, &room, &world.bob, &origin, &opener).await;
    assert_counts(&world, &room, (4, 2), (2, 1), Some((tree, (2, 1)))).await;

    read_to(&world, &room, &world.bob, "m.read", &hot_main).await;
    assert_counts(&world, &room, (2, 0), (1, 0), Some((tree, (1, 0)))).await;

    read_thread_to(&world, &room, &world.bob, &origin, &reaction).await;
    assert_counts(&world, &room, (1, 0), (1, 0), None).await;
}

#[tokio::test]
async fn an_event_related_to_a_thread_event_counts_in_the_thread() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let room = shared_room(&world).await;
    let origin = related(&world, &room, "root", None, false).await;
    let thread = Some(("m.thread", origin.as_str()));
    let reply = related(&world, &room, "reply", thread, false).await;
    let to_reply = Some(("m.reference", reply.as_str()));
    let reference = related(&world, &room, "ref", to_reply, false).await;
    let towards_origin = Some(("m.reference", origin.as_str()));
    let on_origin = related(&world, &room, "ref root", towards_origin, false).await;
    for event in [&origin, &reply, &reference, &on_origin] {
        assert_eq!(push(&world, event).await, 1, "Bob is notified of {event}");
    }

    let thread_count = Some((origin.as_str(), (2, 0)));
    assert_counts(&world, &room, (4, 0), (2, 0), thread_count).await;
}
