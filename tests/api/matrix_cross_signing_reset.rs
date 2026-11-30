//! `POST /api/v1/wired/matrix/cross_signing_reset`: `WiredFE` approves replacing
//! the account's Matrix cross-signing keys for ten minutes.
//!
//! The clock-injected expiry and the upload that spends the approval are
//! tested in the crate (`src/matrix/cross_signing_reset.rs` and
//! `src/matrix/client/keys/tests/reset_approval.rs`); these tests cover the
//! HTTP surface: the gate, the Matrix identity, two-factor auth and the answer.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use wired_be::{
    models::{
        matrix_account,
        user::{User, mfa::MfaSettings},
    },
    util::totp,
};

use crate::common;

/// The path under test.
const ROUTE: &str = "/api/v1/wired/matrix/cross_signing_reset";

/// A new account `nickname` with a Matrix identity.
async fn with_matrix_identity(pool: &sqlx::PgPool, nickname: &str) -> User {
    let user = common::create_local_user(pool, nickname).await;
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
    user
}

/// Gives `user` confirmed TOTP and returns its secret.
async fn enable_totp(pool: &sqlx::PgPool, user: &User) -> String {
    let secret = totp::generate_secret();
    let mut settings = MfaSettings::default();
    settings.setup_totp(&secret);
    settings.confirm_totp();
    wired_be::models::user::mfa::save(pool, user.id, &settings)
        .await
        .expect("MFA settings save");
    secret
}

/// `POST`s `body` to the route as `token`.
async fn post(app: &Router, token: &str, body: &Value) -> common::TestResponse {
    common::TestRequest::post(ROUTE)
        .bearer(token)
        .json(body)
        .send(app)
        .await
}

/// The answer's `expires_at`, parsed.
fn expires_at(response: &common::TestResponse) -> DateTime<Utc> {
    let body = response.json_value();
    let text = body["expires_at"].as_str().expect("expires_at is a string");
    text.parse().expect("expires_at is a timestamp")
}

/// A write token for an account with a Matrix identity gets an approval ending in ten minutes.
#[tokio::test]
async fn an_approval_is_created_and_answered() {
    let db = common::test_db().await;
    let app = common::matrix::matrix_app(&db);
    let user = with_matrix_identity(&app.pool, "csr_http").await;
    let token = common::create_app_and_token(&app.pool, &user, "write").await;
    let before = Utc::now();

    let response = post(&app.router, &token, &json!({})).await;

    common::assert_answer(&response, StatusCode::OK, "the owner's write token");
    let ends = expires_at(&response);
    assert!(
        ends >= before + TimeDelta::minutes(10) && ends <= Utc::now() + TimeDelta::minutes(10),
        "ten minutes from the request, got {ends}"
    );
    let stored: DateTime<Utc> = sqlx::query_scalar(
        "SELECT expires_at FROM matrix_cross_signing_reset_approvals WHERE user_id = $1",
    )
    .bind("@csr_http:test.example")
    .fetch_one(&app.pool)
    .await
    .expect("the approval is stored");
    assert_eq!(stored, ends, "the row holds what the answer says");
}

/// An empty body is a request without a code.
#[tokio::test]
async fn an_empty_body_is_accepted() {
    let db = common::test_db().await;
    let app = common::matrix::matrix_app(&db);
    let user = with_matrix_identity(&app.pool, "csr_empty").await;
    let token = common::create_app_and_token(&app.pool, &user, "write").await;

    let response = common::TestRequest::post(ROUTE)
        .bearer(&token)
        .send(&app.router)
        .await;

    common::assert_answer(&response, StatusCode::OK, "no body");
}

/// A request without a token is 401, and a read-only token 403.
#[tokio::test]
async fn the_route_needs_a_write_token() {
    let db = common::test_db().await;
    let app = common::matrix::matrix_app(&db);
    let user = with_matrix_identity(&app.pool, "csr_scope").await;
    let read = common::create_app_and_token(&app.pool, &user, "read").await;

    let anonymous = common::TestRequest::post(ROUTE).send(&app.router).await;
    let read_only = post(&app.router, &read, &json!({})).await;

    common::assert_answer(&anonymous, StatusCode::UNAUTHORIZED, "no token");
    common::assert_answer(&read_only, StatusCode::FORBIDDEN, "a read token");
}

/// An account with no Matrix identity is 404.
#[tokio::test]
async fn no_matrix_identity_is_404() {
    let db = common::test_db().await;
    let app = common::matrix::matrix_app(&db);
    let user = common::create_local_user(&app.pool, "csr_nomatrix").await;
    let token = common::create_app_and_token(&app.pool, &user, "write").await;

    let response = post(&app.router, &token, &json!({})).await;

    common::assert_answer(&response, StatusCode::NOT_FOUND, "no Matrix identity");
}

/// An account with two-factor auth must send a current `mfa_code`.
#[tokio::test]
async fn two_factor_accounts_must_send_a_code() {
    let db = common::test_db().await;
    let app = common::matrix::matrix_app(&db);
    let user = with_matrix_identity(&app.pool, "csr_2fa").await;
    let secret = enable_totp(&app.pool, &user).await;
    let token = common::create_app_and_token(&app.pool, &user, "write").await;

    let missing = post(&app.router, &token, &json!({})).await;
    let wrong = post(&app.router, &token, &json!({"mfa_code": "abcdef"})).await;
    let code = totp::code_at(&secret, Utc::now().timestamp()).expect("a code");
    let right = post(&app.router, &token, &json!({"mfa_code": code})).await;

    common::assert_answer(&missing, StatusCode::UNPROCESSABLE_ENTITY, "no code");
    common::assert_answer(&wrong, StatusCode::UNPROCESSABLE_ENTITY, "a wrong code");
    common::assert_answer(&right, StatusCode::OK, "the current code");
}
