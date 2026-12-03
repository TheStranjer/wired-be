//! Tests of when a remote user's device list counts as changed: only when the cache does.

use std::sync::Arc;

use ruma::OwnedUserId;
use serde_json::{Value, json};

use super::{
    support::{Mock, device_keys, devices_path, rig, seed, spawn, user},
    updates::{devices_answer, stream_users, update},
};
use crate::matrix::e2ee::{
    device_list::join::user_joined,
    remote_devices::{
        DeviceListUpdate, UpdateOutcome, apply_device_list_update, resync_user_devices,
    },
};

/// The room [`Rig::track`](super::support::Rig::track) joins its users to.
const ROOM: &str = "!shared:test";

/// The `/user/devices` answer of a user who uploaded no keys, at `stream_id`.
fn keyless_answer(user: &OwnedUserId, stream_id: i64) -> Value {
    json!({"user_id": user, "stream_id": stream_id, "devices": []})
}

/// A joining user's server announcing a device without keys does not report them again.
#[tokio::test]
async fn an_announcement_after_a_join_does_not_report_the_joiner_twice() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let bob = user("bob", &server);
    rig.track(&bob).await;
    user_joined(&rig.state, ROOM, bob.as_str())
        .await
        .expect("the join is handled");
    mock.serve(&devices_path(&bob), keyless_answer(&bob, 3));
    let announced = update(&bob, "D1", 3, &[]);

    let first = apply_device_list_update(&rig.state, &announced)
        .await
        .expect("resynced");
    let again = apply_device_list_update(&rig.state, &announced)
        .await
        .expect("ignored");

    assert_eq!(first, UpdateOutcome::Resynced, "there was no copy");
    assert_eq!(again, UpdateOutcome::AlreadyApplied, "the id was applied");
    assert_eq!(mock.seen().len(), 1, "the repeat asked for nothing");
    assert_eq!(
        stream_users(rig.pool()).await,
        [bob.to_string()],
        "only the join reports bob"
    );
}

/// A resync is reported when it finds other keys than those cached, and only then.
#[tokio::test]
async fn a_resync_reports_only_a_difference() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let bob = user("bob", &server);
    rig.track(&bob).await;
    let mut answer = devices_answer(&bob, 7, "D2");
    mock.serve(&devices_path(&bob), answer.clone());

    for _ in 0..2 {
        resync_user_devices(&rig.state, bob.as_str())
            .await
            .expect("resynced");
    }

    assert_eq!(
        stream_users(rig.pool()).await.len(),
        1,
        "the identical list is not a change"
    );

    answer["master_key"]["keys"] = json!({"ed25519:other": "other"});
    mock.serve(&devices_path(&bob), answer);
    resync_user_devices(&rig.state, bob.as_str())
        .await
        .expect("resynced");

    assert_eq!(
        stream_users(rig.pool()).await.len(),
        2,
        "a new key is a change"
    );
}

/// An update in order that repeats the cached device is applied without a report.
#[tokio::test]
async fn an_update_with_the_cached_device_reports_nothing() {
    let rig = rig().await;
    // No such server resolves: a request would fail the update.
    let bob = user("bob", "same.example");
    rig.track(&bob).await;
    seed(rig.pool(), &bob, Some(5)).await;
    let same = DeviceListUpdate {
        device_display_name: Some("Phone".to_owned()),
        keys: Some(device_keys(&bob, "D1", "cached")),
        ..update(&bob, "D1", 6, &[5])
    };

    let first = apply_device_list_update(&rig.state, &same)
        .await
        .expect("applied");
    let again = apply_device_list_update(&rig.state, &same)
        .await
        .expect("ignored");

    assert_eq!(first, UpdateOutcome::Applied, "it follows 5");
    assert_eq!(again, UpdateOutcome::AlreadyApplied, "6 was applied");
    assert!(stream_users(rig.pool()).await.is_empty(), "nothing changed");

    let rekeyed = DeviceListUpdate {
        keys: Some(device_keys(&bob, "D1", "rotated")),
        ..update(&bob, "D1", 7, &[6])
    };
    let outcome = apply_device_list_update(&rig.state, &rekeyed)
        .await
        .expect("applied");

    assert_eq!(outcome, UpdateOutcome::Applied, "it follows 6");
    assert_eq!(
        stream_users(rig.pool()).await,
        [bob.to_string()],
        "new device keys are a change"
    );
}
