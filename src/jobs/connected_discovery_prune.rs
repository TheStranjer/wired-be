//! The `connected.discovery_prune` job: drops discovery-only posts past the rank window.
//!
//! A post a Connected background fetch pulled, and nothing local ever touched,
//! is of no use once it is 48 hours past its discovery: it has left the rank
//! window, and affinity names no status. Every local touch clears
//! `statuses.discovery_only` for good, so a post anybody interacted with is
//! never deleted here.
//!
//! The delete is a local removal of a remote mirror: nothing is federated and
//! no tombstone is left, so a post that later arrives for a real reason is
//! ingested afresh. Runs on [`QUEUE_CONNECTED`](super::QUEUE_CONNECTED) and
//! yields between batches under load.

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use tracing::debug;

use super::{AttemptInfo, HandlerFuture, JobErrorExt as _};
use crate::{
    error::AppResult,
    models::media_proxy_cache,
    services::{connected::load::should_yield, runtime_config::connected_settings},
    state::AppState,
};

/// The job kind (hourly).
pub const KIND_DISCOVERY_PRUNE: &str = "connected.discovery_prune";
/// Posts one batch deletes at most.
pub const DISCOVERY_PRUNE_BATCH: i64 = 200;

/// Deletes up to `$1` posts discovered before `$2`, answering their count and media URLs.
///
/// Rows referring to a deleted status go by its foreign keys. The counters of
/// the authors and of the surviving reply, reblog and quote targets step down
/// as in the bulk soft delete. `gone` re-checks the flag, for a clear that
/// landed after `doomed` was read.
const BATCH_SQL: &str = "WITH doomed AS (
    SELECT id FROM statuses s
     WHERE s.discovery_only
       AND s.local = false
       AND s.discovered_at < $2
     ORDER BY s.discovered_at
     LIMIT $1
       FOR UPDATE SKIP LOCKED
), media AS (
    SELECT remote_url AS url FROM media_attachments
     WHERE status_id IN (SELECT id FROM doomed) AND remote_url IS NOT NULL
    UNION
    SELECT preview_url FROM media_attachments
     WHERE status_id IN (SELECT id FROM doomed) AND preview_url IS NOT NULL
), gone AS (
    DELETE FROM statuses
     WHERE id IN (SELECT id FROM doomed) AND discovery_only
    RETURNING id, user_id, in_reply_to_id, reblog_of_id, quote_of_id
), authors AS (
    UPDATE users u SET statuses_count = GREATEST(0, u.statuses_count - g.n)
      FROM (SELECT user_id, count(*)::int AS n FROM gone GROUP BY user_id) g
     WHERE u.id = g.user_id
), targets AS (
    SELECT id, sum(replies)::int AS replies, sum(reblogs)::int AS reblogs,
           sum(quotes)::int AS quotes
      FROM (SELECT in_reply_to_id AS id, 1 AS replies, 0 AS reblogs, 0 AS quotes
              FROM gone WHERE in_reply_to_id IS NOT NULL
            UNION ALL
            SELECT reblog_of_id, 0, 1, 0 FROM gone WHERE reblog_of_id IS NOT NULL
            UNION ALL
            SELECT quote_of_id, 0, 0, 1 FROM gone WHERE quote_of_id IS NOT NULL) links
     GROUP BY id
), stepped AS (
    UPDATE statuses s
       SET replies_count = GREATEST(0, s.replies_count - t.replies),
           reblogs_count = GREATEST(0, s.reblogs_count - t.reblogs),
           quotes_count = GREATEST(0, s.quotes_count - t.quotes)
      FROM targets t
     WHERE s.id = t.id AND s.id NOT IN (SELECT id FROM gone)
)
SELECT (SELECT count(*) FROM gone), COALESCE((SELECT array_agg(url) FROM media), '{}')";

/// The registry handler for [`KIND_DISCOVERY_PRUNE`].
pub fn handle_discovery_prune(
    state: AppState,
    _attempt: AttemptInfo,
    _args: Value,
) -> HandlerFuture {
    Box::pin(async move {
        prune_discovery(&state)
            .await
            .map(drop)
            .job_retry("connected discovery prune")
    })
}

/// Deletes the expired untouched discovery posts and answers how many.
///
/// A post expires 48 hours after its discovery. Runs batch by batch until none
/// is left or the server is busy. Outside crawl mode it deletes nothing;
/// leftovers from an earlier crawl are cleaned up when the mode is lowered.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn prune_discovery(state: &AppState) -> AppResult<u64> {
    prune_discovery_in_batches(state, DISCOVERY_PRUNE_BATCH).await
}

/// [`prune_discovery`] with at most `batch` posts per delete statement.
pub(crate) async fn prune_discovery_in_batches(state: &AppState, batch: i64) -> AppResult<u64> {
    if !connected_settings(&state.db).await?.mode.crawls() {
        return Ok(0);
    }
    let cutoff = Utc::now() - TimeDelta::hours(48);
    let (total, _busy) = delete_discovered_before(state, cutoff, batch).await?;
    Ok(total)
}

/// Deletes the untouched discovery posts discovered before `cutoff`, in batches.
///
/// Answers how many went, and whether it stopped early because the server was
/// busy. It does not look at the Connected mode: that is the caller's check.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub(crate) async fn delete_discovered_before(
    state: &AppState,
    cutoff: DateTime<Utc>,
    batch: i64,
) -> AppResult<(u64, bool)> {
    let full = u64::try_from(batch).unwrap_or(u64::MAX);
    let mut total = 0_u64;
    while !should_yield(state, "discovery_prune").await {
        let (count, urls) = sqlx::query_as::<_, (i64, Vec<String>)>(BATCH_SQL)
            .bind(batch)
            .bind(cutoff)
            .fetch_one(&state.db)
            .await?;
        let forgotten = media_proxy_cache::remove(&state.db, &urls).await?;
        let deleted = u64::try_from(count).unwrap_or(0);
        debug!(deleted, forgotten, "connected discovery prune batch");
        total = total.saturating_add(deleted);
        if deleted < full {
            return Ok((total, false));
        }
    }
    Ok((total, true))
}

#[cfg(test)]
mod tests;
