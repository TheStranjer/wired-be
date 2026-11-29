//! The Matrix scopes over `/oauth/token`: a token whose scopes include the
//! Matrix API scope belongs to a Matrix device. A device scope names it, an
//! absent one gets a generated id (and the scope is added to the grant), a
//! refresh keeps the device and revoking the token leaves the device row
//! behind, unbound. A token without the Matrix API scope creates no device.

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wired_be::models::{matrix_device, oauth_app::OauthApp, user::User};

use super::authorize_get::issue_code;
use super::support::{REDIRECT, fixtures, grant_body, post_json};
use crate::common;

/// The stable Matrix API scope.
const API: &str = "urn:matrix:client:api:*";
/// The unstable (MSC2967) Matrix API scope Element still sends.
const API_UNSTABLE: &str = "urn:matrix:org.matrix.msc2967.client:api:*";
/// The stable device scope of the device `PHONE01`.
const DEVICE: &str = "urn:matrix:client:device:PHONE01";
/// The unstable device scope of the device `PHONE01`.
const DEVICE_UNSTABLE: &str = "urn:matrix:org.matrix.msc2967.client:device:PHONE01";
/// The scopes the app fixtures register: everything Matrix and Mastodon.
const APP_SCOPES: &str = "read urn:matrix:client:api:* \
     urn:matrix:org.matrix.msc2967.client:api:*";

/// The id of the token a 200 answer minted.
fn token_id(body: &Value) -> Uuid {
    body["id"]
        .as_str()
        .and_then(|text| Uuid::parse_str(text).ok())
        .expect("the answer carries the token uuid")
}

/// The device scope a 200 answer carries: the one scope that is not `api`.
fn device_scope_of(body: &Value) -> String {
    body["scope"]
        .as_str()
        .expect("scope is a string")
        .split(' ')
        .find(|scope| scope.contains(":device:"))
        .expect("the grant carries a device scope")
        .to_owned()
}

/// The device id after the last `:` of a device scope.
fn device_id_of(scope: &str) -> &str {
    scope.rsplit(':').next().expect("a device scope has an id")
}

/// The authorization-code exchange body for `code`.
fn code_body(app: &OauthApp, code: &str) -> Value {
    json!({
        "grant_type": "authorization_code",
        "code": code,
        "redirect_uri": REDIRECT,
        "client_id": app.client_id,
        "client_secret": app.client_secret,
    })
}

/// The refresh-grant body for `refresh_token`.
fn refresh_body(app: &OauthApp, refresh_token: &str) -> Value {
    json!({
        "grant_type": "refresh_token",
        "refresh_token": refresh_token,
        "client_id": app.client_id,
        "client_secret": app.client_secret,
    })
}

/// The device `device_id` of `user`, which must exist.
async fn device(pool: &PgPool, user: &User, device_id: &str) -> matrix_device::MatrixDevice {
    matrix_device::get(pool, user.id, device_id)
        .await
        .expect("the lookup reaches the database")
        .expect("the device exists")
}

/// How many Matrix devices `user` has.
async fn device_count(pool: &PgPool, user: &User) -> usize {
    matrix_device::list_for_user(pool, user.id)
        .await
        .expect("the listing reaches the database")
        .len()
}

/// A password grant naming a device creates it and binds the token to it.
#[tokio::test]
async fn a_password_grant_with_a_device_scope_creates_and_binds_the_device() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (user, app) = fixtures(&pool, "mxpass", APP_SCOPES).await;
    let http = common::test_app(pool.clone());
    let scope = format!("{API} {DEVICE}");

    let response = post_json(&http, &grant_body(&app, "mxpass", &scope)).await;

    assert_eq!(response.status, StatusCode::OK, "the grant succeeds");
    let body = response.json_value();
    assert_eq!(body["scope"], scope, "the scopes are granted as asked");
    let stored = device(&pool, &user, "PHONE01").await;
    assert_eq!(
        stored.oauth_token_id,
        Some(token_id(&body)),
        "the device is bound to the new token"
    );
    assert_eq!(
        device_count(&pool, &user).await,
        1,
        "and it is the only one"
    );
}

/// A password grant without a device scope generates a device and adds its
/// scope to the grant.
#[tokio::test]
async fn a_password_grant_without_a_device_scope_generates_one() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (user, app) = fixtures(&pool, "mxgen", APP_SCOPES).await;
    let http = common::test_app(pool.clone());

    let response = post_json(&http, &grant_body(&app, "mxgen", &format!("read {API}"))).await;

    assert_eq!(response.status, StatusCode::OK, "the grant succeeds");
    let body = response.json_value();
    let scope = device_scope_of(&body);
    assert!(
        scope.starts_with("urn:matrix:client:device:"),
        "the stable spelling follows the stable API scope, got {scope}"
    );
    let id = device_id_of(&scope);
    assert_eq!(id.len(), 10, "a generated id has ten characters");
    assert!(
        id.chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
        "from A-Z and 0-9, got {id}"
    );
    assert_eq!(
        body["scope"],
        format!("read {API} {scope}"),
        "the device scope is appended to the grant"
    );
    assert_eq!(
        device(&pool, &user, id).await.oauth_token_id,
        Some(token_id(&body)),
        "the generated device holds the token"
    );
}

/// The unstable spelling behaves exactly like the stable one, and the
/// generated device scope uses the spelling of the API scope.
#[tokio::test]
async fn the_unstable_spelling_is_treated_the_same() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (user, app) = fixtures(&pool, "mxunst", APP_SCOPES).await;
    let http = common::test_app(pool.clone());

    let named = post_json(
        &http,
        &grant_body(&app, "mxunst", &format!("{API_UNSTABLE} {DEVICE_UNSTABLE}")),
    )
    .await;
    assert_eq!(named.status, StatusCode::OK, "the named grant succeeds");
    assert_eq!(
        device(&pool, &user, "PHONE01").await.oauth_token_id,
        Some(token_id(&named.json_value())),
        "the unstable device scope names the device"
    );

    let generated = post_json(&http, &grant_body(&app, "mxunst", API_UNSTABLE)).await;
    assert_eq!(generated.status, StatusCode::OK, "the bare grant succeeds");
    let scope = device_scope_of(&generated.json_value());
    assert!(
        scope.starts_with("urn:matrix:org.matrix.msc2967.client:device:"),
        "the generated scope is unstable too, got {scope}"
    );
    assert_eq!(device_count(&pool, &user).await, 2, "two devices now");
}

/// The authorization-code grant creates a named device, and generates one
/// when the approved scopes name none.
#[tokio::test]
async fn the_authorization_code_grant_creates_the_device() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (user, app) = fixtures(&pool, "mxcode", APP_SCOPES).await;
    let http = common::test_app(pool.clone());

    let named = issue_code(&pool, &user, &app, &format!("{API} {DEVICE}"), REDIRECT).await;
    let named_answer = post_json(&http, &code_body(&app, &named)).await;
    assert_eq!(
        named_answer.status,
        StatusCode::OK,
        "the named code redeems"
    );
    assert_eq!(
        device(&pool, &user, "PHONE01").await.oauth_token_id,
        Some(token_id(&named_answer.json_value())),
        "the named device holds the token"
    );

    let bare = issue_code(&pool, &user, &app, API, REDIRECT).await;
    let bare_answer = post_json(&http, &code_body(&app, &bare)).await;
    assert_eq!(bare_answer.status, StatusCode::OK, "the bare code redeems");
    let body = bare_answer.json_value();
    let scope = device_scope_of(&body);
    assert_eq!(
        device(&pool, &user, device_id_of(&scope))
            .await
            .oauth_token_id,
        Some(token_id(&body)),
        "the generated device holds the token"
    );
    assert_eq!(device_count(&pool, &user).await, 2, "two devices");
}

/// A refresh keeps the device: the same id, the new token bound, the old
/// one released, and the generated device scope carried over.
#[tokio::test]
async fn a_refresh_keeps_the_same_device() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (user, app) = fixtures(&pool, "mxrefresh", APP_SCOPES).await;
    let http = common::test_app(pool.clone());
    let first = post_json(&http, &grant_body(&app, "mxrefresh", API)).await;
    assert_eq!(first.status, StatusCode::OK, "the grant succeeds");
    let first = first.json_value();
    let scope = device_scope_of(&first);
    let id = device_id_of(&scope);
    let refresh = first["refresh_token"].as_str().expect("a refresh token");

    let second = post_json(&http, &refresh_body(&app, refresh)).await;

    assert_eq!(second.status, StatusCode::OK, "the refresh succeeds");
    let second = second.json_value();
    assert_eq!(second["scope"], first["scope"], "the same scopes");
    assert_eq!(device_scope_of(&second), scope, "the same device scope");
    assert_ne!(token_id(&second), token_id(&first), "a new token");
    assert_eq!(
        device(&pool, &user, id).await.oauth_token_id,
        Some(token_id(&second)),
        "the device now holds the new token"
    );
    assert_eq!(device_count(&pool, &user).await, 1, "no second device");
}

/// A refresh of a token with a named device keeps that device too.
#[tokio::test]
async fn a_refresh_keeps_a_named_device() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (user, app) = fixtures(&pool, "mxnamed", APP_SCOPES).await;
    let http = common::test_app(pool.clone());
    let scope = format!("{API} {DEVICE}");
    let first = post_json(&http, &grant_body(&app, "mxnamed", &scope))
        .await
        .json_value();
    let refresh = first["refresh_token"].as_str().expect("a refresh token");

    let second = post_json(&http, &refresh_body(&app, refresh))
        .await
        .json_value();

    assert_eq!(
        device(&pool, &user, "PHONE01").await.oauth_token_id,
        Some(token_id(&second)),
        "the named device follows the rotation"
    );
    assert_eq!(device_count(&pool, &user).await, 1, "still one device");
}

/// Mastodon-only scopes create no device, and a device scope without the
/// API scope does not either.
#[tokio::test]
async fn tokens_without_the_matrix_api_scope_create_no_device() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (user, app) = fixtures(&pool, "mxnone", &format!("read {DEVICE}")).await;
    let http = common::test_app(pool.clone());

    let plain = post_json(&http, &grant_body(&app, "mxnone", "read")).await;
    let device_only = post_json(&http, &grant_body(&app, "mxnone", DEVICE)).await;

    assert_eq!(plain.status, StatusCode::OK, "the Mastodon grant succeeds");
    assert_eq!(plain.json_value()["scope"], "read", "scopes untouched");
    assert_eq!(device_only.status, StatusCode::OK, "the device-only grant");
    assert_eq!(device_only.json_value()["scope"], DEVICE, "untouched too");
    assert_eq!(device_count(&pool, &user).await, 0, "no device rows");
}

/// Matrix scopes outside the app's registration are refused like any scope.
#[tokio::test]
async fn matrix_scopes_outside_the_registration_are_refused() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (user, app) = fixtures(&pool, "mxrefuse", "read").await;
    let http = common::test_app(pool.clone());

    let response = post_json(&http, &grant_body(&app, "mxrefuse", API)).await;

    assert_eq!(
        response.status,
        StatusCode::BAD_REQUEST,
        "a Mastodon registration does not cover Matrix"
    );
    assert_eq!(device_count(&pool, &user).await, 0, "no device rows");
}

/// A Matrix-only token reaches nothing on the Mastodon API.
#[tokio::test]
async fn a_matrix_token_grants_nothing_on_the_mastodon_api() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (_user, app) = fixtures(&pool, "mxmasto", APP_SCOPES).await;
    let http = common::test_app(pool.clone());
    let grant = post_json(&http, &grant_body(&app, "mxmasto", API)).await;
    let body = grant.json_value();
    let access = body["access_token"].as_str().expect("an access token");

    let response = common::TestRequest::get("/api/v1/accounts/verify_credentials")
        .bearer(access)
        .send(&http)
        .await;

    assert_eq!(
        response.status,
        StatusCode::FORBIDDEN,
        "the Matrix scope grants no `read:accounts`"
    );
}

/// Revoking the token leaves the device row; its binding is cleared.
#[tokio::test]
async fn revoking_the_token_leaves_the_device_unbound() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (user, app) = fixtures(&pool, "mxrevoke", APP_SCOPES).await;
    let http = common::test_app(pool.clone());
    let scope = format!("{API} {DEVICE}");
    let grant = post_json(&http, &grant_body(&app, "mxrevoke", &scope))
        .await
        .json_value();
    let access = grant["access_token"].as_str().expect("an access token");

    let revoked = common::TestRequest::post("/oauth/revoke")
        .json(&json!({
            "token": access,
            "client_id": app.client_id,
            "client_secret": app.client_secret,
        }))
        .send(&http)
        .await;

    assert_eq!(revoked.status, StatusCode::OK, "the revocation succeeds");
    let stored = device(&pool, &user, "PHONE01").await;
    assert_eq!(stored.oauth_token_id, None, "the binding went away");
}
