//! The data move of `20261213175754_enqueue_connected_mode_cleanup.sql`: an
//! upgraded instance queues one cleanup of what crawling by default pulled.

use serde_json::{Value, json};

use crate::{
    services::{
        config_registry::{GROUP_WIRED, KEY_CONNECTED},
        runtime_config::RuntimeConfig,
    },
    test_support::app_state,
};

/// The migration's own SQL.
const MIGRATION_SQL: &str =
    include_str!("../../../migrations/20261213175754_enqueue_connected_mode_cleanup.sql");

/// One queued job's `(queue, kind, args, state, max_attempts, unique_key)`.
type QueuedJob = (String, String, Value, String, i32, Option<String>);

/// The jobs the migration queues on an instance that stored `mode`, if any.
async fn queued_for(mode: Option<&str>) -> Vec<QueuedJob> {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    if let Some(mode) = mode {
        let state = app_state(&pool);
        let _stored = RuntimeConfig::new(&pool, &state.config)
            .set(
                GROUP_WIRED,
                KEY_CONNECTED,
                &json!([{"tuple": [":mode", mode]}]),
            )
            .await
            .expect("the mode stores");
    }
    let _migrated = sqlx::raw_sql(MIGRATION_SQL)
        .execute(&pool)
        .await
        .expect("the migration runs");
    sqlx::query_as("SELECT queue, kind, args, state, max_attempts, unique_key FROM jobs")
        .fetch_all(&pool)
        .await
        .expect("the jobs read")
}

/// The single cleanup job an upgrade queues.
fn cleanup_job() -> Vec<QueuedJob> {
    vec![(
        "connected".to_owned(),
        "connected.mode_cleanup".to_owned(),
        json!({"from": "crawl", "to": "passive"}),
        "available".to_owned(),
        3,
        Some("connected.mode_cleanup:crawl:passive".to_owned()),
    )]
}

/// Unless the admin chose crawl, the upgrade cleans up once.
#[tokio::test]
async fn an_instance_not_set_to_crawl_queues_a_cleanup() {
    for mode in [None, Some("passive"), Some("off")] {
        assert_eq!(queued_for(mode).await, cleanup_job(), "{mode:?}");
    }
}

/// A stored crawl mode keeps what the crawl pulled.
#[tokio::test]
async fn a_crawling_instance_queues_nothing() {
    assert_eq!(queued_for(Some("crawl")).await, vec![]);
}
