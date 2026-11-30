//! Tests of [`FederationClient`] against a mock homeserver on loopback.
//!
//! The mock speaks plain HTTP, so the client is switched to the `http`
//! scheme; names are IP literals with a port, which the resolver takes
//! without any DNS. The clock is a [`ManualClock`], so back-off never waits.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{HeaderMap, Method, StatusCode, Uri},
    routing::{any, get},
};
use ruma::{
    serde::Base64,
    signatures::{PublicKeyMap, PublicKeySet},
};
use serde_json::{Value, json};
use tokio::net::TcpListener;

use super::{
    CallOptions, DEFAULT_MAX_BYTES, DEFAULT_TIMEOUT, FederationClient, FederationError,
    LARGE_MAX_BYTES,
    backoff::{MAX_INTERVAL_MS, MIN_INTERVAL_MS},
    test_support::NoDns,
};
use crate::{
    config::{Config, MatrixSigningKey},
    http_client::HttpClient,
    matrix::{
        federation::resolve::Resolver,
        signing::{to_canonical_object, verify_json},
        signing_key::ServerSigningKey,
    },
    models::matrix_destination::{self, DestinationHealth},
    rate_limit::ManualClock,
    test_db::{TestDb, test_db},
};

/// The path of the route that echoes the request.
const ECHO: &str = "/_matrix/federation/v1/echo";

/// A mock homeserver, a client for it, and what the tests need to steer both.
struct Rig {
    /// The client under test.
    client: FederationClient,
    /// The key the client signs with.
    key: Arc<ServerSigningKey>,
    /// The mock's server name: `127.0.0.1:<port>`.
    destination: String,
    /// How many requests reached the echo route.
    hits: Arc<AtomicUsize>,
    /// The client's clock.
    clock: Arc<ManualClock>,
    /// The database slot, held for the test.
    db: TestDb,
}

/// The echo route: what the mock saw of the request.
async fn echo(
    State(hits): State<Arc<AtomicUsize>>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Json<Value> {
    let _seen = hits.fetch_add(1, Ordering::SeqCst);
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
            .to_owned()
    };
    Json(json!({
        "method": method.as_str(),
        "uri": uri.path_and_query().map(ToString::to_string),
        "host": header("host"),
        "authorization": header("authorization"),
        "content_type": header("content-type"),
        "body": serde_json::from_slice::<Value>(&body).ok(),
    }))
}

/// A Matrix error answer.
async fn forbidden() -> (StatusCode, Json<Value>) {
    (
        StatusCode::FORBIDDEN,
        Json(json!({"errcode": "M_FORBIDDEN", "error": "You are not in the room"})),
    )
}

/// A server error answer.
async fn boom() -> (StatusCode, Json<Value>) {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(json!({"errcode": "M_UNKNOWN", "error": "boom"})),
    )
}

/// An answer of about 2 KiB.
async fn big() -> Json<Value> {
    Json(json!({"data": "x".repeat(2048)}))
}

/// An answer that never comes.
async fn hang() -> Json<Value> {
    std::future::pending::<Json<Value>>().await
}

/// A success that is not JSON.
async fn not_json() -> &'static str {
    "this is not json"
}

/// The mock homeserver's routes.
fn mock_routes(hits: Arc<AtomicUsize>) -> Router {
    Router::new()
        .route(ECHO, any(echo))
        .route("/_matrix/federation/v1/forbidden", get(forbidden))
        .route("/_matrix/federation/v1/boom", get(boom))
        .route("/_matrix/federation/v1/big", get(big))
        .route("/_matrix/federation/v1/hang", get(hang))
        .route("/_matrix/federation/v1/not_json", get(not_json))
        .with_state(hits)
}

/// A server key for `server`.
fn key_for(server: &str) -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_cli1".to_owned(),
        seed: [3_u8; 32],
    };
    ServerSigningKey::from_seed(server, &seed).expect("the seed makes a key")
}

/// A rig whose client has federation on.
async fn rig() -> Rig {
    rig_with(|_| ()).await
}

/// A rig whose client's Matrix config `tweak` has adjusted, federation on before.
async fn rig_with<F>(tweak: F) -> Rig
where
    F: FnOnce(&mut crate::config::MatrixConfig),
{
    let db = test_db().await.expect("test database slot");
    let mut config = Config::for_tests().matrix;
    config.federation = true.into();
    tweak(&mut config);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let destination = listener.local_addr().expect("a local address").to_string();
    let hits = Arc::new(AtomicUsize::new(0));
    let app = mock_routes(Arc::clone(&hits));
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("mock homeserver stopped: {err}");
        }
    }));
    let key = Arc::new(key_for(&config.server_name));
    let http = HttpClient::new_for_tests("Wired (https://wired.test)");
    let resolver = Resolver::new(http.clone(), Arc::new(NoDns));
    let clock = Arc::new(ManualClock::new());
    let mut client =
        FederationClient::new(db.pool().clone(), http, resolver, Arc::clone(&key), &config)
            .with_clock(Arc::<ManualClock>::clone(&clock));
    client.scheme = "http";
    Rig {
        client,
        key,
        destination,
        hits,
        clock,
        db,
    }
}

/// The health row of `destination`.
async fn health(rig: &Rig, destination: &str) -> Option<DestinationHealth> {
    matrix_destination::get(rig.db.pool(), destination)
        .await
        .expect("the health lookup")
}

/// Checks that `header` is an `X-Matrix` header from `key` whose signature covers the request.
fn assert_signed(
    key: &ServerSigningKey,
    header: &str,
    request: (&str, &str, &str),
    content: Option<&Value>,
) {
    let (method, uri, destination) = request;
    let fields: BTreeMap<&str, &str> = header
        .strip_prefix("X-Matrix ")
        .expect("an X-Matrix header")
        .split(',')
        .filter_map(|field| field.split_once('='))
        .map(|(name, value)| (name, value.trim_matches('"')))
        .collect();
    assert_eq!(fields["origin"], key.server_name, "signed as this server");
    assert_eq!(fields["destination"], destination, "addressed to the mock");
    assert_eq!(fields["key"], key.key_id, "with our key");
    let mut object = json!({
        "method": method,
        "uri": uri,
        "origin": key.server_name,
        "destination": destination,
        "signatures": {(key.server_name.as_str()): {(key.key_id.as_str()): fields["sig"]}},
    });
    if let Some(content) = content {
        object["content"] = content.clone();
    }
    let canonical = to_canonical_object(&object).expect("canonical JSON");
    let keys = PublicKeyMap::from([(
        key.server_name.clone(),
        PublicKeySet::from([(
            key.key_id.clone(),
            Base64::new(key.keypair.public_key().to_vec()),
        )]),
    )]);
    verify_json(&canonical, &keys).expect("the signature verifies");
}

/// A GET reaches the mock signed, addressed and with the right `Host`.
#[tokio::test]
async fn a_signed_get_reaches_the_mock_with_the_right_headers() {
    let rig = rig().await;
    let path = format!("{ECHO}?ver=11&ver=12");

    let seen = rig
        .client
        .get_json(&rig.destination, &path)
        .await
        .expect("the mock answers");

    assert_eq!(seen["method"], "GET", "the verb");
    assert_eq!(seen["uri"], path, "the path and query as signed");
    assert_eq!(
        seen["host"], rig.destination,
        "the Host header is the server name"
    );
    assert_eq!(seen["content_type"], "", "a GET has no body type");
    assert_signed(
        &rig.key,
        seen["authorization"].as_str().expect("a header"),
        ("GET", &path, &rig.destination),
        None,
    );
    assert_eq!(rig.hits.load(Ordering::SeqCst), 1, "one request");
}

/// PUT and POST carry their JSON body, and the signature covers it.
#[tokio::test]
async fn put_and_post_send_the_signed_body() {
    let rig = rig().await;
    let body = json!({"pdus": [], "origin": "somewhere"});

    let put = rig
        .client
        .put_json(&rig.destination, ECHO, &body)
        .await
        .expect("the mock answers a PUT");
    let post = rig
        .client
        .post_json(&rig.destination, ECHO, &body)
        .await
        .expect("the mock answers a POST");

    for (seen, method) in [(&put, "PUT"), (&post, "POST")] {
        assert_eq!(seen["method"], method, "the verb");
        assert_eq!(seen["body"], body, "{method}: the body arrived intact");
        assert_eq!(
            seen["content_type"], "application/json",
            "{method}: body type"
        );
        assert_signed(
            &rig.key,
            seen["authorization"].as_str().expect("a header"),
            (method, ECHO, &rig.destination),
            Some(&body),
        );
    }
}

/// The `_with` variants take their limits from the caller.
#[tokio::test]
async fn the_with_variants_send_too() {
    let rig = rig().await;
    let options = CallOptions::large().with_timeout(Duration::from_secs(5));
    let body = json!({"a": 1});

    let get = rig
        .client
        .get_json_with(&rig.destination, ECHO, &options)
        .await;
    let put = rig
        .client
        .put_json_with(&rig.destination, ECHO, &body, &options)
        .await;
    let post = rig
        .client
        .post_json_with(&rig.destination, ECHO, &body, &options)
        .await;

    assert!(
        get.is_ok() && put.is_ok() && post.is_ok(),
        "all three are answered"
    );
}

/// The defaults are 10 MiB and 60 s; the large preset is 50 MiB.
#[test]
fn default_limits() {
    let options = CallOptions::default();
    assert_eq!(options.max_bytes, DEFAULT_MAX_BYTES, "the default cap");
    assert_eq!(options.max_bytes, 10 * 1024 * 1024, "is 10 MiB");
    assert_eq!(options.timeout, DEFAULT_TIMEOUT, "the default timeout");
    assert_eq!(options.timeout, Duration::from_secs(60), "is 60 s");
    assert_eq!(
        CallOptions::large().max_bytes,
        LARGE_MAX_BYTES,
        "the large cap"
    );
    assert_eq!(LARGE_MAX_BYTES, 50 * 1024 * 1024, "is 50 MiB");
    assert_eq!(
        CallOptions::large().timeout,
        DEFAULT_TIMEOUT,
        "same timeout"
    );
    assert_eq!(options.with_max_bytes(7).max_bytes, 7, "the cap can be set");
}

/// A Matrix error body becomes a typed error, and a live answer does not back off.
#[tokio::test]
async fn a_matrix_error_is_parsed() {
    let rig = rig().await;

    let err = rig
        .client
        .get_json(&rig.destination, "/_matrix/federation/v1/forbidden")
        .await
        .expect_err("the mock refuses");

    assert_eq!(
        err,
        FederationError::Remote {
            status: 403,
            errcode: "M_FORBIDDEN".to_owned(),
            error: "You are not in the room".to_owned(),
        },
        "status, errcode and error"
    );
    assert!(
        !rig.client.is_backing_off(&rig.destination).await,
        "a 403 is an answer from a healthy server"
    );
}

/// An answer over the cap is refused; the same answer fits a larger cap.
#[tokio::test]
async fn an_answer_over_the_cap_is_refused() {
    let rig = rig().await;
    let path = "/_matrix/federation/v1/big";

    let tight = rig
        .client
        .get_json_with(
            &rig.destination,
            path,
            &CallOptions::default().with_max_bytes(1024),
        )
        .await;
    let roomy = rig.client.get_json(&rig.destination, path).await;

    assert_eq!(
        tight,
        Err(FederationError::TooLarge),
        "2 KiB over a 1 KiB cap"
    );
    assert!(roomy.is_ok(), "2 KiB fits the default cap");
    assert!(
        !rig.client.is_backing_off(&rig.destination).await,
        "a big answer is not a sick server"
    );
}

/// A server that does not answer in time is a timeout, and backs off.
#[tokio::test]
async fn a_slow_server_times_out() {
    let rig = rig().await;

    let result = rig
        .client
        .get_json_with(
            &rig.destination,
            "/_matrix/federation/v1/hang",
            &CallOptions::default().with_timeout(Duration::from_millis(100)),
        )
        .await;

    assert_eq!(
        result,
        Err(FederationError::Timeout),
        "the per-call timeout applies"
    );
    assert!(
        rig.client.is_backing_off(&rig.destination).await,
        "silence puts the destination into back-off"
    );
}

/// A connection nobody listens on is a network error, and backs off.
#[tokio::test]
async fn a_refused_connection_is_a_network_error() {
    let rig = rig().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let closed = listener.local_addr().expect("a local address").to_string();
    drop(listener);

    let result = rig.client.get_json(&closed, ECHO).await;

    assert!(
        matches!(result, Err(FederationError::Network(_))),
        "got {result:?}"
    );
    assert!(
        rig.client.is_backing_off(&closed).await,
        "unreachable backs off"
    );
}

/// A name with no address is a DNS error, and backs off.
#[tokio::test]
async fn an_unresolvable_name_is_a_dns_error() {
    let rig = rig().await;

    let result = rig.client.get_json("nowhere.test:8448", ECHO).await;

    assert!(
        matches!(result, Err(FederationError::Dns(_))),
        "got {result:?}"
    );
    assert!(
        rig.client.is_backing_off("nowhere.test:8448").await,
        "an unresolvable server backs off"
    );
}

/// A success that is not JSON is its own error and leaves the health alone.
#[tokio::test]
async fn a_success_that_is_not_json_is_an_invalid_response() {
    let rig = rig().await;

    let result = rig
        .client
        .get_json(&rig.destination, "/_matrix/federation/v1/not_json")
        .await;

    assert!(
        matches!(result, Err(FederationError::InvalidResponse(_))),
        "got {result:?}"
    );
    assert_eq!(health(&rig, &rig.destination).await, None, "no back-off");
}

/// A request that cannot be formed is refused before anything is sent.
#[tokio::test]
async fn unusable_requests_are_refused() {
    let rig = rig().await;

    let relative = rig.client.get_json(&rig.destination, "no-slash").await;
    let invalid = rig.client.get_json("not a server name", ECHO).await;

    assert!(
        matches!(relative, Err(FederationError::InvalidRequest(_))),
        "got {relative:?}"
    );
    assert!(
        matches!(invalid, Err(FederationError::InvalidDestination(_))),
        "got {invalid:?}"
    );
    assert_eq!(rig.hits.load(Ordering::SeqCst), 0, "nothing was sent");
}

/// Failures grow the interval, a call during back-off is still sent, and a success resets.
#[tokio::test]
async fn backoff_grows_and_resets() {
    let rig = rig().await;
    let boom = "/_matrix/federation/v1/boom";
    let dest = rig.destination.as_str();
    assert!(
        !rig.client.is_backing_off(dest).await,
        "a new destination is fine"
    );

    let first_error = rig.client.get_json(dest, boom).await;
    assert!(
        matches!(
            first_error,
            Err(FederationError::Remote { status: 500, .. })
        ),
        "got {first_error:?}"
    );
    let first = health(&rig, dest).await.expect("the failure is recorded");
    assert!(
        (MIN_INTERVAL_MS..MIN_INTERVAL_MS + 300_000).contains(&first.retry_interval_ms),
        "the first interval is between 10 and 15 minutes, was {}",
        first.retry_interval_ms
    );
    assert!(rig.client.is_backing_off(dest).await, "now backing off");

    let direct = rig.client.get_json(dest, boom).await;
    assert!(
        matches!(direct, Err(FederationError::Remote { status: 500, .. })),
        "a direct call is sent while backing off, got {direct:?}"
    );
    assert_eq!(
        health(&rig, dest).await,
        Some(first),
        "a failure inside the window does not lengthen it"
    );

    let wait = u64::try_from(first.retry_interval_ms).expect("a positive interval");
    rig.clock.advance(Duration::from_millis(wait + 1));
    assert!(
        !rig.client.is_backing_off(dest).await,
        "the window has passed"
    );

    let second_error = rig.client.get_json(dest, boom).await;
    assert!(second_error.is_err(), "still failing");
    let second = health(&rig, dest).await.expect("recorded again");
    assert!(
        second.retry_interval_ms * 5 >= first.retry_interval_ms * 8,
        "the interval grew by at least x1.6: {} then {}",
        first.retry_interval_ms,
        second.retry_interval_ms
    );
    assert_eq!(second.failure_ts, first.failure_ts, "the run began once");
    assert!(rig.client.is_backing_off(dest).await, "backing off again");

    let ok = rig.client.get_json(dest, ECHO).await;
    assert!(ok.is_ok(), "a direct call that succeeds");
    assert!(!rig.client.is_backing_off(dest).await, "a success resets");
    assert_eq!(health(&rig, dest).await, None, "the row is gone");
}

/// The interval stops growing at 24 hours.
#[tokio::test]
async fn backoff_stops_at_a_day() {
    let rig = rig().await;
    let boom = "/_matrix/federation/v1/boom";
    let dest = rig.destination.as_str();
    let day = u64::try_from(MAX_INTERVAL_MS).expect("a positive interval");

    let mut last = 0;
    for _ in 0..14 {
        let failed = rig.client.get_json(dest, boom).await;
        assert!(failed.is_err(), "the mock keeps failing");
        let row = health(&rig, dest).await.expect("recorded");
        assert!(
            row.retry_interval_ms <= MAX_INTERVAL_MS,
            "never above a day"
        );
        assert!(row.retry_interval_ms >= last, "never shrinks");
        last = row.retry_interval_ms;
        rig.clock.advance(Duration::from_millis(day + 1));
    }

    assert_eq!(last, MAX_INTERVAL_MS, "it ends at a day");
}

/// Back-off is per destination.
#[tokio::test]
async fn backoff_is_per_destination() {
    let rig = rig().await;

    let failed = rig
        .client
        .get_json(&rig.destination, "/_matrix/federation/v1/boom")
        .await;

    assert!(failed.is_err(), "the mock fails");
    assert!(
        !rig.client.is_backing_off("other.example").await,
        "another server is unaffected"
    );
}

/// The client never sends to its own server name, in any case.
#[tokio::test]
async fn the_own_server_is_refused() {
    let rig = rig().await;
    let own = rig.key.server_name.clone();

    for name in [own.clone(), own.to_uppercase()] {
        let result = rig.client.get_json(&name, ECHO).await;
        assert_eq!(result, Err(FederationError::OwnServer), "{name}");
    }

    assert_eq!(rig.hits.load(Ordering::SeqCst), 0, "nothing was sent");
    assert!(
        !rig.client.is_backing_off(&own).await,
        "a refusal is no failure"
    );
}

/// With federation off nothing is sent, whatever the destination.
#[tokio::test]
async fn nothing_is_sent_while_federation_is_disabled() {
    let rig = rig_with(|config| config.federation = false.into()).await;
    let body = json!({});

    let get = rig.client.get_json(&rig.destination, ECHO).await;
    let put = rig.client.put_json(&rig.destination, ECHO, &body).await;
    let post = rig.client.post_json(&rig.destination, ECHO, &body).await;

    for result in [get, put, post] {
        assert_eq!(result, Err(FederationError::Disabled), "refused");
    }
    assert_eq!(rig.hits.load(Ordering::SeqCst), 0, "nothing was sent");
    assert_eq!(health(&rig, &rig.destination).await, None, "no back-off");
}

/// `backoff_remaining` counts down the window and ends with it.
#[tokio::test]
async fn backoff_remaining_counts_down_the_window() {
    let rig = rig().await;
    let dest = rig.destination.as_str();
    assert_eq!(
        rig.client.backoff_remaining(dest).await,
        None,
        "a healthy destination has no window"
    );

    let failed = rig
        .client
        .get_json(dest, "/_matrix/federation/v1/boom")
        .await;
    assert!(failed.is_err(), "the mock fails");
    let row = health(&rig, dest).await.expect("recorded");
    let interval = u64::try_from(row.retry_interval_ms).expect("a positive interval");
    let full = rig
        .client
        .backoff_remaining(dest)
        .await
        .expect("inside the window");
    assert!(
        full <= Duration::from_millis(interval),
        "no more than the interval"
    );

    rig.clock
        .advance(Duration::from_millis(interval).mul_f64(0.5));
    let half = rig
        .client
        .backoff_remaining(dest)
        .await
        .expect("still inside");
    assert!(half < full, "the window shrinks as the clock moves");

    rig.clock.advance(Duration::from_millis(interval));
    assert_eq!(
        rig.client.backoff_remaining(dest).await,
        None,
        "the window has passed"
    );
}

/// `can_send_to` is false for the own server in any case, and for everything when federation is off.
#[tokio::test]
async fn can_send_to_refuses_the_own_server_and_a_disabled_federation() {
    let rig = rig().await;
    let own = rig.key.server_name.clone();
    assert!(rig.client.can_send_to(&rig.destination), "another server");
    assert!(!rig.client.can_send_to(&own), "the own server");
    assert!(!rig.client.can_send_to(&own.to_uppercase()), "in any case");

    let off = rig_with(|config| config.federation = false.into()).await;
    assert!(!off.client.can_send_to(&off.destination), "federation off");
}
