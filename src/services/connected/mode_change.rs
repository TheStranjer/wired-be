//! What a change of the Connected mode by an admin sets in motion.
//!
//! Lowering the mode queues the cleanup of what the higher one produced;
//! switching it on from `off` queues the backfill of the ranking rows;
//! switching to `crawl` queues a seed of the crawl frontier.

use sqlx::PgPool;

use crate::{
    error::AppResult,
    jobs::{
        connected_backfill::enqueue_backfill, connected_crawl::enqueue_seed,
        connected_mode_cleanup::enqueue_mode_cleanup,
    },
    services::runtime_config::ConnectedMode,
};

/// Enqueues what a change of the Connected mode from `before` to `after` needs.
///
/// A switch to crawl queues a frontier seed, so crawling need not wait for the
/// daily one.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub(crate) async fn follow_mode_change(
    pool: &PgPool,
    before: ConnectedMode,
    after: ConnectedMode,
) -> AppResult<()> {
    if after < before {
        enqueue_mode_cleanup(pool, before, after).await?;
    }
    if before == ConnectedMode::Off && after.is_on() {
        enqueue_backfill(pool).await?;
    }
    if after.crawls() && !before.crawls() {
        enqueue_seed(pool).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    /// Every job's kind and args after following one change on an empty queue.
    async fn jobs_after(before: ConnectedMode, after: ConnectedMode) -> Vec<(String, Value)> {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        follow_mode_change(&pool, before, after)
            .await
            .expect("the change is followed");
        sqlx::query_as("SELECT kind, args FROM jobs ORDER BY kind")
            .fetch_all(&pool)
            .await
            .expect("the jobs read")
    }

    /// The one cleanup job of a lowering `from` one mode `to` another.
    fn cleanup(from: &str, to: &str) -> Vec<(String, Value)> {
        vec![(
            "connected.mode_cleanup".to_owned(),
            json!({"from": from, "to": to}),
        )]
    }

    /// Leaving crawl cleans up and ranks nothing again.
    #[tokio::test]
    async fn leaving_crawl_enqueues_only_a_cleanup() {
        let jobs = jobs_after(ConnectedMode::Crawl, ConnectedMode::Passive).await;
        assert_eq!(jobs, cleanup("crawl", "passive"));
    }

    /// Switching off cleans up.
    #[tokio::test]
    async fn going_off_enqueues_a_cleanup() {
        let jobs = jobs_after(ConnectedMode::Passive, ConnectedMode::Off).await;
        assert_eq!(jobs, cleanup("passive", "off"));
    }

    /// Switching on from off to passive only backfills.
    #[tokio::test]
    async fn switching_on_to_passive_enqueues_only_a_backfill() {
        let jobs = jobs_after(ConnectedMode::Off, ConnectedMode::Passive).await;
        assert_eq!(jobs, vec![("connected.backfill".to_owned(), json!({}))]);
    }

    /// Switching on from off to crawl backfills and seeds the frontier.
    #[tokio::test]
    async fn switching_on_to_crawl_enqueues_a_backfill_and_a_seed() {
        let jobs = jobs_after(ConnectedMode::Off, ConnectedMode::Crawl).await;
        assert_eq!(
            jobs,
            vec![
                ("connected.backfill".to_owned(), json!({})),
                ("connected.seed_peers".to_owned(), json!({})),
            ]
        );
    }

    /// Raising passive to crawl seeds the frontier.
    #[tokio::test]
    async fn switching_to_crawl_from_passive_enqueues_a_seed() {
        let jobs = jobs_after(ConnectedMode::Passive, ConnectedMode::Crawl).await;
        assert_eq!(jobs, vec![("connected.seed_peers".to_owned(), json!({}))]);
    }

    /// Keeping a mode enqueues nothing.
    #[tokio::test]
    async fn other_changes_enqueue_nothing() {
        for (before, after) in [
            (ConnectedMode::Passive, ConnectedMode::Passive),
            (ConnectedMode::Crawl, ConnectedMode::Crawl),
        ] {
            let jobs = jobs_after(before, after).await;
            assert_eq!(jobs, vec![], "{} to {}", before.name(), after.name());
        }
    }
}
