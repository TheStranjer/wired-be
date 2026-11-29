//! The interface locale `POST /api/v1/accounts` stores in `users.locale`:
//! the body's `locale` when it is a non-blank string (English when its
//! language is unsupported), else the `Accept-Language` header, else English.

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::models::user;

use super::{FULL_SCOPES, REGISTER, body_for, body_with};
use crate::common;

/// Registers `username` with `extra` merged into the body and
/// `accept_language` as the request header (when given), asserts the 200,
/// and returns the stored `users.locale`.
async fn registered_locale(
    app: &axum::Router,
    pool: &sqlx::PgPool,
    username: &str,
    extra: &Value,
    accept_language: Option<&str>,
) -> String {
    let token = common::create_app_only_token(pool, FULL_SCOPES).await;
    let body = if extra.is_null() {
        body_for(username)
    } else {
        body_with(username, extra)
    };
    let mut request = common::TestRequest::post(REGISTER).bearer(&token);
    if let Some(header) = accept_language {
        request = request.header("accept-language", header);
    }
    let response = request.json(&body).send(app).await;
    assert_eq!(response.status, StatusCode::OK, "{username} registers");
    user::get_by_nickname(pool, username)
        .await
        .expect("the lookup reaches the database")
        .expect("the registration stored a row")
        .locale
}

/// One registration: username, extra body fields (`Null` for none), the
/// `Accept-Language` header, and the locale the row must end up with.
type LocaleCase = (&'static str, Value, Option<&'static str>, &'static str);

/// Every rule of the choice, end to end through the stored column.
#[tokio::test]
async fn registration_stores_the_chosen_interface_locale() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let cases: [LocaleCase; 9] = [
        ("loc_ja", json!({"locale": "ja"}), None, "ja"),
        ("loc_tw", json!({"locale": "zh-TW"}), None, "zh-Hans"),
        ("loc_fr", json!({"locale": "fr"}), Some("de"), "en"),
        ("loc_de", Value::Null, Some("de-AT, en;q=0.5"), "de"),
        ("loc_num", json!({"locale": 9001}), Some("ru"), "ru"),
        ("loc_blank", json!({"locale": "  "}), Some("es"), "es"),
        ("loc_none", Value::Null, None, "en"),
        ("loc_star", Value::Null, Some("*"), "en"),
        ("loc_fr_only", Value::Null, Some("fr-CA, pt;q=0.8"), "en"),
    ];
    for (username, extra, accept_language, expected) in cases {
        let stored = registered_locale(&app, &pool, username, &extra, accept_language).await;
        assert_eq!(
            stored, expected,
            "{username}: body {extra}, Accept-Language {accept_language:?}"
        );
    }
}
