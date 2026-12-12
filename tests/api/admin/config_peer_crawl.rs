//! The `:wired/:peer_crawl` admin-config key (WBE-1183) over HTTP: the
//! write an admin reads back, the 422 of a value outside its range, its
//! documentation and the moderator's refusal.

use axum::http::StatusCode;
use serde_json::{Value, json};

use super::config_writes::{CONFIG, CONFIG_DESCRIPTIONS, config_admin, post_configs, tuple_value};
use super::support::{NOT_ADMIN, moderator};
use crate::common::{self, TestRequest};

/// One `:peer_crawl` upsert of the single subkey `name`.
fn peer_crawl_item(name: &str, value: &Value) -> Value {
    json!([{
        "group": ":wired",
        "key": ":peer_crawl",
        "value": [{"tuple": [name, value]}],
    }])
}

/// A stored budget reads back as the row and, over the defaults, as the
/// effective value.
#[tokio::test]
async fn an_admin_can_store_peer_crawl() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "crawlstore").await;

    let posted = post_configs(&app, &token, peer_crawl_item(":hourly_budget", &json!(60))).await;
    common::assert_answer(&posted, StatusCode::OK, "the write");

    let rows = TestRequest::get(&format!("{CONFIG}?only_db=true"))
        .bearer(&token)
        .send(&app)
        .await
        .json_value();
    assert_eq!(rows["configs"][0]["group"], ":wired", "Wired's group");
    assert_eq!(rows["configs"][0]["key"], ":peer_crawl", "the key");
    assert_eq!(
        rows["configs"][0]["value"],
        json!([{"tuple": [":hourly_budget", 60]}]),
        "the stored subkey"
    );

    let view = TestRequest::get(CONFIG)
        .bearer(&token)
        .send(&app)
        .await
        .json_value();
    let entry = view["configs"]
        .as_array()
        .expect("the entries")
        .iter()
        .find(|entry| entry["key"] == json!(":peer_crawl"))
        .expect("the key answers");
    assert_eq!(
        tuple_value(&entry["value"], ":hourly_budget"),
        Some(&json!(60)),
        "the row wins"
    );
    assert_eq!(
        tuple_value(&entry["value"], ":frontier_cap"),
        Some(&json!(5000)),
        "an unstored subkey keeps its default"
    );
    assert_eq!(entry["db"], json!([":hourly_budget"]), "db names the row's");
}

/// A value outside its range is the 422 naming the rule, and nothing is
/// written.
#[tokio::test]
async fn an_out_of_range_value_is_422() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "crawlrange").await;

    let refused = post_configs(
        &app,
        &token,
        peer_crawl_item(":hourly_budget", &json!(10_001)),
    )
    .await;
    common::assert_answer(&refused, StatusCode::UNPROCESSABLE_ENTITY, "too large");
    common::assert_error(
        &refused,
        "hourly_budget must be an integer between 0 and 10000",
        "the rule is named",
    );
    let rows = TestRequest::get(&format!("{CONFIG}?only_db=true"))
        .bearer(&token)
        .send(&app)
        .await;
    assert_eq!(rows.json_value()["configs"], json!([]), "nothing written");
}

/// The descriptions payload documents the six children with their types.
#[tokio::test]
async fn descriptions_document_peer_crawl() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let token = config_admin(&pool, "crawldocs").await;

    let page = TestRequest::get(CONFIG_DESCRIPTIONS)
        .bearer(&token)
        .send(&app)
        .await;
    common::assert_answer(&page, StatusCode::OK, "the descriptions payload");
    let body = page.json_value();
    let entry = body
        .as_array()
        .expect("the descriptions")
        .iter()
        .find(|entry| entry["key"] == json!(":peer_crawl"))
        .expect("the key is documented");
    assert_eq!(entry["group"], ":wired", "Wired's group");
    assert_eq!(entry["type"], "group", "a documented container");
    let children: Vec<(&str, &str)> = entry["children"]
        .as_array()
        .expect("the children")
        .iter()
        .map(|child| {
            (
                child["key"].as_str().expect("a key"),
                child["type"].as_str().expect("a type"),
            )
        })
        .collect();
    assert_eq!(
        children,
        vec![
            ("enabled", "boolean"),
            ("hourly_budget", "integer"),
            ("frontier_cap", "integer"),
            ("trend_fetch_top_n", "integer"),
            ("refresh_hourly_budget", "integer"),
            ("refresh_sample_ratio", "float"),
        ],
        "the six settings and their types"
    );
}

/// A moderator holding the write scope is refused the role.
#[tokio::test]
async fn a_moderator_cannot_write_it() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let (_, token) = moderator(&pool, "crawlmod", "admin:write:config").await;

    let refused = post_configs(&app, &token, peer_crawl_item(":enabled", &json!(false))).await;
    common::assert_answer(&refused, StatusCode::FORBIDDEN, "a moderator");
    common::assert_error(&refused, NOT_ADMIN, "the role is named");
}
