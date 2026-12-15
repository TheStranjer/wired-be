//! Tests for `WebFinger` resolving the instance's own origin and
//! `domain@domain` to the instance actor (`src/api/well_known.rs`, WBE-1232).
//!
//! The answer must equal the one for the actor URL `/internal/fetch`, and a
//! fresh database (no instance actor row yet) must still answer.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::Value;
use sqlx::PgPool;

use crate::common;

/// The media type of the XML answers.
const XRD_XML: &str = "application/xrd+xml";
/// The instance actor's actor id.
const INSTANCE_ACTOR_URL: &str = "https://test.example/internal/fetch";

/// Requests `/.well-known/webfinger?resource=<encoded>` from `pool`'s app.
async fn webfinger(pool: &PgPool, resource: &str) -> common::TestResponse {
    let app = common::test_app(pool.clone());
    common::TestRequest::get(&format!("/.well-known/webfinger?resource={resource}"))
        .send(&app)
        .await
}

/// The origin form resolves, on a database with no instance actor yet.
#[tokio::test]
async fn the_instance_origin_resolves_to_the_instance_actor() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let response = webfinger(&pool, "https%3A%2F%2Ftest.example").await;
    assert_eq!(response.status, StatusCode::OK, "the origin resolves");
    let document = response.json_value();
    assert_eq!(document["subject"], "acct:internal.fetch@test.example");
    let self_href = document["links"]
        .as_array()
        .and_then(|links| links.iter().find(|link| link["rel"] == "self"))
        .map(|link| link["href"].clone());
    assert_eq!(self_href, Some(Value::from(INSTANCE_ACTOR_URL)));
    let by_url = webfinger(&pool, "https%3A%2F%2Ftest.example%2Finternal%2Ffetch").await;
    assert_eq!(by_url.status, StatusCode::OK, "the actor URL resolves");
    assert_eq!(document, by_url.json_value(), "same JRD as the actor URL");
    for resource in [
        "https%3A%2F%2Ftest.example%2F",
        "http%3A%2F%2Ftest.example",
        "test.example",
    ] {
        let other = webfinger(&pool, resource).await;
        assert_eq!(other.status, StatusCode::OK, "{resource} resolves");
        assert_eq!(
            other.json_value(),
            document,
            "{resource} gives the same JRD"
        );
    }
    let foreign = webfinger(&pool, "https%3A%2F%2Fother.example").await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND, "a foreign origin");
}

/// `acct:domain@domain` resolves to the same document.
#[tokio::test]
async fn acct_domain_at_domain_resolves_to_the_instance_actor() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let response = webfinger(&pool, "acct%3Atest.example%40test.example").await;
    assert_eq!(response.status, StatusCode::OK, "domain@domain resolves");
    let by_url = webfinger(&pool, "https%3A%2F%2Ftest.example%2Finternal%2Ffetch").await;
    assert_eq!(by_url.status, StatusCode::OK, "the actor URL resolves");
    assert_eq!(response.json_value(), by_url.json_value(), "same JRD");
    let foreign = webfinger(&pool, "acct%3Aother.example%40test.example").await;
    assert_eq!(foreign.status, StatusCode::NOT_FOUND, "a foreign name");
}

/// `format=xml` serves the XRD form of the instance actor.
#[tokio::test]
async fn the_xrd_form_works_too() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let response = webfinger(&pool, "https%3A%2F%2Ftest.example&format=xml").await;
    assert_eq!(response.status, StatusCode::OK, "the origin resolves");
    assert_eq!(response.header("content-type"), Some(XRD_XML));
    assert!(
        response
            .text()
            .contains("<Subject>acct:internal.fetch@test.example</Subject>"),
        "the XRD names the instance actor: {}",
        response.text()
    );
}
