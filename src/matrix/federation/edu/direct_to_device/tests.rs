//! Tests of inbound `m.direct_to_device`: delivery, de-duplication, the sender check.

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::matrix::federation::edu::{
    EduHandlers,
    test_rig::{Rig, rig},
};

/// The server the EDUs come from.
const ORIGIN: &str = "remote.test";
/// A user of that server.
const SENDER: &str = "@alice:remote.test";

/// The content of an EDU of `sender` with `message_id` for `messages`.
fn edu(sender: &str, message_id: &str, messages: &Value) -> Value {
    json!({
        "sender": sender,
        "type": "m.room_key_request",
        "message_id": message_id,
        "messages": messages,
    })
}

/// Hands `content` from `origin` to the handler.
async fn handle(rig: &Rig, origin: &str, content: &Value) -> Result<(), String> {
    DirectToDeviceHandler
        .handle_edu(&rig.state, origin, content)
        .await
}

/// The events in `device`'s inbox of `user`.
async fn inbox(pool: &PgPool, user: Uuid, device: &str) -> Vec<Value> {
    let (events, _position) = to_device::to_device_since(pool, user, device, 0, 100)
        .await
        .expect("the inbox reads");
    events
}

/// A message to one device, then one to `*`, reach the right inboxes as `{sender, type, content}`.
#[tokio::test]
async fn messages_reach_a_device_and_all_devices() {
    let rig = rig().await;
    let bob = rig.account("edu_dd_bob", &["D1", "D2"]).await;
    let bob_id = rig.local("edu_dd_bob");

    let one = edu(
        SENDER,
        "m1",
        &json!({ bob_id.as_str(): { "D1": {"n": 1} } }),
    );
    handle(&rig, ORIGIN, &one).await.expect("delivered");
    assert_eq!(
        inbox(rig.pool(), bob, "D1").await,
        [json!({"sender": SENDER, "type": "m.room_key_request", "content": {"n": 1}})],
        "the named device got the event"
    );
    assert!(
        inbox(rig.pool(), bob, "D2").await.is_empty(),
        "the other device did not"
    );

    let all = edu(SENDER, "m2", &json!({ bob_id.as_str(): { "*": {"n": 2} } }));
    handle(&rig, ORIGIN, &all).await.expect("delivered");
    assert_eq!(inbox(rig.pool(), bob, "D1").await.len(), 2, "D1 got both");
    assert_eq!(
        inbox(rig.pool(), bob, "D2").await,
        [json!({"sender": SENDER, "type": "m.room_key_request", "content": {"n": 2}})],
        "`*` reached D2"
    );
}

/// The same `(origin, message_id)` is delivered once; another origin's repeat is not one.
#[tokio::test]
async fn a_repeated_message_id_is_delivered_once() {
    let rig = rig().await;
    let bob = rig.account("edu_dd_dup", &["D1"]).await;
    let to_bob = json!({ rig.local("edu_dd_dup"): { "D1": {"n": 1} } });
    let content = edu(SENDER, "same", &to_bob);

    handle(&rig, ORIGIN, &content).await.expect("first");
    handle(&rig, ORIGIN, &content)
        .await
        .expect("a repeat is accepted");
    assert_eq!(
        inbox(rig.pool(), bob, "D1").await.len(),
        1,
        "delivered once"
    );

    let other = edu("@carol:other.test", "same", &to_bob);
    handle(&rig, "other.test", &other)
        .await
        .expect("another origin");
    assert_eq!(
        inbox(rig.pool(), bob, "D1").await.len(),
        2,
        "the same id from another origin is a different message"
    );
}

/// A sender who is not on the origin is refused, and nothing is delivered or remembered.
#[tokio::test]
async fn a_sender_not_on_the_origin_is_refused() {
    let rig = rig().await;
    let bob = rig.account("edu_dd_forged", &["D1"]).await;
    let to_bob = json!({ rig.local("edu_dd_forged"): { "D1": {"n": 1} } });

    let err = handle(&rig, "evil.test", &edu(SENDER, "m1", &to_bob))
        .await
        .expect_err("a forged sender");

    assert!(err.contains("not on the origin"), "{err}");
    assert!(
        inbox(rig.pool(), bob, "D1").await.is_empty(),
        "nothing delivered"
    );
    let seen: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM matrix_federation_to_device_seen")
        .fetch_one(rig.pool())
        .await
        .expect("count");
    assert_eq!(seen, 0, "the message id was not remembered");
}

/// A message id is remembered for 24 hours, then forgotten.
#[tokio::test]
async fn message_ids_are_remembered_for_a_day() {
    let rig = rig().await;
    let bob = rig.account("edu_dd_age", &["D1"]).await;
    let to_bob = json!({ rig.local("edu_dd_age"): { "D1": {"n": 1} } });
    for (message_id, hours_ago) in [("recent", 23_i32), ("old", 25_i32)] {
        sqlx::query(
            "INSERT INTO matrix_federation_to_device_seen (origin, message_id, inserted_at)
             VALUES ($1, $2, now() - make_interval(hours => $3))",
        )
        .bind(ORIGIN)
        .bind(message_id)
        .bind(hours_ago)
        .execute(rig.pool())
        .await
        .map(drop)
        .expect("a remembered id");
    }

    handle(&rig, ORIGIN, &edu(SENDER, "recent", &to_bob))
        .await
        .expect("accepted");
    assert!(
        inbox(rig.pool(), bob, "D1").await.is_empty(),
        "an id seen 23 hours ago is a repeat"
    );

    handle(&rig, ORIGIN, &edu(SENDER, "old", &to_bob))
        .await
        .expect("accepted");
    assert_eq!(
        inbox(rig.pool(), bob, "D1").await.len(),
        1,
        "an id seen 25 hours ago is new again"
    );
}

/// Users of other servers, unknown users and unknown devices are skipped without an error.
#[tokio::test]
async fn recipients_that_are_not_local_devices_are_skipped() {
    let rig = rig().await;
    let bob = rig.account("edu_dd_skip", &["D1"]).await;
    let messages = json!({
        "@far:elsewhere.test": { "*": {"n": 1} },
        rig.local("edu_dd_nobody"): { "*": {"n": 2} },
        rig.local("edu_dd_skip"): { "NODEVICE": {"n": 3}, "D1": {"n": 4} },
    });

    handle(&rig, ORIGIN, &edu(SENDER, "m1", &messages))
        .await
        .expect("skipping is not an error");

    let events = inbox(rig.pool(), bob, "D1").await;
    assert_eq!(events.len(), 1, "only the real device got a message");
    assert_eq!(events[0]["content"], json!({"n": 4}), "its own content");
}

/// Content that is not an `m.direct_to_device` is an error, and delivers nothing.
#[tokio::test]
async fn malformed_content_is_an_error() {
    let rig = rig().await;

    for content in [
        json!({}),
        json!({"sender": SENDER, "type": "t"}),
        json!({"sender": "not a user", "type": "t", "message_id": "m", "messages": {}}),
        json!({"sender": SENDER, "type": "t", "message_id": "m", "messages": {"@a:b": {"*": 1}}}),
    ] {
        assert!(
            handle(&rig, ORIGIN, &content).await.is_err(),
            "refused: {content}"
        );
    }
}

/// The default registry routes `m.direct_to_device` to this handler.
#[tokio::test]
async fn the_registry_delivers_the_edu() {
    let rig = rig().await;
    let bob = rig.account("edu_dd_reg", &["D1"]).await;
    let to_bob = json!({ rig.local("edu_dd_reg"): { "D1": {"n": 1} } });

    let handled = EduHandlers::default()
        .dispatch(&rig.state, ORIGIN, EDU_TYPE, &edu(SENDER, "m1", &to_bob))
        .await;

    assert_eq!(handled, Ok(true), "a handler took it");
    assert_eq!(
        inbox(rig.pool(), bob, "D1").await.len(),
        1,
        "and delivered it"
    );
}
