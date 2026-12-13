//! The `connected.mode_cleanup` job: drops what a higher Connected mode left behind.
//!
//! Enqueued when the `:connected` mode is lowered. Leaving `crawl` deletes
//! every untouched discovery post, whatever its age; going to `off` also
//! empties the ranking tables. It runs once on [`QUEUE_CONNECTED`] and, when
//! the server is busy, queues itself again for later.
//!
//! The migration `enqueue_connected_mode_cleanup` also inserts one job of
//! [`KIND_MODE_CLEANUP`] by name, so the kind's name must never change.

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::info;

use super::{
    AttemptInfo, HandlerFuture, JobError, JobErrorExt as _, QUEUE_CONNECTED,
    connected_discovery_prune::{DISCOVERY_PRUNE_BATCH, delete_discovered_before},
    parse_args,
};
use crate::{
    error::AppResult,
    models::job::{NewJob, enqueue},
    services::runtime_config::ConnectedMode,
    state::AppState,
};

/// The job kind of the cleanup that follows a lowered Connected mode.
pub const KIND_MODE_CLEANUP: &str = "connected.mode_cleanup";

/// Seconds a cleanup that found the server busy waits, and its unique-key bucket.
const RETRY_SECS: i64 = 300;

/// The attempt budget of a cleanup.
const MAX_ATTEMPTS: i32 = 3;

/// Empties every ranking table and the served log; no other table has a foreign key into them.
const CLEAR_RANKING_SQL: &str = "TRUNCATE post_rank_base, viewer_author_affinity,
    viewer_tag_affinity, connected_snapshots, connected_show_less, viewer_interest_profiles,
    connected_served";

/// What the cleanup was enqueued for.
#[derive(Debug, Deserialize, Serialize)]
pub struct CleanupArgs {
    /// The mode before the change (`"off"`, `"passive"`, `"crawl"`).
    pub from: String,
    /// The mode after it.
    pub to: String,
}

/// The registry handler for [`KIND_MODE_CLEANUP`].
pub fn handle_mode_cleanup(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        let CleanupArgs { from, to } = parse_args(&args, KIND_MODE_CLEANUP)?;
        let from = mode_named(&from)?;
        let to = mode_named(&to)?;
        clean_up(&state, from, to)
            .await
            .job_retry("connected mode cleanup")
    })
}

/// Queues the cleanup for a change of the mode `from` one `to` another.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn enqueue_mode_cleanup(
    pool: &PgPool,
    from: ConnectedMode,
    to: ConnectedMode,
) -> AppResult<()> {
    let key = format!("{KIND_MODE_CLEANUP}:{}:{}", from.name(), to.name());
    enqueue(pool, cleanup_job(from, to, None, &key))
        .await
        .map(drop)
}

/// The mode `name` names; an unknown one discards the job.
fn mode_named(name: &str) -> Result<ConnectedMode, JobError> {
    ConnectedMode::parse(name).ok_or_else(|| {
        JobError::Discard(format!(
            "{KIND_MODE_CLEANUP} job names an unknown mode {name}"
        ))
    })
}

/// Removes what the mode `from` produced and the mode `to` does not keep.
///
/// Does nothing unless `to` is lower than `from`.
async fn clean_up(state: &AppState, from: ConnectedMode, to: ConnectedMode) -> AppResult<()> {
    if to >= from {
        return Ok(());
    }
    let deleted = if from.crawls() && !to.crawls() {
        let (count, busy) =
            delete_discovered_before(state, Utc::now(), DISCOVERY_PRUNE_BATCH).await?;
        if busy {
            return requeue(&state.db, from, to).await;
        }
        count
    } else {
        0
    };
    if !to.is_on() {
        sqlx::query(CLEAR_RANKING_SQL)
            .execute(&state.db)
            .await
            .map(drop)?;
    }
    info!(
        from = from.name(),
        to = to.name(),
        deleted,
        "connected mode cleanup"
    );
    Ok(())
}

/// Queues the same cleanup again, [`RETRY_SECS`] from now.
///
/// The key carries the time bucket, so the job still running does not hold it.
async fn requeue(pool: &PgPool, from: ConnectedMode, to: ConnectedMode) -> AppResult<()> {
    let now = Utc::now();
    let bucket = now.timestamp().div_euclid(RETRY_SECS);
    let key = format!("{KIND_MODE_CLEANUP}:{}:{}:{bucket}", from.name(), to.name());
    let run_at = now + TimeDelta::seconds(RETRY_SECS);
    enqueue(pool, cleanup_job(from, to, Some(run_at), &key))
        .await
        .map(drop)
}

/// The queue row of one cleanup.
fn cleanup_job(
    from: ConnectedMode,
    to: ConnectedMode,
    run_at: Option<DateTime<Utc>>,
    key: &str,
) -> NewJob<'_> {
    NewJob {
        queue: QUEUE_CONNECTED,
        kind: KIND_MODE_CLEANUP,
        args: json!({"from": from.name(), "to": to.name()}),
        run_at,
        max_attempts: Some(MAX_ATTEMPTS),
        unique_key: Some(key),
    }
}

#[cfg(test)]
mod tests;
