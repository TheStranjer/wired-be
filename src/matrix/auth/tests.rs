//! Tests of the Matrix access-token extractors, through a tiny router.

use axum::{
    Json, Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
    routing::get,
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::{MatrixUser, MatrixUserEvenIfLocked, MaybeMatrixUser};
use crate::{
    models::{
        matrix_account, matrix_device,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
        user::User,
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state,
};

/// What a [`MatrixUser`] handler echoes back.
async fn whoami(caller: MatrixUser) -> Json<Value> {
    Json(json!({
        "user_id": caller.user_id.as_str(),
        "localpart": caller.localpart,
        "device_id": caller.device_key(),
        "token_id": caller.token.as_ref().map(|token| token.id),
        "nickname": caller.user.nickname,
        "suspended": caller.suspended,
    }))
}

/// What a [`MatrixUserEvenIfLocked`] handler echoes back.
async fn locked_ok(MatrixUserEvenIfLocked(caller): MatrixUserEvenIfLocked) -> Json<Value> {
    Json(json!({ "user_id": caller.user_id.as_str() }))
}

/// What a [`MaybeMatrixUser`] handler echoes back.
async fn maybe_whoami(MaybeMatrixUser(caller): MaybeMatrixUser) -> Json<Value> {
    Json(json!({ "user_id": caller.map(|c| c.user_id.to_string()) }))
}

/// The two test routes over `state`.
fn app(state: AppState) -> Router {
    Router::new()
        .route("/whoami", get(whoami))
        .route("/maybe", get(maybe_whoami))
        .route("/locked-ok", get(locked_ok))
        .with_state(state)
}

/// Sends a `GET` of `uri`, with an `Authorization` header when `auth` is given.
async fn get_json(state: &AppState, uri: &str, auth: Option<&str>) -> (StatusCode, Value) {
    let mut builder = Request::get(uri);
    if let Some(value) = auth {
        builder = builder.header(AUTHORIZATION, value);
    }
    let response = app(state.clone())
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A Matrix-capable account: a user with a `matrix_accounts` row and a bound device.
struct Signed {
    /// The account.
    user: User,
    /// The access token string.
    token: String,
    /// The access token's row id.
    token_id: Uuid,
}

/// Issues a token for `user_id`, returning its string and row id.
async fn issue_token(pool: &PgPool, user_id: Uuid) -> (String, Uuid) {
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
            user_id: Some(user_id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    (token.token, token.id)
}

/// How much of a Matrix identity [`signed`] gives its user.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Setup {
    /// A Matrix account and a device bound to the token.
    Complete,
    /// A Matrix account, but the token is bound to no device.
    NoDevice,
    /// A bound device, but no `matrix_accounts` row.
    NoAccount,
}

/// A user named `nickname` with a token, and the Matrix identity `setup` describes.
async fn signed(pool: &PgPool, nickname: &str, setup: Setup) -> Signed {
    let user = local_user(pool, nickname).await;
    let (token, token_id) = issue_token(pool, user.id).await;
    if setup != Setup::NoAccount {
        let wrote = matrix_account::insert_new(pool, user.id, nickname)
            .await
            .expect("account");
        assert!(wrote, "the Matrix account was written");
    }
    if setup != Setup::NoDevice {
        let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
            .await
            .expect("device");
        let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token_id)
            .await
            .expect("bind");
        assert!(bound, "the token was bound");
    }
    Signed {
        user,
        token,
        token_id,
    }
}

/// The `Bearer` header value of `token`.
fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}

/// Asserts a rejection's status and `errcode`.
fn assert_rejected(result: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(result.0, status, "status of {}", result.1);
    assert_eq!(result.1["errcode"], errcode, "errcode of {}", result.1);
}

/// A valid bearer token yields the account and the device.
#[tokio::test]
async fn a_valid_token_yields_the_user_and_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_ok", Setup::Complete).await;

    let (status, body) = get_json(&state, "/whoami", Some(&bearer(&who.token))).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let expected = format!("@matrix_auth_ok:{}", state.config.matrix.server_name);
    assert_eq!(body["user_id"], expected, "user id");
    assert_eq!(body["localpart"], "matrix_auth_ok", "localpart");
    assert_eq!(body["device_id"], "DEVICE1", "device id");
    assert_eq!(body["token_id"], who.token_id.to_string(), "token");
    assert_eq!(body["nickname"], who.user.nickname, "user");
}

/// The deprecated `access_token` query parameter authenticates too.
#[tokio::test]
async fn the_query_parameter_authenticates() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_query", Setup::Complete).await;

    let uri = format!("/whoami?access_token={}", who.token);
    let (status, body) = get_json(&state, &uri, None).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["device_id"], "DEVICE1", "device id");
}

/// A successful request records the device's `last_seen`.
#[tokio::test]
async fn a_request_touches_last_seen() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_seen", Setup::Complete).await;

    let (status, _body) = get_json(&state, "/whoami", Some(&bearer(&who.token))).await;
    let device = matrix_device::get(db.pool(), who.user.id, "DEVICE1")
        .await
        .expect("read")
        .expect("device");

    assert_eq!(status, StatusCode::OK, "authenticated");
    assert!(device.last_seen_ts.is_some(), "last_seen was written");
}

/// No token at all is 401 `M_MISSING_TOKEN`.
#[tokio::test]
async fn no_token_is_m_missing_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let result = get_json(&state, "/whoami", None).await;

    assert_rejected(&result, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}

/// An unknown token is 401 `M_UNKNOWN_TOKEN` with `soft_logout: false`.
#[tokio::test]
async fn an_unknown_token_is_m_unknown_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let result = get_json(&state, "/whoami", Some("Bearer no-such-token")).await;

    assert_rejected(&result, StatusCode::UNAUTHORIZED, "M_UNKNOWN_TOKEN");
    assert_eq!(result.1["soft_logout"], false, "soft_logout");
}

/// An expired token is 401 `M_UNKNOWN_TOKEN` with `soft_logout: false`.
#[tokio::test]
async fn an_expired_token_is_m_unknown_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_expired", Setup::Complete).await;
    sqlx::query("UPDATE oauth_tokens SET valid_until = now() - interval '1 hour' WHERE id = $1")
        .bind(who.token_id)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("expire the token");

    let result = get_json(&state, "/whoami", Some(&bearer(&who.token))).await;

    assert_rejected(&result, StatusCode::UNAUTHORIZED, "M_UNKNOWN_TOKEN");
    assert_eq!(result.1["soft_logout"], false, "soft_logout");
}

/// A valid token with no bound device is 401 `M_UNKNOWN_TOKEN`.
#[tokio::test]
async fn a_token_without_a_device_is_m_unknown_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_nodev", Setup::NoDevice).await;

    let result = get_json(&state, "/whoami", Some(&bearer(&who.token))).await;

    assert_rejected(&result, StatusCode::UNAUTHORIZED, "M_UNKNOWN_TOKEN");
    assert_eq!(result.1["soft_logout"], false, "soft_logout");
}

/// A deactivated user is 401 `M_USER_DEACTIVATED`.
#[tokio::test]
async fn a_deactivated_user_is_m_user_deactivated() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_deact", Setup::Complete).await;
    sqlx::query("UPDATE users SET is_active = false WHERE id = $1")
        .bind(who.user.id)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("deactivate the user");

    let result = get_json(&state, "/whoami", Some(&bearer(&who.token))).await;

    assert_rejected(&result, StatusCode::UNAUTHORIZED, "M_USER_DEACTIVATED");
}

/// A Matrix account that was itself deactivated is 401 `M_USER_DEACTIVATED`.
#[tokio::test]
async fn a_deactivated_matrix_account_is_m_user_deactivated() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_mdeact", Setup::Complete).await;
    sqlx::query("UPDATE matrix_accounts SET deactivated_at = now() WHERE user_id = $1")
        .bind(who.user.id)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("deactivate the Matrix account");

    let result = get_json(&state, "/whoami", Some(&bearer(&who.token))).await;

    assert_rejected(&result, StatusCode::UNAUTHORIZED, "M_USER_DEACTIVATED");
}

/// A user with no `matrix_accounts` row is 403 `M_FORBIDDEN`.
#[tokio::test]
async fn a_user_without_a_matrix_account_is_m_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_noacct", Setup::NoAccount).await;

    let result = get_json(&state, "/whoami", Some(&bearer(&who.token))).await;

    assert_rejected(&result, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// The optional extractor yields `None` without a token.
#[tokio::test]
async fn maybe_without_a_token_is_anonymous() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let (status, body) = get_json(&state, "/maybe", None).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user_id"], Value::Null, "anonymous");
}

/// The optional extractor yields the caller for a valid token.
#[tokio::test]
async fn maybe_with_a_valid_token_yields_the_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_maybe", Setup::Complete).await;

    let (status, body) = get_json(&state, "/maybe", Some(&bearer(&who.token))).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let expected = format!("@matrix_auth_maybe:{}", state.config.matrix.server_name);
    assert_eq!(body["user_id"], expected, "the caller");
}

/// The optional extractor still rejects a token that is present but bad.
#[tokio::test]
async fn maybe_with_a_bad_token_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let result = get_json(&state, "/maybe", Some("Bearer no-such-token")).await;

    assert_rejected(&result, StatusCode::UNAUTHORIZED, "M_UNKNOWN_TOKEN");
}

/// Runs `sql` over the user `id`.
async fn update_user(pool: &PgPool, sql: &'static str, id: Uuid) {
    sqlx::query(sql)
        .bind(id)
        .execute(pool)
        .await
        .map(drop)
        .expect("update the user");
}

/// A suspended account authenticates, flagged `suspended`.
#[tokio::test]
async fn a_suspended_user_authenticates_flagged() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_susp", Setup::Complete).await;
    let (_status, before) = get_json(&state, "/whoami", Some(&bearer(&who.token))).await;
    update_user(
        db.pool(),
        "UPDATE users SET is_active = false, local_deactivated = true, suspended_at = now()
          WHERE id = $1",
        who.user.id,
    )
    .await;

    let (status, after) = get_json(&state, "/whoami", Some(&bearer(&who.token))).await;

    assert_eq!(before["suspended"], false, "not suspended at first");
    assert_eq!(status, StatusCode::OK, "{after}");
    assert_eq!(after["suspended"], true, "now suspended");
}

/// A suspended account whose deletion started is deactivated, not suspended.
#[tokio::test]
async fn a_deleted_suspended_user_is_deactivated() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_gone", Setup::Complete).await;
    update_user(
        db.pool(),
        "UPDATE users SET is_active = false, suspended_at = now(), deleted_at = now()
          WHERE id = $1",
        who.user.id,
    )
    .await;

    let result = get_json(&state, "/whoami", Some(&bearer(&who.token))).await;

    assert_rejected(&result, StatusCode::UNAUTHORIZED, "M_USER_DEACTIVATED");
}

/// An admin-disabled account is 401 `M_USER_LOCKED` with `soft_logout: true`.
#[tokio::test]
async fn a_disabled_user_is_locked() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_lock", Setup::Complete).await;
    update_user(
        db.pool(),
        "UPDATE users SET disabled_at = now() WHERE id = $1",
        who.user.id,
    )
    .await;

    for uri in ["/whoami", "/maybe"] {
        let result = get_json(&state, uri, Some(&bearer(&who.token))).await;

        assert_rejected(&result, StatusCode::UNAUTHORIZED, "M_USER_LOCKED");
        assert_eq!(result.1["soft_logout"], true, "{uri}: soft_logout");
    }
}

/// The locked-tolerant extractor lets a locked account through, and a normal one too.
#[tokio::test]
async fn the_locked_tolerant_extractor_lets_a_locked_user_through() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_lockok", Setup::Complete).await;
    let (ordinary, _body) = get_json(&state, "/locked-ok", Some(&bearer(&who.token))).await;
    assert_eq!(ordinary, StatusCode::OK, "an ordinary account");
    update_user(
        db.pool(),
        "UPDATE users SET disabled_at = now() WHERE id = $1",
        who.user.id,
    )
    .await;

    let (status, body) = get_json(&state, "/locked-ok", Some(&bearer(&who.token))).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let expected = format!("@matrix_auth_lockok:{}", state.config.matrix.server_name);
    assert_eq!(body["user_id"], expected, "the caller");
}

/// A locked account that is also deactivated stays deactivated.
#[tokio::test]
async fn a_deactivated_matrix_account_is_not_merely_locked() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "matrix_auth_lockdeact", Setup::Complete).await;
    update_user(
        db.pool(),
        "UPDATE users SET disabled_at = now() WHERE id = $1",
        who.user.id,
    )
    .await;
    update_user(
        db.pool(),
        "UPDATE matrix_accounts SET deactivated_at = now() WHERE user_id = $1",
        who.user.id,
    )
    .await;

    let result = get_json(&state, "/locked-ok", Some(&bearer(&who.token))).await;

    assert_rejected(&result, StatusCode::UNAUTHORIZED, "M_USER_DEACTIVATED");
}
