//! Tests of inbound `m.device_list_update`: application, the user check, untracked users.

use serde_json::{Value, json};

use super::*;
use crate::{
    matrix::federation::edu::test_rig::{Rig, rig},
    models::matrix_remote_device::{CachedDevice, Snapshot, StreamRow},
};

/// The server the EDUs come from.
const ORIGIN: &str = "remote.test";
/// A user of that server.
const BOB: &str = "@bob:remote.test";
/// The room a local user and Bob share when Bob is tracked.
const ROOM: &str = "!shared:test";

/// The device keys of Bob's `device`, marked with `marker`.
fn device_keys(device: &str, marker: &str) -> Value {
    json!({
        "user_id": BOB,
        "device_id": device,
        "algorithms": ["m.olm.v1.curve25519-aes-sha2"],
        "keys": {
            format!("curve25519:{device}"): marker,
            format!("ed25519:{device}"): "ed-key",
        },
    })
}

/// Puts Bob and a local user in a joined room, so Bob is tracked.
async fn track(rig: &Rig) {
    rig.join(&rig.local("alice"), ROOM).await;
    rig.join(BOB, ROOM).await;
}

/// Caches Bob's device `D1`, current as of `stream_id`.
async fn seed(rig: &Rig, stream_id: i64) {
    let device = CachedDevice {
        device_id: "D1".to_owned(),
        keys: device_keys("D1", "cached"),
        display_name: Some("Phone".to_owned()),
    };
    let mut conn = rig.pool().acquire().await.expect("a connection");
    matrix_remote_device::replace(
        &mut conn,
        BOB,
        &Snapshot {
            stream_id: Some(stream_id),
            devices: &[device],
            master: None,
            self_signing: None,
        },
    )
    .await
    .expect("the cache is seeded");
}

/// Hands `content` from `origin` to the handler.
async fn handle(rig: &Rig, origin: &str, content: &Value) -> Result<(), String> {
    DeviceListUpdateHandler
        .handle_edu(&rig.state, origin, content)
        .await
}

/// The ids of Bob's cached devices.
async fn cached_ids(rig: &Rig) -> Vec<String> {
    matrix_remote_device::devices(rig.pool(), BOB)
        .await
        .expect("the cache reads")
        .into_iter()
        .map(|device| device.device_id)
        .collect()
}

/// An update that follows the last one is applied in place, and local watchers are told.
#[tokio::test]
async fn an_update_in_order_is_applied() {
    let rig = rig().await;
    track(&rig).await;
    seed(&rig, 5).await;
    let content = json!({
        "user_id": BOB,
        "device_id": "D2",
        "stream_id": 6,
        "prev_id": [5],
        "device_display_name": "Tablet",
        "keys": device_keys("D2", "new"),
    });

    handle(&rig, ORIGIN, &content).await.expect("applied");

    assert_eq!(cached_ids(&rig).await, ["D1", "D2"], "the device is added");
    let row = matrix_remote_device::stream_row(rig.pool(), BOB)
        .await
        .expect("row");
    assert_eq!(
        row,
        Some(StreamRow {
            stream_id: Some(6),
            stale: false
        }),
        "the stream id moves on"
    );
    let changes: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM matrix_device_list_stream WHERE user_id = $1")
            .bind(BOB)
            .fetch_one(rig.pool())
            .await
            .expect("count");
    assert_eq!(changes, 1, "Bob is marked changed for local watchers");
}

/// A deletion removes the cached device.
#[tokio::test]
async fn a_deletion_is_applied() {
    let rig = rig().await;
    track(&rig).await;
    seed(&rig, 5).await;
    let content = json!({
        "user_id": BOB,
        "device_id": "D1",
        "stream_id": 6,
        "prev_id": [5],
        "deleted": true,
    });

    handle(&rig, ORIGIN, &content).await.expect("applied");

    assert!(cached_ids(&rig).await.is_empty(), "the device is gone");
}

/// A user who is not on the origin is refused and nothing changes.
#[tokio::test]
async fn a_user_not_on_the_origin_is_refused() {
    let rig = rig().await;
    track(&rig).await;
    seed(&rig, 5).await;
    let content = json!({
        "user_id": BOB,
        "device_id": "D2",
        "stream_id": 6,
        "prev_id": [5],
        "keys": device_keys("D2", "forged"),
    });

    let err = handle(&rig, "evil.test", &content)
        .await
        .expect_err("a forged user");

    assert!(err.contains("not on the origin"), "{err}");
    assert_eq!(cached_ids(&rig).await, ["D1"], "the cache is unchanged");
}

/// A user who shares no room with a local user is ignored: nothing is cached.
#[tokio::test]
async fn an_untracked_user_is_ignored() {
    let rig = rig().await;
    let content = json!({
        "user_id": BOB,
        "device_id": "D2",
        "stream_id": 6,
        "prev_id": [5],
        "keys": device_keys("D2", "new"),
    });

    handle(&rig, ORIGIN, &content)
        .await
        .expect("ignored, not an error");

    assert!(cached_ids(&rig).await.is_empty(), "nothing cached");
    let row = matrix_remote_device::stream_row(rig.pool(), BOB)
        .await
        .expect("row");
    assert_eq!(row, None, "no stream row either");
}

/// Content that is not a device-list update is an error.
#[tokio::test]
async fn malformed_content_is_an_error() {
    let rig = rig().await;

    for content in [
        json!({}),
        json!({"user_id": BOB, "device_id": "D1"}),
        json!({"user_id": "not a user", "device_id": "D1", "stream_id": 1}),
    ] {
        assert!(
            handle(&rig, ORIGIN, &content).await.is_err(),
            "refused: {content}"
        );
    }
}
