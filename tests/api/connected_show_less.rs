//! `POST /api/v1/wired/timelines/connected/show_less`: the record, the
//! refusals and both body encodings.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wired_be::models::{connected_show_less, status::Visibility, user::User};

use crate::common;

/// The path under test.
const ROUTE: &str = "/api/v1/wired/timelines/connected/show_less";

/// `POST` of `body` as `token`.
async fn show_less(app: &Router, token: &str, body: &Value) -> common::TestResponse {
    common::TestRequest::post(ROUTE)
        .bearer(token)
        .json(body)
        .send(app)
        .await
}

/// Whether `viewer` has a show-less row for `status_id`.
async fn recorded(pool: &PgPool, viewer: &User, status_id: Uuid) -> bool {
    connected_show_less::exists(pool, viewer.id, status_id)
        .await
        .expect("the row reads")
}

/// Asserts `response` is the 404 of a post that is not there to see.
fn assert_not_found(response: &common::TestResponse, context: &str) {
    common::assert_answer(response, StatusCode::NOT_FOUND, context);
    assert_eq!(
        response.json_value(),
        json!({"error": "Record not found"}),
        "{context}"
    );
}

/// A visible post is recorded and the answer is empty.
#[tokio::test]
async fn show_less_answers_an_empty_object() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let bob = common::create_local_user(&pool, "bob").await;
    let status = common::create_status(&pool, &bob, "hello", Visibility::Public).await;
    let token = common::create_app_and_token(&pool, &alice, "write").await;
    let app = common::test_app(pool.clone());

    let response = show_less(&app, &token, &json!({"status_id": status.id})).await;

    common::assert_answer(&response, StatusCode::OK, "a public post");
    assert_eq!(response.json_value(), json!({}), "an empty object");
    assert!(recorded(&pool, &alice, status.id).await, "the row exists");
}

/// A well-formed id of no post is not found.
#[tokio::test]
async fn an_unknown_id_is_404() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool);

    let response = show_less(&app, &token, &json!({"status_id": Uuid::now_v7()})).await;

    assert_not_found(&response, "an id nothing has");
}

/// Text that is no id is not found either.
#[tokio::test]
async fn a_malformed_id_is_404() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool);

    let response = show_less(&app, &token, &json!({"status_id": "nonsense"})).await;

    assert_not_found(&response, "a word for an id");
}

/// A post hidden from the caller answers as if absent and records nothing.
#[tokio::test]
async fn a_private_post_the_viewer_cannot_see_is_404() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let bob = common::create_local_user(&pool, "bob").await;
    let status = common::create_status(&pool, &bob, "for followers", Visibility::Private).await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool.clone());

    let response = show_less(&app, &token, &json!({"status_id": status.id})).await;

    assert_not_found(&response, "a stranger's followers-only post");
    assert!(!recorded(&pool, &alice, status.id).await, "no row");
}

/// The body must name a post.
#[tokio::test]
async fn a_missing_status_id_is_422() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool);

    let response = show_less(&app, &token, &json!({})).await;

    common::assert_answer(&response, StatusCode::UNPROCESSABLE_ENTITY, "an empty body");
}

/// The route needs a token.
#[tokio::test]
async fn no_token_is_401() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());

    let response = common::TestRequest::post(ROUTE)
        .json(&json!({"status_id": Uuid::now_v7()}))
        .send(&app)
        .await;

    common::assert_answer(&response, StatusCode::UNAUTHORIZED, "an anonymous write");
}

/// A token that may only read is refused.
#[tokio::test]
async fn a_read_only_token_is_403() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let bob = common::create_local_user(&pool, "bob").await;
    let status = common::create_status(&pool, &bob, "hello", Visibility::Public).await;
    let token = common::create_app_and_token(&pool, &alice, "read").await;
    let app = common::test_app(pool.clone());

    let response = show_less(&app, &token, &json!({"status_id": status.id})).await;

    common::assert_answer(&response, StatusCode::FORBIDDEN, "a read token writing");
    assert!(!recorded(&pool, &alice, status.id).await, "no row");
}

/// `status_id` is taken from a JSON body and from a form body.
#[tokio::test]
async fn a_json_and_a_form_body_both_work() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let bob = common::create_local_user(&pool, "bob").await;
    let first = common::create_status(&pool, &bob, "one", Visibility::Public).await;
    let second = common::create_status(&pool, &bob, "two", Visibility::Public).await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool.clone());
    let second_id = second.id.to_string();

    let from_json = show_less(&app, &token, &json!({"status_id": first.id})).await;
    let from_form = common::TestRequest::post(ROUTE)
        .bearer(&token)
        .form(&[("status_id", second_id.as_str())])
        .send(&app)
        .await;

    common::assert_answer(&from_json, StatusCode::OK, "a JSON body");
    common::assert_answer(&from_form, StatusCode::OK, "a form body");
    assert!(recorded(&pool, &alice, first.id).await, "the JSON row");
    assert!(recorded(&pool, &alice, second.id).await, "the form row");
}
