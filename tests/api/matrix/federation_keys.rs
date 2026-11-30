//! The federation endpoints serving our users' devices and keys, called by a fake server.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::test_db::TestDb;

use crate::common::{
    self,
    matrix::{MatrixClient, assert_errcode, matrix_user},
    matrix_federation::{FakeServer, FederatingApp, matrix_app_federating},
};

/// The fake server that asks.
const REMOTE: &str = "remote.test";
/// A user of the fake server.
const FOREIGN: &str = "@bob:remote.test";
/// Alice's master key id, bare.
const MASTER_ID: &str = "MASTERKEY";
/// Alice's self-signing key id, bare.
const SELF_ID: &str = "SELFKEY";
/// Alice's user-signing key id, bare.
const USER_SIGNING_ID: &str = "USERKEY";

/// The app, the server that calls it, and Alice with a device.
struct World {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The federating app.
    fed: FederatingApp,
    /// The trusted caller.
    remote: FakeServer,
    /// A local user with one device.
    alice: MatrixClient,
}

/// A federating app, a trusted fake server and Alice.
async fn world() -> World {
    let db = common::test_db().await;
    let fed = matrix_app_federating(&db).await;
    let remote = FakeServer::new(REMOTE);
    remote.trust(&fed.app).await;
    let alice = matrix_user(&fed.app, "alice").await;
    World {
        _db: db,
        fed,
        remote,
        alice,
    }
}

/// The path of a federation endpoint.
fn fed(path: &str) -> String {
    format!("/_matrix/federation{path}")
}

/// A call from the fake server to `path`.
async fn call(
    world: &World,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    world
        .remote
        .request(&world.fed.app, method, &fed(path), body)
        .await
}

/// Alice's device keys, with a signature of her self-signing key.
fn device_keys(world: &World) -> Value {
    let user = &world.alice.user_id;
    let device = &world.alice.device_id;
    json!({
        "user_id": user,
        "device_id": device,
        "algorithms": ["m.olm.v1.curve25519-aes-sha2"],
        "keys": {
            format!("curve25519:{device}"): "curve",
            format!("ed25519:{device}"): "edkey",
        },
        "signatures": {user: {format!("ed25519:{device}"): "devicesig"}},
    })
}

/// Which keys besides her device keys Alice uploads.
#[derive(Clone, Copy, Debug)]
enum Extras {
    /// Only the device keys.
    None,
    /// A one-time key.
    OneTime,
    /// A one-time key and a fallback key.
    Both,
}

/// Uploads Alice's device keys and the `extras` as her client.
async fn upload_keys(world: &World, extras: Extras) {
    let mut body = json!({"device_keys": device_keys(world)});
    if let Some(object) = body.as_object_mut() {
        if matches!(extras, Extras::OneTime | Extras::Both) {
            let _slot = object.insert(
                "one_time_keys".to_owned(),
                json!({"signed_curve25519:AAAAA": {"key": "otk", "signatures": {}}}),
            );
        }
        if matches!(extras, Extras::Both) {
            let _slot = object.insert(
                "fallback_keys".to_owned(),
                json!({"signed_curve25519:FALLB": {"key": "fbk", "fallback": true}}),
            );
        }
    }
    let answer = world.alice.post("/v3/keys/upload", &body).await;
    assert_eq!(answer.0, StatusCode::OK, "upload answered {}", answer.1);
}

/// A cross-signing key of Alice of `usage` with the bare id `id`.
fn signing_key(world: &World, usage: &str, id: &str) -> Value {
    json!({
        "user_id": world.alice.user_id,
        "usage": [usage],
        "keys": {format!("ed25519:{id}"): format!("public-{id}")},
    })
}

/// Stores Alice's three cross-signing keys and two signatures over her keys.
async fn store_cross_signing(world: &World) {
    let pool = &world.fed.app.pool;
    let user = world.alice.user_id.as_str();
    for (kind, usage, id) in [
        ("master", "master", MASTER_ID),
        ("self_signing", "self_signing", SELF_ID),
        ("user_signing", "user_signing", USER_SIGNING_ID),
    ] {
        sqlx::query(
            "INSERT INTO matrix_cross_signing_keys (user_id, key_type, key_json)
             VALUES ($1, $2, $3)",
        )
        .bind(user)
        .bind(kind)
        .bind(signing_key(world, usage, id))
        .execute(pool)
        .await
        .map(drop)
        .expect("a cross-signing key is stored");
    }
    let device = world.alice.device_id.as_str();
    for (signer, target, signature) in [
        (format!("ed25519:{MASTER_ID}"), SELF_ID, "mastersig"),
        (format!("ed25519:{SELF_ID}"), device, "selfsig"),
    ] {
        sqlx::query(
            "INSERT INTO matrix_e2e_signatures
                 (signer_user, signer_key_id, target_user, target_key_id, signature)
             VALUES ($1, $2, $1, $3, $4)",
        )
        .bind(user)
        .bind(signer)
        .bind(target)
        .bind(signature)
        .execute(pool)
        .await
        .map(drop)
        .expect("a signature is stored");
    }
}

/// The user's latest `matrix_device_list_stream` id.
async fn latest_stream_id(world: &World) -> i64 {
    sqlx::query_scalar(
        "SELECT COALESCE(MAX(stream_id), 0)::bigint FROM matrix_device_list_stream
          WHERE user_id = $1",
    )
    .bind(&world.alice.user_id)
    .fetch_one(&world.fed.app.pool)
    .await
    .expect("the stream is readable")
}

/// The devices of a local user come with the stream id and the cross-signing keys, but no user-signing key.
#[tokio::test]
async fn a_users_devices_come_with_stream_id_and_cross_signing_keys() {
    let world = world().await;
    upload_keys(&world, Extras::None).await;
    store_cross_signing(&world).await;
    sqlx::query("UPDATE matrix_devices SET display_name = 'Phone' WHERE device_id = $1")
        .bind(&world.alice.device_id)
        .execute(&world.fed.app.pool)
        .await
        .map(drop)
        .expect("the display name is set");

    let path = format!("/v1/user/devices/{}", world.alice.user_id);
    let (status, body) = call(&world, "GET", &path, None).await;

    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(body["user_id"], json!(world.alice.user_id));
    assert_eq!(body["stream_id"], json!(latest_stream_id(&world).await));
    let devices = body["devices"].as_array().expect("devices");
    assert_eq!(devices.len(), 1, "one device with keys: {body}");
    let device = devices.first().expect("a device");
    let id = &world.alice.device_id;
    assert_eq!(device["device_id"], json!(id));
    assert_eq!(device["device_display_name"], "Phone");
    assert_eq!(
        device["keys"]["algorithms"],
        json!(["m.olm.v1.curve25519-aes-sha2"])
    );
    assert_eq!(
        device["keys"]["signatures"][&world.alice.user_id][format!("ed25519:{SELF_ID}")],
        "selfsig",
        "the self-signing signature is merged into the device keys"
    );
    assert_eq!(body["master_key"]["usage"], json!(["master"]));
    assert_eq!(
        body["self_signing_key"]["signatures"][&world.alice.user_id]
            [format!("ed25519:{MASTER_ID}")],
        "mastersig",
        "the master signature is merged into the self-signing key"
    );
    assert!(
        body.get("user_signing_key").is_none(),
        "never served: {body}"
    );
}

/// A user without keys has an empty list and no signing keys; unknown and foreign users are 404.
#[tokio::test]
async fn devices_of_unknown_and_foreign_users_are_not_found() {
    let world = world().await;
    let path = format!("/v1/user/devices/{}", world.alice.user_id);
    let (status, body) = call(&world, "GET", &path, None).await;
    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(body["devices"], json!([]));
    assert_eq!(body["stream_id"], json!(latest_stream_id(&world).await));
    assert!(body.get("master_key").is_none(), "no master key: {body}");

    let unknown = call(&world, "GET", "/v1/user/devices/@nobody:test.example", None).await;
    assert_errcode(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let foreign = call(&world, "GET", &format!("/v1/user/devices/{FOREIGN}"), None).await;
    assert_errcode(&foreign, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// An unsigned request to the devices endpoint is refused.
#[tokio::test]
async fn the_endpoints_need_a_signed_request() {
    let world = world().await;
    let path = fed(&format!("/v1/user/devices/{}", world.alice.user_id));
    let answer =
        common::matrix_federation::send_federation(&world.fed.app, "GET", &path, None, None).await;
    assert_errcode(&answer, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
}

/// A query answers device keys, master and self-signing keys, never a user-signing key, and skips foreign users.
#[tokio::test]
async fn a_keys_query_has_no_user_signing_keys_and_ignores_foreign_users() {
    let world = world().await;
    upload_keys(&world, Extras::None).await;
    store_cross_signing(&world).await;
    let user = world.alice.user_id.clone();
    let body = json!({"device_keys": {user.clone(): [], FOREIGN: []}});

    let (status, answer) = call(&world, "POST", "/v1/user/keys/query", Some(&body)).await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    let device = &answer["device_keys"][&user][&world.alice.device_id];
    assert_eq!(device["user_id"], json!(user));
    assert_eq!(
        device["signatures"][&user][format!("ed25519:{SELF_ID}")],
        "selfsig",
        "signatures are merged"
    );
    assert_eq!(answer["master_keys"][&user]["usage"], json!(["master"]));
    assert_eq!(
        answer["self_signing_keys"][&user]["signatures"][&user][format!("ed25519:{MASTER_ID}")],
        "mastersig"
    );
    assert!(
        answer.get("user_signing_keys").is_none(),
        "never served: {answer}"
    );
    assert!(
        answer["device_keys"].get(FOREIGN).is_none(),
        "the foreign user is ignored: {answer}"
    );
    assert!(answer["master_keys"].get(FOREIGN).is_none(), "{answer}");
}

/// A query for named devices answers only those.
#[tokio::test]
async fn a_keys_query_can_name_devices() {
    let world = world().await;
    upload_keys(&world, Extras::None).await;
    let user = world.alice.user_id.clone();
    let body = json!({"device_keys": {user.clone(): ["OTHERDEVICE"]}});
    let (status, answer) = call(&world, "POST", "/v1/user/keys/query", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "answered {answer}");
    assert_eq!(
        answer["device_keys"][&user],
        json!({}),
        "no such device: {answer}"
    );
}

/// The claim hands out the one-time key once, then the fallback key.
#[tokio::test]
async fn a_claim_takes_the_one_time_key_then_the_fallback() {
    let world = world().await;
    upload_keys(&world, Extras::Both).await;
    let user = world.alice.user_id.clone();
    let device = world.alice.device_id.clone();
    let body = json!({"one_time_keys": {user.clone(): {device.clone(): "signed_curve25519"}}});

    let first = call(&world, "POST", "/v1/user/keys/claim", Some(&body)).await;
    assert_eq!(first.0, StatusCode::OK, "answered {}", first.1);
    assert_eq!(
        first.1["one_time_keys"][&user][&device]["signed_curve25519:AAAAA"]["key"],
        "otk"
    );
    let second = call(&world, "POST", "/v1/user/keys/claim", Some(&body)).await;
    assert_eq!(
        second.1["one_time_keys"][&user][&device]["signed_curve25519:FALLB"]["key"], "fbk",
        "the pool is empty, so the fallback key answers: {}",
        second.1
    );
}

/// Two claims at once for one key: it goes to exactly one of them.
#[tokio::test]
async fn concurrent_claims_never_hand_out_a_key_twice() {
    let world = world().await;
    upload_keys(&world, Extras::OneTime).await;
    let user = world.alice.user_id.clone();
    let device = world.alice.device_id.clone();
    let body = json!({"one_time_keys": {user.clone(): {device.clone(): "signed_curve25519"}}});

    let (one, two) = tokio::join!(
        call(&world, "POST", "/v1/user/keys/claim", Some(&body)),
        call(&world, "POST", "/v1/user/keys/claim", Some(&body)),
    );

    let got_key = |(status, answer): &(StatusCode, Value)| {
        *status == StatusCode::OK
            && answer["one_time_keys"][&user][&device]["signed_curve25519:AAAAA"].is_object()
    };
    let claimed = usize::from(got_key(&one)) + usize::from(got_key(&two));
    assert_eq!(claimed, 1, "exactly one claim got the key");
}

/// A claim for a foreign user, or for a local one with no keys, answers nothing for them.
#[tokio::test]
async fn a_claim_ignores_foreign_users() {
    let world = world().await;
    upload_keys(&world, Extras::Both).await;
    let body = json!({"one_time_keys": {FOREIGN: {"DEV": "signed_curve25519"}}});
    let (status, answer) = call(&world, "POST", "/v1/user/keys/claim", Some(&body)).await;
    assert_eq!(status, StatusCode::OK, "answered {answer}");
    assert_eq!(answer, json!({"one_time_keys": {}}));
    assert!(
        answer.get("failures").is_none(),
        "no failures over federation"
    );
}
