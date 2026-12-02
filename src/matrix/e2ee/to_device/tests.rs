//! Tests of the to-device inbox: storing, fetching since a position, and acking.

use super::*;
use crate::test_fixtures::local_user;

/// The header every test message carries.
const HEADER: Header<'static> = Header {
    sender: "@sender:test.example",
    event_type: "m.room_key_request",
};

/// A user named `nickname` with a device for each of `devices`.
async fn user_with_devices(pool: &PgPool, nickname: &str, devices: &[&str]) -> Uuid {
    let user = local_user(pool, nickname).await;
    for device in devices {
        let _device = matrix_device::upsert(pool, user.id, device, None)
            .await
            .expect("device");
    }
    user.id
}

/// The content `{"n": n}`.
fn content(n: u64) -> Map<String, Value> {
    let mut map = Map::new();
    let _previous = map.insert("n".to_owned(), Value::from(n));
    map
}

/// Contents addressed to the devices of `targets`, each with its own number.
fn contents(targets: &[(&str, u64)]) -> DeviceContents {
    targets
        .iter()
        .map(|(device, n)| ((*device).to_owned(), content(*n)))
        .collect()
}

/// Stores `contents` for `user` on a fresh connection.
async fn store_on(pool: &PgPool, user: Uuid, contents: &DeviceContents) -> u64 {
    let mut conn = pool.acquire().await.expect("connection");
    store(&mut conn, user, HEADER, contents)
        .await
        .expect("store")
}

/// The numbers `n` of `events`' contents, in order.
fn numbers(events: &[Value]) -> Vec<u64> {
    events
        .iter()
        .map(|event| event["content"]["n"].as_u64().expect("a numbered content"))
        .collect()
}

/// The events waiting in `device`'s inbox of `user`.
async fn inbox(pool: &PgPool, user: Uuid, device: &str) -> Vec<Value> {
    let (events, _position) = to_device_since(pool, user, device, 0, SYNC_LIMIT)
        .await
        .expect("fetch");
    events
}

/// A message to one device is stored as `{sender, type, content}`.
#[tokio::test]
async fn a_message_reaches_the_named_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let user = user_with_devices(pool, "td_named", &["A", "B"]).await;

    let written = store_on(pool, user, &contents(&[("A", 1)])).await;

    assert_eq!(written, 1, "one row");
    let events = inbox(pool, user, "A").await;
    assert_eq!(
        events,
        vec![serde_json::json!({
            "sender": "@sender:test.example",
            "type": "m.room_key_request",
            "content": {"n": 1},
        })],
        "the event"
    );
    let other = inbox(pool, user, "B").await;
    assert!(other.is_empty(), "the other device has nothing");
}

/// `*` addresses every device of the user.
#[tokio::test]
async fn the_wildcard_reaches_every_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let user = user_with_devices(pool, "td_wild", &["A", "B", "C"]).await;

    let written = store_on(pool, user, &contents(&[(ALL_DEVICES, 7)])).await;

    assert_eq!(written, 3, "one row per device");
    for device in ["A", "B", "C"] {
        let events = inbox(pool, user, device).await;
        assert_eq!(numbers(&events), vec![7], "device {device}");
    }
}

/// A device named beside `*` takes its own content, and unknown devices are skipped.
#[tokio::test]
async fn an_explicit_device_beats_the_wildcard_and_unknown_devices_are_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let user = user_with_devices(pool, "td_mixed", &["A", "B"]).await;

    let written = store_on(
        pool,
        user,
        &contents(&[(ALL_DEVICES, 1), ("A", 2), ("NOPE", 3)]),
    )
    .await;

    assert_eq!(written, 2, "A and B only");
    let a = inbox(pool, user, "A").await;
    let b = inbox(pool, user, "B").await;
    assert_eq!(numbers(&a), vec![2], "A has its own content, once");
    assert_eq!(numbers(&b), vec![1], "B has the wildcard's");
}

/// Fetching since a position returns only later messages, oldest first, and the new position.
#[tokio::test]
async fn fetching_since_a_position_returns_the_later_messages() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let user = user_with_devices(pool, "td_since", &["A"]).await;
    for n in 1..=3 {
        let _written = store_on(pool, user, &contents(&[("A", n)])).await;
    }

    let (all, position) = to_device_since(pool, user, "A", 0, SYNC_LIMIT)
        .await
        .expect("fetch");
    assert_eq!(numbers(&all), vec![1, 2, 3], "everything, in order");

    let (none, same) = to_device_since(pool, user, "A", position, SYNC_LIMIT)
        .await
        .expect("fetch");
    assert!(none.is_empty(), "nothing after the position");
    assert_eq!(same, position, "an empty fetch keeps the position");

    let _written = store_on(pool, user, &contents(&[("A", 4)])).await;
    let (later, newer) = to_device_since(pool, user, "A", position, SYNC_LIMIT)
        .await
        .expect("fetch");
    assert_eq!(numbers(&later), vec![4], "only the new message");
    assert!(newer > position, "the position moved on");
}

/// The limit caps a fetch, and the position is that of its last event.
#[tokio::test]
async fn the_limit_caps_a_fetch() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let user = user_with_devices(pool, "td_limit", &["A"]).await;
    for n in 1..=3 {
        let _written = store_on(pool, user, &contents(&[("A", n)])).await;
    }

    let (first, position) = to_device_since(pool, user, "A", 0, 2).await.expect("fetch");
    assert_eq!(numbers(&first), vec![1, 2], "the first two");

    let (rest, _position) = to_device_since(pool, user, "A", position, 2)
        .await
        .expect("fetch");
    assert_eq!(numbers(&rest), vec![3], "the remainder");
}

/// Acking deletes the delivered rows and nothing else.
#[tokio::test]
async fn ack_deletes_up_to_the_position() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let user = user_with_devices(pool, "td_ack", &["A", "B"]).await;
    let both = store_on(pool, user, &contents(&[("A", 1), ("B", 1)])).await;
    let later = store_on(pool, user, &contents(&[("A", 2)])).await;
    assert_eq!((both, later), (2, 1), "rows written");
    let (first, position) = to_device_since(pool, user, "A", 0, 1).await.expect("fetch");
    assert_eq!(numbers(&first), vec![1], "the first message");

    let deleted = ack_up_to(pool, user, "A", position).await.expect("ack");

    assert_eq!(deleted, 1, "one row deleted");
    let left = inbox(pool, user, "A").await;
    assert_eq!(numbers(&left), vec![2], "the later message stays");
    let other = inbox(pool, user, "B").await;
    assert_eq!(
        numbers(&other),
        vec![1],
        "another device's inbox is untouched"
    );
    let again = ack_up_to(pool, user, "A", position).await.expect("ack");
    assert_eq!(again, 0, "acking twice deletes nothing more");
}

/// A transaction id is claimed once per device.
#[tokio::test]
async fn a_transaction_is_claimed_once_per_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let user = user_with_devices(pool, "td_txn", &["A", "B"]).await;
    let mut conn = pool.acquire().await.expect("connection");

    let first = claim_txn(&mut conn, user, "A", "t1").await.expect("claim");
    let repeat = claim_txn(&mut conn, user, "A", "t1").await.expect("claim");
    let other_txn = claim_txn(&mut conn, user, "A", "t2").await.expect("claim");
    let other_device = claim_txn(&mut conn, user, "B", "t1").await.expect("claim");

    assert!(first, "the first use is fresh");
    assert!(!repeat, "a repeat is not");
    assert!(other_txn, "another id is fresh");
    assert!(other_device, "another device has its own ids");
}

/// Deleting a device deletes its inbox.
#[tokio::test]
async fn deleting_a_device_clears_its_inbox() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let user = user_with_devices(pool, "td_gone", &["A"]).await;
    let _written = store_on(pool, user, &contents(&[("A", 1)])).await;

    let _outcome = matrix_device::delete(pool, user, "A")
        .await
        .expect("delete");

    let events = inbox(pool, user, "A").await;
    assert!(events.is_empty(), "the inbox went with the device");
}

/// The EDU of remote messages carries the sender, type, message id and the messages.
#[test]
fn the_edu_carries_the_batch() {
    let messages = RemoteMessages {
        sender: OwnedUserId::try_from("@a:test.example").expect("a user id"),
        event_type: "m.dummy".to_owned(),
        message_id: "id-1".to_owned(),
        messages: Messages::from([(
            "@b:remote.example".to_owned(),
            DeviceContents::from([("*".to_owned(), content(1))]),
        )]),
    };

    assert_eq!(
        direct_to_device_edu(&messages),
        json!({
            "edu_type": "m.direct_to_device",
            "content": {
                "sender": "@a:test.example",
                "type": "m.dummy",
                "message_id": "id-1",
                "messages": {"@b:remote.example": {"*": {"n": 1}}},
            },
        }),
        "the spec's m.direct_to_device shape"
    );
}

/// A transaction of a request with no device is claimed once per user.
#[tokio::test]
async fn a_deviceless_transaction_is_claimed_once_per_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let first = user_with_devices(db.pool(), "deviceless_a", &[]).await;
    let second = user_with_devices(db.pool(), "deviceless_b", &[]).await;
    let mut conn = db.pool().acquire().await.expect("connection");
    for (user, txn, fresh) in [
        (first, "t1", true),
        (first, "t1", false),
        (first, "t2", true),
        (second, "t1", true),
    ] {
        let claimed = claim_txn(&mut conn, user, "", txn).await.expect("claim");
        assert_eq!(claimed, fresh, "{txn}");
    }
}
