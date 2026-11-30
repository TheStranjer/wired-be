//! Tests of the end-to-end encryption sections of `/sync`.
//!
//! To-device messages, device-list changes and the key counts.

use std::{collections::BTreeMap, time::Duration};

use serde_json::{Map, Value, json};
use tokio::time::timeout;

use super::support::{DEVICE, Slot, User, World, next_batch, ok_sync, other_device, sync, world};
use crate::matrix::{
    e2ee::{
        device_list::mark_device_list_changed,
        keys::{replace_fallback_key, store_one_time_key},
        to_device::{DeviceContents, Header, SYNC_LIMIT, store},
    },
    ephemeral::presence::PresenceState,
    events::render::Requester,
    filter::Filter,
    sync::{
        long_poll::{Waiter, compute},
        notifier::{WakeReason, Wakeup},
        request::SyncParams,
        token::{StreamPositions, StreamToken},
    },
};

/// The wait a request that should be woken is given: a failsafe only.
const LONG: Duration = Duration::from_secs(60);
/// The real-time ceiling on a test that waits for a wakeup to arrive.
const FAILSAFE: Duration = Duration::from_secs(10);

/// The content `{"n": n}`.
fn content(n: u64) -> Map<String, Value> {
    let mut map = Map::new();
    let _previous = map.insert("n".to_owned(), json!(n));
    map
}

/// Puts message number `n` in the inbox of `device` of `user`.
async fn send_to(world: &World, user: &User, device: &str, n: u64) {
    let contents: DeviceContents = BTreeMap::from([(device.to_owned(), content(n))]);
    let header = Header {
        sender: "@sender:test.example",
        event_type: "m.test",
    };
    let mut conn = world.state.db.acquire().await.expect("a connection");
    let written = store(&mut conn, user.id, header, &contents)
        .await
        .expect("the message stores");
    assert_eq!(written, 1, "one inbox row for message {n}");
}

/// Wakes the waiters of `user`, as sending them a to-device message does.
fn wake(world: &World, user: &User) {
    world
        .state
        .matrix
        .as_deref()
        .expect("Matrix is enabled")
        .notifier
        .notify(Wakeup {
            users: vec![user.mxid.clone()],
            rooms: Vec::new(),
        });
}

/// The numbers `n` of the to-device events of `body`.
fn numbers(body: &Value) -> Vec<u64> {
    body["to_device"]["events"]
        .as_array()
        .expect("a list of events")
        .iter()
        .map(|event| event["content"]["n"].as_u64().expect("a numbered message"))
        .collect()
}

/// How many messages are in the inbox of `device` of `user`.
async fn inbox_rows(world: &World, user: &User, device: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM matrix_device_inbox WHERE user_id = $1 AND device_id = $2",
    )
    .bind(user.id)
    .bind(device)
    .fetch_one(&world.state.db)
    .await
    .expect("the inbox counts")
}

/// The stream token of a sync answer.
fn token_of(body: &Value) -> StreamToken {
    next_batch(body).parse().expect("a stream token")
}

/// The users of `device_lists.<list>` in `body`.
fn listed(body: &Value, list: &str) -> Vec<String> {
    body["device_lists"][list]
        .as_array()
        .expect("a list of users")
        .iter()
        .map(|user| user.as_str().expect("a user id").to_owned())
        .collect()
}

#[tokio::test]
async fn to_device_messages_arrive_and_the_next_sync_deletes_them() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let initial = ok_sync(&world.state, &world.alice, None, "").await;
    assert_eq!(numbers(&initial), Vec::<u64>::new(), "nothing is waiting");
    let since = next_batch(&initial);

    send_to(&world, &world.alice, DEVICE, 1).await;
    send_to(&world, &world.alice, DEVICE, 2).await;
    let body = ok_sync(&world.state, &world.alice, Some(&since), "").await;

    assert_eq!(numbers(&body), vec![1, 2], "both, oldest first");
    assert_eq!(
        body["to_device"]["events"][0]["sender"], "@sender:test.example",
        "the sender is carried"
    );
    assert_eq!(body["to_device"]["events"][0]["type"], "m.test", "the type");
    assert_eq!(
        inbox_rows(&world, &world.alice, DEVICE).await,
        2,
        "kept until the client proves it saw them"
    );
    assert_eq!(
        token_of(&body).to_device,
        StreamPositions::current(&world.state.db)
            .await
            .expect("positions")
            .to_device,
        "the position is the end of the stream"
    );

    let again = ok_sync(&world.state, &world.alice, Some(&next_batch(&body)), "").await;
    assert!(numbers(&again).is_empty(), "delivered once");
    assert_eq!(
        inbox_rows(&world, &world.alice, DEVICE).await,
        0,
        "the next sync deleted them"
    );
}

#[tokio::test]
async fn an_initial_sync_delivers_what_is_waiting() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    send_to(&world, &world.alice, DEVICE, 7).await;

    let body = ok_sync(&world.state, &world.alice, None, "").await;

    assert_eq!(numbers(&body), vec![7], "the waiting message");
}

#[tokio::test]
async fn a_message_is_for_its_device_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let second = other_device(db.pool(), &world.alice, "DEVICE2").await;
    send_to(&world, &world.alice, "DEVICE2", 3).await;

    let first_device = ok_sync(&world.state, &world.alice, None, "").await;
    let second_device = ok_sync(&world.state, &second, None, "").await;

    assert!(numbers(&first_device).is_empty(), "not for DEVICE1");
    assert_eq!(numbers(&second_device), vec![3], "for DEVICE2");
}

#[tokio::test]
async fn more_than_the_cap_returns_at_once_with_a_partial_position() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let cap = u64::from(SYNC_LIMIT);
    for n in 1..=cap + 1 {
        send_to(&world, &world.alice, DEVICE, n).await;
    }

    let first = timeout(
        FAILSAFE,
        ok_sync(&world.state, &world.alice, Some(&since), "timeout=30000"),
    )
    .await
    .expect("a full batch does not wait");

    assert_eq!(numbers(&first), (1..=cap).collect::<Vec<_>>(), "the cap");
    let end = StreamPositions::current(&world.state.db)
        .await
        .expect("positions")
        .to_device;
    assert!(
        token_of(&first).to_device < end,
        "next_batch stops at the last message sent"
    );

    let second = ok_sync(&world.state, &world.alice, Some(&next_batch(&first)), "").await;
    assert_eq!(numbers(&second), vec![cap + 1], "the rest follows");
    assert_eq!(token_of(&second).to_device, end, "now at the end");
    assert_eq!(
        inbox_rows(&world, &world.alice, DEVICE).await,
        1,
        "the first batch is deleted, the last message waits for its ack"
    );
}

#[tokio::test]
async fn device_list_changes_are_reported_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let bob = world.bob.mxid.clone();
    let room = world.room().await;
    let initial = ok_sync(&world.state, &world.alice, None, "").await;
    assert_eq!(listed(&initial, "changed"), Vec::<String>::new(), "initial");
    let since = next_batch(&initial);

    mark_device_list_changed(&world.state, &bob)
        .await
        .expect("the change records");
    let stranger = ok_sync(&world.state, &world.alice, Some(&since), "").await;
    assert!(
        listed(&stranger, "changed").is_empty(),
        "not a roommate yet"
    );

    let _joined = world.join(&room, &bob).await;
    let joined = ok_sync(&world.state, &world.alice, Some(&next_batch(&stranger)), "").await;
    assert_eq!(
        listed(&joined, "changed"),
        vec![bob.clone()],
        "newly shared"
    );

    mark_device_list_changed(&world.state, &bob)
        .await
        .expect("the change records");
    let changed = ok_sync(&world.state, &world.alice, Some(&next_batch(&joined)), "").await;
    assert_eq!(
        listed(&changed, "changed"),
        vec![bob.clone()],
        "a new device"
    );
    assert!(listed(&changed, "left").is_empty(), "nobody left");

    let again = ok_sync(&world.state, &world.alice, Some(&next_batch(&changed)), "").await;
    assert!(listed(&again, "changed").is_empty(), "reported once");

    let _left = world
        .send(
            &room,
            &bob,
            Slot::state("m.room.member", &bob),
            &json!({"membership": "leave"}),
        )
        .await;
    let gone = ok_sync(&world.state, &world.alice, Some(&next_batch(&again)), "").await;
    assert_eq!(listed(&gone, "left"), vec![bob], "no room in common");
}

#[tokio::test]
async fn key_counts_are_present_on_every_sync() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;

    let initial = ok_sync(&world.state, &world.alice, None, "").await;
    assert_eq!(initial["device_one_time_keys_count"], json!({}), "no keys");
    assert_eq!(
        initial["device_unused_fallback_key_types"],
        json!([]),
        "none"
    );

    let mut conn = world.state.db.acquire().await.expect("a connection");
    for key_id in ["AAAA", "BBBB"] {
        store_one_time_key(
            &mut conn,
            world.alice.id,
            DEVICE,
            ("signed_curve25519", key_id),
            &json!({"key": key_id}),
        )
        .await
        .expect("the one-time key stores");
    }
    replace_fallback_key(
        &mut conn,
        world.alice.id,
        DEVICE,
        ("signed_curve25519", "FB"),
        &json!({"key": "fallback", "fallback": true}),
    )
    .await
    .expect("the fallback key stores");
    drop(conn);

    let since = next_batch(&initial);
    let later = ok_sync(&world.state, &world.alice, Some(&since), "").await;
    assert_eq!(
        later["device_one_time_keys_count"],
        json!({"signed_curve25519": 2}),
        "counted on an incremental sync"
    );
    assert_eq!(
        later["device_unused_fallback_key_types"],
        json!(["signed_curve25519"]),
        "the unused fallback"
    );
    let bob = ok_sync(&world.state, &world.bob, None, "").await;
    assert_eq!(bob["device_one_time_keys_count"], json!({}), "per device");
}

#[tokio::test]
async fn a_to_device_message_wakes_the_wait_and_the_answer_has_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let notifier = &world
        .state
        .matrix
        .as_deref()
        .expect("Matrix is enabled")
        .notifier;
    let requester = Requester {
        user_id: &alice,
        device_id: DEVICE,
    };
    let params = SyncParams {
        since: Some(since.parse().expect("a token")),
        timeout: LONG,
        filter: Filter::default(),
        full_state: false,
        set_presence: PresenceState::Online,
    };

    let waiter = Waiter::register(notifier, &alice, &[], LONG);
    let first = compute(&world.state, world.alice.id, requester, &params)
        .await
        .expect("the answer computes");
    assert!(first.is_empty(), "nothing is new before the send");
    send_to(&world, &world.alice, DEVICE, 9).await;
    wake(&world, &world.alice);

    let reason = timeout(FAILSAFE, waiter.wake())
        .await
        .expect("the message woke the wait");
    assert_eq!(reason, WakeReason::Woken, "woken, not timed out");
    let second = compute(&world.state, world.alice.id, requester, &params)
        .await
        .expect("the answer computes");
    assert_eq!(second.to_device.len(), 1, "the message is in the answer");
}

#[tokio::test]
async fn a_request_parked_before_a_to_device_message_answers_with_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let request = {
        let state = world.state.clone();
        let user = world.alice.clone();
        let query = format!("timeout=30000&since={since}");
        tokio::spawn(async move { sync(&state, &user, &query).await })
    };

    send_to(&world, &world.alice, DEVICE, 4).await;
    wake(&world, &world.alice);

    let (_status, body) = timeout(FAILSAFE, request)
        .await
        .expect("the request answered once the message was sent")
        .expect("the request task finished");
    assert_eq!(numbers(&body), vec![4], "the answer carries the message");
}
