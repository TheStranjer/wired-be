//! The engagement refresh: re-reads the remote posts of the rank window.
//!
//! A remote post's totals change only when a document arrives, so this job
//! pulls the documents again. Each run takes the strongest due posts plus a
//! random share of the rest, and `post_rank_base.next_refresh_at` spaces the
//! re-reads of one post: further apart as it ages, closer the more engagement
//! it has.
//!
//! It obeys the crawler's rules: [`QUEUE_CONNECTED`],
//! yielding under load, background fetch permits, per-host spacing and backoff,
//! and never a rejected or unreachable host. It never deletes a status: a post
//! its origin no longer has only loses its rank row.
//!
//! A manual lookup of a stored post also queues a re-read of that one post
//! ([`enqueue_refresh_one`]), so the request itself never fetches.

use std::collections::HashSet;

use chrono::{TimeDelta, Utc};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::debug;
use uuid::Uuid;

use super::{
    AttemptInfo, HandlerFuture, JobErrorExt as _, QUEUE_CONNECTED, enqueue_keyed, parse_args,
};
use crate::{
    error::AppResult,
    federation::{fetch_object::FetchError, handlers::create::names_actor, note_parser},
    models::{
        crawl_peer,
        job::NewJob,
        status::{RemoteEngagement, Status, record_remote_engagement},
    },
    services::{
        connected::{
            fetch::{BackgroundFetchError, background_object},
            load::should_yield,
            peer_fetch::host_bar,
        },
        runtime_config::{connected_settings, peer_crawl_settings},
    },
    state::AppState,
    util::url::http_host,
};

/// The job kind (every 5 minutes).
pub const KIND_REFRESH: &str = "connected.refresh";
/// Refresh runs per hour.
pub const RUNS_PER_HOUR: i64 = 12;
/// The single-post refresh job kind.
pub const KIND_REFRESH_ONE: &str = "connected.refresh_one";
/// Seconds per unique-key bucket of a single-post refresh.
pub const REFRESH_ONE_BUCKET_SECS: i64 = 600;

/// The strongest due posts: `$1` is the batch size, `$2` the sampled share of it.
const STRONGEST_SQL: &str = "SELECT r.status_id FROM post_rank_base r
 WHERE NOT r.local
   AND r.posted_at > now() - interval '48 hours'
   AND (r.next_refresh_at IS NULL OR r.next_refresh_at <= now())
 ORDER BY r.base DESC, r.posted_at DESC
 LIMIT GREATEST(0, $1 - ceil($1 * $2))::bigint";

/// The random share among the posts not in `$3`, due or not.
///
/// Ignoring `next_refresh_at` is how a post with a long interval gets a second
/// look.
const SAMPLE_SQL: &str = "SELECT r.status_id FROM post_rank_base r
 WHERE NOT r.local
   AND r.posted_at > now() - interval '48 hours'
   AND r.status_id <> ALL($3)
 ORDER BY random()
 LIMIT ceil($1 * $2)::bigint";

/// Where a live remote status lives and who wrote it.
const TARGET_SQL: &str = "SELECT s.uri, u.ap_id
  FROM statuses s
  JOIN users u ON u.id = s.user_id
 WHERE s.id = $1 AND s.local = false AND s.deleted_at IS NULL";

/// Sets the next read: 15 minutes for a new post without engagement.
///
/// The interval grows with age and shrinks with `base`, between 5 minutes and
/// an hour.
const SCHEDULE_SQL: &str = "UPDATE post_rank_base
   SET next_refresh_at = now() + make_interval(secs => LEAST(3600.0, GREATEST(300.0,
           900.0 * (1 + EXTRACT(EPOCH FROM now() - posted_at) / 43200.0)
           / sqrt(1 + base / 5.0))))
 WHERE status_id = $1";

/// Drops the rank row of a post its origin no longer has.
const DROP_SQL: &str = "DELETE FROM post_rank_base WHERE status_id = $1";

/// What one run did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RefreshReport {
    /// Posts whose document was read.
    pub refreshed: u32,
    /// Of those, posts whose stored totals moved.
    pub changed: u32,
    /// Posts gone from their origin, whose rank row was dropped.
    pub dropped: u32,
    /// Posts whose read failed or answered somebody else's document.
    pub failed: u32,
}

impl RefreshReport {
    /// Adds one post's `outcome` to the counts.
    fn tally(&mut self, outcome: Outcome) {
        match outcome {
            Outcome::Refreshed { changed } => {
                self.refreshed = self.refreshed.saturating_add(1);
                self.changed = self.changed.saturating_add(u32::from(changed));
            }
            Outcome::Dropped => self.dropped = self.dropped.saturating_add(1),
            Outcome::Failed => self.failed = self.failed.saturating_add(1),
            Outcome::Skipped | Outcome::Busy => {}
        }
    }
}

/// How one post's re-read ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// The document was read and its totals recorded.
    Refreshed {
        /// Whether a stored total moved.
        changed: bool,
    },
    /// The origin no longer has the post: its rank row is gone.
    Dropped,
    /// The read failed, or the document is not the author's.
    Failed,
    /// The post or its host may not be read now.
    Skipped,
    /// The process is loaded or every permit is taken: stop the run.
    Busy,
}

/// The post a re-read is about.
#[derive(Debug)]
struct Target {
    /// The status.
    status_id: Uuid,
    /// Its object id at the origin.
    uri: String,
    /// The `ap_id` of its stored author.
    author: String,
    /// The host of [`uri`](Self::uri).
    host: String,
}

/// The registry handler for [`KIND_REFRESH`].
pub fn handle_refresh(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        refresh(&state)
            .await
            .job_retry("connected refresh")
            .map(|_report| ())
    })
}

/// Queues a refresh of a remote post inside the rank window.
///
/// At most one job per post per [`REFRESH_ONE_BUCKET_SECS`] bucket. A local or
/// older post is left alone. The one insert is all a lookup pays; a failure is
/// logged, not returned.
pub async fn enqueue_refresh_one(pool: &PgPool, status: &Status) {
    if status.local || status.inserted_at < Utc::now() - TimeDelta::hours(48) {
        return;
    }
    let bucket = Utc::now().timestamp().div_euclid(REFRESH_ONE_BUCKET_SECS);
    let key = format!("{KIND_REFRESH_ONE}:{}:{bucket}", status.id);
    let job = NewJob {
        queue: QUEUE_CONNECTED,
        kind: KIND_REFRESH_ONE,
        args: json!({"status_id": status.id}),
        run_at: None,
        max_attempts: Some(1),
        unique_key: Some(&key),
    };
    drop(enqueue_keyed(pool, job, "connected single refresh").await);
}

/// The arguments of a [`KIND_REFRESH_ONE`] job.
#[derive(Debug, Deserialize)]
struct RefreshOneArgs {
    /// The post to re-read.
    status_id: Uuid,
}

/// The registry handler for [`KIND_REFRESH_ONE`]: args `{"status_id": "<uuid>"}`.
///
/// Does nothing outside crawl mode. Every outcome of the re-read is success: a
/// busy or skipped post waits for the periodic pass.
pub fn handle_refresh_one(state: AppState, _attempt: AttemptInfo, args: Value) -> HandlerFuture {
    Box::pin(async move {
        let RefreshOneArgs { status_id } = parse_args(&args, KIND_REFRESH_ONE)?;
        let settings = connected_settings(&state.db)
            .await
            .job_retry("connected single refresh")?;
        if !settings.mode.crawls() {
            return Ok(());
        }
        refresh_one(&state, status_id, &mut HashSet::new())
            .await
            .map(drop)
            .job_retry("connected single refresh")
    })
}

/// One run over the due remote posts of the rank window.
///
/// Reads nothing outside crawl mode or while the hourly budget is under one
/// post per run, and stops as soon as the process is busy.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn refresh(state: &AppState) -> AppResult<RefreshReport> {
    let settings = peer_crawl_settings(&state.db).await?;
    let per_run = settings.refresh_hourly_budget.div_euclid(RUNS_PER_HOUR);
    let mut report = RefreshReport::default();
    let mode = connected_settings(&state.db).await?.mode;
    if !mode.crawls() || per_run <= 0 {
        return Ok(report);
    }
    let batch = select_batch(&state.db, per_run, settings.refresh_sample_ratio).await?;
    let mut claimed = HashSet::new();
    for status_id in batch {
        let outcome = refresh_one(state, status_id, &mut claimed).await?;
        if outcome == Outcome::Busy {
            break;
        }
        report.tally(outcome);
    }
    debug!(
        refreshed = report.refreshed,
        changed = report.changed,
        dropped = report.dropped,
        failed = report.failed,
        "connected engagement refreshed"
    );
    Ok(report)
}

/// The posts of one run: the strongest due ones, then the random sample.
async fn select_batch(pool: &PgPool, per_run: i64, sample_ratio: f64) -> AppResult<Vec<Uuid>> {
    let mut batch = sqlx::query_scalar::<_, Uuid>(STRONGEST_SQL)
        .bind(per_run)
        .bind(sample_ratio)
        .fetch_all(pool)
        .await?;
    let sample = sqlx::query_scalar::<_, Uuid>(SAMPLE_SQL)
        .bind(per_run)
        .bind(sample_ratio)
        .bind(batch.as_slice())
        .fetch_all(pool)
        .await?;
    batch.extend(sample);
    Ok(batch)
}

/// Re-reads one remote post now (also the single-post job of manual lookups).
///
/// `claimed` holds the hosts this run already claimed, which are not spaced
/// again. Unless the answer is [`Outcome::Busy`] or the host could not be
/// claimed, the post's next read is scheduled.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub(crate) async fn refresh_one(
    state: &AppState,
    status_id: Uuid,
    claimed: &mut HashSet<String>,
) -> AppResult<Outcome> {
    if should_yield(state, "connected refresh").await {
        return Ok(Outcome::Busy);
    }
    let Some(target) = open_target(state, status_id).await? else {
        schedule(&state.db, status_id).await?;
        return Ok(Outcome::Skipped);
    };
    if !claimed.contains(&target.host) {
        if !crawl_peer::try_claim(&state.db, &target.host).await? {
            return Ok(Outcome::Skipped);
        }
        claimed.extend([target.host.clone()]);
    }
    let outcome = read(state, &target, claimed).await?;
    if outcome != Outcome::Busy {
        schedule(&state.db, status_id).await?;
    }
    Ok(outcome)
}

/// The post to read, `None` when it is not a live remote one on an open host.
async fn open_target(state: &AppState, status_id: Uuid) -> AppResult<Option<Target>> {
    let row = sqlx::query_as::<_, (String, String)>(TARGET_SQL)
        .bind(status_id)
        .fetch_optional(&state.db)
        .await?;
    let Some((uri, author)) = row else {
        return Ok(None);
    };
    let Some(host) = http_host(&uri) else {
        return Ok(None);
    };
    if host_bar(state, &host).await?.is_some() {
        return Ok(None);
    }
    Ok(Some(Target {
        status_id,
        uri,
        author,
        host,
    }))
}

/// Fetches `target`'s document and acts on the answer.
///
/// A failed fetch backs the host off and releases its claim, so the rest of
/// the run honours the backoff.
async fn read(
    state: &AppState,
    target: &Target,
    claimed: &mut HashSet<String>,
) -> AppResult<Outcome> {
    match background_object(state, &target.uri).await {
        Ok(document) => record(state, target, &document).await,
        Err(BackgroundFetchError::Busy) => Ok(Outcome::Busy),
        Err(BackgroundFetchError::Object(FetchError::Gone | FetchError::NotFound)) => {
            sqlx::query(DROP_SQL)
                .bind(target.status_id)
                .execute(&state.db)
                .await
                .map(drop)?;
            Ok(Outcome::Dropped)
        }
        Err(
            BackgroundFetchError::Object(FetchError::Http(_) | FetchError::Invalid(_))
            | BackgroundFetchError::Status(_)
            | BackgroundFetchError::Http(_),
        ) => {
            debug!(status = %target.status_id, host = %target.host, "connected refresh failed");
            crawl_peer::record_failure(&state.db, &target.host).await?;
            claimed.retain(|host| *host != target.host);
            Ok(Outcome::Failed)
        }
    }
}

/// Records the totals `document` states, when the stored author wrote it.
async fn record(state: &AppState, target: &Target, document: &Value) -> AppResult<Outcome> {
    if !names_actor(document, &target.author) {
        return Ok(Outcome::Failed);
    }
    let counts = engagement(state, &target.host, document).await;
    let changed = record_remote_engagement(&state.db, target.status_id, &counts).await?;
    crawl_peer::record_success(&state.db, &target.host).await?;
    Ok(Outcome::Refreshed { changed })
}

/// The totals of `document`, reading the replies collection for its total if need be.
///
/// Only a collection on `host` is fetched, and a failure to read it leaves the
/// replies total unreported.
async fn engagement(state: &AppState, host: &str, document: &Value) -> RemoteEngagement {
    let parsed = note_parser::parse_engagement(document);
    let mut counts = parsed.counts;
    if counts.replies.is_none()
        && let Some(url) = parsed.replies_collection
        && http_host(&url).as_deref() == Some(host)
    {
        let collection = background_object(state, &url).await.ok();
        counts.replies = note_parser::total_items(collection.as_ref());
    }
    counts
}

/// Sets when post `status_id` is next due; a post without a rank row has none.
async fn schedule(pool: &PgPool, status_id: Uuid) -> AppResult<()> {
    sqlx::query(SCHEDULE_SQL)
        .bind(status_id)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

#[cfg(test)]
mod tests;
