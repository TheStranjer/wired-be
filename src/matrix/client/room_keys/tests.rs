//! Tests of the key backup version endpoints, through the area's real router.

use axum::{
    body::Body,
    http::{
        Method, Request, StatusCode,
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
    models::{
        matrix_account, matrix_device,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state,
};

/// The algorithm the spec defines, used by most tests.
const SUPPORTED_ALGORITHM: &str = "m.megolm_backup.v1.curve25519-aes-sha2";

/// The collection path of the version endpoints.
pub(super) const VERSIONS: &str = "/v3/room_keys/version";

/// A Matrix-capable account: its id and the access token of its device.
pub(super) struct Account {
    /// The `users` row id.
    pub(super) id: Uuid,
    /// The access token string.
    pub(super) token: String,
}

/// A user named `nickname` with a Matrix account and a device bound to a token.
pub(super) async fn account(pool: &PgPool, nickname: &str) -> Account {
    let user = local_user(pool, nickname).await;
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
            user_id: Some(user.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Account {
        id: user.id,
        token: token.token,
    }
}

/// Sends `method` `uri` with `token` and an optional JSON `body` to the area's router.
pub(super) async fn send(
    state: &AppState,
    method: Method,
    uri: &str,
    token: &str,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header(CONTENT_TYPE, "application/json");
    let payload = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
    let response = router()
        .with_state(state.clone())
        .oneshot(builder.body(payload).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The body that creates a version with `auth_data`.
fn new_body(auth_data: &Value) -> Value {
    json!({"algorithm": SUPPORTED_ALGORITHM, "auth_data": auth_data})
}

/// Creates a version for `who` and returns its number as a string.
pub(super) async fn create(state: &AppState, who: &Account, auth_data: &Value) -> String {
    let (status, body) = send(
        state,
        Method::POST,
        VERSIONS,
        &who.token,
        Some(&new_body(auth_data)),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["version"].as_str().expect("version string").to_owned()
}

/// Asserts an error answer's status and `errcode`.
pub(super) fn assert_error(result: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(result.0, status, "status of {}", result.1);
    assert_eq!(result.1["errcode"], errcode, "errcode of {}", result.1);
}

/// Inserts one key into `version` of `who`.
async fn add_key(pool: &PgPool, who: &Account, version: &str) {
    sqlx::query(
        "INSERT INTO matrix_backup_keys (user_id, version, room_id, session_id,
             first_message_index, forwarded_count, is_verified, session_data)
         VALUES ($1, $2, '!r:example.org', 's1', 0, 0, false, '{}')",
    )
    .bind(who.id)
    .bind(version.parse::<i64>().expect("numeric version"))
    .execute(pool)
    .await
    .map(drop)
    .expect("key");
}

/// The whole lifecycle: create, read latest and by number, update, delete.
#[tokio::test]
async fn a_version_goes_through_its_lifecycle() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = account(db.pool(), "backup_lifecycle").await;

    let version = create(&state, &who, &json!({"public_key": "a"})).await;
    let uri = format!("{VERSIONS}/{version}");

    let latest = send(&state, Method::GET, VERSIONS, &who.token, None).await;
    assert_eq!(latest.0, StatusCode::OK, "{}", latest.1);
    assert_eq!(
        latest.1,
        json!({
            "algorithm": SUPPORTED_ALGORITHM,
            "auth_data": {"public_key": "a"},
            "count": 0,
            "etag": "0",
            "version": version,
        }),
        "latest"
    );
    let by_number = send(&state, Method::GET, &uri, &who.token, None).await;
    assert_eq!(by_number.1, latest.1, "by number is the same document");

    add_key(db.pool(), &who, &version).await;
    let counted = send(&state, Method::GET, &uri, &who.token, None).await;
    assert_eq!(counted.1["count"], 1, "one key counted");

    let update = json!({
        "algorithm": SUPPORTED_ALGORITHM,
        "auth_data": {"public_key": "b"},
        "version": version,
    });
    let updated = send(&state, Method::PUT, &uri, &who.token, Some(&update)).await;
    assert_eq!(updated, (StatusCode::OK, json!({})), "update");
    let reread = send(&state, Method::GET, &uri, &who.token, None).await;
    assert_eq!(reread.1["auth_data"], json!({"public_key": "b"}), "updated");
    assert_eq!(reread.1["count"], 1, "keys survive an update");

    let deleted = send(&state, Method::DELETE, &uri, &who.token, None).await;
    assert_eq!(deleted, (StatusCode::OK, json!({})), "delete");
    let gone = send(&state, Method::GET, &uri, &who.token, None).await;
    assert_error(&gone, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let no_latest = send(&state, Method::GET, VERSIONS, &who.token, None).await;
    assert_error(&no_latest, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let keys = sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_backup_keys")
        .fetch_one(db.pool())
        .await
        .expect("count");
    assert_eq!(keys, 0, "deleting removed the keys");
}

/// With no version at all, latest is a 404 `M_NOT_FOUND`.
#[tokio::test]
async fn latest_without_a_version_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = account(db.pool(), "backup_none").await;

    let result = send(&state, Method::GET, VERSIONS, &who.token, None).await;
    assert_error(&result, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// Latest is the newest undeleted version, and its number is a string.
#[tokio::test]
async fn latest_is_the_newest_undeleted_version() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = account(db.pool(), "backup_newest").await;

    let first = create(&state, &who, &json!({"n": 1})).await;
    let second = create(&state, &who, &json!({"n": 2})).await;
    let newest = send(&state, Method::GET, VERSIONS, &who.token, None).await;
    assert_eq!(newest.1["version"], second, "newest is latest");

    let uri = format!("{VERSIONS}/{second}");
    let _deleted = send(&state, Method::DELETE, &uri, &who.token, None).await;
    let fallback = send(&state, Method::GET, VERSIONS, &who.token, None).await;
    assert_eq!(fallback.1["version"], first, "falls back to the older one");
}

/// A version that does not exist, is not a number, or is deleted is 404 everywhere.
#[tokio::test]
async fn unknown_versions_are_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = account(db.pool(), "backup_unknown").await;
    let update = new_body(&json!({}));

    for version in ["999999", "abc"] {
        let uri = format!("{VERSIONS}/{version}");
        let got = send(&state, Method::GET, &uri, &who.token, None).await;
        assert_error(&got, StatusCode::NOT_FOUND, "M_NOT_FOUND");
        let put = send(&state, Method::PUT, &uri, &who.token, Some(&update)).await;
        assert_error(&put, StatusCode::NOT_FOUND, "M_NOT_FOUND");
        let del = send(&state, Method::DELETE, &uri, &who.token, None).await;
        assert_error(&del, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    }

    let version = create(&state, &who, &json!({})).await;
    let uri = format!("{VERSIONS}/{version}");
    let _deleted = send(&state, Method::DELETE, &uri, &who.token, None).await;
    let again = send(&state, Method::DELETE, &uri, &who.token, None).await;
    assert_error(&again, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let put = send(&state, Method::PUT, &uri, &who.token, Some(&update)).await;
    assert_error(&put, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// An update whose body names another version, or another algorithm, is `M_INVALID_PARAM`.
#[tokio::test]
async fn update_mismatches_are_invalid_params() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = account(db.pool(), "backup_mismatch").await;
    let version = create(&state, &who, &json!({"k": 1})).await;
    let other = create(&state, &who, &json!({"k": 2})).await;
    let uri = format!("{VERSIONS}/{version}");

    let wrong_version = json!({
        "algorithm": SUPPORTED_ALGORITHM,
        "auth_data": {"k": 3},
        "version": other,
    });
    let by_version = send(&state, Method::PUT, &uri, &who.token, Some(&wrong_version)).await;
    assert_error(&by_version, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let wrong_algorithm = json!({
        "algorithm": "m.other.algorithm",
        "auth_data": {"k": 3},
        "version": version,
    });
    let by_algorithm = send(
        &state,
        Method::PUT,
        &uri,
        &who.token,
        Some(&wrong_algorithm),
    )
    .await;
    assert_error(&by_algorithm, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let unchanged = send(&state, Method::GET, &uri, &who.token, None).await;
    assert_eq!(unchanged.1["auth_data"], json!({"k": 1}), "nothing changed");
}

/// The body's `version` is optional on update.
#[tokio::test]
async fn update_without_a_body_version_succeeds() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = account(db.pool(), "backup_no_body_version").await;
    let version = create(&state, &who, &json!({"k": 1})).await;
    let uri = format!("{VERSIONS}/{version}");

    let result = send(
        &state,
        Method::PUT,
        &uri,
        &who.token,
        Some(&new_body(&json!({"k": 2}))),
    )
    .await;
    assert_eq!(result.0, StatusCode::OK, "{}", result.1);
    let reread = send(&state, Method::GET, &uri, &who.token, None).await;
    assert_eq!(reread.1["auth_data"], json!({"k": 2}), "updated");
}

/// Any non-empty algorithm string is stored with its opaque `auth_data`.
#[tokio::test]
async fn create_accepts_any_algorithm() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = account(db.pool(), "backup_any_algorithm").await;

    let body = json!({"algorithm": "m.megolm_backup.v1", "auth_data": {"foo": "bar"}});
    let created = send(&state, Method::POST, VERSIONS, &who.token, Some(&body)).await;
    assert_eq!(created.0, StatusCode::OK, "{}", created.1);
    let version = created.1["version"].as_str().expect("a version");

    let uri = format!("{VERSIONS}/{version}");
    let read = send(&state, Method::GET, &uri, &who.token, None).await;
    assert_eq!(read.0, StatusCode::OK, "{}", read.1);
    assert_eq!(read.1["algorithm"], "m.megolm_backup.v1");
    assert_eq!(read.1["auth_data"], json!({"foo": "bar"}));
}

/// Creating needs a non-empty algorithm and both fields.
#[tokio::test]
async fn create_rejects_bad_bodies() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = account(db.pool(), "backup_bad_create").await;

    let unnamed = json!({"algorithm": "", "auth_data": {}});
    let rejected = send(&state, Method::POST, VERSIONS, &who.token, Some(&unnamed)).await;
    assert_error(&rejected, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let missing = json!({"algorithm": SUPPORTED_ALGORITHM});
    let incomplete = send(&state, Method::POST, VERSIONS, &who.token, Some(&missing)).await;
    assert_error(&incomplete, StatusCode::BAD_REQUEST, "M_BAD_JSON");
}

/// Accounts cannot see, change or delete each other's versions.
#[tokio::test]
async fn accounts_are_isolated_from_each_other() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "backup_alice").await;
    let bob = account(db.pool(), "backup_bob").await;

    let version = create(&state, &alice, &json!({"owner": "alice"})).await;
    let uri = format!("{VERSIONS}/{version}");

    let latest = send(&state, Method::GET, VERSIONS, &bob.token, None).await;
    assert_error(&latest, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let got = send(&state, Method::GET, &uri, &bob.token, None).await;
    assert_error(&got, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let put = send(
        &state,
        Method::PUT,
        &uri,
        &bob.token,
        Some(&new_body(&json!({"owner": "bob"}))),
    )
    .await;
    assert_error(&put, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let del = send(&state, Method::DELETE, &uri, &bob.token, None).await;
    assert_error(&del, StatusCode::NOT_FOUND, "M_NOT_FOUND");

    let mine = send(&state, Method::GET, &uri, &alice.token, None).await;
    assert_eq!(mine.0, StatusCode::OK, "alice still has it");
    assert_eq!(mine.1["auth_data"], json!({"owner": "alice"}), "unchanged");

    let bobs = create(&state, &bob, &json!({"owner": "bob"})).await;
    let alices_latest = send(&state, Method::GET, VERSIONS, &alice.token, None).await;
    assert_eq!(alices_latest.1["version"], version, "alice's own latest");
    assert_ne!(bobs, version, "numbers never repeat across accounts");
}

/// Without a token the endpoints are 401 `M_MISSING_TOKEN`.
#[tokio::test]
async fn the_endpoints_need_authentication() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let request = Request::get(VERSIONS).body(Body::empty()).unwrap();
    let response = router().with_state(state).oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED, "401");
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["errcode"], "M_MISSING_TOKEN", "errcode");
}
