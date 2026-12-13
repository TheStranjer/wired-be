//! `GET /api/v1/wired/admin/connected`: the mode, each embedding kind's model,
//! vectors and last run, and the gates.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use wired_be::{
    models::{
        embedding_run::{self, EmbeddingRun},
        status::Visibility,
        status_embedding::{self, EmbeddingKind},
        user::User,
    },
    services::runtime_config,
};

use crate::common;

/// The path under test.
const ROUTE: &str = "/api/v1/wired/admin/connected";

/// The status of a kind with nothing configured, stored or run.
fn untouched() -> Value {
    json!({
        "configured": false,
        "enabled": false,
        "model": null,
        "embedded": 0,
        "last_run": null,
    })
}

/// A new admin and a token of theirs holding `scopes`.
async fn admin_token(pool: &PgPool, scopes: &str) -> (User, String) {
    let admin = common::create_admin_with_password(pool, "root", "correct horse battery").await;
    let token = common::create_app_and_token(pool, &admin, scopes).await;
    (admin, token)
}

/// The answer an admin with `token` gets from `app`.
async fn status_of(app: &Router, token: &str) -> Value {
    let response = common::TestRequest::get(ROUTE)
        .bearer(token)
        .send(app)
        .await;
    common::assert_answer(&response, StatusCode::OK, "an admin's read");
    response.json_value()
}

/// Stores `entry` as the `:wired` `:connected` config entry.
async fn store_settings(pool: &PgPool, entry: &Value) {
    runtime_config::write(pool, ":wired", ":connected", entry)
        .await
        .expect("the connected entry writes");
}

/// Gives a new post by `author` a text vector made by `model`.
async fn text_vector(pool: &PgPool, author: &User, model: &str) {
    let status = common::create_status(pool, author, "a post", Visibility::Public).await;
    let written =
        status_embedding::upsert(pool, EmbeddingKind::Text, model, &[(status.id, vec![1.0])])
            .await
            .expect("the vector stores");
    assert_eq!(written, 1, "one vector");
}

/// Stores `run` as the last run of its kind.
async fn record_run(pool: &PgPool, run: &EmbeddingRun) {
    embedding_run::record(pool, run)
        .await
        .expect("the run stores");
}

/// The fixed time of the runs, with a fraction the answer drops.
fn ran_at() -> DateTime<Utc> {
    "2026-12-13T10:00:00.750Z"
        .parse()
        .expect("a fixed timestamp")
}

/// a fresh server reports passive with nothing configured
#[tokio::test]
async fn a_fresh_server_reports_passive_with_nothing_configured() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (_, token) = admin_token(&pool, "admin:read").await;
    let app = common::test_app(pool);

    assert_eq!(
        status_of(&app, &token).await,
        json!({"mode": "passive", "text": untouched(), "image": untouched()}),
    );
}

/// configured and switched on text with vectors and a run
#[tokio::test]
async fn configured_and_switched_on_text_with_vectors_and_a_run() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (admin, token) = admin_token(&pool, "admin:read:config").await;
    let mut config = common::test_config();
    config.embeddings.text_model_dir = Some("/srv/models/e5".into());
    let app = common::test_app_with_config(pool.clone(), config);
    store_settings(&pool, &json!({"mode": "crawl", "text_embeddings": true})).await;
    text_vector(&pool, &admin, "m0").await;
    let backdated = sqlx::query(
        "UPDATE status_embeddings SET created_at = now() - interval '1 day' WHERE model = 'm0'",
    )
    .execute(&pool)
    .await
    .expect("the old vector is backdated")
    .rows_affected();
    assert_eq!(backdated, 1, "the old vector");
    text_vector(&pool, &admin, "m1").await;
    text_vector(&pool, &admin, "m1").await;
    record_run(
        &pool,
        &EmbeddingRun {
            kind: "text".to_owned(),
            ran_at: ran_at(),
            embedded: 256,
            millis: 8123,
            peak_rss_kb: Some(612_000),
            error: None,
        },
    )
    .await;

    assert_eq!(
        status_of(&app, &token).await,
        json!({
            "mode": "crawl",
            "text": {
                "configured": true,
                "enabled": true,
                "model": "m1",
                "embedded": 2,
                "last_run": {
                    "ran_at": "2026-12-13T10:00:00Z",
                    "embedded": 256,
                    "millis": 8123,
                    "peak_rss_kb": 612_000,
                    "error": null,
                },
            },
            "image": untouched(),
        }),
    );
}

/// a failed run shows its error
#[tokio::test]
async fn a_failed_run_shows_its_error() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (_, token) = admin_token(&pool, "admin:read").await;
    let mut config = common::test_config();
    config.embeddings.image_model_dir = Some("/srv/models/siglip".into());
    let app = common::test_app_with_config(pool.clone(), config);
    store_settings(&pool, &json!({"mode": "off", "image_embeddings": true})).await;
    record_run(
        &pool,
        &EmbeddingRun {
            kind: "image".to_owned(),
            ran_at: ran_at(),
            embedded: 0,
            millis: 3,
            peak_rss_kb: None,
            error: Some("model.safetensors is missing".to_owned()),
        },
    )
    .await;

    assert_eq!(
        status_of(&app, &token).await,
        json!({
            "mode": "off",
            "text": untouched(),
            "image": {
                "configured": true,
                "enabled": true,
                "model": null,
                "embedded": 0,
                "last_run": {
                    "ran_at": "2026-12-13T10:00:00Z",
                    "embedded": 0,
                    "millis": 3,
                    "peak_rss_kb": null,
                    "error": "model.safetensors is missing",
                },
            },
        }),
    );
}

/// The endpoint needs a token.
#[tokio::test]
async fn no_token_is_401() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());

    let response = common::TestRequest::get(ROUTE).send(&app).await;

    common::assert_answer(&response, StatusCode::UNAUTHORIZED, "an anonymous read");
}

/// A user who is not an admin is refused whatever the token grants.
#[tokio::test]
async fn a_non_admin_is_403() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read admin:read").await;
    let app = common::test_app(pool);

    let response = common::TestRequest::get(ROUTE)
        .bearer(&token)
        .send(&app)
        .await;

    common::assert_answer(&response, StatusCode::FORBIDDEN, "an ordinary user");
    common::assert_error(&response, "User is not an admin.", "an ordinary user");
}

/// An admin's token without an admin read scope is refused.
#[tokio::test]
async fn an_admin_token_without_the_scope_is_403() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (_, token) = admin_token(&pool, "read write").await;
    let app = common::test_app(pool);

    let response = common::TestRequest::get(ROUTE)
        .bearer(&token)
        .send(&app)
        .await;

    common::assert_answer(&response, StatusCode::FORBIDDEN, "no admin scope");
    common::assert_error(
        &response,
        "Insufficient permissions: admin:read.",
        "no admin scope",
    );
}
