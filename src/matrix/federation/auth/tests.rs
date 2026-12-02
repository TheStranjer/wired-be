//! Tests of `X-Matrix` signing and verification, through a tiny nested router.
//!
//! The key ring has no network: its transport always fails, and the keys the
//! tests trust are put in the key cache beforehand.

use std::sync::Arc;

use axum::{
    Json, Router,
    body::Body,
    http::{Method, Request, StatusCode, header::AUTHORIZATION},
    routing::{get, put},
};
use futures::future::BoxFuture;
use http_body_util::BodyExt as _;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Semaphore;
use tower::ServiceExt as _;

use super::{FederationOrigin, FederationRequest, request_object, sign_request};
use crate::{
    config::{Config, MatrixSigningKey},
    matrix::{
        federation::{
            backfill::Backfills,
            client::FederationClient,
            keyring::{KeyRing, KeyTransport, TransportError},
            sender::Sender,
            transactions::FederationHandlers,
        },
        signing::{sign_json, to_canonical_object},
        signing_key::ServerSigningKey,
        state_handle::MatrixState,
        sync::notifier::MatrixNotifier,
    },
    models::{
        matrix_destination::{self, Failure},
        matrix_server_key::{self, NewServerKey},
    },
    state::AppState,
    test_support::{app_state, lazy_state},
};

/// The server that signs the requests.
const REMOTE: &str = "remote.example";
/// A `valid_until_ts` far in the future.
const FAR: i64 = 4_000_000_000_000;
/// The path of the route that names the caller.
const WHOAMI: &str = "/_matrix/federation/v1/whoami";
/// The path of the route that echoes a JSON body.
const ECHO: &str = "/_matrix/federation/v1/echo";
/// The path of the route that wants a typed body.
const TYPED: &str = "/_matrix/federation/v1/typed";

/// A transport that reaches nobody, so only cached keys are known.
#[derive(Debug)]
struct Offline;

impl KeyTransport for Offline {
    fn fetch_server_keys<'a>(
        &'a self,
        server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async move { Err(TransportError(format!("{server} is unreachable"))) })
    }

    fn query_notary<'a>(
        &'a self,
        notary: &'a str,
        origin: &'a str,
        key_id: &'a str,
        minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async move {
            Err(TransportError(format!(
                "{notary} cannot be asked for {origin} {key_id} {minimum_valid_until_ts}"
            )))
        })
    }
}

/// A signing key of `server` with the id `a_key1` and a seed of `byte`s.
fn key_of(server: &str, byte: u8) -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_key1".to_owned(),
        seed: [byte; 32],
    };
    ServerSigningKey::from_seed(server, &seed).expect("the seed is usable")
}

/// A body with one required field.
#[derive(Debug, Deserialize)]
struct Named {
    /// The required name.
    name: String,
}

/// Names the server that called.
async fn whoami(FederationOrigin(origin): FederationOrigin) -> String {
    origin.to_string()
}

/// Echoes the caller and the body.
async fn echo(request: FederationRequest<Value>) -> Json<Value> {
    Json(json!({"origin": request.origin.as_str(), "body": request.body}))
}

/// Echoes the name of a typed body.
async fn typed(request: FederationRequest<Named>) -> String {
    request.body.name
}

/// The three routes under the federation prefix, as the real router nests them.
fn app(state: AppState) -> Router {
    let routes = Router::new()
        .route("/v1/whoami", get(whoami))
        .route("/v1/echo", put(echo))
        .route("/v1/typed", put(typed));
    Router::new()
        .nest("/_matrix/federation", routes)
        .with_state(state)
}

/// Test state whose key ring knows only `known`, which is cached as valid.
async fn state_knowing(pool: &PgPool, known: &ServerSigningKey) -> AppState {
    matrix_server_key::upsert(
        pool,
        &NewServerKey {
            server_name: &known.server_name,
            key_id: &known.key_id,
            public_key: &known.public_key_base64(),
            valid_until_ts: FAR,
            key_json: &json!({}),
        },
    )
    .await
    .expect("the key is cached");
    let mut state = app_state(pool);
    let ring = KeyRing::new(pool.clone(), Arc::new(Offline), Vec::new());
    let signing_key = Arc::new(key_of(&state.config.matrix.server_name, 9));
    let federation =
        FederationClient::for_tests(pool, Arc::clone(&signing_key), &state.config.matrix);
    state.matrix = Some(Arc::new(MatrixState {
        signing_key,
        federation,
        notifier: MatrixNotifier::new(pool),
        key_ring: ring,
        state_res_permits: Semaphore::new(1),
        federation_permits: Semaphore::new(1),
        inbound: FederationHandlers::default(),
        acls: crate::matrix::federation::acl::ServerAcls::default(),
        backfills: Backfills::new(1),
        app_services: crate::matrix::appservice::AppServiceRegistry::default(),
    }));
    state
}

/// This server's name in `state`.
fn our_name(state: &AppState) -> String {
    state.config.matrix.server_name.clone()
}

/// Sends `method` `uri` with the `Authorization` header `auth` and `body`.
async fn send(
    state: &AppState,
    method: Method,
    uri: &str,
    auth: Option<&str>,
    body: &str,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(value) = auth {
        builder = builder.header(AUTHORIZATION, value);
    }
    let request = builder.body(Body::from(body.to_owned())).unwrap();
    let response = app(state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::from(String::from_utf8_lossy(&bytes).into_owned()));
    (status, value)
}

/// Sends a `GET` of `uri` signed by `signer` as the header for `signed_uri`.
async fn signed_get(
    state: &AppState,
    signer: &ServerSigningKey,
    signed_uri: &str,
    uri: &str,
) -> (StatusCode, Value) {
    let auth = sign_request(signer, "GET", signed_uri, &our_name(state), None).unwrap();
    send(state, Method::GET, uri, Some(&auth), "").await
}

/// A signed `PUT` of `body` to `uri`, whose signature covers `signed_body`.
async fn signed_put(
    state: &AppState,
    uri: &str,
    signed_body: &Value,
    body: &str,
) -> (StatusCode, Value) {
    let remote = key_of(REMOTE, 1);
    let auth = sign_request(&remote, "PUT", uri, &our_name(state), Some(signed_body)).unwrap();
    send(state, Method::PUT, uri, Some(&auth), body).await
}

/// Asserts `answer` is a rejection with `status` and `errcode`.
fn assert_rejected(answer: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(answer.0, status, "status of {}", answer.1);
    assert_eq!(answer.1["errcode"], errcode, "errcode of {}", answer.1);
    assert!(answer.1["error"].is_string(), "a message");
}

/// The header names the origin, destination and key, and signs with a base64 `sig`.
#[test]
fn sign_request_makes_an_x_matrix_header() {
    let remote = key_of(REMOTE, 1);
    let header = sign_request(&remote, "GET", WHOAMI, "here.example", None).unwrap();
    let prefix = "X-Matrix origin=\"remote.example\",destination=\"here.example\",\
                  key=\"ed25519:a_key1\",sig=\"";
    assert!(header.starts_with(prefix), "{header}");
    assert!(header.ends_with('"'), "the signature is quoted: {header}");
    assert!(header.len() > prefix.len() + 2, "there is a signature");
}

/// Content that is not canonical JSON cannot be signed.
#[test]
fn sign_request_refuses_a_float_in_the_content() {
    let remote = key_of(REMOTE, 1);
    let result = sign_request(
        &remote,
        "PUT",
        ECHO,
        "here.example",
        Some(&json!({"a": 1.5})),
    );
    assert!(result.is_err(), "floats are not canonical JSON");
}

/// A request signed by a known server names that server.
#[tokio::test]
async fn a_signed_get_round_trips() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(REMOTE, 1);
    let state = state_knowing(db.pool(), &remote).await;
    let uri = format!("{WHOAMI}?room=a&limit=3");
    let answer = signed_get(&state, &remote, &uri, &uri).await;
    assert_eq!(answer.0, StatusCode::OK, "verified: {}", answer.1);
    assert_eq!(answer.1, json!("remote.example"), "the origin");
}

/// A signed `PUT` is verified over its content and the handler still gets the body.
#[tokio::test]
async fn a_signed_put_round_trips_and_the_handler_reads_the_body() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_knowing(db.pool(), &key_of(REMOTE, 1)).await;
    let content = json!({"pdus": [{"a": 1}], "edus": []});
    let answer = signed_put(
        &state,
        ECHO,
        &content,
        r#"{ "edus": [], "pdus": [ {"a":1} ] }"#,
    )
    .await;
    assert_eq!(answer.0, StatusCode::OK, "verified: {}", answer.1);
    assert_eq!(
        answer.1,
        json!({"origin": REMOTE, "body": content}),
        "the handler saw the body"
    );
}

/// A typed body is deserialized after verification.
#[tokio::test]
async fn a_typed_body_is_deserialized() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_knowing(db.pool(), &key_of(REMOTE, 1)).await;
    let content = json!({"name": "alice"});
    let answer = signed_put(&state, TYPED, &content, r#"{"name":"alice"}"#).await;
    assert_eq!(answer.0, StatusCode::OK, "verified: {}", answer.1);
    assert_eq!(answer.1, json!("alice"), "the name");
}

/// A verified body of the wrong shape is `M_BAD_JSON`.
#[tokio::test]
async fn a_verified_body_of_the_wrong_shape_is_m_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_knowing(db.pool(), &key_of(REMOTE, 1)).await;
    let content = json!({"name": 5});
    let answer = signed_put(&state, TYPED, &content, r#"{"name":5}"#).await;
    assert_rejected(&answer, StatusCode::BAD_REQUEST, "M_BAD_JSON");
}

/// A body that is not JSON, or no body where one is needed, is `M_NOT_JSON`.
#[tokio::test]
async fn a_body_that_is_not_json_is_m_not_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(REMOTE, 1);
    let state = state_knowing(db.pool(), &remote).await;
    let auth = sign_request(&remote, "PUT", ECHO, &our_name(&state), None).unwrap();
    for body in ["not json", ""] {
        let answer = send(&state, Method::PUT, ECHO, Some(&auth), body).await;
        assert_rejected(&answer, StatusCode::BAD_REQUEST, "M_NOT_JSON");
    }
}

/// A uri changed after signing no longer verifies.
#[tokio::test]
async fn a_tampered_uri_is_unauthorized() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(REMOTE, 1);
    let state = state_knowing(db.pool(), &remote).await;
    let signed = format!("{WHOAMI}?room=a");
    let sent = format!("{WHOAMI}?room=b");
    let answer = signed_get(&state, &remote, &signed, &sent).await;
    assert_rejected(&answer, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
    let dropped = signed_get(&state, &remote, &signed, WHOAMI).await;
    assert_rejected(&dropped, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
}

/// Content changed after signing no longer verifies.
#[tokio::test]
async fn tampered_content_is_unauthorized() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_knowing(db.pool(), &key_of(REMOTE, 1)).await;
    let answer = signed_put(&state, ECHO, &json!({"a": 1}), r#"{"a": 2}"#).await;
    assert_rejected(&answer, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
    let added = signed_put(&state, ECHO, &json!({"a": 1}), r#"{"a": 1, "b": 1}"#).await;
    assert_rejected(&added, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
}

/// A request signed for another destination is `M_FORBIDDEN`.
#[tokio::test]
async fn a_wrong_destination_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(REMOTE, 1);
    let state = state_knowing(db.pool(), &remote).await;
    let auth = sign_request(&remote, "GET", WHOAMI, "elsewhere.example", None).unwrap();
    let answer = send(&state, Method::GET, WHOAMI, Some(&auth), "").await;
    assert_rejected(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// A signature of a server whose keys cannot be had is unauthorized.
#[tokio::test]
async fn an_unknown_key_is_unauthorized() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_knowing(db.pool(), &key_of(REMOTE, 1)).await;
    let stranger = key_of("stranger.example", 3);
    let answer = signed_get(&state, &stranger, WHOAMI, WHOAMI).await;
    assert_rejected(&answer, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
}

/// A signature made with another key of the same id is unauthorized.
#[tokio::test]
async fn a_signature_by_another_key_is_unauthorized() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_knowing(db.pool(), &key_of(REMOTE, 1)).await;
    let forger = key_of(REMOTE, 2);
    let answer = signed_get(&state, &forger, WHOAMI, WHOAMI).await;
    assert_rejected(&answer, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
}

/// A request claiming to come from this server is unauthorized.
#[tokio::test]
async fn an_origin_that_is_this_server_is_unauthorized() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_knowing(db.pool(), &key_of(REMOTE, 1)).await;
    let ours = key_of(&our_name(&state), 4);
    let answer = signed_get(&state, &ours, WHOAMI, WHOAMI).await;
    assert_rejected(&answer, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
}

/// Quoted values, bare values and unknown parameters all verify.
#[tokio::test]
async fn header_variants_verify() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(REMOTE, 1);
    let state = state_knowing(db.pool(), &remote).await;
    let quoted = sign_request(&remote, "GET", WHOAMI, &our_name(&state), None).unwrap();
    let bare = quoted.replace('"', "");
    let extra = format!("{quoted},future=\"param\"");
    let lowered = quoted.replacen("X-Matrix", "x-matrix", 1);
    for (label, auth) in [
        ("quoted", &quoted),
        ("bare", &bare),
        ("extra", &extra),
        ("lowercase scheme", &lowered),
    ] {
        let answer = send(&state, Method::GET, WHOAMI, Some(auth), "").await;
        assert_eq!(answer.0, StatusCode::OK, "{label}: {}", answer.1);
    }
}

/// A header without `destination` verifies against a signature made without it.
#[tokio::test]
async fn a_header_without_a_destination_verifies() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(REMOTE, 1);
    let state = state_knowing(db.pool(), &remote).await;
    let object = request_object("GET", WHOAMI, REMOTE, None, None);
    let mut canonical = to_canonical_object(&Value::Object(object)).unwrap();
    sign_json(REMOTE, &remote.keypair, &mut canonical).unwrap();
    let signed = serde_json::to_value(&canonical).unwrap();
    let signature = signed["signatures"][REMOTE][&remote.key_id]
        .as_str()
        .unwrap();
    let auth = format!(
        "X-Matrix origin={REMOTE},key={},sig={signature}",
        remote.key_id
    );
    let answer = send(&state, Method::GET, WHOAMI, Some(&auth), "").await;
    assert_eq!(answer.0, StatusCode::OK, "verified: {}", answer.1);
}

/// A missing, foreign or malformed header is unauthorized.
#[tokio::test]
async fn a_bad_header_is_unauthorized() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = state_knowing(db.pool(), &key_of(REMOTE, 1)).await;
    for auth in [
        None,
        Some("Bearer abc"),
        Some("X-Matrix origin=remote.example"),
        Some("X-Matrix origin=remote.example,key=rsa:1,sig=abc"),
        Some("X-Matrix origin=not a name!,key=ed25519:a_key1,sig=abc"),
        Some("X-Matrix origin=remote.example,key=ed25519:a_key1,sig=!!!"),
    ] {
        let answer = send(&state, Method::GET, WHOAMI, auth, "").await;
        assert_rejected(&answer, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
    }
}

/// With federation off, every request is `M_FORBIDDEN`, valid or not.
#[tokio::test]
async fn federation_disabled_is_forbidden_before_verification() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(REMOTE, 1);
    let mut state = state_knowing(db.pool(), &remote).await;
    let mut config = Config::for_tests();
    config.matrix.federation = false.into();
    state.config = Arc::new(config);
    let valid = sign_request(&remote, "GET", WHOAMI, &our_name(&state), None).unwrap();
    for auth in [Some(valid.as_str()), None, Some("garbage")] {
        let answer = send(&state, Method::GET, WHOAMI, auth, "").await;
        assert_rejected(&answer, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    }
}

/// Without the Matrix state a verified-looking request is a 500, not a pass.
#[tokio::test]
async fn a_missing_matrix_state_is_a_server_error() {
    let state = lazy_state();
    let remote = key_of(REMOTE, 1);
    let auth = sign_request(&remote, "GET", WHOAMI, &our_name(&state), None).unwrap();
    let answer = send(&state, Method::GET, WHOAMI, Some(&auth), "").await;
    assert_rejected(&answer, StatusCode::INTERNAL_SERVER_ERROR, "M_UNKNOWN");
}

/// Backs `REMOTE` off for ten minutes and queues an EDU for it, which leaves a send job waiting.
async fn back_off_remote(state: &AppState) {
    let matrix = state.matrix.as_deref().expect("the Matrix state");
    matrix_destination::record_failure(
        &state.db,
        REMOTE,
        Failure {
            at_ms: matrix.federation.now_ms(),
            retry_interval_ms: 10 * 60 * 1000,
        },
    )
    .await
    .expect("a failure is recorded");
    Sender::of(state)
        .expect("a sender")
        .queue_edu(REMOTE, &json!({"edu_type": "m.typing", "content": {}}))
        .await
        .expect("an EDU is queued");
}

/// Whether the send job of `REMOTE` is due within a minute.
async fn remote_job_is_due(pool: &PgPool) -> bool {
    sqlx::query_scalar::<_, bool>(
        "SELECT run_at < now() + interval '1 minute' FROM jobs WHERE unique_key = $1",
    )
    .bind(format!("matrix.federation_send:{REMOTE}"))
    .fetch_one(pool)
    .await
    .expect("the send job")
}

/// A verified request from a destination that is backing off ends its back-off and wakes its job.
#[tokio::test]
async fn a_request_from_a_backed_off_server_wakes_its_queue() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(REMOTE, 1);
    let state = state_knowing(db.pool(), &remote).await;
    back_off_remote(&state).await;
    assert!(!remote_job_is_due(db.pool()).await, "the job waits");

    let answer = signed_get(&state, &remote, WHOAMI, WHOAMI).await;

    assert_eq!(answer.0, StatusCode::OK, "verified: {}", answer.1);
    let federation = &state.matrix.as_deref().expect("matrix").federation;
    assert!(
        !federation.is_backing_off(REMOTE).await,
        "its back-off ended"
    );
    assert!(remote_job_is_due(db.pool()).await, "its job is due now");
}

/// A request that fails verification proves nothing, and leaves the back-off alone.
#[tokio::test]
async fn a_rejected_request_leaves_the_backoff_alone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(REMOTE, 1);
    let state = state_knowing(db.pool(), &remote).await;
    back_off_remote(&state).await;

    let signed = format!("{WHOAMI}?room=a");
    let sent = format!("{WHOAMI}?room=b");
    let answer = signed_get(&state, &remote, &signed, &sent).await;

    assert_rejected(&answer, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
    let federation = &state.matrix.as_deref().expect("matrix").federation;
    assert!(federation.is_backing_off(REMOTE).await, "still backing off");
    assert!(!remote_job_is_due(db.pool()).await, "the job still waits");
}
