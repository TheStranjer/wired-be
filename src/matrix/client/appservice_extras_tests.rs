//! Application service extras through the client router: user and alias
//! queries and ping, against a mock service on loopback.

mod events;

use std::{
    future,
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    routing::{get, post},
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;

use super::test_accounts::{Signed, call, quiet_state, user};
use crate::{
    matrix::appservice::{AppServiceRegistry, ping::ping},
    models::matrix_account,
    state::AppState,
    test_db::{TestDb, test_db},
};

/// The `Authorization` header of the registered service.
const SERVICE: &str = "Bearer bridge-as-secret";
/// The `Authorization` header the mock expects.
const HOMESERVER: &str = "Bearer bridge-hs-secret";
/// The ID of the registered service.
const ID: &str = "bridge";
/// The mock status that never answers.
const HANG: u16 = 0;
/// The ping route of the registered service.
const PING: &str = "/v1/appservice/bridge/ping";

/// What the mock keeps and answers.
#[derive(Debug)]
struct Mock {
    /// Every request: what was asked, and its `Authorization` header.
    asked: Mutex<Vec<(String, String)>>,
    /// The status to answer with; 200 also creates what was asked about.
    status: AtomicU16,
    /// The server, for the mock to call back.
    server: OnceLock<AppState>,
}

impl Mock {
    /// Notes a request and returns the status to answer it with.
    async fn answer(&self, what: String, headers: &HeaderMap) -> StatusCode {
        let authorization = headers
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned();
        self.asked
            .lock()
            .expect("the log")
            .push((what, authorization));
        let status = self.status.load(Ordering::SeqCst);
        if status == HANG {
            future::pending::<()>().await;
        }
        StatusCode::from_u16(status).expect("a status")
    }

    /// Calls the server as the service, which must succeed.
    async fn call_back(&self, path: &str, body: &Value) {
        let state = self.server.get().expect("the server is set");
        let (status, answer) = call(state, "POST", path, SERVICE, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
    }
}

/// The localpart of a user ID or alias.
fn localpart(name: &str) -> &str {
    let rest = name.get(1..).unwrap_or_default();
    rest.split_once(':').map_or(rest, |(local, _)| local)
}

/// `GET /_matrix/app/v1/users/{userId}`: registers the user.
async fn query_user(
    State(mock): State<Arc<Mock>>,
    Path(user_id): Path<String>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let status = mock.answer(format!("user {user_id}"), &headers).await;
    if status == StatusCode::OK {
        let body = json!({
            "type": "m.login.application_service",
            "username": localpart(&user_id),
            "inhibit_login": true,
        });
        mock.call_back("/v3/register", &body).await;
    }
    (status, Json(json!({})))
}

/// `GET /_matrix/app/v1/rooms/{roomAlias}`: creates the room.
async fn query_room(
    State(mock): State<Arc<Mock>>,
    Path(alias): Path<String>,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let status = mock.answer(format!("room {alias}"), &headers).await;
    if status == StatusCode::OK {
        let body = json!({"preset": "public_chat", "room_alias_name": localpart(&alias)});
        mock.call_back("/v3/createRoom", &body).await;
    }
    (status, Json(json!({})))
}

/// `POST /_matrix/app/v1/ping`.
async fn take_ping(
    State(mock): State<Arc<Mock>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let status = mock.answer(format!("ping {body}"), &headers).await;
    (status, Json(json!({"said": "pong"})))
}

/// A server with one application service, its mock, and a local user.
struct Rig {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The server.
    state: AppState,
    /// What the mock received and answers.
    mock: Arc<Mock>,
    /// A user outside every namespace.
    alice: Signed,
}

/// How a [`rig`] differs from the usual.
#[derive(Clone, Copy, Debug)]
enum Setup {
    /// The mock listens and the registration says nothing of rate limits.
    Usual,
    /// `url: null`.
    NoUrl,
    /// A `url` nothing listens on.
    Unreachable,
    /// The limiter is on and the registration says `rate_limited` so.
    Limited(Option<bool>),
}

/// Serves the mock on loopback and returns its URL.
async fn serve(mock: Arc<Mock>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let url = format!("http://{}", listener.local_addr().expect("an address"));
    let app = Router::new()
        .route("/_matrix/app/v1/users/{user_id}", get(query_user))
        .route("/_matrix/app/v1/rooms/{alias}", get(query_room))
        .route("/_matrix/app/v1/ping", post(take_ping))
        .with_state(mock);
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("mock application service stopped: {err}");
        }
    }));
    url
}

/// A rig set up as `setup` says.
async fn rig(setup: Setup) -> Rig {
    let db = test_db().await.expect("test database slot");
    let mock = Arc::new(Mock {
        asked: Mutex::new(Vec::new()),
        status: AtomicU16::new(200),
        server: OnceLock::new(),
    });
    let url = match setup {
        Setup::NoUrl => Value::Null,
        Setup::Unreachable => {
            let closed = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
            json!(format!(
                "http://{}",
                closed.local_addr().expect("an address")
            ))
        }
        Setup::Usual | Setup::Limited(_) => json!(serve(Arc::clone(&mock)).await),
    };
    let mut registration = json!({
        "id": ID,
        "url": url,
        "as_token": "bridge-as-secret",
        "hs_token": "bridge-hs-secret",
        "sender_localpart": "bridgebot",
        "namespaces": {
            "users": [{"exclusive": true, "regex": "@_bridge_.*:.*"}],
            "aliases": [{"exclusive": true, "regex": "#_bridge_.*:.*"}],
        },
    });
    let mut state = quiet_state(db.pool());
    if let Setup::Limited(flag) = setup {
        if let Some(value) = flag {
            registration["rate_limited"] = json!(value);
        }
        events::limit(&mut state);
    }
    let dir = TempDir::new().expect("a directory");
    let path = dir.path().join("bridge.yaml");
    std::fs::write(&path, registration.to_string()).expect("the file writes");
    let registry = AppServiceRegistry::load(&[path], &state.config.matrix.server_name)
        .await
        .expect("the registration loads");
    let matrix = state.matrix.as_mut().and_then(Arc::get_mut);
    matrix.expect("the only handle").app_services = registry;
    assert!(mock.server.set(state.clone()).is_ok(), "set once");
    let alice = user(db.pool(), &state, "alice").await;
    Rig {
        _db: db,
        state,
        mock,
        alice,
    }
}

impl Rig {
    /// Makes a request.
    async fn call(
        &self,
        method: &str,
        path: &str,
        bearer: &str,
        body: &Value,
    ) -> (StatusCode, Value) {
        call(&self.state, method, path, bearer, body).await
    }

    /// Makes a request that must succeed.
    async fn ok(&self, method: &str, path: &str, bearer: &str, body: &Value) -> Value {
        let (status, answer) = self.call(method, path, bearer, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        answer
    }

    /// A `GET` as alice.
    async fn read(&self, path: &str) -> (StatusCode, Value) {
        self.call("GET", path, &self.alice.bearer, &Value::Null)
            .await
    }

    /// A room made as `bearer` with `body`.
    async fn room(&self, bearer: &str, body: &Value) -> String {
        let created = self.ok("POST", "/v3/createRoom", bearer, body).await;
        created["room_id"].as_str().expect("a room").to_owned()
    }

    /// The `origin_server_ts` of the event `answer` names, read by the service.
    async fn stamp(&self, room: &str, answer: &Value) -> i64 {
        let id = answer["event_id"].as_str().expect("an event");
        let path = format!("/v3/rooms/{room}/event/{id}");
        let event = self.ok("GET", &path, SERVICE, &Value::Null).await;
        event["origin_server_ts"].as_i64().expect("a time")
    }

    /// The user ID of `localpart` here.
    fn id(&self, localpart: &str) -> String {
        format!("@{localpart}:{}", self.state.config.matrix.server_name)
    }

    /// The path-encoded alias `#localpart` here.
    fn alias(&self, localpart: &str) -> String {
        format!("%23{localpart}:{}", self.state.config.matrix.server_name)
    }

    /// What the mock was asked so far, every time with the `hs_token`.
    fn asked(&self) -> Vec<String> {
        let log = self.mock.asked.lock().expect("the log").clone();
        log.into_iter()
            .map(|(what, authorization)| {
                assert_eq!(authorization, HOMESERVER, "{what}");
                what
            })
            .collect()
    }

    /// Sets what the mock answers.
    fn mock_answers(&self, status: u16) {
        self.mock.status.store(status, Ordering::SeqCst);
    }
}

/// A profile lookup of a missing namespaced user has the service register it, once.
#[tokio::test]
async fn a_profile_lookup_provisions_a_namespaced_user() {
    let rig = rig(Setup::Usual).await;
    let ghost = rig.id("_bridge_new");
    for _ in 0..2 {
        let (status, answer) = rig.read(&format!("/v3/profile/{ghost}")).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(answer["displayname"], "_bridge_new", "{answer}");
    }
    assert_eq!(rig.asked(), [format!("user {ghost}")], "asked once");
}

/// Existing users, users outside the namespace, the sender and availability checks ask nothing.
#[tokio::test]
async fn nothing_is_asked_about_other_users() {
    let rig = rig(Setup::Usual).await;
    for (name, want) in [
        ("alice", StatusCode::OK),
        ("nobody", StatusCode::NOT_FOUND),
        ("bridgebot", StatusCode::NOT_FOUND),
    ] {
        let (status, answer) = rig.read(&format!("/v3/profile/{}", rig.id(name))).await;
        assert_eq!(status, want, "{name}: {answer}");
    }
    let (status, answer) = rig
        .read("/v3/register/available?username=_bridge_free")
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert!(rig.asked().is_empty(), "{:?}", rig.asked());
}

/// A refusal or an unreachable service is a user not found.
#[tokio::test]
async fn a_failed_user_query_is_not_found() {
    for (setup, status) in [
        (Setup::Usual, 404),
        (Setup::Usual, 500),
        (Setup::Unreachable, 200),
        (Setup::NoUrl, 200),
    ] {
        let rig = rig(setup).await;
        rig.mock_answers(status);
        let path = format!("/v3/profile/{}", rig.id("_bridge_gone"));
        let (found, answer) = rig.read(&path).await;
        assert_eq!(found, StatusCode::NOT_FOUND, "{setup:?} {status}: {answer}");
    }
}

/// Invites, by `/invite` and by `createRoom`, provision the invitee.
#[tokio::test]
async fn an_invite_provisions_the_invitee() {
    let rig = rig(Setup::Usual).await;
    let (first, second) = (rig.id("_bridge_one"), rig.id("_bridge_two"));
    let created = rig
        .ok(
            "POST",
            "/v3/createRoom",
            &rig.alice.bearer,
            &json!({"invite": [first]}),
        )
        .await;
    let room = created["room_id"].as_str().expect("a room");
    let path = format!("/v3/rooms/{room}/invite");
    let _answer = rig
        .ok(
            "POST",
            &path,
            &rig.alice.bearer,
            &json!({"user_id": second}),
        )
        .await;
    assert_eq!(
        rig.asked(),
        [format!("user {first}"), format!("user {second}")]
    );
    for localpart in ["_bridge_one", "_bridge_two"] {
        let account = matrix_account::get_by_localpart(&rig.state.db, localpart)
            .await
            .expect("reads");
        assert!(account.is_some(), "{localpart} is registered");
    }
}

/// Resolving a missing alias, and joining by one, have the service create the room, once.
#[tokio::test]
async fn an_alias_query_creates_the_room() {
    let rig = rig(Setup::Usual).await;
    let path = format!("/v3/directory/room/{}", rig.alias("_bridge_chan"));
    let (status, first) = rig.read(&path).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let (_, again) = rig.read(&path).await;
    assert_eq!(again["room_id"], first["room_id"], "the same room");
    let join = format!("/v3/join/{}", rig.alias("_bridge_hall"));
    let joined = rig.ok("POST", &join, &rig.alice.bearer, &json!({})).await;
    assert!(joined["room_id"].is_string(), "{joined}");
    let server = &rig.state.config.matrix.server_name;
    assert_eq!(
        rig.asked(),
        [
            format!("room #_bridge_chan:{server}"),
            format!("room #_bridge_hall:{server}"),
        ]
    );
}

/// A refused alias query, and an alias outside the namespace, are not found.
#[tokio::test]
async fn a_failed_alias_query_is_not_found() {
    let rig = rig(Setup::Usual).await;
    rig.mock_answers(404);
    for name in ["_bridge_none", "elsewhere"] {
        let path = format!("/v3/directory/room/{}", rig.alias(name));
        let (status, answer) = rig.read(&path).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{name}: {answer}");
    }
    assert_eq!(rig.asked().len(), 1, "only the namespaced one is asked");
}

/// A ping reaches the service with the transaction ID and reports how long it took.
#[tokio::test]
async fn a_ping_reaches_the_service() {
    let rig = rig(Setup::Usual).await;
    for body in [json!({"transaction_id": "meow"}), json!({})] {
        let answer = rig.ok("POST", PING, SERVICE, &body).await;
        assert!(answer["duration_ms"].is_u64(), "{answer}");
    }
    assert_eq!(
        rig.asked(),
        [r#"ping {"transaction_id":"meow"}"#, "ping {}"]
    );
}

/// Only the service itself may ping it.
#[tokio::test]
async fn only_the_service_may_ping_itself() {
    let rig = rig(Setup::Usual).await;
    for (path, bearer) in [
        (PING, rig.alice.bearer.as_str()),
        ("/v1/appservice/other/ping", SERVICE),
    ] {
        let (status, answer) = rig.call("POST", path, bearer, &json!({})).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{path}: {answer}");
        assert_eq!(answer["errcode"], "M_FORBIDDEN", "{answer}");
    }
    assert!(rig.asked().is_empty(), "nothing was pinged");
}

/// A bad status is passed on with its body.
#[tokio::test]
async fn a_ping_answered_badly_is_a_bad_status() {
    let rig = rig(Setup::Usual).await;
    rig.mock_answers(403);
    let (status, answer) = rig.call("POST", PING, SERVICE, &json!({})).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY, "{answer}");
    assert_eq!(answer["errcode"], "M_BAD_STATUS", "{answer}");
    assert_eq!(answer["status"], 403, "{answer}");
    assert_eq!(answer["body"], r#"{"said":"pong"}"#, "{answer}");
}

/// No URL and no connection each have their error.
#[tokio::test]
async fn a_ping_without_a_way_there_fails() {
    for (setup, status, errcode) in [
        (Setup::NoUrl, StatusCode::BAD_REQUEST, "M_URL_NOT_SET"),
        (
            Setup::Unreachable,
            StatusCode::BAD_GATEWAY,
            "M_CONNECTION_FAILED",
        ),
    ] {
        let rig = rig(setup).await;
        let (found, answer) = rig.call("POST", PING, SERVICE, &json!({})).await;
        assert_eq!(found, status, "{setup:?}: {answer}");
        assert_eq!(answer["errcode"], errcode, "{answer}");
    }
}

/// A service that does not answer in time is a connection timeout.
#[tokio::test]
async fn a_ping_that_is_not_answered_times_out() {
    let rig = rig(Setup::Usual).await;
    rig.mock_answers(HANG);
    let matrix = rig.state.matrix.as_deref().expect("Matrix");
    let service = matrix.app_services.by_id(ID).expect("registered");
    let error = ping(&rig.state, service, None, Duration::from_millis(200))
        .await
        .expect_err("no answer");
    assert_eq!(error.status, StatusCode::GATEWAY_TIMEOUT, "{error:?}");
    assert_eq!(error.errcode, "M_CONNECTION_TIMEOUT", "{error:?}");
}
