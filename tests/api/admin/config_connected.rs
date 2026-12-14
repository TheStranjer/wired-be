//! The `:wired/:connected` admin-config key over HTTP: the mode and switches an
//! admin reads back, the 422 of bad ones, the refusals of everyone else and
//! the jobs a change of the mode queues.

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;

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

/// One `:connected` upsert of the `text_embeddings` switch.
fn switch_item(value: &Value) -> Value {
    json!([{
        "group": ":wired",
        "key": ":connected",
        "value": [{"tuple": [":text_embeddings", value]}],
    }])
}

/// The effective `subkey` value `GET /config` answers for `token`.
async fn effective(app: &Router, token: &str, subkey: &str) -> Value {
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
    tuple_value(&entry["value"], subkey)
        .expect("the subkey answers")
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
        effective(&app, &token, ":mode").await,
        json!("passive"),
        "the default"
    );

    let posted = post_configs(&app, &token, mode_item("crawl")).await;
    common::assert_answer(&posted, StatusCode::OK, "the write");

    assert_eq!(
        effective(&app, &token, ":mode").await,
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

/// The embedding switches are off until an admin stores one, which reads back.
#[tokio::test]
async fn an_admin_can_switch_text_embeddings_on() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "embedstore").await;
    assert_eq!(
        effective(&app, &token, ":text_embeddings").await,
        json!(false),
        "the default"
    );

    let posted = post_configs(&app, &token, switch_item(&json!(true))).await;
    common::assert_answer(&posted, StatusCode::OK, "the write");

    assert_eq!(
        effective(&app, &token, ":text_embeddings").await,
        json!(true),
        "the row wins"
    );
    assert_eq!(
        effective(&app, &token, ":image_embeddings").await,
        json!(false),
        "the other switch stays off"
    );
}

/// Learned ranking is off until an admin stores it, which reads back.
#[tokio::test]
async fn an_admin_can_switch_learned_ranking_on() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "learnstore").await;
    assert_eq!(
        effective(&app, &token, ":learned_ranking").await,
        json!(false),
        "the default"
    );

    let posted = post_configs(
        &app,
        &token,
        json!([{
            "group": ":wired",
            "key": ":connected",
            "value": [{"tuple": [":learned_ranking", true]}],
        }]),
    )
    .await;
    common::assert_answer(&posted, StatusCode::OK, "the write");

    assert_eq!(
        effective(&app, &token, ":learned_ranking").await,
        json!(true),
        "the row wins"
    );
}

/// A switch that is not a boolean is a 422.
#[tokio::test]
async fn a_non_boolean_switch_is_422() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "embedbad").await;

    let refused = post_configs(&app, &token, switch_item(&json!("yes"))).await;

    common::assert_answer(&refused, StatusCode::UNPROCESSABLE_ENTITY, "not a boolean");
    common::assert_error(
        &refused,
        "text_embeddings must be a boolean",
        "the switch is named",
    );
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

/// Every queued Connected job's kind and args, by kind.
async fn connected_jobs(pool: &PgPool) -> Vec<(String, Value)> {
    sqlx::query_as("SELECT kind, args FROM jobs WHERE queue = 'connected' ORDER BY kind")
        .fetch_all(pool)
        .await
        .expect("the jobs read")
}

/// Turning the mode off queues the cleanup of the passive default.
#[tokio::test]
async fn switching_the_mode_off_queues_a_cleanup() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "modeoff").await;

    let posted = post_configs(&app, &token, mode_item("off")).await;
    common::assert_answer(&posted, StatusCode::OK, "the write");

    assert_eq!(
        connected_jobs(&pool).await,
        vec![(
            "connected.mode_cleanup".to_owned(),
            json!({"from": "passive", "to": "off"}),
        )]
    );
}

/// Turning the mode back on from off queues the backfill.
#[tokio::test]
async fn switching_the_mode_on_queues_a_backfill() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "modeon").await;
    let off = post_configs(&app, &token, mode_item("off")).await;
    common::assert_answer(&off, StatusCode::OK, "off");

    let on = post_configs(&app, &token, mode_item("passive")).await;
    common::assert_answer(&on, StatusCode::OK, "back on");

    let kinds: Vec<String> = connected_jobs(&pool)
        .await
        .into_iter()
        .map(|(kind, _args)| kind)
        .collect();
    assert_eq!(kinds, ["connected.backfill", "connected.mode_cleanup"]);
}

/// Deleting a stored crawl mode lowers it to the default, which cleans up.
#[tokio::test]
async fn deleting_a_crawl_mode_queues_a_cleanup() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "modedelete").await;
    let crawl = post_configs(&app, &token, mode_item("crawl")).await;
    common::assert_answer(&crawl, StatusCode::OK, "crawl");
    let seed = ("connected.seed_peers".to_owned(), json!({}));
    assert_eq!(
        connected_jobs(&pool).await,
        vec![seed.clone()],
        "raising to crawl queues a seed"
    );

    let deleted = post_configs(
        &app,
        &token,
        json!([{"group": ":wired", "key": ":connected", "delete": true}]),
    )
    .await;
    common::assert_answer(&deleted, StatusCode::OK, "the delete");

    assert_eq!(
        connected_jobs(&pool).await,
        vec![
            (
                "connected.mode_cleanup".to_owned(),
                json!({"from": "crawl", "to": "passive"}),
            ),
            seed,
        ]
    );
}

/// A change of another key, or of another `:connected` subkey, queues nothing.
#[tokio::test]
async fn changes_that_keep_the_mode_queue_nothing() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "modekeep").await;

    let instance = post_configs(
        &app,
        &token,
        json!([{
            "group": ":pleroma",
            "key": ":instance",
            "value": [{"tuple": [":name", "Wired"]}],
        }]),
    )
    .await;
    common::assert_answer(&instance, StatusCode::OK, "the instance write");
    let switched = post_configs(&app, &token, switch_item(&json!(true))).await;
    common::assert_answer(&switched, StatusCode::OK, "the switch write");

    assert_eq!(connected_jobs(&pool).await, vec![]);
}
