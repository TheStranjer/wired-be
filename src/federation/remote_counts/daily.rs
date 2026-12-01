//! The daily sweep that keeps the counts of followed and following accounts fresh.
//!
//! Counts are otherwise refreshed only when someone opens a profile. The
//! `actors.refresh_counts_sweep` job ([`KIND_SWEEP`], handled by
//! [`handle_sweep`]) runs once a day from the
//! [`periodic_jobs`](crate::jobs::scheduler::periodic_jobs) registry and
//! queues one [`KIND_REFRESH`](super::KIND_REFRESH) job per remote account
//! that this instance actually shows to people: an active remote account in
//! an accepted follow with a local account, in either direction, whose
//! counts were never read or were read more than
//! [`COUNTS_FRESH_FOR`](super::COUNTS_FRESH_FOR) ago. An account on a host
//! marked unreachable is skipped, so the queue does not fill with refreshes
//! that would return at once.
//!
//! The accounts are read a page at a time, ordered by id, so a large
//! instance never loads every row at once.

use serde_json::Value;
use sqlx::PgPool;
use tracing::info;
use uuid::Uuid;

use super::{COUNTS_FRESH_FOR, enqueue_refresh_on, unreachable_grace};
use crate::{
    error::AppResult,
    jobs::{AttemptInfo, HandlerFuture, retry},
    state::AppState,
};

/// The [`JobRegistry`](crate::jobs::JobRegistry) key of the daily sweep:
/// args `{}`.
pub const KIND_SWEEP: &str = "actors.refresh_counts_sweep";

/// The job name in the retry text of this job.
const JOB: &str = "remote counts sweep";

/// Accounts one page of the sweep reads and queues.
const BATCH_SIZE: i64 = 500;

/// One page of the accounts that need a refresh, after the id `$1`.
///
/// `$2` is how long counts stay fresh, `$3` the unreachable-host grace and
/// `$4` the page size. A remote account qualifies when it is active, has an
/// accepted follow with a local account in either direction, has no counts
/// or stale ones, and its host is not past the unreachable mark.
const PAGE_SQL: &str = "SELECT u.id FROM users u
     WHERE NOT u.local
       AND u.is_active
       AND u.id > $1
       AND (u.remote_counts_fetched_at IS NULL
            OR u.remote_counts_fetched_at < now() - $2::interval)
       AND (EXISTS (SELECT 1 FROM follows f
                      JOIN users l ON l.id = f.followee_id
                     WHERE f.follower_id = u.id AND f.state = 'accepted' AND l.local)
            OR EXISTS (SELECT 1 FROM follows f
                         JOIN users l ON l.id = f.follower_id
                        WHERE f.followee_id = u.id AND f.state = 'accepted' AND l.local))
       AND NOT EXISTS (SELECT 1 FROM instances i
                        WHERE i.host = u.domain
                          AND i.unreachable_since IS NOT NULL
                          AND i.unreachable_since < now() - $3::interval)
     ORDER BY u.id
     LIMIT $4";

/// Queues a count refresh for every account that needs one, 500 at a time.
///
/// Returns how many accounts it walked; one already queued is deduplicated by its key.
///
/// # Errors
///
/// Any database failure, as [`AppError::Database`](crate::error::AppError).
pub async fn sweep(state: &AppState) -> AppResult<usize> {
    sweep_in_pages(state, BATCH_SIZE).await
}

/// [`sweep`] with an explicit page size.
async fn sweep_in_pages(state: &AppState, batch: i64) -> AppResult<usize> {
    let grace = unreachable_grace(state);
    let mut after = Uuid::nil();
    let mut walked = 0_usize;
    loop {
        let page = next_page(&state.db, after, grace, batch).await?;
        for &user_id in &page {
            enqueue_refresh_on(&state.db, user_id).await;
        }
        walked = walked.saturating_add(page.len());
        match page.last() {
            Some(&last) if i64::try_from(page.len()).is_ok_and(|len| len >= batch) => after = last,
            _ => break,
        }
    }
    Ok(walked)
}

/// The next page of accounts that need a refresh, with ids above `after`.
async fn next_page(
    pool: &PgPool,
    after: Uuid,
    grace: chrono::TimeDelta,
    batch: i64,
) -> AppResult<Vec<Uuid>> {
    let ids = sqlx::query_scalar::<_, Uuid>(PAGE_SQL)
        .bind(after)
        .bind(COUNTS_FRESH_FOR)
        .bind(grace)
        .bind(batch)
        .fetch_all(pool)
        .await?;
    Ok(ids)
}

/// The [`HandlerFn`](crate::jobs::HandlerFn) bound to [`KIND_SWEEP`].
///
/// Runs one [`sweep`]. A failed sweep is retried, and the next period's row
/// runs it again regardless.
///
/// # Errors
///
/// [`JobError::Retry`](crate::jobs::JobError::Retry) when the sweep fails.
pub fn handle_sweep(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        let walked = sweep(&state).await.map_err(|err| retry(JOB, &err))?;
        info!(walked, "remote counts refreshes queued");
        Ok(())
    })
}

#[cfg(test)]
mod tests;
