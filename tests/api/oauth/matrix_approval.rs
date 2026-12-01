//! The frontend's consent approval (`POST /oauth/authorize` with a bearer
//! token) for the Matrix scopes: a trusted token holding `read` and `write`
//! may approve `urn:matrix:...:api:*` and a device scope it never held, a
//! token without both may not, and the non-Matrix part of the request is
//! still checked against the token.

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use wired_be::config::{
    BASE_URL_VAR, Config, DATABASE_URL_VAR, PROTOCOLS_VAR, RATE_LIMITS_ENABLED_VAR,
    RATE_LIMITS_VAR, TEST_BASE_URL, TEST_DATABASE_URL,
};
use wired_be::models::{matrix_account, oauth_app::OauthApp, user};

use super::authorize_get::query_param;
use super::json_authorize::{frontend_token, post_verdict, verdict};
use super::support::{REDIRECT, post_json};
use crate::common;

/// What the third-party app registers: Mastodon scopes and both Matrix API spellings.
const APP_SCOPES: &str = "read write follow admin:read urn:matrix:client:api:* \
     urn:matrix:org.matrix.msc2967.client:api:*";
/// What the consent page's own session holds.
const FRONTEND_SCOPES: &str = "read write follow push";

/// The test app with Matrix enabled.
///
/// # Panics
///
/// If the fixed values are not a valid configuration.
fn matrix_app(pool: PgPool) -> Router {
    let config = Config::from_lookup(|key| match key {
        DATABASE_URL_VAR => Some(TEST_DATABASE_URL.to_owned()),
        BASE_URL_VAR => Some(TEST_BASE_URL.to_owned()),
        PROTOCOLS_VAR => Some("activitypub,matrix".to_owned()),
        RATE_LIMITS_ENABLED_VAR => Some("false".to_owned()),
        RATE_LIMITS_VAR => Some(String::new()),
        _ => None,
    })
    .expect("the fixed matrix test config is valid");
    common::test_app_with_config(pool, config)
}

/// Approves `scope` for `app` with `token`, exchanges the code and returns
/// the token answer.
async fn approve_and_exchange(http: &Router, token: &str, app: &OauthApp, scope: &str) -> Value {
    let response = post_verdict(http, Some(token), &verdict(app, REDIRECT, scope, true)).await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    let redirect = response.json_value()["redirect_uri"]
        .as_str()
        .expect("a redirect_uri")
        .to_owned();
    let code = query_param(&redirect, "code").expect("a code");
    let grant = json!({
        "grant_type": "authorization_code",
        "code": code,
        "client_id": app.client_id,
        "client_secret": app.client_secret,
        "redirect_uri": REDIRECT,
    });
    let exchanged = post_json(http, &grant).await;
    assert_eq!(exchanged.status, StatusCode::OK, "{}", exchanged.text());
    exchanged.json_value()
}

/// The device id `whoami` answers for `access_token`.
async fn whoami_device(http: &Router, access_token: &str) -> String {
    let response = common::TestRequest::get("/_matrix/client/v3/account/whoami")
        .bearer(access_token)
        .send(http)
        .await;
    assert_eq!(response.status, StatusCode::OK, "{}", response.text());
    response.json_value()["device_id"]
        .as_str()
        .expect("whoami names a device")
        .to_owned()
}

/// Gives the account `nickname` a Matrix identity, as `whoami` needs one.
async fn give_matrix_identity(pool: &PgPool, nickname: &str) {
    let user = user::get_by_nickname(pool, nickname)
        .await
        .expect("the user lookup reaches the database")
        .expect("the fixture user exists");
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
}

/// Approves `scope`, exchanges the code and checks `whoami` names `ABC`.
async fn assert_device_abc(nickname: &str, scope: &str) {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (token, app) = frontend_token(&pool, nickname, FRONTEND_SCOPES, APP_SCOPES).await;
    give_matrix_identity(&pool, nickname).await;
    let http = matrix_app(pool);

    let granted = approve_and_exchange(&http, &token, &app, scope).await;

    assert_eq!(granted["scope"], scope, "the approved scopes are granted");
    let access = granted["access_token"].as_str().expect("an access token");
    assert_eq!(whoami_device(&http, access).await, "ABC", "the device");
}

/// A `read write` trusted token approves the stable Matrix scopes and the
/// code's token belongs to the requested device.
#[tokio::test]
async fn read_write_approves_the_stable_matrix_scopes() {
    assert_device_abc(
        "mxstable",
        "read write urn:matrix:client:api:* urn:matrix:client:device:ABC",
    )
    .await;
}

/// The same holds for the `org.matrix.msc2967` spellings.
#[tokio::test]
async fn read_write_approves_the_unstable_matrix_scopes() {
    assert_device_abc(
        "mxunstable",
        "read write urn:matrix:org.matrix.msc2967.client:api:* \
         urn:matrix:org.matrix.msc2967.client:device:ABC",
    )
    .await;
}

/// A trusted token with only `read` cannot approve Matrix scopes.
#[tokio::test]
async fn a_read_only_token_cannot_approve_matrix_scopes() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (token, app) = frontend_token(&pool, "mxreadonly", "read", APP_SCOPES).await;
    let http = matrix_app(pool);
    let scope = "read urn:matrix:client:api:* urn:matrix:client:device:ABC";

    let response = post_verdict(&http, Some(&token), &verdict(&app, REDIRECT, scope, true)).await;

    assert_eq!(
        response.status,
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );
    assert_eq!(response.json_value()["error"], "invalid_scope", "its code");
}

/// A non-Matrix scope the token lacks is still refused beside Matrix scopes.
#[tokio::test]
async fn a_missing_non_matrix_scope_is_still_refused() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (token, app) = frontend_token(&pool, "mxadmin", FRONTEND_SCOPES, APP_SCOPES).await;
    let http = matrix_app(pool);
    let scope = "read admin:read urn:matrix:client:api:* urn:matrix:client:device:ABC";

    let response = post_verdict(&http, Some(&token), &verdict(&app, REDIRECT, scope, true)).await;

    assert_eq!(
        response.status,
        StatusCode::FORBIDDEN,
        "{}",
        response.text()
    );
    assert_eq!(response.json_value()["error"], "invalid_scope", "its code");
}
