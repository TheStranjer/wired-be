//! The loopback mock peer and the database helpers of the crawl tests.

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    extract::State,
    http::{StatusCode, Uri, header},
    response::{IntoResponse as _, Response},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    config::Config,
    http_client::HttpClient,
    jobs::connected_crawl::{CrawlReport, crawl},
    models::crawl_peer::{self, CrawlPeer},
    services::{
        config_registry::{GROUP_WIRED, KEY_CONNECTED, KEY_PEER_CRAWL},
        runtime_config,
    },
    state::AppState,
    test_db::TestDb,
    test_server::{bind, origin, spawn},
};

/// Where the mock serves its discovery document.
pub(super) const DISCOVERY: &str = "/.well-known/nodeinfo";
/// Where the mock serves its `NodeInfo` document.
const DOCUMENT: &str = "/nodeinfo/2.0";
/// Where the mock serves its peers list.
pub(super) const PEERS: &str = "/api/v1/instance/peers";

/// What the mock answers, and the requests it saw.
#[derive(Clone, Debug)]
pub(super) struct Mock {
    /// The mock's own origin.
    base: String,
    /// The software its `NodeInfo` names.
    software: &'static str,
    /// The status of every answer.
    status: StatusCode,
    /// The peers list it serves.
    peers: Arc<Mutex<Vec<String>>>,
    /// The paths asked for, in order.
    paths: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    /// Replaces the peers list.
    pub(super) fn set_peers(&self, peers: &[&str]) {
        let listed = peers.iter().map(|peer| (*peer).to_owned()).collect();
        *self.peers.lock().expect("the peers lock") = listed;
    }

    /// How many requests arrived.
    pub(super) fn hits(&self) -> usize {
        self.paths.lock().expect("the paths lock").len()
    }

    /// How many requests arrived for `path`.
    pub(super) fn hits_of(&self, path: &str) -> usize {
        self.paths
            .lock()
            .expect("the paths lock")
            .iter()
            .filter(|seen| *seen == path)
            .count()
    }
}

/// Records the path and answers it.
async fn serve(State(mock): State<Mock>, uri: Uri) -> Response {
    mock.paths
        .lock()
        .expect("the paths lock")
        .push(uri.path().to_owned());
    let body = match uri.path() {
        DISCOVERY => json!({"links": [{
            "rel": "http://nodeinfo.diaspora.software/ns/schema/2.0",
            "href": format!("{}{DOCUMENT}", mock.base),
        }]}),
        DOCUMENT => json!({
            "software": {"name": mock.software},
            "usage": {"users": {"activeMonth": 45}, "localPosts": 7},
        }),
        PEERS => json!(*mock.peers.lock().expect("the peers lock")),
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    (
        mock.status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Starts a mock peer of `software` answering `status`, listing `peers`.
pub(super) async fn mock_with(software: &'static str, status: StatusCode, peers: &[&str]) -> Mock {
    let listener = bind().await;
    let mock = Mock {
        base: origin(&listener),
        software,
        status,
        peers: Arc::default(),
        paths: Arc::default(),
    };
    mock.set_peers(peers);
    let app = Router::new().fallback(serve).with_state(mock.clone());
    let _server = spawn(listener, app);
    mock
}

/// A healthy `mastodon` mock listing `peers`.
pub(super) async fn mock_peer(peers: &[&str]) -> Mock {
    mock_with("mastodon", StatusCode::OK, peers).await
}

/// The state under test: `pool` on the test config, with a loopback client.
pub(super) fn test_state(pool: &PgPool) -> AppState {
    AppState {
        http_client: HttpClient::new_for_tests("Wired (https://test.example)"),
        ..AppState::for_tests(pool.clone(), Config::for_tests())
    }
}

/// Runs the statement `sql`, which must touch at least one row.
pub(super) async fn exec(pool: &PgPool, sql: &'static str) {
    let done = sqlx::query(sql)
        .execute(pool)
        .await
        .expect("the statement runs");
    assert!(done.rows_affected() > 0, "the statement touches rows");
}

/// Adds never-polled frontier rows for `hosts`.
pub(super) async fn add_hosts(pool: &PgPool, hosts: &[&str]) {
    for host in hosts {
        let done = sqlx::query("INSERT INTO crawl_peers (host) VALUES ($1)")
            .bind(*host)
            .execute(pool)
            .await
            .expect("the peer row inserts");
        assert_eq!(done.rows_affected(), 1, "one row per host");
    }
}

/// The row of `host`, `None` when the frontier lacks it.
pub(super) async fn find(pool: &PgPool, host: &str) -> Option<CrawlPeer> {
    crawl_peer::get(pool, host).await.expect("the row reads")
}

/// The row of `host`, which must exist.
pub(super) async fn row(pool: &PgPool, host: &str) -> CrawlPeer {
    find(pool, host).await.expect("the host is known")
}

/// Every frontier host, sorted.
pub(super) async fn frontier(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar::<_, String>("SELECT host FROM crawl_peers ORDER BY host")
        .fetch_all(pool)
        .await
        .expect("the hosts read")
}

/// Stores `value` as the `:peer_crawl` setting.
pub(super) async fn configure(pool: &PgPool, value: &Value) {
    runtime_config::write(pool, GROUP_WIRED, KEY_PEER_CRAWL, value)
        .await
        .expect("the setting is stored");
}

/// Stores `mode` as the `:connected` mode.
pub(super) async fn set_mode(pool: &PgPool, mode: &str) {
    runtime_config::write(pool, GROUP_WIRED, KEY_CONNECTED, &json!({"mode": mode}))
        .await
        .expect("the mode is stored");
}

/// The pool of `db`, with the instance in crawl mode.
pub(super) async fn crawling_pool(db: &TestDb) -> PgPool {
    let pool = db.pool().clone();
    set_mode(&pool, "crawl").await;
    pool
}

/// Runs one crawl against `mock`.
pub(super) async fn run(state: &AppState, mock: &Mock) -> CrawlReport {
    crawl(state, Some(&mock.base))
        .await
        .expect("the crawl runs")
}

/// A report of `visited` successful visits adding `discovered` hosts.
pub(super) const fn report(visited: u32, discovered: u64) -> CrawlReport {
    CrawlReport {
        visited,
        failed: 0,
        discovered,
    }
}
