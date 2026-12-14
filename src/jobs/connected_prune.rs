//! The `connected.prune` job: drops the Connected tables' expired rows.
//!
//! Runs on [`QUEUE_CONNECTED`](super::QUEUE_CONNECTED), one delete at a time,
//! and yields between them under load. It first drops the served log's old
//! rows, then works through the other tables in bounded batches. It deletes
//! rows of the Connected feed's own tables only, never a status, so a post
//! anybody interacted with is untouched here.

use serde_json::Value;
use sqlx::PgPool;
use tracing::debug;

use super::{AttemptInfo, HandlerFuture, JobErrorExt as _};
use crate::{
    error::AppResult, models::connected_served, services::connected::load::should_yield,
    state::AppState,
};

/// The job kind.
pub const KIND_PRUNE: &str = "connected.prune";
/// Rows one delete statement removes at most.
pub const PRUNE_BATCH: i64 = 5000;

/// Each prune in the order it runs, as its name and its delete of up to `$1` rows.
///
/// A show-less row older than 48 hours names a post that has left the rank
/// window, so dropping it cannot bring the post back. The embeddings go after
/// the rank rows, so a post that just left the window loses its vector in the
/// same run unless a local user engaged with it in the last 30 days.
const PRUNES: [(&str, &str); 7] = [
    (
        "rank",
        "DELETE FROM post_rank_base WHERE status_id IN (
    SELECT status_id FROM post_rank_base
     WHERE posted_at < now() - interval '48 hours' LIMIT $1)",
    ),
    (
        "show_less",
        "DELETE FROM connected_show_less WHERE (viewer_id, status_id) IN (
    SELECT viewer_id, status_id FROM connected_show_less
     WHERE created_at < now() - interval '48 hours' LIMIT $1)",
    ),
    (
        "snapshots",
        "DELETE FROM connected_snapshots WHERE token IN (
    SELECT token FROM connected_snapshots
     WHERE created_at < now() - interval '15 minutes' LIMIT $1)",
    ),
    (
        "discoveries",
        "DELETE FROM connected_discoveries WHERE (follower_id, followee_id) IN (
    SELECT follower_id, followee_id FROM connected_discoveries
     WHERE followed_at < now() - interval '30 days' LIMIT $1)",
    ),
    (
        "author_affinity",
        "DELETE FROM viewer_author_affinity WHERE (viewer_id, author_id, day) IN (
    SELECT viewer_id, author_id, day FROM viewer_author_affinity
     WHERE day <= current_date - 90 LIMIT $1)",
    ),
    (
        "tag_affinity",
        "DELETE FROM viewer_tag_affinity WHERE (viewer_id, hashtag_id, day) IN (
    SELECT viewer_id, hashtag_id, day FROM viewer_tag_affinity
     WHERE day <= current_date - 90 LIMIT $1)",
    ),
    (
        "embeddings",
        "WITH stale AS (
    SELECT e.status_id, e.kind FROM status_embeddings e
     WHERE NOT EXISTS (SELECT 1 FROM post_rank_base r WHERE r.status_id = e.status_id)
       AND NOT EXISTS (SELECT 1 FROM favourites f JOIN users u ON u.id = f.user_id
            WHERE f.status_id = e.status_id AND u.domain IS NULL
              AND f.inserted_at > now() - interval '30 days')
       AND NOT EXISTS (SELECT 1 FROM statuses s JOIN users u ON u.id = s.user_id
            WHERE s.reblog_of_id = e.status_id AND u.domain IS NULL
              AND s.inserted_at > now() - interval '30 days')
       AND NOT EXISTS (SELECT 1 FROM statuses s JOIN users u ON u.id = s.user_id
            WHERE s.in_reply_to_id = e.status_id AND u.domain IS NULL
              AND s.inserted_at > now() - interval '30 days')
     LIMIT $1)
DELETE FROM status_embeddings WHERE (status_id, kind) IN (SELECT status_id, kind FROM stale)",
    ),
];

/// The registry handler for [`KIND_PRUNE`].
pub fn handle_prune(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move { prune(&state).await.map(drop).job_retry("connected prune") })
}

/// Runs every prune in order, batch by batch, and answers the rows deleted.
///
/// Stops early, successfully, when the server is busy.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn prune(state: &AppState) -> AppResult<u64> {
    prune_in_batches(state, PRUNE_BATCH).await
}

/// [`prune`] with at most `batch` rows per delete statement.
pub(crate) async fn prune_in_batches(state: &AppState, batch: i64) -> AppResult<u64> {
    let full = u64::try_from(batch).unwrap_or(u64::MAX);
    let mut total = prune_served(state).await?;
    for (name, sql) in PRUNES {
        loop {
            if should_yield(state, name).await {
                return Ok(total);
            }
            let deleted = delete_batch(&state.db, name, sql, batch).await?;
            total = total.saturating_add(deleted);
            if deleted < full {
                break;
            }
        }
    }
    Ok(total)
}

/// Drops the served log's expired rows, unless the server is busy.
async fn prune_served(state: &AppState) -> AppResult<u64> {
    if should_yield(state, "served").await {
        return Ok(0);
    }
    let deleted = connected_served::prune(&state.db).await?;
    debug!(name = "served", deleted, "connected prune batch");
    Ok(deleted)
}

/// Runs one delete of the prune `name` and answers the rows it removed.
async fn delete_batch(pool: &PgPool, name: &str, sql: &'static str, batch: i64) -> AppResult<u64> {
    let deleted = sqlx::query(sql)
        .bind(batch)
        .execute(pool)
        .await?
        .rows_affected();
    debug!(name, deleted, "connected prune batch");
    Ok(deleted)
}

#[cfg(test)]
mod discovery_tests;
#[cfg(test)]
mod tests;
