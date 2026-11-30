//! Tests of the key endpoints: the self document, the notary and its filters.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{Request, StatusCode, header::CONTENT_TYPE},
};
use http_body_util::BodyExt as _;
use ruma::{
    CanonicalJsonValue,
    serde::Base64,
    signatures::{self as ruma_signatures, PublicKeyMap},
};
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::*;
use crate::{
    config::{Config, MatrixSigningKey},
    http_client::HttpClient,
    models::matrix_server_key::NewServerKey,
};

/// The `valid_until_ts` of the cached remote key.
const REMOTE_VALID_UNTIL: i64 = 4_000_000_000_000;

/// An app state with the Matrix state loaded over `pool`.
async fn app_state(pool: &PgPool) -> AppState {
    let config = Config::for_tests();
    let matrix = MatrixState::load(pool, &config.matrix, &HttpClient::from(&config))
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..AppState::for_tests(pool.clone(), config)
    }
}

/// This server's own signing key in `state`.
fn ours(state: &AppState) -> &ServerSigningKey {
    &state.matrix.as_ref().expect("the Matrix state").signing_key
}

/// Sends `request` to the key router over `state`, reporting status and JSON body.
async fn send(state: &AppState, request: Request<Body>) -> (StatusCode, Value) {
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
    (status, serde_json::from_slice(&bytes).expect("a JSON body"))
}

/// `GET path` against the key router.
async fn get_json(state: &AppState, path: &str) -> (StatusCode, Value) {
    let request = Request::get(path).body(Body::empty()).expect("a request");
    send(state, request).await
}

/// `POST /v2/query` with `body`.
async fn post_query(state: &AppState, body: &Value) -> (StatusCode, Value) {
    let request = Request::post("/v2/query")
        .header(CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .expect("a request");
    send(state, request).await
}

/// The body of a successful `GET path`.
async fn get_ok(state: &AppState, path: &str) -> Value {
    let (status, body) = get_json(state, path).await;
    assert_eq!(status, StatusCode::OK, "GET {path} answers: {body}");
    body
}

/// The body of a successful `POST /v2/query` of `body`.
async fn post_ok(state: &AppState, body: &Value) -> Value {
    let (status, answer) = post_query(state, body).await;
    assert_eq!(status, StatusCode::OK, "POST answers: {answer}");
    answer
}

/// A query body asking `server` for `key_id` (any key when `None`), at least until `minimum`.
fn query_body(server: &str, key_id: Option<&str>, minimum: Option<i64>) -> Value {
    let criteria = minimum.map_or_else(|| json!({}), |ts| json!({"minimum_valid_until_ts": ts}));
    let keys: Map<String, Value> = key_id
        .into_iter()
        .map(|id| (id.to_owned(), criteria.clone()))
        .collect();
    let servers: Map<String, Value> =
        std::iter::once((server.to_owned(), Value::Object(keys))).collect();
    json!({"server_keys": servers})
}

/// How many documents an answer holds.
fn count(answer: &Value) -> Option<usize> {
    answer["server_keys"].as_array().map(Vec::len)
}

/// A signing key of `remote.example`.
fn remote_key() -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_Rem1".to_owned(),
        seed: [5; 32],
    };
    ServerSigningKey::from_seed("remote.example", &seed).expect("the seed is usable")
}

/// Caches `remote`'s self-signed document, valid until `valid_until_ts`.
async fn cache_remote(pool: &PgPool, remote: &ServerSigningKey, valid_until_ts: i64) {
    let document = own_document(remote, &[], valid_until_ts).expect("the document signs");
    matrix_server_key::upsert(
        pool,
        &NewServerKey {
            server_name: &remote.server_name,
            key_id: &remote.key_id,
            public_key: &remote.public_key_base64(),
            valid_until_ts,
            key_json: &document,
        },
    )
    .await
    .expect("the key is cached");
}

/// Whether every signature of `document` verifies against the public keys of `keys`.
fn verifies(document: &Value, keys: &[&ServerSigningKey]) -> bool {
    let mut map = PublicKeyMap::new();
    for key in keys {
        let public = Base64::new(key.keypair.public_key().to_vec());
        let _replaced = map
            .entry(key.server_name.clone())
            .or_default()
            .insert(key.key_id.clone(), public);
    }
    let object = to_canonical_object(document).expect("the document is canonical JSON");
    ruma_signatures::verify_json(&map, &object).is_ok()
}

/// The sorted names of the servers that signed `document`.
fn signers(document: &Value) -> Vec<String> {
    let mut names: Vec<String> = document["signatures"]
        .as_object()
        .expect("a signatures object")
        .keys()
        .cloned()
        .collect();
    names.sort();
    names
}

/// The self document verifies, names this server and its key, and expires in a week.
#[tokio::test]
async fn the_self_document_verifies_and_is_in_range() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let key = ours(&state);

    let before = now_ms();
    let document = get_ok(&state, "/v2/server").await;
    let after = now_ms();

    assert_eq!(document["server_name"], key.server_name.as_str(), "server");
    assert_eq!(
        document["verify_keys"][&key.key_id]["key"],
        key.public_key_base64().as_str(),
        "the public key is advertised"
    );
    assert_eq!(document["old_verify_keys"], json!({}), "nothing retired");
    let valid_until = document["valid_until_ts"].as_i64().expect("an integer");
    assert!(
        (before + KEY_VALIDITY_MS..=after + KEY_VALIDITY_MS).contains(&valid_until),
        "valid_until_ts {valid_until} is now plus seven days"
    );
    assert_eq!(
        signers(&document),
        std::slice::from_ref(&key.server_name),
        "self-signed"
    );
    assert!(verifies(&document, &[key]), "the signature verifies");
}

/// Retired keys are listed under `old_verify_keys` with their `expired_ts`.
#[tokio::test]
async fn old_keys_are_listed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    sqlx::query("INSERT INTO matrix_old_signing_keys VALUES ('ed25519:a_Old1', 'b2xk', 1234)")
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the old key is stored");

    let document = get_ok(&state, "/v2/server").await;

    assert_eq!(
        document["old_verify_keys"],
        json!({"ed25519:a_Old1": {"key": "b2xk", "expired_ts": 1234}}),
        "the retired key is advertised"
    );
    assert!(verifies(&document, &[ours(&state)]), "still self-signed");
}

/// The notary returns a cached document with its origin's signature and ours.
#[tokio::test]
async fn the_notary_adds_our_signature_to_cached_keys() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let remote = remote_key();
    cache_remote(db.pool(), &remote, REMOTE_VALID_UNTIL).await;

    let answer = get_ok(&state, "/v2/query/remote.example").await;

    assert_eq!(count(&answer), Some(1), "one document: {answer}");
    let document = &answer["server_keys"][0];
    assert_eq!(document["server_name"], "remote.example", "the origin's");
    assert_eq!(document["valid_until_ts"], REMOTE_VALID_UNTIL, "as cached");
    let mut expected = vec![
        "remote.example".to_owned(),
        ours(&state).server_name.clone(),
    ];
    expected.sort();
    assert_eq!(
        signers(document),
        expected,
        "the origin's signature and ours"
    );
    assert!(
        verifies(document, &[&remote, ours(&state)]),
        "both signatures verify"
    );
}

/// `POST /v2/query` answers like the `GET`, and a key id selects that key.
#[tokio::test]
async fn the_notary_answers_a_post_query() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let remote = remote_key();
    cache_remote(db.pool(), &remote, REMOTE_VALID_UNTIL).await;

    let by_id = post_ok(
        &state,
        &query_body("remote.example", Some(&remote.key_id), None),
    )
    .await;
    assert_eq!(count(&by_id), Some(1), "a named key is found: {by_id}");
    let by_server = post_ok(&state, &query_body("remote.example", None, None)).await;
    assert_eq!(by_server, by_id, "no key id asks for every key");
    let by_get = get_ok(&state, "/v2/query/remote.example").await;
    assert_eq!(by_get, by_id, "the GET gives the same answer");

    let unknown_key = post_ok(
        &state,
        &query_body("remote.example", Some("ed25519:nope"), None),
    )
    .await;
    assert_eq!(count(&unknown_key), Some(0), "an unknown key id");
    let unknown_server = post_ok(&state, &query_body("unknown.example", None, None)).await;
    assert_eq!(count(&unknown_server), Some(0), "an uncached server");
    let nothing = post_ok(&state, &json!({"server_keys": {}})).await;
    assert_eq!(nothing, json!({"server_keys": []}), "an empty query");
}

/// `minimum_valid_until_ts` filters, in the `GET` parameter and the `POST` body.
#[tokio::test]
async fn minimum_valid_until_ts_filters() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let remote = remote_key();
    cache_remote(db.pool(), &remote, 5000).await;

    let exact = get_ok(
        &state,
        "/v2/query/remote.example?minimum_valid_until_ts=5000",
    )
    .await;
    assert_eq!(count(&exact), Some(1), "valid exactly long enough");
    let too_short = get_ok(
        &state,
        "/v2/query/remote.example?minimum_valid_until_ts=5001",
    )
    .await;
    assert_eq!(count(&too_short), Some(0), "valid too briefly");

    let key = Some(remote.key_id.as_str());
    let enough = post_ok(&state, &query_body("remote.example", key, Some(100))).await;
    assert_eq!(count(&enough), Some(1), "the body asks for less");
    let more = post_ok(&state, &query_body("remote.example", key, Some(6000))).await;
    assert_eq!(count(&more), Some(0), "the body asks for more");
}

/// A query for this server is answered from the live key, without a second signature.
#[tokio::test]
async fn our_own_keys_come_from_the_live_key() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let key = ours(&state);
    let path = format!("/v2/query/{}", key.server_name);

    let answer = get_ok(&state, &path).await;
    assert_eq!(count(&answer), Some(1), "our own document: {answer}");
    let document = &answer["server_keys"][0];
    assert_eq!(
        signers(document),
        std::slice::from_ref(&key.server_name),
        "ours only"
    );
    assert!(verifies(document, &[key]), "the live key verifies it");

    let too_late = format!(
        "{path}?minimum_valid_until_ts={}",
        now_ms() + 2 * KEY_VALIDITY_MS
    );
    let refused = get_ok(&state, &too_late).await;
    assert_eq!(count(&refused), Some(0), "we cannot promise that long");

    let named = post_ok(
        &state,
        &query_body(&key.server_name, Some(&key.key_id), None),
    )
    .await;
    assert_eq!(count(&named), Some(1), "by key id");
    let other = post_ok(
        &state,
        &query_body(&key.server_name, Some("ed25519:nope"), None),
    )
    .await;
    assert_eq!(count(&other), Some(0), "an id we never had");
}

/// A `minimum_valid_until_ts` that is not an integer is `M_INVALID_PARAM`.
#[tokio::test]
async fn a_bad_minimum_is_an_invalid_param() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let (status, body) = get_json(
        &state,
        "/v2/query/remote.example?minimum_valid_until_ts=soon",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "400");
    assert_eq!(body["errcode"], "M_INVALID_PARAM", "the errcode");
}

/// A body of the wrong shape is `M_BAD_JSON`.
#[tokio::test]
async fn a_bad_query_body_is_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let (status, body) = post_query(&state, &json!({"server_keys": []})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "400");
    assert_eq!(body["errcode"], "M_BAD_JSON", "the errcode");
}

/// Without the Matrix state the endpoint fails as `M_UNKNOWN`, not a panic.
#[tokio::test]
async fn without_matrix_state_the_endpoints_fail_cleanly() {
    let state = AppState::lazy_for_tests(Config::for_tests());
    let (status, body) = get_json(&state, "/v2/server").await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "500");
    assert_eq!(body["errcode"], "M_UNKNOWN", "the errcode");
}

/// A body becomes one request per key id, and one per server that names none.
#[test]
fn a_body_becomes_one_request_per_key() {
    let body: QueryBody = serde_json::from_value(json!({"server_keys": {
        "a.org": {"ed25519:1": {"minimum_valid_until_ts": 7}, "ed25519:2": {}},
        "b.org": {},
    }}))
    .expect("a valid body");
    let request = |server: &str, key: Option<&str>, min: i64| KeyRequest {
        server_name: server.to_owned(),
        key_id: key.map(str::to_owned),
        minimum_valid_until_ts: min,
    };
    assert_eq!(
        body.into_requests(),
        vec![
            request("a.org", Some("ed25519:1"), 7),
            request("a.org", Some("ed25519:2"), 0),
            request("b.org", None, 0),
        ],
        "sorted by server then key"
    );
}

/// The signed document keeps `valid_until_ts` an integer, as canonical JSON requires.
#[test]
fn the_signed_document_keeps_integers() {
    let document = own_document(&remote_key(), &[], 42).expect("the document signs");
    let object = to_canonical_object(&document).expect("canonical JSON");
    assert!(
        matches!(
            object.get("valid_until_ts"),
            Some(CanonicalJsonValue::Integer(_))
        ),
        "an integer, not a float"
    );
}
