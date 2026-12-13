//! The `connected.pull_trends` job: peers' trending posts become Connected candidates.
//!
//! Every fifteen minutes the trends-capable [`crawl_peer`] hosts of highest
//! priority are asked for `GET /api/v1/trends/statuses`. Each listed post is
//! resolved at its origin through the normal ingest, with discovery
//! provenance, so it may be pruned once it stops ranking unless someone here
//! interacts with it. Its rank row then gets a peer boost that decays with its
//! place in the peer's list.
//!
//! It obeys the crawler's rules: [`QUEUE_CONNECTED`](super::QUEUE_CONNECTED),
//! yielding under load, background fetch permits, per-host spacing and backoff,
//! and never a rejected or unreachable host.

use std::collections::HashSet;

use serde::Deserialize;
use serde_json::Value;
use tracing::debug;
use uuid::Uuid;

use super::{AttemptInfo, HandlerFuture, JobErrorExt as _};
use crate::{
    error::AppResult,
    federation::fetch_object::resolve_status_for_discovery,
    models::{crawl_peer, post_rank},
    services::{
        connected::{
            fetch::{BackgroundFetchError, background_get_json, try_permit},
            load::should_yield,
            peer_fetch::{host_bar, origin_for},
        },
        runtime_config::{connected_settings, peer_crawl_settings},
    },
    state::AppState,
    util::url::http_host,
};

/// The job kind (every 15 minutes).
pub const KIND_PULL: &str = "connected.pull_trends";
/// Peers asked per run.
pub const PEERS_PER_RUN: i64 = 10;
/// How long a peer's trends stay fresh, in minutes.
pub const TRENDS_FRESH_MINUTES: i32 = 60;
/// The `limit` sent to a peer's trends API.
pub const PEER_TRENDS_LIMIT: usize = 20;
/// The weakest boost a pulled post gets.
pub const MIN_PEER_BOOST: f64 = 0.1;

/// The `$1` trends-capable hosts not polled for `$2` minutes, highest priority first.
const PEERS_SQL: &str = "SELECT host FROM crawl_peers
 WHERE has_trends
   AND (retry_at IS NULL OR retry_at <= now())
   AND (trends_polled_at IS NULL OR trends_polled_at < now() - make_interval(mins => $2))
 ORDER BY priority DESC, host
 LIMIT $1";

/// Records that a peer serves no trends.
const TRENDLESS_SQL: &str = "UPDATE crawl_peers SET has_trends = false WHERE host = $1";

/// Stamps a peer's trends as just read.
const POLLED_SQL: &str = "UPDATE crawl_peers SET trends_polled_at = now() WHERE host = $1";

/// The one field read off a peer's trending status.
#[derive(Debug, Deserialize)]
struct TrendingStatus {
    /// The post's object id at its origin.
    uri: String,
}

/// What a step leaves the run to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    /// Go on with the next step.
    Continue,
    /// The process is loaded or every permit is taken.
    Stop,
}

/// One run in progress.
#[derive(Debug)]
struct Run<'a> {
    /// The application state.
    state: &'a AppState,
    /// Where peer requests go in tests.
    base_override: Option<&'a str>,
    /// Posts taken from each peer's list.
    top_n: usize,
    /// Hosts this run already claimed, which are not spaced again.
    claimed: HashSet<String>,
    /// Posts that got a boost.
    boosted: u32,
}

/// The registry handler for [`KIND_PULL`].
pub fn handle_pull(state: AppState, _attempt: AttemptInfo, _args: Value) -> HandlerFuture {
    Box::pin(async move {
        pull(&state, None)
            .await
            .map(drop)
            .job_retry("connected trend pull")
    })
}

/// One run; answers how many posts got a boost. `base_override` sends peer requests to a test origin.
///
/// Pulls nothing outside crawl mode or while it takes no trending posts, and
/// stops as soon as the process is busy or no background permit is free.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError). A peer or post that cannot
/// be read is skipped, not an error.
pub async fn pull(state: &AppState, base_override: Option<&str>) -> AppResult<u32> {
    let settings = peer_crawl_settings(&state.db).await?;
    let mode = connected_settings(&state.db).await?.mode;
    if !mode.crawls() || settings.trend_fetch_top_n == 0 {
        return Ok(0);
    }
    let mut run = Run {
        state,
        base_override,
        top_n: usize::try_from(settings.trend_fetch_top_n)
            .unwrap_or(0)
            .min(PEER_TRENDS_LIMIT),
        claimed: HashSet::new(),
        boosted: 0,
    };
    let peers = sqlx::query_scalar::<_, String>(PEERS_SQL)
        .bind(PEERS_PER_RUN)
        .bind(TRENDS_FRESH_MINUTES)
        .fetch_all(&state.db)
        .await?;
    for host in &peers {
        if run.pull_peer(host).await? == Flow::Stop {
            break;
        }
    }
    debug!(boosted = run.boosted, "connected trends pulled");
    Ok(run.boosted)
}

/// The boost of the post at 0-based `rank` in a peer's list: `max(MIN_PEER_BOOST, 1 - rank / 40)`.
#[must_use]
pub fn boost_for_rank(rank: usize) -> f64 {
    let r = f64::from(u32::try_from(rank).unwrap_or(u32::MAX));
    (1.0 - r / 40.0).max(MIN_PEER_BOOST)
}

impl Run<'_> {
    /// Reads one peer's trends and takes its first [`top_n`](Self::top_n) posts.
    async fn pull_peer(&mut self, host: &str) -> AppResult<Flow> {
        if should_yield(self.state, "connected trend pull").await {
            return Ok(Flow::Stop);
        }
        if !self.may_ask(host).await? {
            return Ok(Flow::Continue);
        }
        let origin = origin_for(host, self.base_override);
        let url = format!("{origin}/api/v1/trends/statuses?limit={PEER_TRENDS_LIMIT}");
        match background_get_json::<Vec<TrendingStatus>>(self.state, &url).await {
            Ok(entries) => self.take(host, &entries).await,
            Err(BackgroundFetchError::Busy) => Ok(Flow::Stop),
            Err(BackgroundFetchError::Status(404)) => {
                sqlx::query(TRENDLESS_SQL)
                    .bind(host)
                    .execute(&self.state.db)
                    .await
                    .map(drop)?;
                Ok(Flow::Continue)
            }
            Err(
                BackgroundFetchError::Object(_)
                | BackgroundFetchError::Status(_)
                | BackgroundFetchError::Http(_),
            ) => self.back_off(host).await,
        }
    }

    /// Records a failed peer and releases its claim, so the run honours the backoff.
    async fn back_off(&mut self, host: &str) -> AppResult<Flow> {
        debug!(host, "connected trend pull failed");
        crawl_peer::record_failure(&self.state.db, host).await?;
        self.claimed.retain(|claimed| claimed != host);
        Ok(Flow::Continue)
    }

    /// Stamps the answered peer, then takes its posts in list order.
    async fn take(&mut self, host: &str, entries: &[TrendingStatus]) -> AppResult<Flow> {
        crawl_peer::record_success(&self.state.db, host).await?;
        sqlx::query(POLLED_SQL)
            .bind(host)
            .execute(&self.state.db)
            .await
            .map(drop)?;
        for (rank, entry) in entries.iter().take(self.top_n).enumerate() {
            if self.take_post(host, &entry.uri, rank).await? == Flow::Stop {
                return Ok(Flow::Stop);
            }
        }
        Ok(Flow::Continue)
    }

    /// Resolves the post at `uri` and boosts it for its place in `peer`'s list.
    async fn take_post(&mut self, peer: &str, uri: &str, rank: usize) -> AppResult<Flow> {
        if should_yield(self.state, "connected trend post").await {
            return Ok(Flow::Stop);
        }
        let Some(origin) = http_host(uri) else {
            return Ok(Flow::Continue);
        };
        if !self.may_ask(&origin).await? {
            return Ok(Flow::Continue);
        }
        let Some(_permit) = try_permit(self.state) else {
            return Ok(Flow::Stop);
        };
        match resolve_status_for_discovery(self.state, uri).await {
            Ok(Some(row)) => self.boost(row.id, rank, peer).await?,
            Ok(None) => debug!(uri, "a trending post that resolves to nothing"),
            Err(err) => debug!(%err, uri, "a trending post could not be resolved"),
        }
        Ok(Flow::Continue)
    }

    /// Ranks post `id` and gives it the boost of place `rank` in `peer`'s list.
    ///
    /// A post outside the rank window has no row to boost, and still counts.
    async fn boost(&mut self, id: Uuid, rank: usize, peer: &str) -> AppResult<()> {
        post_rank::refresh(&self.state.db, id).await?;
        post_rank::set_peer_boost(&self.state.db, id, boost_for_rank(rank), peer).await?;
        self.boosted = self.boosted.saturating_add(1);
        Ok(())
    }

    /// Whether `host` is open to this run, claiming it on first use.
    ///
    /// One claim covers the run's sequential requests to the host.
    async fn may_ask(&mut self, host: &str) -> AppResult<bool> {
        if host_bar(self.state, host).await?.is_some() {
            return Ok(false);
        }
        if self.claimed.contains(host) {
            return Ok(true);
        }
        let claimed = crawl_peer::try_claim(&self.state.db, host).await?;
        if claimed {
            self.claimed.extend([host.to_owned()]);
        }
        Ok(claimed)
    }
}

#[cfg(test)]
mod tests;
