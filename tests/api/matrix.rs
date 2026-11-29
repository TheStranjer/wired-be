//! Tests for the Matrix protocol's routes (`docs/MATRIX.md`).
//!
//! Only built with the `matrix` feature. Which `PROTOCOLS` values mount the
//! Matrix routers is what the scaffold test below pins down.

#![cfg(test)]

use axum::http::StatusCode;
use wired_be::config::{
    BASE_URL_VAR, Config, DATABASE_URL_VAR, PROTOCOLS_VAR, TEST_BASE_URL, TEST_DATABASE_URL,
};

use crate::common;

/// The test configuration with `PROTOCOLS` set to `protocols`.
///
/// # Panics
///
/// If `protocols` is not a valid `PROTOCOLS` value; the tests pass fixed ones.
fn config_with_protocols(protocols: &str) -> Config {
    Config::from_lookup(|key| match key {
        DATABASE_URL_VAR => Some(TEST_DATABASE_URL.to_owned()),
        BASE_URL_VAR => Some(TEST_BASE_URL.to_owned()),
        PROTOCOLS_VAR => Some(protocols.to_owned()),
        _ => None,
    })
    .expect("the fixed matrix test config is valid")
}

/// An unknown client path is the Matrix router's 404 with `matrix`, the app fallback without.
#[tokio::test]
async fn an_unknown_client_path_is_routed_to_matrix_only_when_enabled() {
    let db = common::test_db().await;
    let with_matrix = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );
    let without_matrix =
        common::test_app_with_config(db.pool().clone(), config_with_protocols("activitypub"));

    let routed = common::TestRequest::get("/_matrix/client/v3/nonexistent")
        .send(&with_matrix)
        .await;
    assert_eq!(routed.status, StatusCode::NOT_FOUND, "no such endpoint");
    assert_eq!(
        routed.header("x-wired-fallback"),
        None,
        "the Matrix router answers, not the app fallback"
    );
    assert!(
        routed.text().contains("M_UNRECOGNIZED"),
        "with the spec's errcode"
    );

    let fallback = common::TestRequest::get("/_matrix/client/v3/nonexistent")
        .send(&without_matrix)
        .await;
    assert_eq!(fallback.status, StatusCode::NOT_FOUND, "no such endpoint");
    assert_eq!(
        fallback.header("x-wired-fallback"),
        Some("1"),
        "without matrix the app fallback answers"
    );
}

/// Every Matrix prefix is routed to Matrix, not only the client one.
#[tokio::test]
async fn every_matrix_prefix_is_mounted() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    for path in [
        "/_matrix/federation/v1/nonexistent",
        "/_matrix/key/v2/nonexistent",
        "/_matrix/media/v3/nonexistent",
    ] {
        let response = common::TestRequest::get(path).send(&app).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path} is a 404");
        assert_eq!(
            response.header("x-wired-fallback"),
            None,
            "{path} reaches the Matrix router"
        );
    }
}

/// The Matrix 404 is a Matrix error body and carries the spec's CORS origin header.
#[tokio::test]
async fn a_matrix_404_is_a_matrix_error_with_cors() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    let response = common::TestRequest::get("/_matrix/client/v3/nonexistent")
        .header("origin", "https://client.example")
        .send(&app)
        .await;

    assert_eq!(response.status, StatusCode::NOT_FOUND, "no such endpoint");
    assert_eq!(
        response.json_value(),
        serde_json::json!({"errcode": "M_UNRECOGNIZED", "error": "Unrecognized request"}),
        "the spec's body, not the app's {{\"error\"}}"
    );
    assert_eq!(
        response.header("access-control-allow-origin"),
        Some("*"),
        "any origin"
    );
}

/// A preflight under every Matrix prefix is a 204 with the spec's CORS headers.
#[tokio::test]
async fn a_matrix_preflight_is_a_204_with_the_spec_headers() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    for path in [
        "/_matrix/client/v3/nonexistent",
        "/_matrix/federation/v1/nonexistent",
        "/_matrix/key/v2/nonexistent",
        "/_matrix/media/v3/nonexistent",
    ] {
        let response = common::TestRequest::options(path)
            .header("origin", "https://client.example")
            .header("access-control-request-method", "PUT")
            .send(&app)
            .await;

        assert_eq!(response.status, StatusCode::NO_CONTENT, "{path} preflight");
        assert!(response.text().is_empty(), "{path} has no body");
        assert_eq!(
            response.header("access-control-allow-origin"),
            Some("*"),
            "{path} origin"
        );
        assert_eq!(
            response.header("access-control-allow-methods"),
            Some("GET, POST, PUT, DELETE, OPTIONS"),
            "{path} methods"
        );
        assert_eq!(
            response.header("access-control-allow-headers"),
            Some("X-Requested-With, Content-Type, Authorization"),
            "{path} headers"
        );
    }
}

/// `/api/v1` keeps the application's CORS policy with Matrix enabled.
#[tokio::test]
async fn api_v1_responses_are_unchanged_by_matrix() {
    let db = common::test_db().await;
    let app = common::test_app_with_config(
        db.pool().clone(),
        config_with_protocols("activitypub,matrix"),
    );

    let preflight = common::TestRequest::options("/api/v1/instance")
        .header("origin", "https://client.example")
        .header("access-control-request-method", "GET")
        .send(&app)
        .await;
    assert_eq!(
        preflight.status,
        StatusCode::OK,
        "the app's preflight status"
    );
    assert_eq!(
        preflight.header("access-control-allow-methods"),
        Some("GET,POST,PUT,PATCH,DELETE,OPTIONS"),
        "the app's methods, with PATCH"
    );

    let plain = common::TestRequest::get("/api/v1/instance")
        .header("origin", "https://client.example")
        .send(&app)
        .await;
    assert_eq!(plain.status, StatusCode::OK, "the instance document");
    assert_eq!(
        plain.header("access-control-expose-headers"),
        Some("link,x-ratelimit-limit,x-ratelimit-remaining,x-ratelimit-reset"),
        "the app's exposed headers"
    );
    assert_eq!(
        plain.header("access-control-allow-headers"),
        None,
        "no Matrix allow list on an app response"
    );
}
