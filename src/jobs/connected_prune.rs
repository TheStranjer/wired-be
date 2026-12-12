//! The `connected.prune` job: drops the Connected tables' expired rows.
//!
//! Runs on [`QUEUE_CONNECTED`](super::QUEUE_CONNECTED), one bounded delete at a
//! time, and yields between batches under load. It deletes rows of the
//! Connected feed's own tables only, never a status, so a post anybody
//! interacted with is untouched here.

use serde_json::Value;
use sqlx::PgPool;
use tracing::debug;

use super::{AttemptInfo, HandlerFuture, JobErrorExt as _};
use crate::{error::AppResult, services::connected::load::should_yield, state::AppState};

/// The job kind.
pub const KIND_PRUNE: &str = "connected.prune";
/// Rows one delete statement removes at most.
pub const PRUNE_BATCH: i64 = 5000;

/// Each prune in the order it runs, as its name and its delete of up to `$1` rows.
///
/// A show-less row older than 48 hours names a post that has left the rank
/// window, so dropping it cannot bring the post back.
const PRUNES: [(&str, &str); 5] = [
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
    let mut total = 0_u64;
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
mod tests;
