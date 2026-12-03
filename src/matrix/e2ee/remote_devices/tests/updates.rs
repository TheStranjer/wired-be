//! Tests of resyncing a remote user's devices and applying device-list EDUs.

use std::sync::Arc;

use ruma::OwnedUserId;
use serde_json::json;
use sqlx::PgPool;

use super::support::{Mock, device_keys, devices_path, rig, seed, signing_key, spawn, user};
use crate::{
    matrix::e2ee::remote_devices::{
        DeviceListUpdate, UpdateOutcome, apply_device_list_update, resync_user_devices,
    },
    models::matrix_remote_device::{self, StreamRow},
};

/// The users of the device-list stream's rows, oldest first.
pub(super) async fn stream_users(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT user_id FROM matrix_device_list_stream ORDER BY stream_id")
        .fetch_all(pool)
        .await
        .expect("the stream reads")
}

/// The ids of the cached devices of `user`.
async fn device_ids(pool: &PgPool, user: &OwnedUserId) -> Vec<String> {
    matrix_remote_device::devices(pool, user.as_str())
        .await
        .expect("cache")
        .into_iter()
        .map(|device| device.device_id)
        .collect()
}

/// How fresh the copy of `user` is.
async fn row_of(pool: &PgPool, user: &OwnedUserId) -> Option<StreamRow> {
    matrix_remote_device::stream_row(pool, user.as_str())
        .await
        .expect("row")
}

/// An update of `device` of `user` numbered `stream_id` that follows `prev_id`, with no keys.
pub(super) fn update(
    user: &OwnedUserId,
    device: &str,
    stream_id: i64,
    prev_id: &[i64],
) -> DeviceListUpdate {
    DeviceListUpdate {
        user_id: user.to_string(),
        device_id: device.to_owned(),
        device_display_name: None,
        stream_id,
        prev_id: prev_id.to_vec(),
        deleted: false,
        keys: None,
    }
}

/// The `/user/devices` answer for `user` at `stream_id` listing the device `id`.
pub(super) fn devices_answer(user: &OwnedUserId, stream_id: i64, id: &str) -> serde_json::Value {
    json!({
        "user_id": user,
        "stream_id": stream_id,
        "devices": [{
            "device_id": id,
            "keys": device_keys(user, id, "listed"),
            "device_display_name": "Laptop",
        }],
        "master_key": signing_key(user, "master"),
        "self_signing_key": signing_key(user, "self_signing"),
    })
}

/// A resync replaces the cached copy by the server's and tells local users.
#[tokio::test]
async fn resync_replaces_the_cache_and_notifies() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let bob = user("bob", &server);
    let eve = user("eve", &server);
    rig.track(&bob).await;
    seed(rig.pool(), &bob, Some(2)).await;
    let mut answer = devices_answer(&bob, 7, "D2");
    answer["devices"]
        .as_array_mut()
        .expect("a list")
        .push(json!({"device_id": "D3", "keys": device_keys(&eve, "D3", "forged")}));
    mock.serve(&devices_path(&bob), answer);

    resync_user_devices(&rig.state, bob.as_str())
        .await
        .expect("resynced");

    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "one request");
    assert_eq!(seen[0].method, "GET", "the verb");
    assert_eq!(seen[0].path, devices_path(&bob), "the route");
    assert_eq!(
        device_ids(rig.pool(), &bob).await,
        ["D2"],
        "the old device is gone and the forged one was dropped"
    );
    let cached = matrix_remote_device::devices(rig.pool(), bob.as_str())
        .await
        .expect("cache");
    assert_eq!(
        cached[0].display_name.as_deref(),
        Some("Laptop"),
        "the name is stored"
    );
    let keys = matrix_remote_device::cross_signing_keys(rig.pool(), bob.as_str())
        .await
        .expect("keys");
    assert_eq!(keys.len(), 2, "the master and self-signing keys");
    assert_eq!(
        row_of(rig.pool(), &bob).await,
        Some(StreamRow {
            stream_id: Some(7),
            stale: false
        }),
        "the stream id is the server's"
    );
    assert_eq!(
        stream_users(rig.pool()).await,
        [bob.to_string()],
        "the change is announced to local clients"
    );
}

/// A resync that fails leaves the cached copy as it was.
#[tokio::test]
async fn a_failed_resync_keeps_the_cache() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let bob = user("bob", &server);
    seed(rig.pool(), &bob, Some(2)).await;

    let err = resync_user_devices(&rig.state, bob.as_str())
        .await
        .expect_err("the server has no such route");

    assert_eq!(err.errcode(), "M_UNKNOWN", "the failure");
    assert_eq!(device_ids(rig.pool(), &bob).await, ["D1"], "the old copy");
    assert!(
        stream_users(rig.pool()).await.is_empty(),
        "nobody is told of a change that did not happen"
    );
}

/// A resync only makes sense for users of other servers.
#[tokio::test]
async fn a_local_user_is_not_resynced() {
    let rig = rig().await;

    let err = resync_user_devices(&rig.state, &rig.local("alice"))
        .await
        .expect_err("a local user");

    assert_eq!(err.errcode(), "M_INVALID_PARAM", "refused");
}

/// Updates that follow one another are applied in place, with no request.
#[tokio::test]
async fn updates_in_order_are_applied_in_place() {
    let rig = rig().await;
    // No such server resolves: a request would fail the update.
    let bob = user("bob", "applied.example");
    rig.track(&bob).await;
    seed(rig.pool(), &bob, Some(5)).await;
    let added = DeviceListUpdate {
        device_display_name: Some("Tablet".to_owned()),
        keys: Some(device_keys(&bob, "D2", "added")),
        ..update(&bob, "D2", 6, &[5])
    };
    let renamed = DeviceListUpdate {
        device_display_name: Some("Old phone".to_owned()),
        ..update(&bob, "D1", 7, &[6])
    };
    let deleted = DeviceListUpdate {
        deleted: true,
        ..update(&bob, "D2", 8, &[7])
    };

    let first = apply_device_list_update(&rig.state, &added)
        .await
        .expect("applied");
    assert_eq!(first, UpdateOutcome::Applied, "the first follows 5");
    assert_eq!(
        device_ids(rig.pool(), &bob).await,
        ["D1", "D2"],
        "the device is added"
    );
    assert_eq!(
        row_of(rig.pool(), &bob).await,
        Some(StreamRow {
            stream_id: Some(6),
            stale: false
        }),
        "the stream id moves on"
    );

    let second = apply_device_list_update(&rig.state, &renamed)
        .await
        .expect("applied");
    assert_eq!(second, UpdateOutcome::Applied, "the second follows 6");
    let cached = matrix_remote_device::devices(rig.pool(), bob.as_str())
        .await
        .expect("cache");
    assert_eq!(
        cached[0].display_name.as_deref(),
        Some("Old phone"),
        "the device is renamed"
    );
    assert_eq!(
        cached[0].keys,
        device_keys(&bob, "D1", "cached"),
        "its keys are kept"
    );

    let third = apply_device_list_update(&rig.state, &deleted)
        .await
        .expect("applied");
    assert_eq!(third, UpdateOutcome::Applied, "the third follows 7");
    assert_eq!(
        device_ids(rig.pool(), &bob).await,
        ["D1"],
        "the device is deleted"
    );
    assert_eq!(
        row_of(rig.pool(), &bob).await,
        Some(StreamRow {
            stream_id: Some(8),
            stale: false
        }),
        "the stream id is the last update's"
    );
    assert_eq!(
        stream_users(rig.pool()).await,
        [bob.to_string(), bob.to_string(), bob.to_string()],
        "each update is announced"
    );
}

/// An update that does not follow the last one makes the copy stale and resyncs.
#[tokio::test]
async fn a_gap_triggers_a_resync() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let bob = user("bob", &server);
    rig.track(&bob).await;
    seed(rig.pool(), &bob, Some(5)).await;
    mock.serve(&devices_path(&bob), devices_answer(&bob, 9, "D5"));
    let missed = DeviceListUpdate {
        keys: Some(device_keys(&bob, "D9", "unseen")),
        ..update(&bob, "D9", 9, &[8])
    };

    let outcome = apply_device_list_update(&rig.state, &missed)
        .await
        .expect("resynced");

    assert_eq!(outcome, UpdateOutcome::Resynced, "update 8 was missed");
    assert_eq!(mock.seen().len(), 1, "the server was asked for the list");
    assert_eq!(
        device_ids(rig.pool(), &bob).await,
        ["D5"],
        "the list is the server's"
    );
    assert_eq!(
        row_of(rig.pool(), &bob).await,
        Some(StreamRow {
            stream_id: Some(9),
            stale: false
        }),
        "the copy is current again"
    );
}

/// With no copy at all an update is a reason to fetch one, and a failure leaves it stale.
#[tokio::test]
async fn an_update_without_a_copy_resyncs_and_a_failure_stays_stale() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let bob = user("bob", &server);
    let first = update(&bob, "D1", 1, &[]);

    let err = apply_device_list_update(&rig.state, &first)
        .await
        .expect_err("the server has no such route");

    assert_eq!(err.errcode(), "M_UNKNOWN", "the resync failed");
    assert_eq!(mock.seen().len(), 1, "the list was asked for");
    assert_eq!(
        row_of(rig.pool(), &bob).await,
        Some(StreamRow {
            stream_id: None,
            stale: true
        }),
        "the copy is marked stale, so it is not served"
    );

    mock.serve(&devices_path(&bob), devices_answer(&bob, 1, "D1"));
    let outcome = apply_device_list_update(&rig.state, &first)
        .await
        .expect("resynced");

    assert_eq!(outcome, UpdateOutcome::Resynced, "a copy is fetched");
    assert_eq!(
        row_of(rig.pool(), &bob).await,
        Some(StreamRow {
            stream_id: Some(1),
            stale: false
        }),
        "and it is current"
    );
}

/// An update for a local user, or with keys of another device, changes nothing.
#[tokio::test]
async fn invalid_updates_change_nothing() {
    let rig = rig().await;
    let bob = user("bob", "invalid.example");
    seed(rig.pool(), &bob, Some(5)).await;
    let local = OwnedUserId::try_from(rig.local("zed")).expect("a user ID");
    let for_local = update(&local, "D1", 6, &[5]);
    let wrong_keys = DeviceListUpdate {
        keys: Some(device_keys(&bob, "OTHER", "mismatch")),
        ..update(&bob, "D2", 6, &[5])
    };

    let local_err = apply_device_list_update(&rig.state, &for_local)
        .await
        .expect_err("a local user");
    let keys_err = apply_device_list_update(&rig.state, &wrong_keys)
        .await
        .expect_err("keys of another device");

    assert_eq!(local_err.errcode(), "M_INVALID_PARAM", "local user");
    assert_eq!(keys_err.errcode(), "M_INVALID_PARAM", "mismatched keys");
    assert_eq!(device_ids(rig.pool(), &bob).await, ["D1"], "no change");
    assert_eq!(
        row_of(rig.pool(), &bob).await,
        Some(StreamRow {
            stream_id: Some(5),
            stale: false
        }),
        "the stream id is where it was"
    );
}

/// An EDU's content is read from JSON, its optional fields defaulting.
#[test]
fn an_edu_is_parsed_from_json() {
    let edu: DeviceListUpdate = serde_json::from_value(json!({
        "user_id": "@bob:remote.example",
        "device_id": "D1",
        "stream_id": 3,
    }))
    .expect("the minimal EDU parses");

    assert_eq!(edu.stream_id, 3, "the stream id");
    assert!(edu.prev_id.is_empty(), "no prev_id");
    assert!(!edu.deleted, "not deleted");
    assert_eq!(edu.keys, None, "no keys");
}
