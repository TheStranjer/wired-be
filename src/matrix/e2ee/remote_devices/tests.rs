//! Tests of the remote key hooks: cache hits, fetches, failures and claims.
//!
//! The cache's upkeep (resync and EDUs) is tested in [`updates`], and when it
//! reports a change in [`changes`].

mod changes;
mod support;
mod updates;

use std::{collections::BTreeMap, sync::Arc};

use ruma::{OwnedDeviceId, OwnedUserId};
use serde_json::{Value, json};
use sqlx::PgPool;

use self::support::{
    CLAIM_PATH, Mock, QUERY_PATH, all_devices, closed_destination, device_keys, rig, seed,
    signing_key, spawn, user,
};
use super::FederatedKeys;
use crate::{
    matrix::e2ee::{
        claim::claim_keys,
        query::query_keys,
        remote::{ClaimRequest, RemoteKeys as _, RemoteQueryAnswer},
    },
    models::matrix_remote_device::{self, StreamRow},
};

/// The device `id` of `user` in `answer`.
fn device_of<'a>(answer: &'a RemoteQueryAnswer, user: &OwnedUserId, id: &str) -> &'a Value {
    answer
        .devices
        .get(user)
        .and_then(|devices| devices.get(&OwnedDeviceId::from(id)))
        .expect("the device is in the answer")
}

/// The number of device-list changes recorded.
async fn stream_rows(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM matrix_device_list_stream")
        .fetch_one(pool)
        .await
        .expect("the stream counts")
}

/// What a server answers to a query for `user`'s device `D1`, named `Phone`.
fn query_answer(user: &OwnedUserId) -> Value {
    let mut keys = device_keys(user, "D1", "fetched");
    keys["unsigned"] = json!({"device_display_name": "Phone"});
    json!({
        "device_keys": {user.as_str(): {"D1": keys}},
        "master_keys": {user.as_str(): signing_key(user, "master")},
        "self_signing_keys": {user.as_str(): signing_key(user, "self_signing")},
    })
}

/// A tracked user with a fresh cache is answered without any request.
#[tokio::test]
async fn a_fresh_cache_answers_without_a_request() {
    let rig = rig().await;
    // No such server resolves: a request would fail the query.
    let bob = user("bob", "cached.example");
    rig.track(&bob).await;
    seed(rig.pool(), &bob, Some(4)).await;

    let answer = FederatedKeys::new(&rig.state)
        .query_remote_keys(bob.server_name(), &all_devices(&[&bob]))
        .await
        .expect("answered from the cache");

    let device = device_of(&answer, &bob, "D1");
    assert_eq!(
        device["keys"],
        device_keys(&bob, "D1", "cached")["keys"],
        "the cached keys"
    );
    assert_eq!(
        device["unsigned"]["device_display_name"], "Phone",
        "the cached display name"
    );
    assert_eq!(
        answer.master.get(&bob),
        Some(&signing_key(&bob, "master")),
        "the cached master key"
    );
}

/// A tracked user is fetched once, cached, and then answered from the cache.
#[tokio::test]
async fn a_tracked_user_is_fetched_and_cached() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let bob = user("bob", &server);
    rig.track(&bob).await;
    mock.serve(QUERY_PATH, query_answer(&bob));
    let hook = FederatedKeys::new(&rig.state);
    let wanted = all_devices(&[&bob]);

    let first = hook
        .query_remote_keys(bob.server_name(), &wanted)
        .await
        .expect("fetched");

    let seen = mock.seen();
    assert_eq!(seen.len(), 1, "one request");
    assert_eq!(seen[0].method, "POST", "the verb");
    assert_eq!(seen[0].path, QUERY_PATH, "the route");
    assert_eq!(
        seen[0].body,
        Some(json!({"device_keys": {bob.as_str(): []}})),
        "all of the user's devices are asked for"
    );
    assert_eq!(
        device_of(&first, &bob, "D1")["unsigned"]["device_display_name"],
        "Phone",
        "the display name is relayed"
    );
    assert!(first.master.contains_key(&bob), "the master key");
    assert!(
        first.self_signing.contains_key(&bob),
        "the self-signing key"
    );
    let cached = matrix_remote_device::devices(rig.pool(), bob.as_str())
        .await
        .expect("cache");
    assert_eq!(cached.len(), 1, "the device is cached");
    assert_eq!(
        cached[0].display_name.as_deref(),
        Some("Phone"),
        "with its name"
    );
    assert!(
        cached[0].keys.get("unsigned").is_none(),
        "unsigned is not stored"
    );
    let row = matrix_remote_device::stream_row(rig.pool(), bob.as_str())
        .await
        .expect("row");
    assert_eq!(
        row,
        Some(StreamRow {
            stream_id: None,
            stale: false
        }),
        "a copy from a query carries no stream id"
    );

    let second = hook
        .query_remote_keys(bob.server_name(), &wanted)
        .await
        .expect("cached");

    assert_eq!(second, first, "the same answer");
    assert_eq!(mock.seen().len(), 1, "the second query made no request");
    assert_eq!(
        stream_rows(rig.pool()).await,
        0,
        "a first copy is no change"
    );
}

/// A user nobody local shares a room with is fetched every time and not cached.
#[tokio::test]
async fn an_untracked_user_is_not_cached() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let carol = user("carol", &server);
    mock.serve(QUERY_PATH, query_answer(&carol));
    let hook = FederatedKeys::new(&rig.state);
    let wanted = BTreeMap::from([(carol.clone(), vec![OwnedDeviceId::from("D1")])]);

    for _ in 0..2 {
        let answer = hook
            .query_remote_keys(carol.server_name(), &wanted)
            .await
            .expect("fetched");
        assert!(
            device_of(&answer, &carol, "D1").is_object(),
            "the device is answered"
        );
    }

    let seen = mock.seen();
    assert_eq!(seen.len(), 2, "every query goes to the server");
    assert_eq!(
        seen[0].body,
        Some(json!({"device_keys": {carol.as_str(): ["D1"]}})),
        "the client's device list is passed on"
    );
    let row = matrix_remote_device::stream_row(rig.pool(), carol.as_str())
        .await
        .expect("row");
    assert_eq!(row, None, "nothing is cached");
}

/// A tracked user's whole device list is cached; the client gets what it asked for.
#[tokio::test]
async fn a_tracked_user_is_fetched_whole_and_the_answer_limited() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let bob = user("bob", &server);
    rig.track(&bob).await;
    mock.serve(
        QUERY_PATH,
        json!({"device_keys": {bob.as_str(): {
            "D1": device_keys(&bob, "D1", "one"),
            "D2": device_keys(&bob, "D2", "two"),
        }}}),
    );
    let wanted = BTreeMap::from([(bob.clone(), vec![OwnedDeviceId::from("D2")])]);

    let answer = FederatedKeys::new(&rig.state)
        .query_remote_keys(bob.server_name(), &wanted)
        .await
        .expect("fetched");

    assert_eq!(
        mock.seen()[0].body,
        Some(json!({"device_keys": {bob.as_str(): []}})),
        "every device is asked for"
    );
    assert_eq!(answer.devices[&bob].len(), 1, "only D2 is answered");
    assert!(device_of(&answer, &bob, "D2").is_object(), "D2");
    let cached = matrix_remote_device::devices(rig.pool(), bob.as_str())
        .await
        .expect("cache");
    assert_eq!(cached.len(), 2, "both devices are cached");
}

/// A stale copy is not served: the user is fetched and the copy replaced.
#[tokio::test]
async fn a_stale_cache_is_fetched_again() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let bob = user("bob", &server);
    rig.track(&bob).await;
    seed(rig.pool(), &bob, Some(4)).await;
    matrix_remote_device::mark_stale(rig.pool(), bob.as_str())
        .await
        .expect("marked");
    mock.serve(
        QUERY_PATH,
        json!({"device_keys": {bob.as_str(): {"D9": device_keys(&bob, "D9", "new")}}}),
    );

    let answer = FederatedKeys::new(&rig.state)
        .query_remote_keys(bob.server_name(), &all_devices(&[&bob]))
        .await
        .expect("fetched");

    assert_eq!(mock.seen().len(), 1, "the server was asked");
    assert!(
        device_of(&answer, &bob, "D9").is_object(),
        "the fresh device"
    );
    assert_eq!(answer.devices[&bob].len(), 1, "not the stale one");
    let ids: Vec<String> = matrix_remote_device::devices(rig.pool(), bob.as_str())
        .await
        .expect("cache")
        .into_iter()
        .map(|device| device.device_id)
        .collect();
    assert_eq!(ids, ["D9"], "the copy was replaced");
    let row = matrix_remote_device::stream_row(rig.pool(), bob.as_str())
        .await
        .expect("row");
    assert_eq!(
        row,
        Some(StreamRow {
            stream_id: None,
            stale: false
        }),
        "the copy is fresh again"
    );
    assert_eq!(
        stream_rows(rig.pool()).await,
        1,
        "local users are told the copy differs"
    );
}

/// A device that names another user is dropped from what a server says.
#[tokio::test]
async fn keys_of_other_users_are_dropped() {
    let rig = rig().await;
    let mock = Arc::new(Mock::default());
    let server = spawn(&mock).await;
    let bob = user("bob", &server);
    let eve = user("eve", &server);
    mock.serve(
        QUERY_PATH,
        json!({"device_keys": {
            bob.as_str(): {"D1": device_keys(&eve, "D1", "forged")},
            eve.as_str(): {"D1": device_keys(&eve, "D1", "unasked")},
        }}),
    );

    let answer = FederatedKeys::new(&rig.state)
        .query_remote_keys(bob.server_name(), &all_devices(&[&bob]))
        .await
        .expect("fetched");

    assert_eq!(
        answer.devices.get(&bob).map(BTreeMap::len),
        Some(0),
        "the forged device is dropped"
    );
    assert!(
        !answer.devices.contains_key(&eve),
        "a user nobody asked about is not relayed"
    );
}

/// A server that cannot be reached is a `failures` entry of the client's answer.
#[tokio::test]
async fn an_unreachable_server_is_listed_in_failures() {
    let rig = rig().await;
    let closed = closed_destination().await;
    let bob = user("bob", &closed);
    let hook = FederatedKeys::new(&rig.state);

    let answer = query_keys(
        rig.pool(),
        rig.server_name(),
        &rig.local("alice"),
        &hook,
        &all_devices(&[&bob]),
    )
    .await
    .expect("the query itself succeeds");

    assert_eq!(
        answer.failures.keys().collect::<Vec<_>>(),
        [&closed],
        "the server is listed"
    );
    assert_eq!(
        answer.failures[&closed]["errcode"], "M_UNKNOWN",
        "with an error"
    );
    assert!(answer.device_keys.is_empty(), "and no keys");
}

/// One-time keys are claimed with one request per server, and never cached.
#[tokio::test]
async fn claims_are_grouped_per_server() {
    let rig = rig().await;
    let (first, second) = (Arc::new(Mock::default()), Arc::new(Mock::default()));
    let (server_a, server_b) = (spawn(&first).await, spawn(&second).await);
    let (a1, a2, b1) = (
        user("a1", &server_a),
        user("a2", &server_a),
        user("b1", &server_b),
    );
    let key = |id: &str| json!({format!("signed_curve25519:{id}"): {"key": id}});
    first.serve(
        CLAIM_PATH,
        json!({"one_time_keys": {a1.as_str(): {"D1": key("ka1")}, a2.as_str(): {"D2": key("ka2")}}}),
    );
    second.serve(
        CLAIM_PATH,
        json!({"one_time_keys": {b1.as_str(): {"D3": key("kb1")}}}),
    );
    let algorithm = || "signed_curve25519".to_owned();
    let request: ClaimRequest = BTreeMap::from([
        (a1.clone(), BTreeMap::from([("D1".into(), algorithm())])),
        (a2.clone(), BTreeMap::from([("D2".into(), algorithm())])),
        (b1.clone(), BTreeMap::from([("D3".into(), algorithm())])),
    ]);

    let answer = claim_keys(
        rig.pool(),
        rig.server_name(),
        &FederatedKeys::new(&rig.state),
        &request,
    )
    .await
    .expect("claimed");

    let from_a = first.seen();
    assert_eq!(from_a.len(), 1, "one request to the first server");
    assert_eq!(from_a[0].method, "POST", "the verb");
    assert_eq!(from_a[0].path, CLAIM_PATH, "the route");
    assert_eq!(
        from_a[0].body,
        Some(json!({"one_time_keys": {
            a1.as_str(): {"D1": "signed_curve25519"},
            a2.as_str(): {"D2": "signed_curve25519"},
        }})),
        "both of its users, and no one else"
    );
    let from_b = second.seen();
    assert_eq!(from_b.len(), 1, "one request to the second server");
    assert_eq!(
        from_b[0].body,
        Some(json!({"one_time_keys": {b1.as_str(): {"D3": "signed_curve25519"}}})),
        "its user alone"
    );
    assert_eq!(answer.one_time_keys.len(), 3, "every user's key is relayed");
    assert!(answer.failures.is_empty(), "nothing failed");
    let cached: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_remote_devices")
        .fetch_one(rig.pool())
        .await
        .expect("count");
    assert_eq!(cached, 0, "claims are never cached");
}

/// A server that cannot be asked for keys is a claim failure.
#[tokio::test]
async fn an_unreachable_server_is_a_claim_failure() {
    let rig = rig().await;
    let closed = closed_destination().await;
    let bob = user("bob", &closed);
    let request: ClaimRequest = BTreeMap::from([(
        bob,
        BTreeMap::from([("D1".into(), "signed_curve25519".to_owned())]),
    )]);

    let answer = claim_keys(
        rig.pool(),
        rig.server_name(),
        &FederatedKeys::new(&rig.state),
        &request,
    )
    .await
    .expect("the claim itself succeeds");

    assert!(
        answer.failures.contains_key(&closed),
        "the server is listed"
    );
    assert!(answer.one_time_keys.is_empty(), "and no keys");
}
