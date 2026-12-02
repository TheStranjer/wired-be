//! Application services through the whole client router: authentication,
//! registration, login and exclusive namespaces.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode},
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tempfile::TempDir;
use tower::ServiceExt as _;

use super::test_accounts::{call, quiet_state, user};
use crate::{
    config::MatrixRegistration,
    matrix::appservice::AppServiceRegistry,
    models::{activitypub_actor, matrix_account, matrix_device, user as users},
    protocols::{adapter::ProtocolAdapter as _, identity::ClaimOutcome, matrix::Matrix},
    state::AppState,
    test_fixtures::local_user,
};

/// The `Authorization` header of the registered service.
const SERVICE: &str = "Bearer bridge-as-secret";

/// The login type of an application service.
const KIND: &str = "m.login.application_service";

/// A registration with exclusive user and alias namespaces under `_bridge_`.
const REGISTRATION: &str = "
id: bridge
url: null
as_token: bridge-as-secret
hs_token: bridge-hs-secret
sender_localpart: bridgebot
namespaces:
  users:
    - exclusive: true
      regex: '@_bridge_.*:.*'
  aliases:
    - exclusive: true
      regex: '#_bridge_.*:.*'
";

/// Test state with Matrix on, closed or open as `policy` says, and one service.
async fn bridged(pool: &PgPool, policy: MatrixRegistration) -> AppState {
    let mut state = quiet_state(pool);
    let mut config = (*state.config).clone();
    config.matrix.registration = policy;
    state.config = Arc::new(config);
    let dir = TempDir::new().expect("a directory");
    let path = dir.path().join("bridge.yaml");
    std::fs::write(&path, REGISTRATION).expect("the file writes");
    let registry = AppServiceRegistry::load(&[path], &state.config.matrix.server_name)
        .await
        .expect("the registration loads");
    let matrix = state.matrix.as_mut().and_then(Arc::get_mut);
    matrix.expect("the only handle").app_services = registry;
    state
}

/// The full user ID of `localpart` on the test server.
fn id_of(state: &AppState, localpart: &str) -> String {
    format!("@{localpart}:{}", state.config.matrix.server_name)
}

/// The body of a 200 answer.
fn ok(answer: (StatusCode, Value)) -> Value {
    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    answer.1
}

/// Asserts a rejection's status and `errcode`.
fn assert_error(answer: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(answer.0, status, "status of {}", answer.1);
    assert_eq!(answer.1["errcode"], errcode, "errcode of {}", answer.1);
}

/// The `Bearer` header of the access token in a session `body`.
fn bearer_of(body: &Value) -> String {
    format!("Bearer {}", body["access_token"].as_str().expect("a token"))
}

/// A `POST` of `body` to `path` as `bearer`.
async fn post(state: &AppState, path: &str, bearer: &str, body: &Value) -> (StatusCode, Value) {
    call(state, "POST", path, bearer, body).await
}

/// Registers `localpart` as the service, signing in unless `inhibit`.
async fn register(state: &AppState, localpart: &str, inhibit: bool) -> (StatusCode, Value) {
    let body = json!({"type": KIND, "username": localpart, "inhibit_login": inhibit});
    post(state, "/v3/register", SERVICE, &body).await
}

/// Logs `name` in as the service with `bearer`.
async fn login(state: &AppState, bearer: &str, name: &str) -> (StatusCode, Value) {
    let identifier = json!({"type": "m.id.user", "user": name});
    let body = json!({"type": KIND, "identifier": identifier});
    post(state, "/v3/login", bearer, &body).await
}

/// `GET /v3/account/whoami` with `query` appended, as `bearer`.
async fn whoami(state: &AppState, query: &str, bearer: &str) -> (StatusCode, Value) {
    let path = format!("/v3/account/whoami{query}");
    call(state, "GET", &path, bearer, &Value::Null).await
}

/// The `WiredBE` account holding the Matrix localpart `localpart`.
async fn holder(pool: &PgPool, localpart: &str) -> users::User {
    let account = matrix_account::get_by_localpart(pool, localpart)
        .await
        .expect("the account reads")
        .expect("the account exists");
    users::get_by_id(pool, account.user_id)
        .await
        .expect("the user reads")
        .expect("the user exists")
}

/// Without `user_id` the token acts as the sender, which it creates once.
#[tokio::test]
async fn the_token_alone_is_the_sender() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = bridged(db.pool(), MatrixRegistration::Open).await;
    let sender_id = id_of(&state, "bridgebot");
    let named = format!("?user_id={sender_id}");
    for query in ["", "", named.as_str()] {
        let body = ok(whoami(&state, query, SERVICE).await);
        assert_eq!(body["user_id"], sender_id);
        assert!(body.get("device_id").is_none(), "no device: {body}");
    }
    let sender = holder(db.pool(), "bridgebot").await;
    assert!(sender.is_appservice_user(), "{}", sender.nickname);
}

/// `user_id` must be a registered user of the namespace.
#[tokio::test]
async fn masquerading_is_limited_to_registered_users_of_the_namespace() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = bridged(db.pool(), MatrixRegistration::Open).await;
    let _outsider = user(db.pool(), &state, "outsider").await;
    let _registered = ok(register(&state, "_bridge_alice", false).await);

    let alice = id_of(&state, "_bridge_alice");
    let query = format!("?user_id={alice}");
    assert_eq!(ok(whoami(&state, &query, SERVICE).await)["user_id"], alice);
    for refused in [
        id_of(&state, "_bridge_nobody"),
        id_of(&state, "outsider"),
        "@_bridge_alice:elsewhere.example".to_owned(),
    ] {
        let answer = whoami(&state, &format!("?user_id={refused}"), SERVICE).await;
        assert_error(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    }
}

/// `device_id` selects an existing device of the user.
#[tokio::test]
async fn device_id_selects_a_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = bridged(db.pool(), MatrixRegistration::Open).await;
    let registered = ok(register(&state, "_bridge_dev", true).await);
    assert!(registered.get("access_token").is_none(), "{registered}");

    let query = format!("?user_id={}&device_id=GHOST", id_of(&state, "_bridge_dev"));
    let missing = whoami(&state, &query, SERVICE).await;
    assert_error(&missing, StatusCode::BAD_REQUEST, "M_UNKNOWN_DEVICE");

    let ghost = holder(db.pool(), "_bridge_dev").await;
    let _device = matrix_device::upsert(db.pool(), ghost.id, "GHOST", None)
        .await
        .expect("device");
    let body = ok(whoami(&state, &query, SERVICE).await);
    assert_eq!(body["device_id"], "GHOST");
}

/// A registered user is Matrix-only and unknown to the fediverse.
#[tokio::test]
async fn a_registered_user_is_invisible_to_the_fediverse() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = bridged(db.pool(), MatrixRegistration::Closed).await;
    let session = ok(register(&state, "_bridge_alice", false).await);
    assert_eq!(session["user_id"], id_of(&state, "_bridge_alice"));
    let _own = ok(whoami(&state, "", &bearer_of(&session)).await);

    let ghost = holder(db.pool(), "_bridge_alice").await;
    let actor = activitypub_actor::get(db.pool(), ghost.id).await.unwrap();
    assert!(actor.is_none(), "no ActivityPub identity");
    let visible: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
        "SELECT count(*) FROM users WHERE local = true{}",
        users::NOT_INSTANCE_ACTOR
    )))
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert_eq!(visible, 0, "listings and search leave it out");

    let webfinger = format!(
        "/.well-known/webfinger?resource=acct:{}@{}",
        ghost.nickname, state.config.local_domain
    );
    for path in [webfinger, format!("/users/{}", ghost.nickname)] {
        let request = Request::get(&path)
            .header("accept", "application/activity+json")
            .body(Body::empty())
            .expect("a request");
        let response = crate::app(state.clone())
            .oneshot(request)
            .await
            .expect("the app answers");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
    }
}

/// A service registers only free names of its namespace, with its token.
#[tokio::test]
async fn service_registration_is_checked() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = bridged(db.pool(), MatrixRegistration::Open).await;
    let outside = register(&state, "plain", false).await;
    assert_error(&outside, StatusCode::BAD_REQUEST, "M_EXCLUSIVE");
    let _first = ok(register(&state, "_bridge_twice", false).await);
    let again = register(&state, "_bridge_twice", false).await;
    assert_error(&again, StatusCode::BAD_REQUEST, "M_USER_IN_USE");

    let named = json!({"type": KIND, "username": "_bridge_x"});
    for (bearer, body, status, errcode) in [
        (
            SERVICE,
            json!({"type": KIND}),
            StatusCode::BAD_REQUEST,
            "M_MISSING_PARAM",
        ),
        (
            "",
            named.clone(),
            StatusCode::UNAUTHORIZED,
            "M_MISSING_TOKEN",
        ),
        (
            "Bearer wrong",
            named,
            StatusCode::UNAUTHORIZED,
            "M_UNKNOWN_TOKEN",
        ),
    ] {
        let answer = post(&state, "/v3/register", bearer, &body).await;
        assert_error(&answer, status, errcode);
    }
}

/// Nobody else registers a name of an exclusive namespace.
#[tokio::test]
async fn others_cannot_register_in_an_exclusive_namespace() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = bridged(db.pool(), MatrixRegistration::Open).await;
    let body = json!({"username": "_bridge_squat", "password": "correct horse battery"});
    let squat = post(&state, "/v3/register", "", &body).await;
    assert_error(&squat, StatusCode::BAD_REQUEST, "M_EXCLUSIVE");
    let path = "/v3/register/available?username=bridgebot";
    let available = call(&state, "GET", path, "", &Value::Null).await;
    assert_error(&available, StatusCode::BAD_REQUEST, "M_EXCLUSIVE");

    let account = local_user(db.pool(), "fedi").await;
    let mut conn = db.pool().acquire().await.expect("connection");
    for (localpart, outcome) in [
        ("_bridge_fedi", ClaimOutcome::Taken),
        ("fedi", ClaimOutcome::Claimed),
    ] {
        let claimed = Matrix
            .claim(&mut conn, &account, localpart, &state)
            .await
            .expect("claim");
        assert_eq!(claimed, outcome, "{localpart}");
    }
}

/// Only the service creates aliases in its exclusive namespace.
#[tokio::test]
async fn exclusive_aliases_are_the_services() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = bridged(db.pool(), MatrixRegistration::Open).await;
    let alice = user(db.pool(), &state, "alice").await;
    let path = format!(
        "/v3/directory/room/%23_bridge_chan:{}",
        state.config.matrix.server_name
    );
    let any_room = json!({"room_id": "!any:test.example"});
    let put = call(&state, "PUT", &path, &alice.bearer, &any_room).await;
    assert_error(&put, StatusCode::BAD_REQUEST, "M_EXCLUSIVE");
    let aliased = json!({"room_alias_name": "_bridge_room"});
    let refused = post(&state, "/v3/createRoom", &alice.bearer, &aliased).await;
    assert_error(&refused, StatusCode::BAD_REQUEST, "M_EXCLUSIVE");
    let created = ok(post(&state, "/v3/createRoom", SERVICE, &aliased).await);

    let room = created["room_id"].as_str().expect("a room");
    let own = json!({"room_id": room});
    let _alias = ok(call(&state, "PUT", &path, SERVICE, &own).await);

    // Sending without a device is deduplicated by transaction all the same.
    let send = format!("/v3/rooms/{room}/send/m.room.message/t1");
    let content = json!({"msgtype": "m.text", "body": "hi"});
    let first = ok(call(&state, "PUT", &send, SERVICE, &content).await);
    let second = ok(call(&state, "PUT", &send, SERVICE, &content).await);
    assert_eq!(first["event_id"], second["event_id"], "one event");
}

/// A service signs in as a registered user of its namespace.
#[tokio::test]
async fn a_service_can_log_a_user_in() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = bridged(db.pool(), MatrixRegistration::Open).await;
    let _registered = ok(register(&state, "_bridge_bob", true).await);

    let id = id_of(&state, "_bridge_bob");
    let session = ok(login(&state, SERVICE, &id).await);
    let who = ok(whoami(&state, "", &bearer_of(&session)).await);
    assert_eq!(who["user_id"], id);
    assert_eq!(who["device_id"], session["device_id"]);

    let _sender = ok(login(&state, SERVICE, "bridgebot").await);
    let nobody = login(&state, SERVICE, "_bridge_nobody").await;
    assert_error(&nobody, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    for outside in ["alice", "@_bridge_bob:elsewhere.example"] {
        let answer = login(&state, SERVICE, outside).await;
        assert_error(&answer, StatusCode::BAD_REQUEST, "M_EXCLUSIVE");
    }
    let anonymous = login(&state, "", &id).await;
    assert_error(&anonymous, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");

    let flows = ok(call(&state, "GET", "/v3/login", "", &Value::Null).await);
    let offered = flows["flows"].as_array().expect("flows");
    assert!(offered.contains(&json!({"type": KIND})), "{flows}");
}

/// Without a device, device operations fail and `/logout` revokes nothing.
#[tokio::test]
async fn a_request_without_a_device_cannot_act_as_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = bridged(db.pool(), MatrixRegistration::Open).await;
    let pusher = json!({"app_id": "app", "pushkey": "key", "kind": "http"});
    for (path, body) in [("/v3/keys/upload", json!({})), ("/v3/pushers/set", pusher)] {
        let answer = post(&state, path, SERVICE, &body).await;
        assert_error(&answer, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    }

    let send = "/v3/sendToDevice/m.test/t1";
    for _attempt in 0..2 {
        let none = json!({"messages": {}});
        let _sent = ok(call(&state, "PUT", send, SERVICE, &none).await);
    }
    let _synced = ok(call(&state, "GET", "/v3/sync", SERVICE, &Value::Null).await);
    let _out = ok(post(&state, "/v3/logout", SERVICE, &Value::Null).await);
    let still = ok(whoami(&state, "", SERVICE).await);
    assert_eq!(still["user_id"], id_of(&state, "bridgebot"));
}
