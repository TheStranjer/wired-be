//! The Connected feature flags of the instance documents over HTTP.

use serde_json::{Value, json};
use sqlx::PgPool;

use super::support::get_instance;
use crate::common;

/// The flags the stored Connected mode decides, beside the one it does not.
const CONNECTED_FLAGS: [&str; 4] = [
    "wired:connected_settings",
    "wired:peer_crawl",
    "wired:connected_timeline",
    "wired:trends",
];

/// The [`CONNECTED_FLAGS`] that `document` advertises, in its own order.
fn connected_flags(document: &Value) -> Vec<&str> {
    document["pleroma"]["metadata"]["features"]
        .as_array()
        .expect("a feature list")
        .iter()
        .filter_map(Value::as_str)
        .filter(|feature| CONNECTED_FLAGS.contains(feature))
        .collect()
}

/// Stores `mode` as the `:wired` `:connected` entry.
async fn set_mode(pool: &PgPool, mode: &str) {
    wired_be::services::runtime_config::write(pool, ":wired", ":connected", &json!({"mode": mode}))
        .await
        .expect("the connected entry writes");
}

/// With nothing stored the instance is passive: no peer crawl.
#[tokio::test]
async fn the_default_mode_advertises_the_timeline_and_trends() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());
    let document = get_instance(&app).await;
    assert_eq!(
        connected_flags(&document),
        [
            "wired:connected_settings",
            "wired:connected_timeline",
            "wired:trends",
        ]
    );
}

/// Off leaves only the settings flag, and crawl adds the peer crawl, on both
/// instance documents.
#[tokio::test]
async fn both_documents_follow_the_stored_mode() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    for (mode, flags) in [
        ("off", &["wired:connected_settings"][..]),
        ("crawl", &CONNECTED_FLAGS[..]),
    ] {
        set_mode(&pool, mode).await;
        assert_eq!(
            connected_flags(&get_instance(&app).await),
            flags,
            "v1 while {mode}"
        );
        let v2 = common::TestRequest::get("/api/v2/instance")
            .send(&app)
            .await
            .json_value();
        assert_eq!(connected_flags(&v2), flags, "v2 while {mode}");
    }
}
