//! Trailing slashes on API paths (WBE-921): an unmatched request whose path
//! ends in `/` is handled as the same request without the slash, the way
//! Rails and Phoenix route it.
//!
//! The rewrite is internal, so the method, query string and body travel with
//! it; what still matches nothing keeps the JSON 404, and a route registered
//! with a trailing slash keeps matching directly.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::json;

use crate::common;

/// The exact body of the app-wide `/api` fallback 404.
const NOT_IMPLEMENTED_BODY: &str = r#"{"error":"Not implemented"}"#;

/// `GET /api/v1/lists/` answers exactly what `GET /api/v1/lists` does.
#[tokio::test]
async fn a_slashed_get_answers_like_the_bare_path() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let owner = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &owner, "read:lists").await;

    let bare = common::TestRequest::get("/api/v1/lists")
        .bearer(&token)
        .send(&app)
        .await;
    let slashed = common::TestRequest::get("/api/v1/lists/")
        .bearer(&token)
        .send(&app)
        .await;
    common::assert_answer(&bare, StatusCode::OK, "the bare path");
    assert_eq!(slashed.status, bare.status, "same status");
    assert_eq!(slashed.text(), bare.text(), "same body");
    assert_eq!(
        slashed.header("x-wired-fallback"),
        None,
        "a handler answered, not the fallback"
    );
}

/// The query string travels with the rewritten request.
#[tokio::test]
async fn a_slashed_get_keeps_its_query_string() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let viewer = common::create_local_user(&pool, "alice").await;
    let target = common::create_local_user(&pool, "bob").await;
    let token = common::create_app_and_token(&pool, &viewer, "read:follows").await;

    let response = common::TestRequest::get(&format!(
        "/api/v1/accounts/relationships/?id%5B%5D={}",
        target.id
    ))
    .bearer(&token)
    .send(&app)
    .await;
    common::assert_answer(&response, StatusCode::OK, "the slashed relationships");
    let entries = response.json_value();
    assert_eq!(entries.as_array().map(Vec::len), Some(1), "one entry");
    assert_eq!(
        entries[0]["id"],
        json!(target.id.to_string()),
        "the requested account's relationship"
    );
}

/// The body travels with the rewritten request.
#[tokio::test]
async fn a_slashed_post_keeps_its_body() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let owner = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &owner, "read:lists write:lists").await;

    let created = common::TestRequest::post("/api/v1/lists/")
        .bearer(&token)
        .json(&json!({"title": "Friends"}))
        .send(&app)
        .await;
    common::assert_answer(&created, StatusCode::OK, "the slashed create");
    assert_eq!(created.json_value()["title"], json!("Friends"), "the title");

    let listed = common::TestRequest::get("/api/v1/lists")
        .bearer(&token)
        .send(&app)
        .await;
    assert_eq!(
        listed.json_value().as_array().map(Vec::len),
        Some(1),
        "the list was stored"
    );
}

/// A slashed `/api/pleroma/` path gets both rewrites.
#[tokio::test]
async fn a_slashed_legacy_pleroma_path_reaches_the_v1_route() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());
    let direct = common::TestRequest::get("/api/v1/pleroma/captcha")
        .send(&app)
        .await;
    let slashed = common::TestRequest::get("/api/pleroma/captcha/")
        .send(&app)
        .await;
    assert_eq!(direct.status, StatusCode::OK, "the v1 path answers");
    assert_eq!(slashed.status, direct.status, "same status");
    assert_eq!(slashed.text(), direct.text(), "same body");
    assert_eq!(
        slashed.header("x-wired-fallback"),
        None,
        "a handler answered"
    );
}

/// A slashed path that still matches nothing is the usual JSON 404.
#[tokio::test]
async fn a_slashed_unknown_path_is_the_usual_json_404() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());
    let response = common::TestRequest::get("/api/v1/nonexistent/")
        .send(&app)
        .await;
    assert_eq!(response.status, StatusCode::NOT_FOUND, "status");
    assert_eq!(response.text(), NOT_IMPLEMENTED_BODY, "body");
    assert_eq!(response.header("x-wired-fallback"), Some("1"), "marker");
}

/// `GET /` is not rewritten, and it is still the fallback's plain 404 or its route.
#[tokio::test]
async fn the_root_path_is_unchanged() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());
    let root = common::TestRequest::get("/").send(&app).await;
    let bare = common::TestRequest::get("/nonexistent").send(&app).await;
    assert_eq!(
        root.status, bare.status,
        "the root answers as any unmatched path"
    );
    assert_eq!(root.text(), bare.text(), "same body");
}

/// The explicitly registered `/api/v1/streaming/` route matches directly.
#[tokio::test]
async fn the_registered_streaming_slash_route_still_matches() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());
    let response = common::TestRequest::get("/api/v1/streaming/")
        .send(&app)
        .await;
    assert_eq!(
        response.header("x-wired-fallback"),
        None,
        "the route answered, not the fallback: {}",
        response.text()
    );
}
