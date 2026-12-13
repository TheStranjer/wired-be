//! The `connected.backfill` job: ranks the posts of the rank window once.
//!
//! Nothing writes `post_rank_base` while the Connected mode is off, and rows
//! are otherwise written only when a post's counts change. After the mode is
//! switched on again, this job ranks the last 48 hours so the timeline and the
//! trends do not start empty. Affinity is not rebuilt: it was never recorded.
//!
//! Runs on [`QUEUE_CONNECTED`] and, under load, hands the rest to a delayed
//! continuation job.

use chrono::{TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::{debug, info};
use uuid::Uuid;

use super::{AttemptInfo, HandlerFuture, JobErrorExt as _, QUEUE_CONNECTED, parse_args};
use crate::{
    error::AppResult,
    models::{
        job::{self, NewJob},
        post_rank,
    },
    services::{connected::load::should_yield, runtime_config::connected_settings},
    state::AppState,
};

/// The job kind of the one-off ranking of the last 48 hours.
pub const KIND_BACKFILL: &str = "connected.backfill";
/// Statuses ranked per batch.
const BACKFILL_BATCH: i64 = 500;
/// How long a continuation waits for the load to pass, in minutes.
const CONTINUATION_DELAY_MINUTES: i64 = 2;
/// The attempt budget of a backfill job.
const BACKFILL_MAX_ATTEMPTS: i32 = 3;

/// The next `$2` status ids of the window after `$1`, oldest first.
///
/// Nothing else is filtered: [`post_rank::refresh`] decides eligibility.
const BATCH_SQL: &str = "SELECT id FROM statuses
 WHERE inserted_at > now() - interval '48 hours'
   AND ($1::uuid IS NULL OR id > $1)
 ORDER BY id
 LIMIT $2";

/// Where a backfill resumes.
#[derive(Debug, Default, Deserialize, Serialize)]
pub struct BackfillArgs {
    /// The last status id ranked by an earlier run, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after: Option<Uuid>,
}

/// The registry handler for [`KIND_BACKFILL`]: args [`BackfillArgs`].
pub fn handle_backfill(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        let BackfillArgs { after } = parse_args(&args, KIND_BACKFILL)?;
        backfill_in_batches(&state, after, BACKFILL_BATCH)
            .await
            .job_retry("connected backfill")
    })
}

/// Queues a backfill of the whole rank window.
///
/// While one is already waiting or running, nothing is added.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn enqueue_backfill(pool: &PgPool) -> AppResult<()> {
    let new_job = NewJob {
        queue: QUEUE_CONNECTED,
        kind: KIND_BACKFILL,
        args: json!(BackfillArgs::default()),
        run_at: None,
        max_attempts: Some(BACKFILL_MAX_ATTEMPTS),
        unique_key: Some(KIND_BACKFILL),
    };
    job::enqueue(pool, new_job).await.map(drop)
}

/// Ranks the window after `after`, `batch` statuses at a time.
///
/// Does nothing while the Connected mode is off. When the server is busy after
/// a full batch, queues a continuation and returns.
async fn backfill_in_batches(
    state: &AppState,
    mut after: Option<Uuid>,
    batch: i64,
) -> AppResult<()> {
    if !connected_settings(&state.db).await?.mode.is_on() {
        return Ok(());
    }
    let full = usize::try_from(batch).unwrap_or(usize::MAX);
    let mut total = 0_usize;
    loop {
        let ids = rank_batch(&state.db, after, batch).await?;
        total = total.saturating_add(ids.len());
        let Some(&last) = ids.last().filter(|_| ids.len() >= full) else {
            break;
        };
        if should_yield(state, "connected_backfill").await {
            return enqueue_continuation(&state.db, last).await;
        }
        after = Some(last);
    }
    info!(total, "connected backfill done");
    Ok(())
}

/// Ranks up to `batch` statuses after `after` and answers their ids.
async fn rank_batch(pool: &PgPool, after: Option<Uuid>, batch: i64) -> AppResult<Vec<Uuid>> {
    let ids = sqlx::query_scalar::<_, Uuid>(BATCH_SQL)
        .bind(after)
        .bind(batch)
        .fetch_all(pool)
        .await?;
    for &id in &ids {
        post_rank::refresh(pool, id).await?;
    }
    if let Some(last) = ids.last() {
        debug!(ranked = ids.len(), %last, "connected backfill batch");
    }
    Ok(ids)
}

/// Queues the job that resumes after status `last`, once the load has had time to pass.
async fn enqueue_continuation(pool: &PgPool, last: Uuid) -> AppResult<()> {
    let key = format!("{KIND_BACKFILL}:{last}");
    let new_job = NewJob {
        queue: QUEUE_CONNECTED,
        kind: KIND_BACKFILL,
        args: json!(BackfillArgs { after: Some(last) }),
        run_at: Some(Utc::now() + TimeDelta::minutes(CONTINUATION_DELAY_MINUTES)),
        max_attempts: Some(BACKFILL_MAX_ATTEMPTS),
        unique_key: Some(&key),
    };
    job::enqueue(pool, new_job).await.map(drop)
}

#[cfg(test)]
mod tests;
