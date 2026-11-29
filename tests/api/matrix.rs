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
