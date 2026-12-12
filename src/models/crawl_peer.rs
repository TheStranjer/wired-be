//! The `crawl_peers` and `crawl_peer_edges` tables: the Connected crawl's
//! frontier and the peer graph between its hosts.
//!
//! A host enters the frontier from what this instance already stores
//! ([`seed`]) or from another host's peers list ([`add_to_frontier`]), both
//! under a cap on the total number of rows. [`replace_edges`] stores who lists
//! whom and keeps each row's `in_degree` in step. Every Connected request to a
//! host is gated by [`try_claim`], which spaces requests and honours the
//! backoff that [`record_failure`] and [`record_success`] maintain.

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::error::AppResult;

/// Minimum spacing between two Connected requests to one host, in seconds.
pub const HOST_SPACING_SECS: i32 = 10;
/// Peers one `/api/v1/instance/peers` answer may add, at most.
pub const PEERS_PER_RESPONSE: usize = 5000;

/// [`seed`]: the remote users' domains and the `instances` hosts, up to the cap.
///
/// Known hosts are filtered out before the limit, so they take no room from
/// the new ones.
const SEED_SQL: &str = "INSERT INTO crawl_peers (host)
SELECT h FROM (
    SELECT DISTINCT lower(domain) AS h FROM users WHERE domain IS NOT NULL AND NOT local
    UNION
    SELECT lower(host) FROM instances
) known
 WHERE NOT EXISTS (SELECT 1 FROM crawl_peers p WHERE p.host = known.h)
 LIMIT GREATEST(0, $1 - (SELECT count(*) FROM crawl_peers))
ON CONFLICT (host) DO NOTHING";

/// [`add_to_frontier`]: the unknown hosts of `$1`, up to the cap `$2`.
const ADD_SQL: &str = "INSERT INTO crawl_peers (host)
SELECT h FROM unnest($1::text[]) AS h
 WHERE NOT EXISTS (SELECT 1 FROM crawl_peers p WHERE p.host = h)
 LIMIT GREATEST(0, $2 - (SELECT count(*) FROM crawl_peers))
ON CONFLICT (host) DO NOTHING";

/// [`replace_edges`]: drops the source's edges, answering the old targets.
const DELETE_EDGES_SQL: &str =
    "DELETE FROM crawl_peer_edges WHERE source_host = $1 RETURNING target_host";

/// [`replace_edges`]: stores the source's edges to known hosts but itself.
const INSERT_EDGES_SQL: &str = "INSERT INTO crawl_peer_edges (source_host, target_host)
SELECT $1, h FROM unnest($2::text[]) AS h
 WHERE h <> $1 AND EXISTS (SELECT 1 FROM crawl_peers p WHERE p.host = h)
ON CONFLICT DO NOTHING";

/// [`replace_edges`]: recounts the in-degree of the hosts in `$1`.
const IN_DEGREE_SQL: &str = "UPDATE crawl_peers p
   SET in_degree = (SELECT count(*)::int FROM crawl_peer_edges e WHERE e.target_host = p.host)
 WHERE p.host = ANY($1::text[])";

/// [`try_claim`]: stamps `last_request_at` if the host may be asked now.
const CLAIM_SQL: &str = "INSERT INTO crawl_peers (host, last_request_at) VALUES ($1, now())
ON CONFLICT (host) DO UPDATE SET last_request_at = now()
 WHERE (crawl_peers.last_request_at IS NULL
        OR crawl_peers.last_request_at < now() - make_interval(secs => $2))
   AND (crawl_peers.retry_at IS NULL OR crawl_peers.retry_at <= now())
RETURNING host";

/// [`record_failure`]: 60 s doubling per earlier failure, at most a day.
const FAILURE_SQL: &str = "UPDATE crawl_peers
   SET failures = failures + 1,
       retry_at = now() + make_interval(secs => LEAST(86400, 60 * power(2, LEAST(failures, 10))))
 WHERE host = $1";

/// [`record_success`]: forgets the failures and the backoff.
const SUCCESS_SQL: &str = "UPDATE crawl_peers SET failures = 0, retry_at = NULL WHERE host = $1";

/// [`get`]: every column of one row.
const GET_SQL: &str = "SELECT host, discovered_at, software, active_month, local_posts, \
     has_trends, nodeinfo_at, local_engagement, in_degree, polls, priority, last_polled_at, \
     next_poll_at, trends_polled_at, last_request_at, failures, retry_at \
     FROM crawl_peers WHERE host = $1";

/// One known instance.
#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub struct CrawlPeer {
    /// The instance's host name.
    pub host: String,
    /// When the crawl first learned of the host.
    pub discovered_at: DateTime<Utc>,
    /// The server software its `NodeInfo` names.
    pub software: Option<String>,
    /// Monthly active users its `NodeInfo` reports.
    pub active_month: Option<i32>,
    /// Local posts its `NodeInfo` reports.
    pub local_posts: Option<i64>,
    /// Whether the host serves trends.
    pub has_trends: bool,
    /// When its `NodeInfo` was last read.
    pub nodeinfo_at: Option<DateTime<Utc>>,
    /// How much this instance's users engage with the host's accounts.
    pub local_engagement: i32,
    /// How many crawled hosts list this one as a peer.
    pub in_degree: i32,
    /// How many times its peers list has been polled.
    pub polls: i32,
    /// The crawl priority, 0.0..=1.0.
    pub priority: f64,
    /// When its peers list was last polled.
    pub last_polled_at: Option<DateTime<Utc>>,
    /// When its peers list is next due.
    pub next_poll_at: Option<DateTime<Utc>>,
    /// When its trends were last pulled.
    pub trends_polled_at: Option<DateTime<Utc>>,
    /// When the last Connected request to it was claimed.
    pub last_request_at: Option<DateTime<Utc>>,
    /// Failed requests since the last success.
    pub failures: i32,
    /// The end of the current backoff.
    pub retry_at: Option<DateTime<Utc>>,
}

/// Inserts the hosts this instance already knows, up to `cap` rows in total.
///
/// Those are the remote users' domains and the `instances` table's hosts.
/// Answers how many were added.
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if the insert fails.
pub async fn seed(pool: &PgPool, cap: i64) -> AppResult<u64> {
    let done = sqlx::query(SEED_SQL).bind(cap).execute(pool).await?;
    Ok(done.rows_affected())
}

/// Adds the `hosts` not yet known, without passing `cap` rows in total.
///
/// Answers how many were added.
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if the insert fails.
pub async fn add_to_frontier(pool: &PgPool, hosts: &[String], cap: i64) -> AppResult<u64> {
    let done = sqlx::query(ADD_SQL)
        .bind(hosts)
        .bind(cap)
        .execute(pool)
        .await?;
    Ok(done.rows_affected())
}

/// Replaces `source`'s outgoing edges with `targets`, known hosts only.
///
/// The in-degree of every host `source` listed before or lists now is
/// recounted in the same transaction.
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if a statement
/// fails, including for a `source` outside the frontier given a known target.
pub async fn replace_edges(pool: &PgPool, source: &str, targets: &[String]) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let mut touched = sqlx::query_scalar::<_, String>(DELETE_EDGES_SQL)
        .bind(source)
        .fetch_all(&mut *tx)
        .await?;
    sqlx::query(INSERT_EDGES_SQL)
        .bind(source)
        .bind(targets)
        .execute(&mut *tx)
        .await
        .map(drop)?;
    touched.extend_from_slice(targets);
    sqlx::query(IN_DEGREE_SQL)
        .bind(touched)
        .execute(&mut *tx)
        .await
        .map(drop)?;
    tx.commit().await?;
    Ok(())
}

/// Claims the right to send one request to `host` now.
///
/// Answers `false` while the host was asked within [`HOST_SPACING_SECS`] or is
/// in backoff. An unknown host is inserted, whatever the frontier cap: it is a
/// host this instance already stores posts from.
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if the write fails.
pub async fn try_claim(pool: &PgPool, host: &str) -> AppResult<bool> {
    let claimed = sqlx::query_scalar::<_, String>(CLAIM_SQL)
        .bind(host)
        .bind(HOST_SPACING_SECS)
        .fetch_optional(pool)
        .await?;
    Ok(claimed.is_some())
}

/// Records a failed request: one more failure, a longer backoff.
///
/// `retry_at` is pushed out exponentially: 60 s, 120 s and so on, up to a day.
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if the write fails.
pub async fn record_failure(pool: &PgPool, host: &str) -> AppResult<()> {
    sqlx::query(FAILURE_SQL)
        .bind(host)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// Records a successful request: failures and `retry_at` are cleared.
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if the write fails.
pub async fn record_success(pool: &PgPool, host: &str) -> AppResult<()> {
    sqlx::query(SUCCESS_SQL)
        .bind(host)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// The stored row of `host`.
///
/// # Errors
///
/// [`AppError::Database`](crate::error::AppError::Database) if the query fails.
pub async fn get(pool: &PgPool, host: &str) -> AppResult<Option<CrawlPeer>> {
    let row = sqlx::query_as::<_, CrawlPeer>(GET_SQL)
        .bind(host)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

#[cfg(test)]
mod tests;
