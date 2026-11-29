//! The stored interface locale following `Accept-Language` on authenticated
//! requests: `verify_credentials` (`AuthUser`), an account read
//! (`MaybeAuthUser`) and an app-only token.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use sqlx::PgPool;
use uuid::Uuid;

use crate::common;

/// An authenticated `GET /api/v1/accounts/verify_credentials`, with the
/// `Accept-Language` header `language` when given.
async fn verify(app: &Router, token: &str, language: Option<&str>) -> common::TestResponse {
    let request = common::TestRequest::get("/api/v1/accounts/verify_credentials").bearer(token);
    let request = match language {
        Some(value) => request.header("accept-language", value),
        None => request,
    };
    request.send(app).await
}

/// The locale stored for user `id`.
async fn stored(pool: &PgPool, id: Uuid) -> String {
    common::reload_user(pool, id).await.locale
}

#[tokio::test]
async fn accept_language_updates_the_stored_locale_and_only_then() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let user = common::create_local_user(&pool, "polyglot").await;
    let token = common::create_app_and_token(&pool, &user, "read:accounts").await;
    let app = common::test_app(pool.clone());

    let steps = [
        (Some("ja"), "ja", "ja is stored"),
        (None, "ja", "no header leaves it"),
        (Some("*"), "ja", "`*` leaves it"),
        (Some("fr"), "en", "unsupported means en"),
        (Some("zh-TW"), "zh-Hans", "zh-TW is zh-Hans"),
    ];
    for (language, expected, why) in steps {
        let response = verify(&app, &token, language).await;
        assert_eq!(
            response.status,
            StatusCode::OK,
            "the request still answers: {why}"
        );
        assert_eq!(stored(&pool, user.id).await, expected, "{why}");
    }
}

#[tokio::test]
async fn a_maybe_auth_endpoint_stores_the_locale_of_a_user_token() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let user = common::create_local_user(&pool, "reader").await;
    let token = common::create_app_and_token(&pool, &user, "read:accounts").await;
    let app = common::test_app(pool.clone());

    let response = common::TestRequest::get(&format!("/api/v1/accounts/{}", user.id))
        .bearer(&token)
        .header("accept-language", "de-AT, en;q=0.5")
        .send(&app)
        .await;

    assert_eq!(response.status, StatusCode::OK, "the account answers");
    assert_eq!(stored(&pool, user.id).await, "de", "de is stored");
}

#[tokio::test]
async fn an_app_only_token_changes_no_locale() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let bystander = common::create_local_user(&pool, "bystander").await;
    let token = common::create_app_only_token(&pool, "read:accounts").await;
    let app = common::test_app(pool.clone());

    let response = common::TestRequest::get(&format!("/api/v1/accounts/{}", bystander.id))
        .bearer(&token)
        .header("accept-language", "ja")
        .send(&app)
        .await;
    assert_eq!(response.status, StatusCode::OK, "the read still answers");
    let refused = verify(&app, &token, Some("ja")).await;
    assert_eq!(
        refused.status,
        StatusCode::FORBIDDEN,
        "an app-only token is still refused"
    );

    assert_eq!(stored(&pool, bystander.id).await, "en", "nobody changed");
}
