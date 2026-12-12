//! Tests of the peer probes over a loopback mock peer, and of the host gate.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    extract::State,
    http::{StatusCode, Uri, header},
    response::{IntoResponse as _, Response},
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::*;
use crate::{
    config::Config,
    http_client::HttpClient,
    services::runtime_config,
    test_server::{bind, origin, spawn},
};

/// The schema 2.1 relation.
const REL_2_1: &str = "http://nodeinfo.diaspora.software/ns/schema/2.1";
/// The schema 2.0 relation.
const REL_2_0: &str = "http://nodeinfo.diaspora.software/ns/schema/2.0";
/// Where the mock serves its discovery document.
const DISCOVERY: &str = "/.well-known/nodeinfo";
/// Where the mock serves its peers list.
const PEERS: &str = "/api/v1/instance/peers";

/// One path the mock answers.
#[derive(Clone, Debug)]
struct Route {
    /// The request path.
    path: &'static str,
    /// The status of the answer.
    status: StatusCode,
    /// The body of the answer.
    body: String,
}

/// What the mock answers, and the hits it counts.
#[derive(Clone, Debug)]
struct Served {
    /// Requests the mock answered.
    hits: Arc<AtomicUsize>,
    /// The paths it knows; any other is a 404.
    routes: Arc<Vec<Route>>,
}

/// Counts the hit and answers the route of the path.
async fn serve(State(served): State<Served>, uri: Uri) -> Response {
    let _hits = served.hits.fetch_add(1, Ordering::SeqCst);
    let Some(route) = served.routes.iter().find(|route| route.path == uri.path()) else {
        return StatusCode::NOT_FOUND.into_response();
    };
    (
        route.status,
        [(header::CONTENT_TYPE, "application/json")],
        route.body.clone(),
    )
        .into_response()
}

/// A mock peer serving what `routes` builds from its origin.
///
/// Returns that origin and the hit counter.
async fn mock_peer<F>(routes: F) -> (String, Arc<AtomicUsize>)
where
    F: FnOnce(&str) -> Vec<Route>,
{
    let listener = bind().await;
    let base = origin(&listener);
    let hits = Arc::new(AtomicUsize::new(0));
    let served = Served {
        hits: Arc::clone(&hits),
        routes: Arc::new(routes(&base)),
    };
    let app = Router::new().fallback(serve).with_state(served);
    let _server = spawn(listener, app);
    (base, hits)
}

/// A `200` answer of `body` at `path`.
fn ok(path: &'static str, body: &Value) -> Route {
    Route {
        path,
        status: StatusCode::OK,
        body: body.to_string(),
    }
}

/// A discovery route linking each `(rel, href)` pair.
fn discovery(links: &[(&str, String)]) -> Route {
    let links: Vec<Value> = links
        .iter()
        .map(|(rel, href)| json!({"rel": rel, "href": href}))
        .collect();
    ok(DISCOVERY, &json!({ "links": links }))
}

/// The state under test: `pool` on the test config, with a loopback client.
fn test_state(pool: PgPool) -> AppState {
    AppState {
        http_client: HttpClient::new_for_tests("Wired (https://test.example)"),
        ..AppState::for_tests(pool, Config::for_tests())
    }
}

/// The facts read off a mock whose only 2.0 document is `document`.
async fn facts_of(document: &Value) -> NodeInfoFacts {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (base, _hits) = mock_peer(|base| {
        vec![
            discovery(&[(REL_2_0, format!("{base}/nodeinfo/2.0"))]),
            ok("/nodeinfo/2.0", document),
        ]
    })
    .await;
    fetch_nodeinfo(&state, &base)
        .await
        .expect("the nodeinfo reads")
}

/// The message of the `Http` error a mock with `links` is answered with.
async fn refusal_of(links: &[(&str, String)]) -> String {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (base, hits) = mock_peer(|_base| vec![discovery(links)]).await;
    let outcome = fetch_nodeinfo(&state, &base).await;
    assert_eq!(
        hits.load(Ordering::SeqCst),
        1,
        "only the discovery was read"
    );
    match outcome {
        Err(BackgroundFetchError::Http(message)) => message,
        Ok(_)
        | Err(
            BackgroundFetchError::Busy
            | BackgroundFetchError::Object(_)
            | BackgroundFetchError::Status(_),
        ) => String::new(),
    }
}

/// What `fetch_peers` answers for a peers route of `status` and `body`.
async fn peers_of(status: StatusCode, body: &str) -> Result<Vec<String>, BackgroundFetchError> {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (base, _hits) = mock_peer(|_base| {
        vec![Route {
            path: PEERS,
            status,
            body: body.to_owned(),
        }]
    })
    .await;
    fetch_peers(&state, &base).await
}

/// With both links offered, the 2.1 document is the one read.
#[tokio::test]
async fn nodeinfo_prefers_2_1() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (base, _hits) = mock_peer(|base| {
        vec![
            discovery(&[
                (REL_2_0, format!("{base}/nodeinfo/2.0")),
                (REL_2_1, format!("{base}/nodeinfo/2.1")),
            ]),
            ok("/nodeinfo/2.0", &json!({"software": {"name": "old"}})),
            ok("/nodeinfo/2.1", &json!({"software": {"name": "new"}})),
        ]
    })
    .await;

    let facts = fetch_nodeinfo(&state, &base)
        .await
        .expect("the nodeinfo reads");

    assert_eq!(facts.software, "new", "the 2.1 document is read");
}

/// Software and usage come through, unknown fields ignored.
#[tokio::test]
async fn nodeinfo_reads_software_and_usage() {
    let facts = facts_of(&json!({
        "version": "2.0",
        "software": {"name": "mastodon", "version": "4.3.2"},
        "usage": {
            "users": {"total": 120, "activeMonth": 45, "activeHalfyear": 80},
            "localPosts": 98765,
        },
        "openRegistrations": false,
        "metadata": {},
    }))
    .await;

    assert_eq!(
        facts,
        NodeInfoFacts {
            software: "mastodon".to_owned(),
            active_month: Some(45),
            local_posts: Some(98765),
        },
        "every fact is read"
    );
}

/// The software name is compared in lowercase.
#[tokio::test]
async fn software_names_are_lowercased() {
    let facts = facts_of(&json!({"software": {"name": "Pleroma"}})).await;

    assert_eq!(facts.software, "pleroma", "the name is lowercased");
}

/// A document without `usage` states no counts.
#[tokio::test]
async fn missing_usage_is_none() {
    let facts = facts_of(&json!({"software": {"name": "akkoma"}})).await;

    assert_eq!(facts.active_month, None, "no active users are stated");
    assert_eq!(facts.local_posts, None, "no posts are stated");
}

/// Negative counts are not believed.
#[tokio::test]
async fn negative_counts_are_none() {
    let facts = facts_of(&json!({
        "software": {"name": "wired"},
        "usage": {"users": {"activeMonth": -1}, "localPosts": -5},
    }))
    .await;

    assert_eq!(facts.active_month, None, "negative users are dropped");
    assert_eq!(facts.local_posts, None, "negative posts are dropped");
}

/// A link to another host is never followed.
#[tokio::test]
async fn a_link_to_another_host_is_refused() {
    let href = "https://elsewhere.example/nodeinfo/2.0".to_owned();

    let message = refusal_of(&[(REL_2_0, href)]).await;

    assert_eq!(
        message, "nodeinfo link leaves the host",
        "the link is refused"
    );
}

/// A link that is not an absolute URL is not on the host.
#[tokio::test]
async fn a_relative_link_is_refused() {
    let message = refusal_of(&[(REL_2_0, "/nodeinfo/2.0".to_owned())]).await;

    assert_eq!(
        message, "nodeinfo link leaves the host",
        "the link is refused"
    );
}

/// Only the 2.x schemas are read.
#[tokio::test]
async fn no_2x_link_is_an_error() {
    let rel = "http://nodeinfo.diaspora.software/ns/schema/1.0";

    let message = refusal_of(&[(rel, "https://m.example/nodeinfo/1.0".to_owned())]).await;

    assert_eq!(message, "no nodeinfo 2.x link", "1.0 is not accepted");
}

/// The peers list is answered as served.
#[tokio::test]
async fn peers_are_read() {
    let peers = peers_of(StatusCode::OK, r#"["mastodon.social","poster.place"]"#)
        .await
        .expect("the list reads");

    assert_eq!(peers, ["mastodon.social", "poster.place"], "both, in order");
}

/// A host that does not offer the list has no peers to report.
#[tokio::test]
async fn a_disabled_peers_api_is_an_empty_list() {
    for status in [
        StatusCode::UNAUTHORIZED,
        StatusCode::FORBIDDEN,
        StatusCode::NOT_FOUND,
    ] {
        let peers = peers_of(status, "{}")
            .await
            .expect("a disabled API is no error");

        assert!(peers.is_empty(), "{status} answers an empty list");
    }
}

/// Any other failure reaches the caller.
#[tokio::test]
async fn a_server_error_is_reported() {
    let outcome = peers_of(StatusCode::INTERNAL_SERVER_ERROR, "{}").await;

    assert!(
        matches!(outcome, Err(BackgroundFetchError::Status(500))),
        "the status is carried"
    );
}

/// With no permit free, neither probe sends anything.
#[tokio::test]
async fn a_saturated_permit_answers_busy() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (base, hits) = mock_peer(|_base| Vec::new()).await;
    let _held = Arc::clone(&state.background_fetches)
        .try_acquire_many_owned(2)
        .expect("both permits are free");

    let nodeinfo = fetch_nodeinfo(&state, &base).await;
    let peers = fetch_peers(&state, &base).await;

    assert!(
        matches!(nodeinfo, Err(BackgroundFetchError::Busy)),
        "the nodeinfo probe is refused"
    );
    assert!(
        matches!(peers, Err(BackgroundFetchError::Busy)),
        "the peers fetch is refused"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing was sent");
}

/// Only `Mastodon`, its `Hometown` fork and `WiredBE` serve trends.
#[test]
fn trends_software_is_recognised() {
    for software in ["mastodon", "hometown", "wired"] {
        assert!(has_trends(software), "{software} serves trends");
    }
    for software in ["pleroma", "akkoma", "misskey", "gotosocial"] {
        assert!(!has_trends(software), "{software} serves none");
    }
}

/// The override wins; without one the host is asked over HTTPS.
#[test]
fn origin_for_uses_the_override() {
    assert_eq!(
        origin_for("m.example", Some("http://127.0.0.1:1")),
        "http://127.0.0.1:1",
        "the override is used"
    );
    assert_eq!(
        origin_for("m.example", None),
        "https://m.example",
        "the host is used"
    );
}

/// An instance-policy `reject` row bars the host.
#[tokio::test]
async fn a_policy_rejected_host_is_barred() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let inserted = sqlx::query(
        "INSERT INTO instance_policy_domains (domain, action) VALUES ('bad.example', 'reject')",
    )
    .execute(&pool)
    .await
    .expect("the policy row inserts");
    assert_eq!(inserted.rows_affected(), 1, "the row is there");

    let bar = host_bar(&test_state(pool), "bad.example")
        .await
        .expect("the gate reads");

    assert_eq!(bar, Some(HostBar::Rejected), "the host is rejected");
}

/// The MRF `simple` reject list bars the host too.
#[tokio::test]
async fn an_mrf_rejected_host_is_barred() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    runtime_config::write(
        &pool,
        ":pleroma",
        ":mrf",
        &json!({"policies": ["simple"], "simple": {"reject": ["mrf.example"]}}),
    )
    .await
    .expect("the MRF entry is stored");

    let bar = host_bar(&test_state(pool), "mrf.example")
        .await
        .expect("the gate reads");

    assert_eq!(bar, Some(HostBar::Rejected), "the host is rejected");
}

/// A host marked unreachable for longer than the grace is barred.
#[tokio::test]
async fn an_unreachable_host_is_barred() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = test_state(pool.clone());
    let since = Utc::now() - unreachable_grace(&state) - TimeDelta::days(1);
    instance::set_unreachable(&pool, "gone.example", since)
        .await
        .expect("the mark is stored");

    let bar = host_bar(&state, "gone.example")
        .await
        .expect("the gate reads");

    assert_eq!(bar, Some(HostBar::Unreachable), "the host is unreachable");
}

/// A host nothing is held against is open.
#[tokio::test]
async fn an_ordinary_host_is_open() {
    let db = crate::test_db::test_db().await.expect("test database slot");

    let bar = host_bar(&test_state(db.pool().clone()), "fine.example")
        .await
        .expect("the gate reads");

    assert_eq!(bar, None, "nothing bars the host");
}
