//! Tests of other servers' directories, through the client router and a mock homeserver.
//!
//! The mock speaks plain HTTP on loopback, so the federation client is
//! switched to the `http` scheme; names are IP literals with a port, which the
//! resolver takes without any DNS. The answer cache is aged by a
//! [`ManualClock`], never by waiting.

use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    routing::any,
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::tests::{call, make_room};
use crate::{
    config::{Config, Toggle},
    matrix::{
        ephemeral::fixtures::{Signed, signed},
        federation::client::FederationClient,
        media::test_rig::with_matrix,
    },
    rate_limit::ManualClock,
    state::AppState,
    test_db::{TestDb, test_db},
    test_support::app_state_with,
};

/// The path of the directory on a federation server.
const PATH: &str = "/_matrix/federation/v1/publicRooms";
/// A server that nothing listens on: connecting is refused at once.
const NOBODY: &str = "127.0.0.1:1";

/// One request the mock saw.
#[derive(Clone, Debug)]
struct Seen {
    /// The verb.
    method: String,
    /// The path and query.
    target: String,
    /// The `Authorization` header.
    authorization: String,
    /// The JSON body, when there was one.
    body: Option<Value>,
}

/// What the mock answers, and what it saw.
#[derive(Clone)]
struct Mock {
    /// The status a `POST` is answered with; a `GET` is always answered 200.
    post_status: StatusCode,
    /// The page a success carries.
    page: Value,
    /// Every request, in order.
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// The mock's only route: records the request and answers as configured.
async fn directory(
    State(mock): State<Mock>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    mock.seen
        .lock()
        .expect("the log is not poisoned")
        .push(Seen {
            method: method.as_str().to_owned(),
            target: uri
                .path_and_query()
                .map_or_else(String::new, ToString::to_string),
            authorization,
            body: serde_json::from_slice(&body).ok(),
        });
    if method == Method::POST && mock.post_status != StatusCode::OK {
        return (
            mock.post_status,
            Json(json!({"errcode": "M_UNRECOGNIZED", "error": "no such POST"})),
        );
    }
    (StatusCode::OK, Json(mock.page))
}

/// The page the mock gives: a room with a field this server does not know.
fn page() -> Value {
    json!({
        "chunk": [{
            "room_id": "!far:far.test",
            "name": "Far Away",
            "num_joined_members": 3,
            "world_readable": true,
            "guest_can_join": false,
            "join_rule": "public",
            "a_future_field": {"nested": [1, 2]}
        }],
        "total_room_count_estimate": 41,
        "next_batch": "remote-next",
        "prev_batch": "remote-prev"
    })
}

/// A mock homeserver, the app state that reaches it, and what steers both.
struct Rig {
    /// The state the client router is served with.
    state: AppState,
    /// The mock's server name: `127.0.0.1:<port>`.
    destination: String,
    /// What the mock saw.
    seen: Arc<Mutex<Vec<Seen>>>,
    /// The federation client's clock.
    clock: Arc<ManualClock>,
    /// The database slot, held for the test.
    db: TestDb,
}

impl Rig {
    /// A rig whose mock answers `POST` with `post_status`; federation is on or off.
    async fn new(post_status: StatusCode, federation: bool) -> Self {
        Self::with_page(post_status, federation, page()).await
    }

    /// As [`new`](Self::new), the mock's successes carrying `page`.
    async fn with_page(post_status: StatusCode, federation: bool, page: Value) -> Self {
        let db = test_db().await.expect("test database slot");
        let mut state = with_matrix(
            app_state_with(db.pool(), |config: &mut Config| {
                config.rate_limit.enabled = Toggle::new(false);
                config.matrix.federation = federation.into();
            }),
            db.pool(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
        let destination = listener.local_addr().expect("a local address").to_string();
        let mock = Mock {
            post_status,
            page,
            seen: Arc::default(),
        };
        let seen = Arc::clone(&mock.seen);
        let app = Router::new().route(PATH, any(directory)).with_state(mock);
        drop(tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                tracing::debug!("mock homeserver stopped: {err}");
            }
        }));
        let clock = Arc::new(ManualClock::new());
        let key = Arc::clone(&state.matrix.as_ref().expect("Matrix state").signing_key);
        let federation_client = FederationClient::for_tests(db.pool(), key, &state.config.matrix)
            .with_clock(Arc::<ManualClock>::clone(&clock))
            .with_plain_http();
        Arc::get_mut(state.matrix.as_mut().expect("Matrix state"))
            .expect("the state is not shared yet")
            .federation = federation_client;
        Self {
            state,
            destination,
            seen,
            clock,
            db,
        }
    }

    /// A signed-in user.
    async fn user(&self, nickname: &str) -> Signed {
        signed(self.db.pool(), &self.state, nickname).await
    }

    /// Everything the mock has seen so far.
    fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("the log is not poisoned").clone()
    }

    /// `GET /v3/publicRooms?server=<the mock>{extra}`.
    async fn get(&self, extra: &str) -> (StatusCode, Value) {
        let uri = format!("/v3/publicRooms?server={}{extra}", self.destination);
        call(&self.state, "GET", &uri, None, None).await
    }

    /// `POST /v3/publicRooms?server=<the mock>` as `who`, with `body`.
    async fn post(&self, who: &Signed, body: &Value) -> (StatusCode, Value) {
        let uri = format!("/v3/publicRooms?server={}", self.destination);
        call(&self.state, "POST", &uri, Some(who), Some(body)).await
    }
}

/// The verbs of `seen`, in order.
fn verbs(seen: &[Seen]) -> Vec<&str> {
    seen.iter().map(|request| request.method.as_str()).collect()
}

/// Asserts that `answer` is `status` with Matrix error `errcode`.
fn assert_error(answer: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(answer.0, status, "status of {}", answer.1);
    assert_eq!(answer.1["errcode"], errcode, "errcode of {}", answer.1);
}

/// A signed `POST` carries the filter, limit and since; the page comes back as it was.
#[tokio::test]
async fn a_remote_directory_is_asked_by_post() {
    let rig = Rig::new(StatusCode::OK, true).await;
    let alice = rig.user("remote_post").await;
    let body = json!({
        "filter": {"generic_search_term": "cats", "room_types": [null, "m.space"]},
        "limit": 5,
        "since": "remote-token"
    });

    let answer = rig.post(&alice, &body).await;

    assert_eq!(
        answer,
        (StatusCode::OK, page()),
        "the page, chunk and tokens as is"
    );
    let seen = rig.seen();
    assert_eq!(seen.len(), 1, "one request");
    assert_eq!(seen[0].method, "POST", "the verb");
    assert_eq!(seen[0].target, PATH, "the path");
    assert_eq!(seen[0].body, Some(body), "the filter, limit and since");
    assert!(
        seen[0].authorization.starts_with("X-Matrix "),
        "signed: {}",
        seen[0].authorization
    );
}

/// A `GET` of ours reaches the remote as a `POST` with `limit` and `since`.
#[tokio::test]
async fn a_remote_get_passes_limit_and_since_on() {
    let rig = Rig::new(StatusCode::OK, true).await;

    let answer = rig.get("&limit=7&since=abc").await;

    assert_eq!(answer, (StatusCode::OK, page()), "the page as is");
    let seen = rig.seen();
    assert_eq!(verbs(&seen), ["POST"], "asked once, by POST");
    assert_eq!(
        seen[0].body,
        Some(json!({"filter": {}, "limit": 7, "since": "abc"})),
        "limit and since, no filter"
    );
}

/// A server with no `POST` (404 or 405) is asked again by `GET`.
#[tokio::test]
async fn a_missing_post_falls_back_to_get() {
    for refusal in [StatusCode::NOT_FOUND, StatusCode::METHOD_NOT_ALLOWED] {
        let rig = Rig::new(refusal, true).await;

        let answer = rig.get("&limit=5&since=s%2F0").await;

        assert_eq!(
            answer,
            (StatusCode::OK, page()),
            "{refusal}: the page as is"
        );
        let seen = rig.seen();
        assert_eq!(seen.len(), 2, "{refusal}: two requests");
        assert_eq!(verbs(&seen), ["POST", "GET"], "{refusal}: POST, then GET");
        assert_eq!(
            seen[1].target,
            format!("{PATH}?limit=5&since=s%2F0"),
            "{refusal}: limit and since in the query"
        );
        assert_eq!(seen[1].body, None, "{refusal}: a GET has no body");
        assert!(
            seen[1].authorization.starts_with("X-Matrix "),
            "{refusal}: the GET is signed"
        );
    }
}

/// Any other error of the remote is a 502 and is not retried by `GET`.
#[tokio::test]
async fn another_error_is_a_502_without_a_fallback() {
    for failure in [StatusCode::FORBIDDEN, StatusCode::INTERNAL_SERVER_ERROR] {
        let rig = Rig::new(failure, true).await;

        let answer = rig.get("").await;

        assert_error(&answer, StatusCode::BAD_GATEWAY, "M_UNKNOWN");
        assert_eq!(verbs(&rig.seen()), ["POST"], "{failure}: no second try");
    }
}

/// An answer is kept for 60 seconds per server and request.
#[tokio::test]
async fn an_answer_is_cached_for_sixty_seconds() {
    let rig = Rig::new(StatusCode::OK, true).await;
    let alice = rig.user("remote_cache").await;

    let first = rig.get("&limit=5").await;
    let again = rig.get("&limit=5").await;
    assert_eq!(first, again, "the same page");
    assert_eq!(rig.seen().len(), 1, "the second read came from the cache");

    let other_limit = rig.get("&limit=6").await;
    assert_eq!(other_limit.0, StatusCode::OK, "another limit");
    assert_eq!(rig.seen().len(), 2, "another request is another entry");

    let filtered = json!({"filter": {"generic_search_term": "x"}, "limit": 5});
    let by_post = rig.post(&alice, &filtered).await;
    assert_eq!(by_post.0, StatusCode::OK, "another filter");
    assert_eq!(rig.seen().len(), 3, "another filter is another entry");
    let by_post_again = rig.post(&alice, &filtered).await;
    assert_eq!(by_post_again, by_post, "the same filter");
    assert_eq!(rig.seen().len(), 3, "and is served from the cache");

    rig.clock.advance(Duration::from_secs(59));
    let _still = rig.get("&limit=5").await;
    assert_eq!(rig.seen().len(), 3, "59 seconds on: still cached");

    rig.clock.advance(Duration::from_secs(2));
    let fresh = rig.get("&limit=5").await;
    assert_eq!(fresh, first, "the same page");
    assert_eq!(rig.seen().len(), 4, "61 seconds on: asked again");
}

/// A server that cannot be reached is a 502 `M_UNKNOWN`, by `GET` and by `POST`.
#[tokio::test]
async fn an_unreachable_server_is_a_502() {
    let rig = Rig::new(StatusCode::OK, true).await;
    let alice = rig.user("remote_down").await;

    let get = call(
        &rig.state,
        "GET",
        &format!("/v3/publicRooms?server={NOBODY}"),
        None,
        None,
    )
    .await;
    let post = call(
        &rig.state,
        "POST",
        &format!("/v3/publicRooms?server={NOBODY}"),
        Some(&alice),
        Some(&json!({})),
    )
    .await;

    assert_error(&get, StatusCode::BAD_GATEWAY, "M_UNKNOWN");
    assert_error(&post, StatusCode::BAD_GATEWAY, "M_UNKNOWN");
    assert!(rig.seen().is_empty(), "the mock was not involved");
}

/// A remote answer that is no directory page is a 502.
#[tokio::test]
async fn an_answer_without_a_chunk_is_a_502() {
    for wrong in [json!({"rooms": []}), json!([]), json!("rooms"), json!(null)] {
        let rig = Rig::with_page(StatusCode::OK, true, wrong.clone()).await;

        let answer = rig.get("").await;

        assert_error(&answer, StatusCode::BAD_GATEWAY, "M_UNKNOWN");
        assert_eq!(rig.seen().len(), 1, "{wrong}: the remote was asked");
    }
}

/// With federation off nobody is asked, and a bad server name is a 400.
#[tokio::test]
async fn federation_off_and_bad_names_are_refused() {
    let off = Rig::new(StatusCode::OK, false).await;
    let refused = off.get("").await;
    assert_error(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert!(off.seen().is_empty(), "nothing was sent");

    let on = Rig::new(StatusCode::OK, true).await;
    let malformed = call(
        &on.state,
        "GET",
        "/v3/publicRooms?server=not%20a%20server",
        None,
        None,
    )
    .await;
    assert_error(&malformed, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

/// This server's own name is listed locally, never sent anywhere.
#[tokio::test]
async fn our_own_name_is_not_sent_to_the_remote() {
    let rig = Rig::new(StatusCode::OK, true).await;
    let alice = rig.user("remote_own").await;
    let room = make_room(&rig.state, &alice, &json!({"visibility": "public"})).await;
    let ours = rig.state.config.matrix.server_name.clone();

    let (status, listing) = call(
        &rig.state,
        "GET",
        &format!("/v3/publicRooms?server={ours}"),
        None,
        None,
    )
    .await;

    assert_eq!(status, StatusCode::OK, "listed: {listing}");
    assert_eq!(listing["chunk"][0]["room_id"], room, "our room");
    assert!(rig.seen().is_empty(), "no request left this server");
}
