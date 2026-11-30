//! Tests of remote profile lookups, against a mock homeserver on loopback.
//!
//! The mock speaks plain HTTP, so the federation client is switched to the
//! `http` scheme; names are IP literals with a port, which the resolver takes
//! without any DNS. The cache is aged by back-dating its rows, never by waiting.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Json, Router,
    body::Body,
    extract::State,
    http::{HeaderMap, Method, Request, StatusCode, Uri},
    routing::get,
};
use chrono::{Duration, Utc};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use crate::{
    matrix::{
        client::profile::router, federation::client::FederationClient, state_handle::MatrixState,
    },
    models::matrix_remote_profile::{self, RemoteProfile},
    state::AppState,
    test_db::{TestDb, test_db},
    test_support::app_state_with,
};

/// A server that nothing listens on: connecting is refused at once.
const NOBODY: &str = "127.0.0.1:1";

/// One request the mock saw: its path and query, and its `Authorization` header.
type Seen = (String, String);

/// What the mock saw and what it answers.
#[derive(Clone)]
struct Mock {
    /// The status it answers.
    status: StatusCode,
    /// The JSON body it answers.
    body: Value,
    /// How many requests arrived.
    hits: Arc<AtomicUsize>,
    /// The path and query, and the `Authorization` header, of each request.
    seen: Arc<Mutex<Vec<Seen>>>,
}

/// The mock's only route: records the request and gives the canned answer.
async fn answer(
    State(mock): State<Mock>,
    uri: Uri,
    headers: HeaderMap,
) -> (StatusCode, Json<Value>) {
    let _count = mock.hits.fetch_add(1, Ordering::SeqCst);
    let authorization = headers
        .get("authorization")
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let target = uri.path_and_query().map(ToString::to_string);
    mock.seen
        .lock()
        .expect("the log is not poisoned")
        .push((target.unwrap_or_default(), authorization));
    (mock.status, Json(mock.body))
}

/// A mock homeserver, the app state that reaches it, and the database slot.
struct Rig {
    /// The state the profile router is served with.
    state: AppState,
    /// The mock's server name: `127.0.0.1:<port>`.
    destination: String,
    /// The mock, for what it saw.
    mock: Mock,
    /// The database slot, held for the test.
    db: TestDb,
}

impl Rig {
    /// The user `localpart` on the mock server.
    fn user(&self, localpart: &str) -> String {
        format!("@{localpart}:{}", self.destination)
    }

    /// How many requests the mock has had.
    fn hits(&self) -> usize {
        self.mock.hits.load(Ordering::SeqCst)
    }

    /// The pool of the database slot.
    fn pool(&self) -> &PgPool {
        self.db.pool()
    }
}

/// A rig whose mock answers `status` with `body`; federation is on or off.
async fn rig(status: u16, body: Value, federation: bool) -> Rig {
    let db = test_db().await.expect("test database slot");
    let mut state = app_state_with(db.pool(), |config| {
        config.matrix.federation = federation.into();
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let destination = listener.local_addr().expect("a local address").to_string();
    let mock = Mock {
        status: StatusCode::from_u16(status).expect("a status"),
        body,
        hits: Arc::new(AtomicUsize::new(0)),
        seen: Arc::default(),
    };
    let app = Router::new()
        .route("/_matrix/federation/v1/query/profile", get(answer))
        .with_state(mock.clone());
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("mock homeserver stopped: {err}");
        }
    }));
    let mut matrix = MatrixState::load(db.pool(), &state.config.matrix, &state.http_client)
        .await
        .expect("the Matrix state loads");
    matrix.federation = FederationClient::for_tests(
        db.pool(),
        Arc::clone(&matrix.signing_key),
        &state.config.matrix,
    )
    .over_plain_http();
    state.matrix = Some(Arc::new(matrix));
    Rig {
        state,
        destination,
        mock,
        db,
    }
}

/// A rig whose mock gives the profile of `Remote Bob`.
async fn working_rig() -> Rig {
    rig(
        200,
        json!({"displayname": "Remote Bob", "avatar_url": "mxc://far.example/bob"}),
        true,
    )
    .await
}

/// `GET path` on the profile router: status and JSON body.
async fn get_json(state: &AppState, path: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(Method::GET)
        .uri(path)
        .body(Body::empty())
        .expect("a request");
    let response = router()
        .with_state(state.clone())
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body reads")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Records a member event of `user_id` that carries `name` and `avatar`.
async fn member_event(pool: &PgPool, user_id: &str, name: Option<&str>, avatar: Option<&str>) {
    let done = sqlx::query(
        "INSERT INTO matrix_memberships
             (room_id, user_id, membership, event_id, stream_ordering, sender,
              display_name, avatar_url)
         VALUES ('!room:far.example', $1, 'join', '$member:far.example', 1, $1, $2, $3)",
    )
    .bind(user_id)
    .bind(name)
    .bind(avatar)
    .execute(pool)
    .await
    .expect("the membership is inserted");
    assert_eq!(done.rows_affected(), 1, "one row");
}

/// Asserts that `answer` is `status` with Matrix error `errcode`.
fn assert_error(answer: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(answer.0, status, "status of {}", answer.1);
    assert_eq!(answer.1["errcode"], errcode, "errcode of {}", answer.1);
}

/// A remote profile is fetched signed, answered, cached, and then served from the cache.
#[tokio::test]
async fn a_remote_profile_is_fetched_and_cached() {
    let rig = working_rig().await;
    let bob = rig.user("bob");
    let before = Utc::now() - Duration::seconds(1);

    let whole = get_json(&rig.state, &format!("/v3/profile/{bob}")).await;
    assert_eq!(
        whole,
        (
            StatusCode::OK,
            json!({"displayname": "Remote Bob", "avatar_url": "mxc://far.example/bob"})
        ),
        "the remote's profile"
    );
    assert_eq!(rig.hits(), 1, "one query went out");
    let (target, authorization) = rig
        .mock
        .seen
        .lock()
        .expect("the log is not poisoned")
        .first()
        .cloned()
        .expect("a request was seen");
    assert_eq!(
        target,
        format!(
            "/_matrix/federation/v1/query/profile?user_id=%40bob%3A{}",
            rig.destination.replace(':', "%3A")
        ),
        "the user is in the query string"
    );
    assert!(
        authorization.starts_with("X-Matrix origin="),
        "the query is signed: {authorization}"
    );
    let cached = matrix_remote_profile::get(rig.pool(), &bob)
        .await
        .expect("read")
        .expect("the answer is cached");
    assert_eq!(
        cached.displayname.as_deref(),
        Some("Remote Bob"),
        "the name"
    );
    assert!(
        cached.fetched_at.is_some_and(|at| at >= before),
        "the fetch time is recorded"
    );

    let name = get_json(&rig.state, &format!("/v3/profile/{bob}/displayname")).await;
    assert_eq!(name, (StatusCode::OK, json!({"displayname": "Remote Bob"})));
    let avatar = get_json(&rig.state, &format!("/v3/profile/{bob}/avatar_url")).await;
    assert_eq!(
        avatar,
        (
            StatusCode::OK,
            json!({"avatar_url": "mxc://far.example/bob"})
        )
    );
    assert_eq!(rig.hits(), 1, "the field variants came from the cache");
}

/// A profile under ten minutes old is served as is; an older one is fetched again.
#[tokio::test]
async fn the_cache_lasts_ten_minutes() {
    let rig = working_rig().await;
    let bob = rig.user("bob");
    let old = |name: &str| RemoteProfile {
        displayname: Some(name.to_owned()),
        avatar_url: None,
        fetched_at: None,
    };

    let young = Utc::now() - Duration::minutes(9);
    matrix_remote_profile::upsert(rig.pool(), &bob, &old("Cached Bob"), young)
        .await
        .expect("store");
    let served = get_json(&rig.state, &format!("/v3/profile/{bob}")).await;
    assert_eq!(
        served.1,
        json!({"displayname": "Cached Bob"}),
        "from the cache"
    );
    assert_eq!(rig.hits(), 0, "nothing was asked");

    let stale = Utc::now() - Duration::minutes(11);
    matrix_remote_profile::upsert(rig.pool(), &bob, &old("Stale Bob"), stale)
        .await
        .expect("store");
    let fresh = get_json(&rig.state, &format!("/v3/profile/{bob}")).await;
    assert_eq!(fresh.1["displayname"], "Remote Bob", "fetched again");
    assert_eq!(rig.hits(), 1, "one query went out");
    let row = matrix_remote_profile::get(rig.pool(), &bob)
        .await
        .expect("read")
        .expect("row");
    assert_eq!(row.displayname.as_deref(), Some("Remote Bob"), "replaced");
    assert!(
        row.fetched_at
            .is_some_and(|at| at > Utc::now() - Duration::minutes(1)),
        "the fetch time moved up"
    );
}

/// An unreachable server gives the latest member event's profile, or 404.
#[tokio::test]
async fn an_unreachable_server_falls_back_to_the_member_event() {
    let rig = rig(200, json!({}), true).await;
    let path = format!("/v3/profile/@bob:{NOBODY}");

    let none = get_json(&rig.state, &path).await;
    assert_error(&none, StatusCode::NOT_FOUND, "M_NOT_FOUND");

    member_event(
        rig.pool(),
        &format!("@bob:{NOBODY}"),
        Some("Member Bob"),
        Some("mxc://far.example/member"),
    )
    .await;
    let whole = get_json(&rig.state, &path).await;
    assert_eq!(
        whole,
        (
            StatusCode::OK,
            json!({"displayname": "Member Bob", "avatar_url": "mxc://far.example/member"})
        ),
        "the member event's profile"
    );
    let name = get_json(&rig.state, &format!("{path}/displayname")).await;
    assert_eq!(name.1, json!({"displayname": "Member Bob"}), "one field");
    let cached = matrix_remote_profile::get(rig.pool(), &format!("@bob:{NOBODY}"))
        .await
        .expect("read");
    assert_eq!(cached, None, "a fallback is not cached");
}

/// A server that errors, or federation being off, also gives the member event.
#[tokio::test]
async fn a_failing_server_or_disabled_federation_falls_back() {
    let broken = rig(500, json!({"errcode": "M_UNKNOWN", "error": "boom"}), true).await;
    let broken_bob = broken.user("bob");
    member_event(broken.pool(), &broken_bob, Some("Member Bob"), None).await;
    let after_500 = get_json(&broken.state, &format!("/v3/profile/{broken_bob}")).await;
    assert_eq!(
        after_500,
        (StatusCode::OK, json!({"displayname": "Member Bob"})),
        "after a 500"
    );
    assert_eq!(broken.hits(), 1, "the server was tried");

    let off = rig(200, json!({"displayname": "Remote Bob"}), false).await;
    let off_bob = off.user("bob");
    member_event(off.pool(), &off_bob, Some("Member Bob"), None).await;
    let while_off = get_json(&off.state, &format!("/v3/profile/{off_bob}")).await;
    assert_eq!(
        while_off,
        (StatusCode::OK, json!({"displayname": "Member Bob"})),
        "with federation off"
    );
    assert_eq!(off.hits(), 0, "nothing was sent");
}

/// A 403 from the remote server is passed through, member event or not.
#[tokio::test]
async fn a_403_is_passed_through() {
    let rig = rig(
        403,
        json!({"errcode": "M_FORBIDDEN", "error": "Profiles are only for room mates"}),
        true,
    )
    .await;
    let bob = rig.user("bob");
    member_event(rig.pool(), &bob, Some("Member Bob"), None).await;

    for suffix in ["", "/displayname", "/avatar_url"] {
        let answer = get_json(&rig.state, &format!("/v3/profile/{bob}{suffix}")).await;
        assert_error(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
        assert_eq!(
            answer.1["error"], "Profiles are only for room mates",
            "the remote's message, on {suffix:?}"
        );
    }
    let cached = matrix_remote_profile::get(rig.pool(), &bob)
        .await
        .expect("read");
    assert_eq!(cached, None, "a refusal is not cached");
}

/// A 404 from the remote server is 404, even with a member event held.
#[tokio::test]
async fn a_404_from_the_remote_is_not_found() {
    let rig = rig(
        404,
        json!({"errcode": "M_NOT_FOUND", "error": "No such user"}),
        true,
    )
    .await;
    let bob = rig.user("bob");
    member_event(rig.pool(), &bob, Some("Member Bob"), None).await;

    let answer = get_json(&rig.state, &format!("/v3/profile/{bob}")).await;

    assert_error(&answer, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// A remote profile with no fields answers `{}`, and is cached as such.
#[tokio::test]
async fn an_empty_remote_profile_is_empty() {
    let rig = rig(200, json!({"displayname": null}), true).await;
    let bob = rig.user("bob");

    let whole = get_json(&rig.state, &format!("/v3/profile/{bob}")).await;
    assert_eq!(whole, (StatusCode::OK, json!({})), "nothing to show");
    let name = get_json(&rig.state, &format!("/v3/profile/{bob}/displayname")).await;
    assert_eq!(name, (StatusCode::OK, json!({})), "no name");
    assert_eq!(rig.hits(), 1, "the empty answer was cached");
}
