//! What bridges need for end-to-end encryption: to-device messages and key
//! state in transactions, MSC4190 device management and cross-signing.

use axum::http::StatusCode;
use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
use serde_json::{Value, json};

use super::{Rig, SERVICE, rig_with};
use crate::{
    matrix::{
        appservice::{LOGIN_TYPE, send::Outcome},
        client::test_accounts::call,
        federation::edu::{EduHandler as _, direct_to_device::DirectToDeviceHandler},
    },
    models::matrix_account,
};

/// The key of the to-device list.
const TO_DEVICE: &str = "de.sorunome.msc2409.to_device";
/// The key of the one-time key counts.
const COUNTS: &str = "org.matrix.msc3202.device_one_time_keys_count";
/// The older spelling of [`COUNTS`].
const OLD_COUNTS: &str = "org.matrix.msc3202.device_one_time_key_counts";
/// The key of the unused fallback key types.
const FALLBACK: &str = "org.matrix.msc3202.device_unused_fallback_key_types";
/// The key of the device-list changes.
const DEVICE_LISTS: &str = "org.matrix.msc3202.device_lists";
/// The device the bridge makes for bob.
const DEVICE: &str = "BRIDGEDEV";

/// A rig of an encrypting bridge: every extension on.
async fn encrypting() -> Rig {
    rig_with(&json!({
        "receive_ephemeral": true,
        "org.matrix.msc3202": true,
        "io.element.msc4190": true,
    }))
    .await
}

/// The path `path` acting as bob.
fn as_bob(rig: &Rig, path: &str) -> String {
    format!("{path}?user_id={}", rig.bob)
}

/// The path `path` acting as bob's device [`DEVICE`].
fn as_device(rig: &Rig, path: &str) -> String {
    format!("{}&device_id={DEVICE}", as_bob(rig, path))
}

/// Creates bob's device [`DEVICE`] and sends what that queued.
async fn make_device(rig: &Rig) {
    let path = as_bob(rig, &format!("/v3/devices/{DEVICE}"));
    let (status, answer) = call(&rig.state, "PUT", &path, SERVICE, &json!({})).await;
    assert_eq!(status, StatusCode::CREATED, "{answer}");
    assert_eq!(rig.deliver().await, Outcome::Drained);
}

/// Alice sends the to-device message `n` to every device of `user_id`, as `txn`.
async fn to_device(rig: &Rig, user_id: &str, txn: &str, n: u32) {
    let path = format!("/v3/sendToDevice/m.room_key_request/{txn}");
    let body = json!({"messages": {user_id: {"*": {"n": n}}}});
    let _sent = rig.ok("PUT", &path, &rig.alice.bearer, &body).await;
}

/// How many messages wait in the inboxes of `localpart`.
async fn inbox_len(rig: &Rig, localpart: &str) -> i64 {
    let account = matrix_account::get_by_localpart(rig.db.pool(), localpart)
        .await
        .expect("reads")
        .expect("an account");
    sqlx::query_scalar("SELECT count(*) FROM matrix_device_inbox WHERE user_id = $1")
        .bind(account.user_id)
        .fetch_one(rig.db.pool())
        .await
        .expect("counts")
}

/// Whether the array `list` holds the string `wanted`.
fn holds(list: &Value, wanted: &str) -> bool {
    list.as_array()
        .is_some_and(|items| items.iter().any(|item| item == wanted))
}

/// The message `n` of alice as bob's device is sent it.
fn delivered(rig: &Rig, n: u32) -> Value {
    json!({
        "sender": rig.alice.user_id,
        "type": "m.room_key_request",
        "content": {"n": n},
        "to_user_id": rig.bob,
        "to_device_id": DEVICE,
    })
}

#[tokio::test]
async fn a_to_device_message_is_pushed_once_and_leaves_the_inbox() {
    let rig = encrypting().await;
    make_device(&rig).await;
    to_device(&rig, &rig.bob, "t1", 1).await;
    assert_eq!(inbox_len(&rig, "_bridge_bob").await, 1);

    rig.answer_with(StatusCode::INTERNAL_SERVER_ERROR);
    assert!(matches!(rig.deliver().await, Outcome::Failed { .. }));
    assert_eq!(inbox_len(&rig, "_bridge_bob").await, 1, "not yet taken");
    let first = rig.last();
    rig.answer_with(StatusCode::OK);
    assert_eq!(rig.deliver().await, Outcome::Drained);

    let retried = rig.last();
    assert_eq!(retried.txn_id, first.txn_id, "the same transaction");
    assert_eq!(retried.body[TO_DEVICE], json!([delivered(&rig, 1)]));
    assert_eq!(inbox_len(&rig, "_bridge_bob").await, 0, "delivered");
    assert_eq!(rig.waiting().await, 0);

    to_device(&rig, &rig.bob, "t2", 2).await;
    assert_eq!(rig.deliver().await, Outcome::Drained);
    assert_eq!(rig.last().body[TO_DEVICE], json!([delivered(&rig, 2)]));
}

#[tokio::test]
async fn a_transaction_carries_at_most_a_hundred_to_device_messages() {
    let rig = encrypting().await;
    make_device(&rig).await;
    for n in 0..101 {
        to_device(&rig, &rig.bob, &format!("t{n}"), n).await;
    }
    let before = rig.received().len();
    assert_eq!(rig.deliver().await, Outcome::Drained);

    let sizes: Vec<usize> = rig
        .received()
        .iter()
        .skip(before)
        .map(|txn| txn.body[TO_DEVICE].as_array().map_or(0, Vec::len))
        .collect();
    assert_eq!(sizes, [100, 1]);
    assert_eq!(inbox_len(&rig, "_bridge_bob").await, 0);
}

#[tokio::test]
async fn a_federated_to_device_message_is_pushed() {
    let rig = encrypting().await;
    make_device(&rig).await;
    let content = json!({
        "sender": "@carol:remote.test",
        "type": "m.room_key_request",
        "message_id": "m1",
        "messages": {rig.bob.as_str(): {DEVICE: {"n": 7}}},
    });
    DirectToDeviceHandler
        .handle_edu(&rig.state, "remote.test", &content)
        .await
        .expect("delivered");
    assert_eq!(rig.deliver().await, Outcome::Drained);

    assert_eq!(
        rig.last().body[TO_DEVICE][0]["sender"],
        "@carol:remote.test"
    );
    assert_eq!(inbox_len(&rig, "_bridge_bob").await, 0);
}

#[tokio::test]
async fn ordinary_users_keep_their_to_device_messages() {
    let rig = encrypting().await;
    make_device(&rig).await;
    let path = as_device(&rig, "/v3/sendToDevice/m.dummy/t1");
    let body = json!({"messages": {rig.alice.user_id.as_str(): {"*": {}}}});
    let _sent = rig.ok("PUT", &path, SERVICE, &body).await;

    assert_eq!(rig.waiting().await, 0, "nothing for the bridge");
    assert_eq!(inbox_len(&rig, "alice").await, 1, "left for /sync");
}

#[tokio::test]
async fn without_the_flags_nothing_is_added() {
    let rig = rig_with(&json!({"io.element.msc4190": true})).await;
    make_device(&rig).await;
    let room = rig.invite_bob().await;
    rig.join_bob(&room).await;
    to_device(&rig, &rig.bob, "t1", 1).await;
    assert_eq!(rig.deliver().await, Outcome::Drained);

    for txn in rig.received() {
        for key in [TO_DEVICE, COUNTS, OLD_COUNTS, FALLBACK, DEVICE_LISTS] {
            assert!(txn.body.get(key).is_none(), "{key}: {}", txn.body);
        }
    }
    assert_eq!(inbox_len(&rig, "_bridge_bob").await, 1, "kept for /sync");
}

#[tokio::test]
async fn a_bridge_acts_per_device_and_is_told_its_key_counts() {
    let rig = encrypting().await;
    make_device(&rig).await;
    let keys = json!({
        "one_time_keys": {
            "signed_curve25519:AAAA": {"key": "one"},
            "signed_curve25519:BBBB": {"key": "two"},
        },
        "fallback_keys": {"signed_curve25519:CCCC": {"key": "three", "fallback": true}},
    });
    let upload = as_device(&rig, "/v3/keys/upload");
    let uploaded = rig.ok("POST", &upload, SERVICE, &keys).await;
    assert_eq!(uploaded["one_time_key_counts"]["signed_curve25519"], 2);
    let claim = as_device(&rig, "/v3/keys/claim");
    let wanted = json!({"one_time_keys": {rig.bob.as_str(): {DEVICE: "signed_curve25519"}}});
    let claimed = rig.ok("POST", &claim, SERVICE, &wanted).await;
    assert!(claimed["one_time_keys"][&rig.bob][DEVICE].is_object());

    to_device(&rig, &rig.bob, "t1", 1).await;
    assert_eq!(rig.deliver().await, Outcome::Drained);

    let body = rig.last().body;
    let counts = json!({rig.bob.as_str(): {DEVICE: {"signed_curve25519": 1}}});
    assert_eq!(body[COUNTS], counts);
    assert_eq!(body[OLD_COUNTS], counts);
    assert_eq!(
        body[FALLBACK],
        json!({rig.bob.as_str(): {DEVICE: ["signed_curve25519"]}})
    );
}

#[tokio::test]
async fn device_list_changes_follow_shared_rooms() {
    let rig = encrypting().await;
    make_device(&rig).await;
    let room = rig.invite_bob().await;
    rig.join_bob(&room).await;
    assert_eq!(rig.deliver().await, Outcome::Drained);
    let joined = rig.last().body;
    assert!(
        holds(&joined[DEVICE_LISTS]["changed"], &rig.alice.user_id),
        "newly shared: {joined}"
    );

    let keys = json!({"device_keys": {
        "user_id": rig.alice.user_id,
        "device_id": "DEVICE1",
        "algorithms": [],
        "keys": {},
        "signatures": {},
    }});
    let _uploaded = rig
        .ok("POST", "/v3/keys/upload", &rig.alice.bearer, &keys)
        .await;
    assert_eq!(rig.deliver().await, Outcome::Drained);
    assert_eq!(
        rig.last().body[DEVICE_LISTS],
        json!({"changed": [rig.alice.user_id], "left": []})
    );

    let leave = format!("/v3/rooms/{room}/leave");
    let _left = rig.ok("POST", &leave, &rig.alice.bearer, &json!({})).await;
    assert_eq!(rig.deliver().await, Outcome::Drained);
    assert_eq!(
        rig.last().body[DEVICE_LISTS],
        json!({"changed": [], "left": [rig.alice.user_id]})
    );
}

#[tokio::test]
async fn msc4190_manages_devices_without_authentication() {
    let rig = encrypting().await;
    make_device(&rig).await;
    let one = as_bob(&rig, &format!("/v3/devices/{DEVICE}"));
    let named = json!({"display_name": "Bridge"});
    let _renamed = rig.ok("PUT", &one, SERVICE, &named).await;
    let device = rig.ok("GET", &one, SERVICE, &json!({})).await;
    assert_eq!(device["display_name"], "Bridge");

    let _deleted = rig.ok("DELETE", &one, SERVICE, &json!({})).await;
    let (status, _answer) = call(&rig.state, "GET", &one, SERVICE, &json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    make_device(&rig).await;
    let many = as_bob(&rig, "/v3/delete_devices");
    let _all = rig
        .ok("POST", &many, SERVICE, &json!({"devices": [DEVICE]}))
        .await;
    let list = as_bob(&rig, "/v3/devices");
    let listed = rig.ok("GET", &list, SERVICE, &json!({})).await;
    assert_eq!(listed["devices"], json!([]));
}

#[tokio::test]
async fn without_msc4190_devices_are_neither_made_nor_deleted() {
    let rig = rig_with(&json!({})).await;
    let path = as_bob(&rig, &format!("/v3/devices/{DEVICE}"));
    let refusals = [
        ("PUT", StatusCode::NOT_FOUND),
        ("DELETE", StatusCode::UNAUTHORIZED),
    ];
    for (method, expected) in refusals {
        let (status, answer) = call(&rig.state, method, &path, SERVICE, &json!({})).await;
        assert_eq!(status, expected, "{method}: {answer}");
    }
}

#[tokio::test]
async fn msc4190_refuses_login_and_a_signed_in_registration() {
    let rig = encrypting().await;
    let login = json!({
        "type": LOGIN_TYPE,
        "identifier": {"type": "m.id.user", "user": "_bridge_bob"},
    });
    let register = json!({"type": LOGIN_TYPE, "username": "_bridge_new"});
    for (path, body) in [("/v3/login", &login), ("/v3/register", &register)] {
        let (status, answer) = call(&rig.state, "POST", path, SERVICE, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {answer}");
        assert_eq!(
            answer["errcode"], "M_APPSERVICE_LOGIN_UNSUPPORTED",
            "{path}"
        );
    }
    let inhibited = json!({
        "type": LOGIN_TYPE,
        "username": "_bridge_new",
        "inhibit_login": true,
    });
    let made = rig.ok("POST", "/v3/register", SERVICE, &inhibited).await;
    assert!(made.get("access_token").is_none(), "{made}");
}

#[tokio::test]
async fn a_service_replaces_cross_signing_keys_without_authentication() {
    let rig = rig_with(&json!({})).await;
    let path = as_bob(&rig, "/v3/keys/device_signing/upload");
    for seed in [1_u8, 2] {
        let public = STANDARD_NO_PAD.encode([seed; 32]);
        let body = json!({"master_key": {
            "user_id": rig.bob,
            "usage": ["master"],
            "keys": {format!("ed25519:{public}"): public},
        }});
        let _stored = rig.ok("POST", &path, SERVICE, &body).await;
    }
}
