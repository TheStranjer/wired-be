//! `GET` and `PUT /api/v1/wired/timelines/connected/preferences`: the
//! defaults, partial changes, the refusals and the scope gates.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wired_be::models::status::Visibility;

use crate::common;

/// The path under test.
const ROUTE: &str = "/api/v1/wired/timelines/connected/preferences";

/// The refusal of a bad `consent`.
const BAD_CONSENT: &str = "consent must be off, connected, learning or device";

/// The refusal of a bad language list.
const BAD_LANGUAGES: &str = "languages must be up to 20 two- or three-letter language codes";

/// The answer body for `consent`, `enabled` and `languages`.
fn body(consent: Option<&str>, enabled: bool, languages: &[&str]) -> Value {
    json!({
        "consent": consent,
        "language_filter": {"enabled": enabled, "languages": languages},
    })
}

/// `GET` of the preferences as `token`.
async fn get_preferences(app: &Router, token: &str) -> common::TestResponse {
    common::TestRequest::get(ROUTE)
        .bearer(token)
        .send(app)
        .await
}

/// `PUT` of `patch` as `token`.
async fn put_preferences(app: &Router, token: &str, patch: &Value) -> common::TestResponse {
    common::TestRequest::put(ROUTE)
        .bearer(token)
        .json(patch)
        .send(app)
        .await
}

/// An app and a read-write token for a fresh local user.
async fn signed_in(pool: PgPool) -> (Router, String) {
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    (common::test_app(pool), token)
}

/// Sets the posting language and interface locale of `user_id`.
async fn set_languages(pool: &PgPool, user_id: Uuid, language: Option<&str>, locale: &str) {
    sqlx::query("UPDATE users SET language = $2, locale = $3 WHERE id = $1")
        .bind(user_id)
        .bind(language)
        .bind(locale)
        .execute(pool)
        .await
        .map(drop)
        .expect("the user's languages update");
}

/// preferences default to undecided and the posting language
#[tokio::test]
async fn preferences_default_to_undecided_and_the_posting_language() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read").await;
    let app = common::test_app(pool.clone());

    for (language, locale, expected) in [
        (Some("de"), "pt-BR", "de"),
        (None, "pt-BR", "pt"),
        (None, "", "en"),
    ] {
        set_languages(&pool, alice.id, language, locale).await;

        let response = get_preferences(&app, &token).await;

        common::assert_answer(&response, StatusCode::OK, "the owner's read token");
        assert_eq!(
            response.json_value(),
            body(None, true, &[expected]),
            "language {language:?}, locale {locale:?}"
        );
    }
}

/// consent can be chosen
#[tokio::test]
async fn consent_can_be_chosen() {
    let db = common::test_db().await;
    let (app, token) = signed_in(db.pool().clone()).await;

    for consent in ["off", "connected", "device", "learning"] {
        let changed = put_preferences(&app, &token, &json!({"consent": consent})).await;

        common::assert_answer(&changed, StatusCode::OK, "the owner's write token");
        let expected = body(Some(consent), true, &["en"]);
        assert_eq!(changed.json_value(), expected, "the full object");
        let read = get_preferences(&app, &token).await;
        assert_eq!(read.json_value(), expected, "and the choice is stored");
    }
}

/// languages can be set and are de-duplicated
#[tokio::test]
async fn languages_can_be_set_and_are_de_duplicated() {
    let db = common::test_db().await;
    let (app, token) = signed_in(db.pool().clone()).await;
    let patch = json!({"language_filter": {"languages": ["en", "ja", "en"]}});

    let changed = put_preferences(&app, &token, &patch).await;

    common::assert_answer(&changed, StatusCode::OK, "the owner's write token");
    let expected = body(None, true, &["en", "ja"]);
    assert_eq!(
        changed.json_value(),
        expected,
        "first occurrences, in order"
    );
    let read = get_preferences(&app, &token).await;
    assert_eq!(read.json_value(), expected, "and the list is stored");
}

/// Twenty codes pass, three-letter ones included, and duplicates do not count.
#[tokio::test]
async fn twenty_distinct_codes_are_accepted() {
    let db = common::test_db().await;
    let (app, token) = signed_in(db.pool().clone()).await;
    let codes: Vec<String> = ('a'..='t').map(|last| format!("aa{last}")).collect();
    let mut sent = codes.clone();
    sent.extend(codes.clone());

    let changed = put_preferences(
        &app,
        &token,
        &json!({"language_filter": {"languages": sent}}),
    )
    .await;

    common::assert_answer(&changed, StatusCode::OK, "forty codes, twenty distinct");
    assert_eq!(
        changed.json_value()["language_filter"]["languages"],
        json!(codes),
        "the twenty distinct codes"
    );
}

/// the filter can be switched off
#[tokio::test]
async fn the_filter_can_be_switched_off() {
    let db = common::test_db().await;
    let (app, token) = signed_in(db.pool().clone()).await;
    let patch = json!({"language_filter": {"enabled": false}});

    let changed = put_preferences(&app, &token, &patch).await;

    common::assert_answer(&changed, StatusCode::OK, "the owner's write token");
    let expected = body(None, false, &["en"]);
    assert_eq!(changed.json_value(), expected, "the filter is off");
    let read = get_preferences(&app, &token).await;
    assert_eq!(read.json_value(), expected, "and stays off");
}

/// The users logged as served something.
async fn logged_users(pool: &PgPool) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT user_id FROM connected_served")
        .fetch_all(pool)
        .await
        .expect("the served rows read")
}

/// Leaving the learning tier deletes that reader's log; other changes keep it.
#[tokio::test]
async fn leaving_learning_deletes_the_served_log() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let bob = common::create_local_user(&pool, "bob").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool.clone());
    let post = common::create_status(&pool, &bob, "from bob", Visibility::Public).await;
    let chosen = put_preferences(&app, &token, &json!({"consent": "learning"})).await;
    common::assert_answer(&chosen, StatusCode::OK, "alice opts in");
    for reader in [alice.id, bob.id] {
        sqlx::query(
            "INSERT INTO connected_served
                 (user_id, status_id, schema_version, features, score, exploration)
             VALUES ($1, $2, 1, '{0}', 0, false)",
        )
        .bind(reader)
        .bind(post.id)
        .execute(&pool)
        .await
        .map(drop)
        .expect("the row stores");
    }

    for kept in [
        json!({"consent": "learning"}),
        json!({"language_filter": {"enabled": false}}),
    ] {
        let response = put_preferences(&app, &token, &kept).await;
        common::assert_answer(&response, StatusCode::OK, "still learning");
        assert_eq!(logged_users(&pool).await.len(), 2, "{kept} keeps the rows");
    }
    let left = put_preferences(&app, &token, &json!({"consent": "connected"})).await;

    common::assert_answer(&left, StatusCode::OK, "alice leaves the tier");
    assert_eq!(logged_users(&pool).await, [bob.id], "only bob's row stays");
}

/// An empty object changes nothing and answers the current state.
#[tokio::test]
async fn an_empty_patch_changes_nothing() {
    let db = common::test_db().await;
    let (app, token) = signed_in(db.pool().clone()).await;
    let chosen = json!({
        "consent": "off",
        "language_filter": {"enabled": false, "languages": ["fr"]},
    });
    let stored = put_preferences(&app, &token, &chosen).await;
    common::assert_answer(&stored, StatusCode::OK, "the setup write");

    let response = put_preferences(&app, &token, &json!({})).await;

    common::assert_answer(&response, StatusCode::OK, "an empty patch");
    assert_eq!(response.json_value(), chosen, "the current state");
    let read = get_preferences(&app, &token).await;
    assert_eq!(read.json_value(), chosen, "nothing changed");
}

/// Invalid values are refused with their message and nothing is stored.
#[tokio::test]
async fn invalid_values_are_422() {
    let db = common::test_db().await;
    let (app, token) = signed_in(db.pool().clone()).await;
    let too_many: Vec<String> = ('a'..='u').map(|last| format!("a{last}")).collect();
    let languages = |list: Value| json!({"consent": "off", "language_filter": {"languages": list}});
    let cases = [
        (json!({"consent": "maybe"}), BAD_CONSENT),
        (json!({"consent": null}), BAD_CONSENT),
        (json!({"consent": 1}), BAD_CONSENT),
        (languages(json!(["english"])), BAD_LANGUAGES),
        (languages(json!(["EN"])), BAD_LANGUAGES),
        (languages(json!(["e"])), BAD_LANGUAGES),
        (languages(json!(too_many)), BAD_LANGUAGES),
    ];

    for (patch, message) in cases {
        let response = put_preferences(&app, &token, &patch).await;

        common::assert_answer(&response, StatusCode::UNPROCESSABLE_ENTITY, "a bad value");
        assert_eq!(response.json_value(), json!({"error": message}), "{patch}");
    }
    let read = get_preferences(&app, &token).await;
    assert_eq!(
        read.json_value(),
        body(None, true, &["en"]),
        "nothing was stored"
    );
}

/// Both verbs need a token.
#[tokio::test]
async fn no_token_is_401() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());

    let read = common::TestRequest::get(ROUTE).send(&app).await;
    let write = common::TestRequest::put(ROUTE)
        .json(&json!({"consent": "off"}))
        .send(&app)
        .await;

    common::assert_answer(&read, StatusCode::UNAUTHORIZED, "an anonymous read");
    common::assert_answer(&write, StatusCode::UNAUTHORIZED, "an anonymous write");
}

/// A token without the accounts scope of the verb is refused.
#[tokio::test]
async fn a_token_without_the_scope_is_403() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read:statuses").await;
    let app = common::test_app(pool);

    let read = get_preferences(&app, &token).await;
    let write = put_preferences(&app, &token, &json!({"consent": "off"})).await;

    common::assert_answer(&read, StatusCode::FORBIDDEN, "a statuses token reading");
    common::assert_answer(&write, StatusCode::FORBIDDEN, "a statuses token writing");
}
