//! The `connected.crawl` and `connected.seed_peers` jobs: the Connected
//! feed's walk through the peer graph.
//!
//! The frontier ([`crawl_peer`]) starts from the hosts this instance already
//! knows ([`KIND_SEED`], daily and on a switch to crawl mode). Every five
//! minutes [`KIND_CRAWL`] visits the
//! due hosts of highest [`peer_priority`], reads their `NodeInfo` and peers
//! list, and adds the unseen domains, so the walk goes breadth-first through
//! the whole graph until the configured frontier cap. A fixed share of each
//! run goes to never-polled or unengaged hosts, so discovery is not starved by
//! the instances visited most.
//!
//! Both run on [`QUEUE_CONNECTED`]. The crawl asks
//! [`load::should_yield`] before every host and fetches only under a
//! background permit.

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::debug;

use crate::{
    error::AppResult,
    federation::mrf,
    jobs::{AttemptInfo, HandlerFuture, JobErrorExt as _, QUEUE_CONNECTED},
    models::{
        crawl_peer::{self, CrawlPeer},
        job::{self, NewJob},
    },
    services::{
        connected::{
            fetch::BackgroundFetchError,
            load,
            peer_fetch::{self, HostBar},
            peer_hosts, peer_priority,
        },
        runtime_config::{self, PeerCrawlSettings},
    },
    state::AppState,
};

/// The crawl job kind (every 5 minutes).
pub const KIND_CRAWL: &str = "connected.crawl";
/// The frontier seed job kind (daily, and on a switch to crawl mode).
pub const KIND_SEED: &str = "connected.seed_peers";
/// Crawl runs per hour (the job period is 5 minutes).
pub const RUNS_PER_HOUR: i64 = 12;
/// Percent of each run's visits reserved for never-polled or unengaged peers.
pub const EXPLORATION_SHARE_PERCENT: i64 = 30;
/// Days a stored `NodeInfo` stays fresh.
pub const NODEINFO_FRESH_DAYS: i32 = 7;

/// The `$1` due hosts never polled or unengaged, most listed first.
const EXPLORE_SQL: &str = "SELECT host FROM crawl_peers
 WHERE (next_poll_at IS NULL OR next_poll_at <= now())
   AND (retry_at IS NULL OR retry_at <= now())
   AND (polls = 0 OR local_engagement = 0)
 ORDER BY in_degree DESC, discovered_at, host
 LIMIT $1";

/// The `$1` due hosts of highest priority, but those in `$2`.
const REGULAR_SQL: &str = "SELECT host FROM crawl_peers
 WHERE (next_poll_at IS NULL OR next_poll_at <= now())
   AND (retry_at IS NULL OR retry_at <= now())
   AND host <> ALL($2)
 ORDER BY priority DESC, host
 LIMIT $1";

/// Forgets a rejected host; its edges cascade.
const DELETE_SQL: &str = "DELETE FROM crawl_peers WHERE host = $1";

/// Puts an unreachable host off for a day.
const PUT_OFF_SQL: &str =
    "UPDATE crawl_peers SET next_poll_at = now() + interval '1 day' WHERE host = $1";

/// Makes a failed host due again when its backoff ends.
const BACK_OFF_SQL: &str = "UPDATE crawl_peers SET next_poll_at = retry_at WHERE host = $1";

/// Stores what a host's `NodeInfo` says.
const NODEINFO_SQL: &str = "UPDATE crawl_peers
   SET software = $2, active_month = $3, local_posts = $4, has_trends = $5, nodeinfo_at = now()
 WHERE host = $1";

/// The hosts of `$1` that no instance policy rejects.
const UNREJECTED_SQL: &str = "SELECT h FROM unnest($1::text[]) AS h
 WHERE NOT EXISTS (SELECT 1 FROM instance_policy_domains p
                    WHERE p.domain = h AND p.action = 'reject')";

/// Recounts how much local users follow and engage with the host `$1`.
const ENGAGEMENT_SQL: &str = "UPDATE crawl_peers SET local_engagement =
    (SELECT count(*)::int FROM follows f
       JOIN users a ON a.id = f.followee_id
       JOIN users l ON l.id = f.follower_id
      WHERE lower(a.domain) = $1 AND l.local AND f.state = 'accepted')
  + (SELECT COALESCE(sum(v.points), 0)::int FROM viewer_author_affinity v
       JOIN users a ON a.id = v.author_id
      WHERE lower(a.domain) = $1 AND v.day > current_date - 90 AND v.points > 0)
 WHERE host = $1";

/// The largest in-degree in the graph.
const MAX_IN_DEGREE_SQL: &str = "SELECT COALESCE(max(in_degree), 0) FROM crawl_peers";

/// Stores a poll: the priority `$2` sets the next one, one hour to a week out.
const POLLED_SQL: &str = "UPDATE crawl_peers
   SET priority = $2, polls = polls + 1, last_polled_at = now(),
       next_poll_at = now() + make_interval(secs => 3600 + 601200 * (1 - $2))
 WHERE host = $1";

/// What one run did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CrawlReport {
    /// Hosts visited successfully.
    pub visited: u32,
    /// Hosts whose visit failed (backoff recorded).
    pub failed: u32,
    /// Hosts added to the frontier.
    pub discovered: u64,
}

/// How the visit of one host ended.
#[derive(Clone, Copy, Debug)]
enum Visit {
    /// The host answered and was rescored.
    Done {
        /// Hosts its peers list added to the frontier.
        discovered: u64,
    },
    /// A request failed; the backoff is recorded.
    Failed,
    /// No background permit is free.
    Busy,
    /// The host may not be asked now.
    Skipped,
}

/// The registry handler for [`KIND_CRAWL`].
pub fn handle_crawl(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        crawl(&state, None)
            .await
            .map(drop)
            .job_retry("connected crawl")
    })
}

/// The registry handler for [`KIND_SEED`].
pub fn handle_seed(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move { seed(&state).await.job_retry("connected peer seed") })
}

/// Queues a frontier seed run now, unless one is already queued.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn enqueue_seed(pool: &PgPool) -> AppResult<()> {
    let new_job = NewJob {
        queue: QUEUE_CONNECTED,
        kind: KIND_SEED,
        args: json!({}),
        run_at: None,
        max_attempts: Some(1),
        unique_key: Some("connected.seed_peers.mode_change"),
    };
    job::enqueue(pool, new_job).await.map(drop)
}

/// Seeds the frontier from the known hosts, in crawl mode only.
async fn seed(state: &AppState) -> AppResult<()> {
    if runtime_config::connected_settings(&state.db)
        .await?
        .mode
        .crawls()
    {
        let settings = runtime_config::peer_crawl_settings(&state.db).await?;
        let added = crawl_peer::seed(&state.db, settings.frontier_cap).await?;
        debug!(added, "connected frontier seeded");
    }
    Ok(())
}

/// One crawl run; `base_override` sends every request to a test origin.
///
/// Visits this run's share of the hourly budget, exploration picks first, and
/// stops early under load or when no background permit is free. Outside crawl
/// mode it visits nobody.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError::Database). A host that does
/// not answer is counted in the report, not an error.
pub async fn crawl(state: &AppState, base_override: Option<&str>) -> AppResult<CrawlReport> {
    let settings = runtime_config::peer_crawl_settings(&state.db).await?;
    let per_run = settings.hourly_budget.div_euclid(RUNS_PER_HOUR);
    let mode = runtime_config::connected_settings(&state.db).await?.mode;
    if !mode.crawls() || per_run <= 0 {
        return Ok(CrawlReport::default());
    }
    let hosts = pick_hosts(&state.db, per_run).await?;
    let report = visit_all(state, &hosts, &settings, base_override).await?;
    debug!(
        visited = report.visited,
        failed = report.failed,
        discovered = report.discovered,
        "connected crawl run"
    );
    Ok(report)
}

/// The `per_run` hosts to visit, the exploration share first.
async fn pick_hosts(db: &PgPool, per_run: i64) -> AppResult<Vec<String>> {
    let share = per_run
        .saturating_mul(EXPLORATION_SHARE_PERCENT)
        .div_euclid(100);
    let explore_n = if share == 0 && per_run >= 2 { 1 } else { share };
    let mut hosts = sqlx::query_scalar::<_, String>(EXPLORE_SQL)
        .bind(explore_n)
        .fetch_all(db)
        .await?;
    let picked = i64::try_from(hosts.len()).unwrap_or(i64::MAX);
    let regular = sqlx::query_scalar::<_, String>(REGULAR_SQL)
        .bind(per_run.saturating_sub(picked))
        .bind(hosts.as_slice())
        .fetch_all(db)
        .await?;
    hosts.extend(regular);
    Ok(hosts)
}

/// Visits `hosts` in order until the load or the permits say stop.
async fn visit_all(
    state: &AppState,
    hosts: &[String],
    settings: &PeerCrawlSettings,
    base_override: Option<&str>,
) -> AppResult<CrawlReport> {
    let mut report = CrawlReport::default();
    for host in hosts {
        if load::should_yield(state, "crawl").await {
            break;
        }
        match visit(state, host, settings, base_override).await? {
            Visit::Done { discovered } => {
                report.visited = report.visited.saturating_add(1);
                report.discovered = report.discovered.saturating_add(discovered);
            }
            Visit::Failed => report.failed = report.failed.saturating_add(1),
            Visit::Busy => break,
            Visit::Skipped => {}
        }
    }
    Ok(report)
}

/// Reads one host's `NodeInfo` and peers, grows the frontier and rescores it.
///
/// One claim covers the visit's sequential requests.
async fn visit(
    state: &AppState,
    host: &str,
    settings: &PeerCrawlSettings,
    base_override: Option<&str>,
) -> AppResult<Visit> {
    if refuse_blocked(state, host).await? || !crawl_peer::try_claim(&state.db, host).await? {
        return Ok(Visit::Skipped);
    }
    let origin = peer_fetch::origin_for(host, base_override);
    if let Err(error) = refresh_nodeinfo(state, host, &origin).await? {
        return fetch_failed(state, host, &error).await;
    }
    let raw = match peer_fetch::fetch_peers(state, &origin).await {
        Ok(raw) => raw,
        Err(error) => return fetch_failed(state, host, &error).await,
    };
    let discovered = grow_frontier(state, host, &raw, settings.frontier_cap).await?;
    rescore(state, host).await?;
    Ok(Visit::Done { discovered })
}

/// Whether `host` is barred: a rejected one is forgotten, an unreachable one put off.
async fn refuse_blocked(state: &AppState, host: &str) -> AppResult<bool> {
    let Some(bar) = peer_fetch::host_bar(state, host).await? else {
        return Ok(false);
    };
    let statement = match bar {
        HostBar::Rejected => DELETE_SQL,
        HostBar::Unreachable => PUT_OFF_SQL,
    };
    sqlx::query(statement)
        .bind(host)
        .execute(&state.db)
        .await
        .map(drop)?;
    Ok(true)
}

/// Reads and stores the host's `NodeInfo` when the stored one is missing or stale.
///
/// The inner result is the fetch's, the outer one the database's.
async fn refresh_nodeinfo(
    state: &AppState,
    host: &str,
    origin: &str,
) -> AppResult<Result<(), BackgroundFetchError>> {
    let row = crawl_peer::get(&state.db, host).await?;
    if row.is_some_and(|peer| is_fresh(peer.nodeinfo_at)) {
        return Ok(Ok(()));
    }
    let facts = match peer_fetch::fetch_nodeinfo(state, origin).await {
        Ok(facts) => facts,
        Err(error) => return Ok(Err(error)),
    };
    sqlx::query(NODEINFO_SQL)
        .bind(host)
        .bind(&facts.software)
        .bind(facts.active_month)
        .bind(facts.local_posts)
        .bind(peer_fetch::has_trends(&facts.software))
        .execute(&state.db)
        .await
        .map(drop)?;
    Ok(Ok(()))
}

/// Whether a `NodeInfo` read at `read_at` still stands.
fn is_fresh(read_at: Option<DateTime<Utc>>) -> bool {
    let max_age = TimeDelta::days(i64::from(NODEINFO_FRESH_DAYS));
    read_at.is_some_and(|at| Utc::now().signed_duration_since(at) <= max_age)
}

/// What a failed fetch makes of the visit: busy permits, or a backoff.
async fn fetch_failed(
    state: &AppState,
    host: &str,
    error: &BackgroundFetchError,
) -> AppResult<Visit> {
    if matches!(error, BackgroundFetchError::Busy) {
        return Ok(Visit::Busy);
    }
    crawl_peer::record_failure(&state.db, host).await?;
    sqlx::query(BACK_OFF_SQL)
        .bind(host)
        .execute(&state.db)
        .await
        .map(drop)?;
    debug!(host, "connected crawl visit failed");
    Ok(Visit::Failed)
}

/// Adds the usable hosts of a peers list and stores `host`'s edges to them.
///
/// Rejected domains are dropped first. Answers how many hosts were new.
async fn grow_frontier(state: &AppState, host: &str, raw: &[String], cap: i64) -> AppResult<u64> {
    let listed = peer_hosts::normalize_peer_list(raw, state.config.web_host());
    let unrejected = sqlx::query_scalar::<_, String>(UNREJECTED_SQL)
        .bind(listed.as_slice())
        .fetch_all(&state.db)
        .await?;
    let mut hosts = Vec::with_capacity(unrejected.len());
    for peer in unrejected {
        let url = format!("https://{peer}/");
        if mrf::refuse_rejected(state, &url).await.is_ok() {
            hosts.push(peer);
        }
    }
    let discovered = crawl_peer::add_to_frontier(&state.db, &hosts, cap).await?;
    crawl_peer::replace_edges(&state.db, host, &hosts).await?;
    Ok(discovered)
}

/// Recounts local engagement, sets the priority and next poll, and clears the backoff.
async fn rescore(state: &AppState, host: &str) -> AppResult<()> {
    sqlx::query(ENGAGEMENT_SQL)
        .bind(host)
        .execute(&state.db)
        .await
        .map(drop)?;
    let Some(row) = crawl_peer::get(&state.db, host).await? else {
        return Ok(());
    };
    store_poll(&state.db, &row).await?;
    crawl_peer::record_success(&state.db, host).await
}

/// Scores `row` against the graph and stores the poll.
async fn store_poll(db: &PgPool, row: &CrawlPeer) -> AppResult<()> {
    let max_in_degree = sqlx::query_scalar::<_, i32>(MAX_IN_DEGREE_SQL)
        .fetch_one(db)
        .await?;
    sqlx::query(POLLED_SQL)
        .bind(&row.host)
        .bind(peer_priority::priority(row, max_in_degree))
        .execute(db)
        .await
        .map(drop)?;
    Ok(())
}

#[cfg(test)]
mod tests;
