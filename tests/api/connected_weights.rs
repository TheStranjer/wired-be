//! `GET` and `PUT /api/v1/wired/timelines/connected/weights`: the defaults,
//! partial changes, the refusals and the scope gates.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};

use crate::common;

/// The path under test.
const ROUTE: &str = "/api/v1/wired/timelines/connected/weights";

/// The body a user without stored weights gets.
fn defaults() -> Value {
    json!({
        "affinity": 1.0,
        "social_proof": 1.0,
        "velocity": 1.0,
        "tag_affinity": 1.0,
        "replies": 1.0,
        "exploration": 0.2,
        "out_of_network": 0.7,
        "content": 1.0,
        "visual": 1.0,
    })
}

/// `GET` of the weights as `token`.
async fn get_weights(app: &Router, token: &str) -> common::TestResponse {
    common::TestRequest::get(ROUTE)
        .bearer(token)
        .send(app)
        .await
}

/// `PUT` of `body` as `token`.
async fn put_weights(app: &Router, token: &str, body: &Value) -> common::TestResponse {
    common::TestRequest::put(ROUTE)
        .bearer(token)
        .json(body)
        .send(app)
        .await
}

/// A user who never changed a weight reads the defaults.
#[tokio::test]
async fn get_answers_the_defaults() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read").await;
    let app = common::test_app(pool);

    let response = get_weights(&app, &token).await;

    common::assert_answer(&response, StatusCode::OK, "the owner's read token");
    assert_eq!(response.json_value(), defaults(), "no row, the defaults");
}

/// A partial `PUT` changes the named weight, answers them all and persists.
#[tokio::test]
async fn put_changes_a_subset_and_answers_all() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool);
    let mut expected = defaults();
    expected["velocity"] = json!(2.5);

    let changed = put_weights(&app, &token, &json!({"velocity": 2.5})).await;

    common::assert_answer(&changed, StatusCode::OK, "the owner's write token");
    assert_eq!(changed.json_value(), expected, "the full set comes back");
    let read = get_weights(&app, &token).await;
    common::assert_answer(&read, StatusCode::OK, "the following read");
    assert_eq!(read.json_value(), expected, "and the change is stored");
}

/// The content weight is stored and read back.
#[tokio::test]
async fn the_content_weight_round_trips() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool);
    let mut expected = defaults();
    expected["content"] = json!(2.5);

    let changed = put_weights(&app, &token, &json!({"content": 2.5})).await;

    common::assert_answer(&changed, StatusCode::OK, "the owner's write token");
    assert_eq!(changed.json_value(), expected, "the full set comes back");
    let read = get_weights(&app, &token).await;
    assert_eq!(read.json_value(), expected, "and the change is stored");
}

/// A content weight above three is refused.
#[tokio::test]
async fn a_content_weight_out_of_range_is_422() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool);

    let response = put_weights(&app, &token, &json!({"content": 3.5})).await;

    common::assert_answer(
        &response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a content weight above three",
    );
    assert_eq!(
        response.json_value(),
        json!({"error": "content must be between 0.0 and 3.0"}),
        "the refusal names the field and its range"
    );
}

/// The visual weight is stored and read back.
#[tokio::test]
async fn the_visual_weight_round_trips() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool);
    let mut expected = defaults();
    expected["visual"] = json!(2.5);

    let changed = put_weights(&app, &token, &json!({"visual": 2.5})).await;

    common::assert_answer(&changed, StatusCode::OK, "the owner's write token");
    assert_eq!(changed.json_value(), expected, "the full set comes back");
    let read = get_weights(&app, &token).await;
    assert_eq!(read.json_value(), expected, "and the change is stored");
}

/// A visual weight above three is refused.
#[tokio::test]
async fn a_visual_weight_out_of_range_is_422() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool);

    let response = put_weights(&app, &token, &json!({"visual": 3.5})).await;

    common::assert_answer(
        &response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a visual weight above three",
    );
    assert_eq!(
        response.json_value(),
        json!({"error": "visual must be between 0.0 and 3.0"}),
        "the refusal names the field and its range"
    );
}

/// A value outside its range is refused and nothing is stored.
#[tokio::test]
async fn put_out_of_range_is_422() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool);

    let response = put_weights(&app, &token, &json!({"exploration": 0.9})).await;

    common::assert_answer(
        &response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "an exploration above one half",
    );
    assert_eq!(
        response.json_value(),
        json!({"error": "exploration must be between 0.0 and 0.5"}),
        "the refusal names the field and its range"
    );
    let read = get_weights(&app, &token).await;
    assert_eq!(read.json_value(), defaults(), "nothing was stored");
}

/// A value that is not a number is refused.
#[tokio::test]
async fn a_non_numeric_value_is_422() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool);

    let response = put_weights(&app, &token, &json!({"affinity": "lots"})).await;

    common::assert_answer(
        &response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a word for a weight",
    );
}

/// Both verbs need a token.
#[tokio::test]
async fn no_token_is_401() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());

    let read = common::TestRequest::get(ROUTE).send(&app).await;
    let write = common::TestRequest::put(ROUTE)
        .json(&json!({"velocity": 2.0}))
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

    let read = get_weights(&app, &token).await;
    let write = put_weights(&app, &token, &json!({"velocity": 2.0})).await;

    common::assert_answer(&read, StatusCode::FORBIDDEN, "a statuses token reading");
    common::assert_answer(&write, StatusCode::FORBIDDEN, "a statuses token writing");
}

/// One user's change leaves another's weights alone.
#[tokio::test]
async fn weights_are_per_user() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let bob = common::create_local_user(&pool, "bob").await;
    let alice_token = common::create_app_and_token(&pool, &alice, "read write").await;
    let bob_token = common::create_app_and_token(&pool, &bob, "read write").await;
    let app = common::test_app(pool);

    let changed = put_weights(&app, &bob_token, &json!({"affinity": 3.0})).await;

    common::assert_answer(&changed, StatusCode::OK, "bob's own write");
    let read = get_weights(&app, &alice_token).await;
    common::assert_answer(&read, StatusCode::OK, "alice's read");
    assert_eq!(read.json_value(), defaults(), "alice keeps the defaults");
}
