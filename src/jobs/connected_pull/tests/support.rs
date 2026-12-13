//! The loopback mock and the database helpers of the trend pull tests.
//!
//! The one mock is both the peer and the origin of the posts it lists.

use std::sync::{Arc, Mutex};

use axum::{
    Router,
    extract::State,
    http::{StatusCode, Uri, header},
    response::{IntoResponse as _, Response},
};
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    config::Config,
    http_client::HttpClient,
    jobs::{QUEUE_DEFAULT, connected_pull::pull},
    models::{
        crawl_peer::{self, CrawlPeer},
        job::{NewJob, enqueue_batch},
    },
    services::{
        config_registry::{GROUP_WIRED, KEY_CONNECTED, KEY_PEER_CRAWL},
        runtime_config,
    },
    state::AppState,
    test_db::TestDb,
    test_server::{bind, origin, spawn},
};

/// Where the mock serves its trending posts.
const TRENDS: &str = "/api/v1/trends/statuses";
/// The peer every test asks.
pub(super) const PEER: &str = "t.example";

/// What the mock answers, and the requests it saw.
#[derive(Clone, Debug)]
pub(super) struct Mock {
    /// The mock's own origin.
    base: String,
    /// The status of the trends answer.
    status: StatusCode,
    /// The `uri`s its trends list names.
    listed: Arc<Mutex<Vec<String>>>,
    /// The paths and queries asked for, in order.
    asked: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    /// The object id of the note named `name`.
    pub(super) fn note(&self, name: &str) -> String {
        format!("{}/objects/{name}", self.base)
    }

    /// Replaces the trends list.
    pub(super) fn list(&self, uris: &[String]) {
        *self.listed.lock().expect("the list lock") = uris.to_vec();
    }

    /// Every request seen.
    pub(super) fn asked(&self) -> Vec<String> {
        self.asked.lock().expect("the requests lock").clone()
    }
}

/// The actor document of the mock's `alice`.
fn actor_document(base: &str) -> Value {
    let id = format!("{base}/users/alice");
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "type": "Person",
        "id": id,
        "preferredUsername": "alice",
        "inbox": format!("{id}/inbox"),
        "publicKey": {
            "id": format!("{id}#main-key"),
            "owner": id,
            "publicKeyPem": "-----BEGIN PUBLIC KEY-----\nPEM\n-----END PUBLIC KEY-----\n",
        },
    })
}

/// A public note of an hour ago, served at `path`.
fn note_document(base: &str, path: &str) -> Value {
    json!({
        "id": format!("{base}{path}"),
        "type": "Note",
        "attributedTo": format!("{base}/users/alice"),
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "content": "<p>trending</p>",
        "published": (Utc::now() - TimeDelta::hours(1)).to_rfc3339(),
    })
}

/// Records the request and answers it.
///
/// The note `missing` answers 404 and the note `broken` 500.
async fn serve(State(mock): State<Mock>, uri: Uri) -> Response {
    mock.asked
        .lock()
        .expect("the requests lock")
        .push(uri.to_string());
    let (status, body) = match uri.path() {
        TRENDS => {
            let listed = mock.listed.lock().expect("the list lock").clone();
            let entries = listed
                .iter()
                .map(|listed_uri| json!({"id": "1", "uri": listed_uri, "content": "<p>x</p>"}))
                .collect::<Vec<_>>();
            (mock.status, json!(entries))
        }
        "/users/alice" => (StatusCode::OK, actor_document(&mock.base)),
        "/objects/missing" => return StatusCode::NOT_FOUND.into_response(),
        "/objects/broken" => return StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        path => (StatusCode::OK, note_document(&mock.base, path)),
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/activity+json")],
        body.to_string(),
    )
        .into_response()
}

/// Starts a mock answering its trends with `status`, listing its notes `one` and `two`.
pub(super) async fn mock_answering(status: StatusCode) -> Mock {
    let listener = bind().await;
    let mock = Mock {
        base: origin(&listener),
        status,
        listed: Arc::default(),
        asked: Arc::default(),
    };
    mock.list(&[mock.note("one"), mock.note("two")]);
    let app = Router::new().fallback(serve).with_state(mock.clone());
    let _server = spawn(listener, app);
    mock
}

/// A healthy mock.
pub(super) async fn mock_peer() -> Mock {
    mock_answering(StatusCode::OK).await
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

/// Adds the trends-capable peer [`PEER`].
pub(super) async fn add_peer(pool: &PgPool) {
    exec(
        pool,
        "INSERT INTO crawl_peers (host, has_trends) VALUES ('t.example', true)",
    )
    .await;
}

/// The row of [`PEER`].
pub(super) async fn peer_row(pool: &PgPool) -> CrawlPeer {
    crawl_peer::get(pool, PEER)
        .await
        .expect("the row reads")
        .expect("the peer is known")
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

/// Runs one pull against `mock`.
pub(super) async fn run(state: &AppState, mock: &Mock) -> u32 {
    pull(state, Some(&mock.base)).await.expect("the pull runs")
}

/// How many statuses are stored.
pub(super) async fn statuses(pool: &PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM statuses")
        .fetch_one(pool)
        .await
        .expect("the count reads")
}

/// One ranked post's `uri`, boost, peer and discovery flag.
pub(super) type Ranked = (String, f64, Option<String>, bool);

/// Every ranked post, strongest first.
pub(super) async fn ranked(pool: &PgPool) -> Vec<Ranked> {
    sqlx::query_as(
        "SELECT s.uri, r.peer_boost, r.peer_domain, s.discovery_only
           FROM statuses s JOIN post_rank_base r ON r.status_id = s.id
          ORDER BY r.peer_boost DESC",
    )
    .fetch_all(pool)
    .await
    .expect("the rank rows read")
}

/// Fills the default queue with enough due jobs to make Connected work yield.
pub(super) async fn make_busy(pool: &PgPool) {
    let jobs: Vec<NewJob<'_>> = std::iter::repeat_with(|| NewJob {
        queue: QUEUE_DEFAULT,
        kind: "test",
        args: json!({}),
        run_at: None,
        max_attempts: None,
        unique_key: None,
    })
    .take(100)
    .collect();
    let queued = enqueue_batch(pool, &jobs).await.expect("the jobs insert");
    assert_eq!(queued, 100, "the backlog is there");
}
