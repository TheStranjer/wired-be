//! Tests of inbound `m.signing_key_update`: caching, the user and key checks, untracked users.

use serde_json::{Value, json};

use super::*;
use crate::matrix::federation::edu::test_rig::{Rig, rig};

/// The server the EDUs come from.
const ORIGIN: &str = "remote.test";
/// A user of that server.
const BOB: &str = "@bob:remote.test";
/// The room a local user and Bob share when Bob is tracked.
const ROOM: &str = "!shared:test";

/// A cross-signing key of `user` for `usage`, marked with `marker`.
fn key(user: &str, usage: &str, marker: &str) -> Value {
    json!({
        "user_id": user,
        "usage": [usage],
        "keys": {format!("ed25519:{marker}"): marker},
    })
}

/// Puts Bob and a local user in a joined room, so Bob is tracked.
async fn track(rig: &Rig) {
    rig.join(&rig.local("alice"), ROOM).await;
    rig.join(BOB, ROOM).await;
}

/// Hands `content` from `origin` to the handler.
async fn handle(rig: &Rig, origin: &str, content: &Value) -> Result<(), String> {
    SigningKeyUpdateHandler
        .handle_edu(&rig.state, origin, content)
        .await
}

/// Bob's cached cross-signing keys as `(key_type, key)`.
async fn cached(rig: &Rig) -> Vec<(String, Value)> {
    matrix_remote_device::cross_signing_keys(rig.pool(), BOB)
        .await
        .expect("the cache reads")
}

/// The number of device-list changes recorded for Bob.
async fn changes(rig: &Rig) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM matrix_device_list_stream WHERE user_id = $1")
        .bind(BOB)
        .fetch_one(rig.pool())
        .await
        .expect("count")
}

/// Both keys are cached and Bob is marked changed for local watchers.
#[tokio::test]
async fn the_keys_are_cached_and_the_user_marked_changed() {
    let rig = rig().await;
    track(&rig).await;
    let content = json!({
        "user_id": BOB,
        "master_key": key(BOB, "master", "m1"),
        "self_signing_key": key(BOB, "self_signing", "s1"),
    });

    handle(&rig, ORIGIN, &content).await.expect("applied");

    assert_eq!(
        cached(&rig).await,
        [
            ("master".to_owned(), key(BOB, "master", "m1")),
            ("self_signing".to_owned(), key(BOB, "self_signing", "s1")),
        ],
        "both keys"
    );
    assert_eq!(changes(&rig).await, 1, "Bob is marked changed");
}

/// A later update replaces the key it carries and leaves the other alone.
#[tokio::test]
async fn an_update_replaces_only_the_keys_it_carries() {
    let rig = rig().await;
    track(&rig).await;
    let first = json!({
        "user_id": BOB,
        "master_key": key(BOB, "master", "m1"),
        "self_signing_key": key(BOB, "self_signing", "s1"),
    });
    handle(&rig, ORIGIN, &first).await.expect("first");

    let second = json!({"user_id": BOB, "self_signing_key": key(BOB, "self_signing", "s2")});
    handle(&rig, ORIGIN, &second).await.expect("second");

    assert_eq!(
        cached(&rig).await,
        [
            ("master".to_owned(), key(BOB, "master", "m1")),
            ("self_signing".to_owned(), key(BOB, "self_signing", "s2")),
        ],
        "the master key stayed, the self-signing key changed"
    );
    assert_eq!(changes(&rig).await, 2, "marked changed each time");
}

/// Keys that are already cached do not mark the user changed again.
#[tokio::test]
async fn a_repeated_update_marks_nothing() {
    let rig = rig().await;
    track(&rig).await;
    let content = json!({"user_id": BOB, "master_key": key(BOB, "master", "m1")});

    handle(&rig, ORIGIN, &content).await.expect("first");
    handle(&rig, ORIGIN, &content).await.expect("repeated");

    assert_eq!(changes(&rig).await, 1, "marked changed once");
}

/// A user who is not on the origin is refused and nothing is cached.
#[tokio::test]
async fn a_user_not_on_the_origin_is_refused() {
    let rig = rig().await;
    track(&rig).await;
    let content = json!({"user_id": BOB, "master_key": key(BOB, "master", "m1")});

    let err = handle(&rig, "evil.test", &content)
        .await
        .expect_err("a forged user");

    assert!(err.contains("not on the origin"), "{err}");
    assert!(cached(&rig).await.is_empty(), "nothing cached");
    assert_eq!(changes(&rig).await, 0, "nobody is told");
}

/// A key that belongs to another user is refused and nothing is cached.
#[tokio::test]
async fn a_key_of_another_user_is_refused() {
    let rig = rig().await;
    track(&rig).await;
    let content = json!({
        "user_id": BOB,
        "master_key": key(BOB, "master", "m1"),
        "self_signing_key": key("@eve:remote.test", "self_signing", "s1"),
    });

    let err = handle(&rig, ORIGIN, &content)
        .await
        .expect_err("someone else's key");

    assert!(err.contains("is not"), "{err}");
    assert!(cached(&rig).await.is_empty(), "not even the good key");
}

/// A user who shares no room with a local user is ignored.
#[tokio::test]
async fn an_untracked_user_is_ignored() {
    let rig = rig().await;
    let content = json!({"user_id": BOB, "master_key": key(BOB, "master", "m1")});

    handle(&rig, ORIGIN, &content)
        .await
        .expect("ignored, not an error");

    assert!(cached(&rig).await.is_empty(), "nothing cached");
    assert_eq!(changes(&rig).await, 0, "nobody is told");
}

/// An update with no keys changes nothing; one that is not an update is an error.
#[tokio::test]
async fn empty_and_malformed_content() {
    let rig = rig().await;
    track(&rig).await;

    handle(&rig, ORIGIN, &json!({"user_id": BOB}))
        .await
        .expect("nothing to do");
    assert_eq!(changes(&rig).await, 0, "no change recorded");

    for content in [json!({}), json!({"user_id": "not a user"})] {
        assert!(
            handle(&rig, ORIGIN, &content).await.is_err(),
            "refused: {content}"
        );
    }
}
