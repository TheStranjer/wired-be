//! `PATCH` on a route that only defines `PUT` (WBE-922): Mastodon's Rails
//! routes accept both verbs for every update action, so the method-not-allowed
//! fallback serves such a `PATCH` with the path's `PUT` handler.
//!
//! A path with its own `PATCH` keeps its handler, and every other 405 stays
//! the default one.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::json;

use crate::common;

/// `PATCH /api/v1/filters/{id}` updates the filter and answers what the `PUT` does.
#[tokio::test]
async fn patch_updates_a_v1_filter_like_put() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let owner = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &owner, "read:filters write:filters").await;

    let created = common::TestRequest::post("/api/v1/filters")
        .bearer(&token)
        .json(&json!({"phrase": "Spoilers", "context": ["home"]}))
        .send(&app)
        .await;
    common::assert_answer(&created, StatusCode::OK, "the create");
    let path = format!(
        "/api/v1/filters/{}",
        created.json_value()["id"].as_str().expect("the id is text")
    );
    let body = json!({"phrase": "Endings", "context": ["home"]});

    let patched = common::TestRequest::patch(&path)
        .bearer(&token)
        .json(&body)
        .send(&app)
        .await;
    common::assert_answer(&patched, StatusCode::OK, "the patch");
    assert_eq!(
        patched.json_value()["phrase"],
        json!("Endings"),
        "new phrase"
    );
    assert_eq!(
        patched.header("x-wired-fallback"),
        None,
        "a handler answered"
    );

    let put = common::TestRequest::put(&path)
        .bearer(&token)
        .json(&body)
        .send(&app)
        .await;
    common::assert_answer(&put, StatusCode::OK, "the put");
    assert_eq!(patched.text(), put.text(), "the same answer as the PUT");

    let shown = common::TestRequest::get(&path)
        .bearer(&token)
        .send(&app)
        .await;
    assert_eq!(shown.json_value()["phrase"], json!("Endings"), "stored");
}

/// `PATCH /api/v2/filters/{id}` updates the title.
#[tokio::test]
async fn patch_updates_a_v2_filter_title() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let owner = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &owner, "read:filters write:filters").await;

    let created = common::TestRequest::post("/api/v2/filters")
        .bearer(&token)
        .json(&json!({"title": "Old", "context": ["home"], "filter_action": "warn"}))
        .send(&app)
        .await;
    common::assert_answer(&created, StatusCode::OK, "the create");
    let id = created.json_value()["id"]
        .as_str()
        .expect("the id is text")
        .to_owned();

    let patched = common::TestRequest::patch(&format!("/api/v2/filters/{id}"))
        .bearer(&token)
        .json(&json!({"title": "New"}))
        .send(&app)
        .await;
    common::assert_answer(&patched, StatusCode::OK, "the patch");
    assert_eq!(patched.json_value()["title"], json!("New"), "the answer");

    let shown = common::TestRequest::get(&format!("/api/v2/filters/{id}"))
        .bearer(&token)
        .send(&app)
        .await;
    assert_eq!(shown.json_value()["title"], json!("New"), "stored");
}

/// `PATCH /api/v1/lists/{id}` renames the list.
#[tokio::test]
async fn patch_renames_a_list() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let owner = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &owner, "read:lists write:lists").await;

    let created = common::TestRequest::post("/api/v1/lists")
        .bearer(&token)
        .json(&json!({"title": "Friends"}))
        .send(&app)
        .await;
    common::assert_answer(&created, StatusCode::OK, "the create");
    let path = format!(
        "/api/v1/lists/{}",
        created.json_value()["id"].as_str().expect("the id is text")
    );

    let patched = common::TestRequest::patch(&path)
        .bearer(&token)
        .json(&json!({"title": "Family"}))
        .send(&app)
        .await;
    common::assert_answer(&patched, StatusCode::OK, "the patch");
    assert_eq!(patched.json_value()["title"], json!("Family"), "renamed");

    let shown = common::TestRequest::get(&path)
        .bearer(&token)
        .send(&app)
        .await;
    assert_eq!(shown.json_value()["title"], json!("Family"), "stored");
}

/// A route with its own `PATCH` still reaches its own handler.
#[tokio::test]
async fn a_route_with_its_own_patch_keeps_it() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let owner = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &owner, "write:accounts").await;

    let patched = common::TestRequest::patch("/api/v1/accounts/update_credentials")
        .bearer(&token)
        .json(&json!({"display_name": "Alice A."}))
        .send(&app)
        .await;
    common::assert_answer(&patched, StatusCode::OK, "update_credentials");
    assert_eq!(
        patched.json_value()["display_name"],
        json!("Alice A."),
        "its own handler answered"
    );
}

/// `PATCH` on a `GET`-only route is the default 405, as any other mismatch.
#[tokio::test]
async fn patch_on_a_get_only_route_is_still_405() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());
    let path = "/api/v1/accounts/verify_credentials";

    let patched = common::TestRequest::patch(path).send(&app).await;
    let posted = common::TestRequest::post(path).send(&app).await;
    assert_eq!(patched.status, StatusCode::METHOD_NOT_ALLOWED, "status");
    assert_eq!(patched.text(), "", "the default 405 has no body");
    assert_eq!(
        patched.header("allow"),
        Some("GET,HEAD"),
        "the Allow header"
    );
    assert_eq!(patched.header("x-wired-fallback"), None, "not the 404");
    assert_eq!(posted.status, patched.status, "same status as POST");
    assert_eq!(posted.text(), patched.text(), "same body as POST");
    assert_eq!(
        posted.header("allow"),
        patched.header("allow"),
        "same Allow"
    );
}

/// `DELETE` on a `PUT`-only route is still 405.
#[tokio::test]
async fn delete_on_a_put_only_route_is_still_405() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());
    let path = "/api/pleroma/notification_settings";

    let deleted = common::TestRequest::delete(path).send(&app).await;
    assert_eq!(deleted.status, StatusCode::METHOD_NOT_ALLOWED, "status");
    assert_eq!(deleted.text(), "", "the default 405 has no body");
    assert_eq!(deleted.header("allow"), Some("PUT"), "the Allow header");
}

/// A trailing-slash `PATCH` gets both rewrites.
#[tokio::test]
async fn a_slashed_patch_is_served_by_the_put_handler() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let owner = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &owner, "read:lists write:lists").await;

    let created = common::TestRequest::post("/api/v1/lists")
        .bearer(&token)
        .json(&json!({"title": "Friends"}))
        .send(&app)
        .await;
    let path = format!(
        "/api/v1/lists/{}/",
        created.json_value()["id"].as_str().expect("the id is text")
    );
    let patched = common::TestRequest::patch(&path)
        .bearer(&token)
        .json(&json!({"title": "Family"}))
        .send(&app)
        .await;
    common::assert_answer(&patched, StatusCode::OK, "the slashed patch");
    assert_eq!(patched.json_value()["title"], json!("Family"), "renamed");
}
