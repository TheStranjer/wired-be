//! Tests of `POST /v3/keys/upload` and the key storage behind it.
//!
//! The query and claim endpoints are tested in the submodules.

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::router;
use crate::{
    matrix::e2ee::keys::{
        DeviceKeysChange, one_time_key_counts, store_device_keys, unused_fallback_key_types,
    },
    models::{
        matrix_account, matrix_device,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state,
};

mod claim;
mod cross_signing;
mod federation_out;
mod query;
mod reset_approval;
mod signatures;

/// A signed-in device: its account, ids and access token.
struct Session {
    /// The account's row id.
    user: Uuid,
    /// The account's Matrix user ID.
    matrix_id: String,
    /// The device's id.
    device: String,
    /// The access token bound to the device.
    token: String,
}

/// Creates the device `device_id` of `user`, bound to a fresh access token.
async fn add_device(pool: &PgPool, user: Uuid, matrix_id: &str, device_id: &str) -> Session {
    let app = create_app(
        pool,
        &NewOauthApp {
            client_name: "matrix-client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("app");
    let token = create_token(
        pool,
        &NewToken {
            user_id: Some(user),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let _device = matrix_device::upsert(pool, user, device_id, None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user, device_id, token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Session {
        user,
        matrix_id: matrix_id.to_owned(),
        device: device_id.to_owned(),
        token: token.token,
    }
}

/// A new account `nickname` with its Matrix identity and the device `DEVICE1`.
async fn sign_in(pool: &PgPool, state: &AppState, nickname: &str) -> Session {
    let user = local_user(pool, nickname).await;
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let matrix_id = format!("@{nickname}:{}", state.config.matrix.server_name);
    add_device(pool, user.id, &matrix_id, "DEVICE1").await
}

/// Sends `POST /v3/keys/upload` with `body`, authenticating as `token` when given.
async fn post_upload(state: &AppState, token: Option<&str>, body: &Value) -> (StatusCode, Value) {
    post_json(state, "/v3/keys/upload", token, body).await
}

/// Sends `POST path` with `body`, authenticating as `token` when given.
async fn post_json(
    state: &AppState,
    path: &str,
    token: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut builder = Request::post(path).header(CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = router()
        .with_state(state.clone())
        .oneshot(builder.body(Body::from(body.to_string())).expect("request"))
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (status, serde_json::from_slice(&bytes).expect("a JSON body"))
}

/// Uploads `body` as `who`, expecting success, and returns the answer.
async fn upload_ok(state: &AppState, who: &Session, body: &Value) -> Value {
    let (status, answer) = post_upload(state, Some(&who.token), body).await;
    assert_eq!(status, StatusCode::OK, "upload answers: {answer}");
    answer
}

/// Uploads `body` as `who`, expecting success and ignoring the answer.
async fn upload_done(state: &AppState, who: &Session, body: &Value) {
    let _answer = upload_ok(state, who, body).await;
}

/// Uploads `body` as `who`, expecting a 400 with `errcode`.
async fn upload_refused(state: &AppState, who: &Session, body: &Value, errcode: &str) {
    let (status, answer) = post_upload(state, Some(&who.token), body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "status of {answer}");
    assert_eq!(answer["errcode"], errcode, "errcode of {answer}");
}

/// The device keys `who` would upload, with `marker` standing for its content.
fn device_keys(who: &Session, marker: &str) -> Value {
    json!({
        "user_id": who.matrix_id,
        "device_id": who.device,
        "algorithms": ["m.olm.v1.curve25519-aes-sha2", "m.megolm.v1.aes-sha2"],
        "keys": {
            format!("curve25519:{}", who.device): marker,
            format!("ed25519:{}", who.device): "ed-key",
        },
        "signatures": { who.matrix_id.clone(): { format!("ed25519:{}", who.device): "sig" } },
    })
}

/// A one-time key body entry for `signed_curve25519:{id}`.
fn one_time(id: &str, marker: &str) -> (String, Value) {
    (
        format!("signed_curve25519:{id}"),
        json!({"key": marker, "signatures": {}}),
    )
}

/// An object holding `entries`.
fn object(entries: Vec<(String, Value)>) -> Value {
    Value::Object(entries.into_iter().collect())
}

/// The stored device keys of `who`.
async fn stored_device_keys(pool: &PgPool, who: &Session) -> Option<Value> {
    sqlx::query_scalar(
        "SELECT key_json FROM matrix_device_keys WHERE user_id = $1 AND device_id = $2",
    )
    .bind(who.user)
    .bind(&who.device)
    .fetch_optional(pool)
    .await
    .expect("read device keys")
}

/// How many one-time keys `who`'s device has stored.
async fn stored_one_time_keys(pool: &PgPool, who: &Session) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM matrix_one_time_keys WHERE user_id = $1")
        .bind(who.user)
        .fetch_one(pool)
        .await
        .expect("count one-time keys")
}

/// A first upload stores the device keys and counts no one-time keys.
#[tokio::test]
async fn a_first_upload_stores_the_device_keys() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_first").await;
    let keys = device_keys(&who, "curve-1");

    let answer = upload_ok(&state, &who, &json!({"device_keys": keys})).await;

    assert_eq!(
        answer,
        json!({"one_time_key_counts": {}}),
        "no one-time keys"
    );
    assert_eq!(stored_device_keys(db.pool(), &who).await, Some(keys));
}

/// An empty body is a valid upload and answers the current counts.
#[tokio::test]
async fn an_empty_upload_answers_the_counts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_empty").await;

    let answer = upload_ok(&state, &who, &json!({})).await;

    assert_eq!(answer, json!({"one_time_key_counts": {}}));
    assert_eq!(stored_device_keys(db.pool(), &who).await, None, "nothing");
}

/// The store tells a first upload, an identical one and a different one apart.
#[tokio::test]
async fn storing_device_keys_reports_what_changed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_change").await;
    let first = device_keys(&who, "curve-1");
    let second = device_keys(&who, "curve-2");
    let mut conn = db.pool().acquire().await.expect("connection");

    let stored = store_device_keys(&mut conn, who.user, &who.device, &first).await;
    let again = store_device_keys(&mut conn, who.user, &who.device, &first).await;
    let replaced = store_device_keys(&mut conn, who.user, &who.device, &second).await;

    assert_eq!(stored.expect("first"), DeviceKeysChange::Stored);
    assert_eq!(again.expect("identical"), DeviceKeysChange::Unchanged);
    assert_eq!(replaced.expect("different"), DeviceKeysChange::Replaced);
    assert!(DeviceKeysChange::Stored.changed() && DeviceKeysChange::Replaced.changed());
    assert!(!DeviceKeysChange::Unchanged.changed());
    assert_eq!(stored_device_keys(db.pool(), &who).await, Some(second));
}

/// `unsigned` is neither stored nor compared.
#[tokio::test]
async fn unsigned_data_is_ignored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_unsigned").await;
    let keys = device_keys(&who, "curve-1");
    let mut with_unsigned = keys.clone();
    with_unsigned["unsigned"] = json!({"device_display_name": "Phone"});
    let mut conn = db.pool().acquire().await.expect("connection");

    let _first = store_device_keys(&mut conn, who.user, &who.device, &keys).await;
    let again = store_device_keys(&mut conn, who.user, &who.device, &with_unsigned).await;

    assert_eq!(again.expect("upload"), DeviceKeysChange::Unchanged);
    assert_eq!(stored_device_keys(db.pool(), &who).await, Some(keys));
}

/// Over HTTP an identical re-upload succeeds and a different one replaces the keys.
#[tokio::test]
async fn reuploading_device_keys_over_http() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_reupload").await;
    let first = device_keys(&who, "curve-1");
    let second = device_keys(&who, "curve-2");

    upload_done(&state, &who, &json!({"device_keys": first})).await;
    upload_done(&state, &who, &json!({"device_keys": first})).await;
    assert_eq!(stored_device_keys(db.pool(), &who).await, Some(first));

    upload_done(&state, &who, &json!({"device_keys": second})).await;
    assert_eq!(stored_device_keys(db.pool(), &who).await, Some(second));
}

/// Device keys naming another user or device are refused and nothing is stored.
#[tokio::test]
async fn mismatched_device_keys_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_mismatch").await;
    let (id, key) = one_time("AAAAAA", "otk");

    let mut other_user = device_keys(&who, "curve-1");
    other_user["user_id"] = json!("@someone_else:example.org");
    let mut other_device = device_keys(&who, "curve-1");
    other_device["device_id"] = json!("OTHERDEVICE");
    let mut no_user = device_keys(&who, "curve-1");
    let removed = no_user.as_object_mut().expect("object").remove("user_id");
    assert!(removed.is_some(), "the user_id was there");

    for keys in [other_user, other_device, no_user, json!("keys")] {
        let body = json!({"device_keys": keys, "one_time_keys": {id.clone(): key.clone()}});
        upload_refused(&state, &who, &body, "M_INVALID_PARAM").await;
    }
    assert_eq!(stored_device_keys(db.pool(), &who).await, None, "no keys");
    assert_eq!(
        stored_one_time_keys(db.pool(), &who).await,
        0,
        "no one-time keys"
    );
}

/// One-time keys are counted per algorithm and per device, across uploads.
#[tokio::test]
async fn one_time_keys_are_counted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_counts").await;
    let other = add_device(db.pool(), who.user, &who.matrix_id, "DEVICE2").await;
    let signed = [one_time("AAAAAA", "k1"), one_time("AAAAAB", "k2")];
    let plain = ("curve25519:AAAAAC".to_owned(), json!("unsigned-curve-key"));

    let answer = upload_ok(
        &state,
        &who,
        &json!({"one_time_keys": object(signed.iter().cloned().chain([plain]).collect())}),
    )
    .await;
    assert_eq!(
        answer,
        json!({"one_time_key_counts": {"signed_curve25519": 2, "curve25519": 1}})
    );

    let more = [one_time("AAAAAD", "k4")];
    let more_answer = upload_ok(
        &state,
        &who,
        &json!({"one_time_keys": object(more.to_vec())}),
    )
    .await;
    assert_eq!(more_answer["one_time_key_counts"]["signed_curve25519"], 3);

    let counts = one_time_key_counts(db.pool(), who.user, &who.device).await;
    assert_eq!(counts.expect("counts").get("curve25519"), Some(&1));
    let theirs = one_time_key_counts(db.pool(), other.user, &other.device).await;
    assert!(
        theirs.expect("counts").is_empty(),
        "the other device has none"
    );
}

/// A key id stored with other content is refused, and the whole upload is undone.
#[tokio::test]
async fn a_conflicting_key_id_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_conflict").await;
    let original = one_time("AAAAAA", "original");
    upload_done(
        &state,
        &who,
        &json!({"one_time_keys": object(vec![original.clone()])}),
    )
    .await;

    let changed = one_time("AAAAAA", "changed");
    let fresh = one_time("AAAAAB", "fresh");
    let body = json!({
        "device_keys": device_keys(&who, "curve-1"),
        "one_time_keys": object(vec![changed, fresh]),
    });
    let (status, refused) = post_upload(&state, Some(&who.token), &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "status of {refused}");
    assert_eq!(refused["errcode"], "M_INVALID_PARAM", "errcode");
    let message = refused["error"].as_str().expect("an error message");
    assert!(
        message.starts_with("One time key signed_curve25519:AAAAAA already exists. Old key: "),
        "message: {message}"
    );
    assert!(message.contains("; new key: "), "message: {message}");
    assert!(message.contains("changed"), "names the new key: {message}");

    let counts = one_time_key_counts(db.pool(), who.user, &who.device).await;
    assert_eq!(counts.expect("counts").get("signed_curve25519"), Some(&1));
    assert_eq!(
        stored_device_keys(db.pool(), &who).await,
        None,
        "rolled back"
    );
    let answer = upload_ok(
        &state,
        &who,
        &json!({"one_time_keys": object(vec![original])}),
    )
    .await;
    assert_eq!(
        answer["one_time_key_counts"]["signed_curve25519"], 1,
        "no-op"
    );
}

/// A key id without an algorithm and a key id is refused.
#[tokio::test]
async fn malformed_key_ids_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_bad_id").await;

    for id in ["nocolon", ":AAAA", "signed_curve25519:"] {
        let body = json!({"one_time_keys": {id: {"key": "x"}}});
        upload_refused(&state, &who, &body, "M_INVALID_PARAM").await;
    }
    let body = json!({"fallback_keys": {"nocolon": {"key": "x"}}});
    upload_refused(&state, &who, &body, "M_INVALID_PARAM").await;
}

/// A new fallback key replaces the old one of its algorithm and is unused again.
#[tokio::test]
async fn a_fallback_key_replaces_the_old_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_fallback").await;
    let first = json!({"key": "fb-1", "fallback": true});
    let second = json!({"key": "fb-2", "fallback": true});

    upload_done(
        &state,
        &who,
        &json!({"fallback_keys": {"signed_curve25519:FB1": first, "curve25519:FBC": "plain"}}),
    )
    .await;
    let unused_first = unused_fallback_key_types(db.pool(), who.user, &who.device).await;
    assert_eq!(
        unused_first.expect("types"),
        ["curve25519", "signed_curve25519"]
    );

    let used = sqlx::query("UPDATE matrix_fallback_keys SET used = true WHERE user_id = $1")
        .bind(who.user)
        .execute(db.pool())
        .await
        .expect("mark used")
        .rows_affected();
    assert_eq!(used, 2, "both fallback keys were used");
    let unused_after_use = unused_fallback_key_types(db.pool(), who.user, &who.device).await;
    assert!(unused_after_use.expect("types").is_empty(), "all used");

    upload_done(
        &state,
        &who,
        &json!({"fallback_keys": {"signed_curve25519:FB2": second}}),
    )
    .await;

    let unused_reset = unused_fallback_key_types(db.pool(), who.user, &who.device).await;
    assert_eq!(
        unused_reset.expect("types"),
        ["signed_curve25519"],
        "reset by the new key"
    );
    let rows: Vec<(String, String, Value, bool)> = sqlx::query_as(
        "SELECT algorithm, key_id, key_json, used FROM matrix_fallback_keys
          WHERE user_id = $1 ORDER BY algorithm",
    )
    .bind(who.user)
    .fetch_all(db.pool())
    .await
    .expect("rows");
    assert_eq!(
        rows,
        [
            (
                "curve25519".to_owned(),
                "FBC".to_owned(),
                json!("plain"),
                true
            ),
            (
                "signed_curve25519".to_owned(),
                "FB2".to_owned(),
                second,
                false
            ),
        ]
    );
    let counts = one_time_key_counts(db.pool(), who.user, &who.device).await;
    assert!(
        counts.expect("counts").is_empty(),
        "fallback keys are not counted"
    );
}

/// Both helpers report nothing for a device that never uploaded.
#[tokio::test]
async fn the_helpers_are_empty_for_a_fresh_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_helpers").await;

    let counts = one_time_key_counts(db.pool(), who.user, &who.device).await;
    let unused = unused_fallback_key_types(db.pool(), who.user, &who.device).await;

    assert!(counts.expect("counts").is_empty());
    assert_eq!(unused.expect("types"), Vec::<String>::new());
}

/// An upload without a token is `M_MISSING_TOKEN`.
#[tokio::test]
async fn an_upload_needs_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let (status, answer) = post_upload(&state, None, &json!({})).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");
    assert_eq!(answer["errcode"], "M_MISSING_TOKEN");
}

/// A body that is not JSON is `M_NOT_JSON`, in the Matrix error shape.
#[tokio::test]
async fn a_body_that_is_not_json_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = sign_in(db.pool(), &state, "e2e_not_json").await;

    let response = router()
        .with_state(state.clone())
        .oneshot(
            Request::post("/v3/keys/upload")
                .header(AUTHORIZATION, format!("Bearer {}", who.token))
                .body(Body::from("not json"))
                .expect("request"),
        )
        .await
        .expect("the router answers");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}
