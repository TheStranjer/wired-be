//! The `:wired/:connected` admin-config key over HTTP: the mode an admin
//! reads back, the 422 of an unknown one and the refusals of everyone else.

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};

use super::config_writes::{CONFIG, config_admin, post_configs, tuple_value};
use super::support::{NOT_ADMIN, moderator};
use crate::common::{self, TestRequest};

/// One `:connected` upsert of `mode`.
fn mode_item(mode: &str) -> Value {
    json!([{
        "group": ":wired",
        "key": ":connected",
        "value": [{"tuple": [":mode", mode]}],
    }])
}

/// The effective mode `GET /config` answers for `token`.
async fn effective_mode(app: &Router, token: &str) -> Value {
    let view = TestRequest::get(CONFIG)
        .bearer(token)
        .send(app)
        .await
        .json_value();
    let entry = view["configs"]
        .as_array()
        .expect("the entries")
        .iter()
        .find(|entry| entry["key"] == json!(":connected"))
        .expect("the key answers");
    tuple_value(&entry["value"], ":mode")
        .expect("the mode answers")
        .clone()
}

/// The mode is passive until an admin stores another, which reads back.
#[tokio::test]
async fn an_admin_can_store_the_mode() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "modestore").await;
    assert_eq!(
        effective_mode(&app, &token).await,
        json!("passive"),
        "the default"
    );

    let posted = post_configs(&app, &token, mode_item("crawl")).await;
    common::assert_answer(&posted, StatusCode::OK, "the write");

    assert_eq!(
        effective_mode(&app, &token).await,
        json!("crawl"),
        "the row wins"
    );
}

/// An unknown mode is the 422 naming the choices, and nothing is written.
#[tokio::test]
async fn an_unknown_mode_is_422() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "modebad").await;

    let refused = post_configs(&app, &token, mode_item("sometimes")).await;

    common::assert_answer(&refused, StatusCode::UNPROCESSABLE_ENTITY, "unknown mode");
    common::assert_error(
        &refused,
        "mode must be off, passive or crawl",
        "the choices are named",
    );
    let rows = TestRequest::get(&format!("{CONFIG}?only_db=true"))
        .bearer(&token)
        .send(&app)
        .await;
    assert_eq!(rows.json_value()["configs"], json!([]), "nothing written");
}

/// Nobody signed in, and a moderator holding the write scope, are refused.
#[tokio::test]
async fn only_an_admin_can_write_it() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let (_, token) = moderator(&pool, "modemod", "admin:write:config").await;

    let anonymous = TestRequest::post(CONFIG)
        .json(&json!({"configs": mode_item("crawl")}))
        .send(&app)
        .await;
    common::assert_answer(&anonymous, StatusCode::UNAUTHORIZED, "no token");
    let refused = post_configs(&app, &token, mode_item("crawl")).await;
    common::assert_answer(&refused, StatusCode::FORBIDDEN, "a moderator");
    common::assert_error(&refused, NOT_ADMIN, "the role is named");
}
