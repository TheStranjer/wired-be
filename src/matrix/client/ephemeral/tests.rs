//! Tests of the presence endpoints, through the area's router.

use std::sync::Arc;

use axum::{
    body::Body,
    http::{
        Method, Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::router;
use crate::{
    config::{Config, Toggle},
    matrix::state_handle::MatrixState,
    models::{
        matrix_account, matrix_device, matrix_presence,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_db::test_db,
    test_fixtures::local_user,
};

mod receipts;

/// The room two of the test users share.
const SHARED_ROOM: &str = "!shared:example.test";

/// An app state with the Matrix state loaded and presence on or off.
async fn app_state(pool: &PgPool, presence: bool) -> AppState {
    let mut config = Config::for_tests();
    config.matrix.presence = Toggle::new(presence);
    let base = AppState::for_tests(pool.clone(), config);
    let matrix = MatrixState::load(pool, &base.config.matrix, &base.http_client)
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..base
    }
}

/// A signed-in Matrix user.
struct Signed {
    /// The access token.
    token: String,
    /// The Matrix user ID, percent-encoded for a path.
    path_id: String,
    /// The Matrix user ID.
    user_id: String,
}

/// Issues an access token for `user_id`.
async fn issue_token(pool: &PgPool, user_id: Uuid) -> (String, Uuid) {
    let app = create_app(
        pool,
        &NewOauthApp {
            client_name: "matrix-client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("app");
    let token = create_token(
        pool,
        &NewToken {
            user_id: Some(user_id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    (token.token, token.id)
}

/// A user named `nickname` with a Matrix account and a device bound to a token.
async fn signed(state: &AppState, nickname: &str) -> Signed {
    let pool = &state.db;
    let user = local_user(pool, nickname).await;
    let (token, token_id) = issue_token(pool, user.id).await;
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token_id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    let user_id = format!("@{nickname}:{}", state.config.matrix.server_name);
    Signed {
        token,
        path_id: user_id.replace('@', "%40").replace(':', "%3A"),
        user_id,
    }
}

/// Joins `user_id` to the shared room.
async fn join(pool: &PgPool, user_id: &str) {
    sqlx::query(
        "INSERT INTO matrix_memberships
           (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, 'join', $3, 1, $2)",
    )
    .bind(SHARED_ROOM)
    .bind(user_id)
    .bind(format!("$join-{user_id}"))
    .execute(pool)
    .await
    .map(drop)
    .expect("the membership is written");
}

/// Sends a request to the presence router, reporting the status and JSON body.
async fn send(
    state: &AppState,
    method: Method,
    path_id: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(format!("/v3/presence/{path_id}/status"));
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = match body {
        Some(json_body) => builder
            .header(CONTENT_TYPE, "application/json")
            .body(Body::from(json_body.to_string())),
        None => builder.body(Body::empty()),
    }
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

/// `PUT`s `body` as `who`'s presence of the user in `path_id`.
async fn put(state: &AppState, who: &Signed, path_id: &str, body: Value) -> (StatusCode, Value) {
    send(state, Method::PUT, path_id, Some(&who.token), Some(body)).await
}

/// `GET`s the presence of the user in `path_id` as `who`.
async fn get(state: &AppState, who: &Signed, path_id: &str) -> (StatusCode, Value) {
    send(state, Method::GET, path_id, Some(&who.token), None).await
}

#[tokio::test]
async fn put_then_get_returns_the_presence() {
    let db = test_db().await.expect("test database slot");
    let state = app_state(db.pool(), true).await;
    let alice = signed(&state, "alice").await;

    let (status, body) = put(
        &state,
        &alice,
        &alice.path_id,
        json!({ "presence": "online", "status_msg": "hello" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the PUT is accepted: {body}");
    assert_eq!(body, json!({}), "the PUT answers an empty object");

    let (read_status, read) = get(&state, &alice, &alice.path_id).await;
    assert_eq!(read_status, StatusCode::OK, "the GET answers: {read}");
    assert_eq!(read["presence"], "online", "the state");
    assert_eq!(read["status_msg"], "hello", "the message");
    assert_eq!(read["currently_active"], true, "active right now");
    assert!(read["last_active_ago"].is_u64(), "an age in milliseconds");
}

#[tokio::test]
async fn a_user_with_no_presence_reads_as_offline() {
    let db = test_db().await.expect("test database slot");
    let state = app_state(db.pool(), true).await;
    let alice = signed(&state, "alice").await;

    let (status, body) = get(&state, &alice, &alice.path_id).await;

    assert_eq!(status, StatusCode::OK, "the GET answers: {body}");
    assert_eq!(body, json!({ "presence": "offline" }), "offline");
}

#[tokio::test]
async fn setting_another_users_presence_is_forbidden() {
    let db = test_db().await.expect("test database slot");
    let state = app_state(db.pool(), true).await;
    let alice = signed(&state, "alice").await;
    let bob = signed(&state, "bob").await;

    let (status, body) = put(
        &state,
        &alice,
        &bob.path_id,
        json!({ "presence": "online" }),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "refused: {body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "the errcode");
    let stored = matrix_presence::get(db.pool(), &bob.user_id)
        .await
        .expect("the row reads");
    assert!(stored.is_none(), "nothing was stored for bob");
}

#[tokio::test]
async fn a_bad_presence_state_or_body_is_a_client_error() {
    let db = test_db().await.expect("test database slot");
    let state = app_state(db.pool(), true).await;
    let alice = signed(&state, "alice").await;

    let (status, body) = put(
        &state,
        &alice,
        &alice.path_id,
        json!({ "presence": "busy" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "an unknown state: {body}");
    assert_eq!(body["errcode"], "M_INVALID_PARAM", "the errcode");

    let (missing_status, missing) =
        put(&state, &alice, &alice.path_id, json!({ "status_msg": "x" })).await;
    assert_eq!(
        missing_status,
        StatusCode::BAD_REQUEST,
        "a missing state: {missing}"
    );
    assert_eq!(missing["errcode"], "M_BAD_JSON", "the errcode");
}

#[tokio::test]
async fn reading_another_users_presence_needs_a_shared_room() {
    let db = test_db().await.expect("test database slot");
    let state = app_state(db.pool(), true).await;
    let alice = signed(&state, "alice").await;
    let bob = signed(&state, "bob").await;
    let (status, body) = put(
        &state,
        &bob,
        &bob.path_id,
        json!({ "presence": "unavailable" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "bob sets his presence: {body}");

    let (denied_status, denied) = get(&state, &alice, &bob.path_id).await;
    assert_eq!(
        denied_status,
        StatusCode::FORBIDDEN,
        "no shared room: {denied}"
    );
    assert_eq!(denied["errcode"], "M_FORBIDDEN", "the errcode");

    join(db.pool(), &alice.user_id).await;
    join(db.pool(), &bob.user_id).await;
    let (shared_status, shared) = get(&state, &alice, &bob.path_id).await;
    assert_eq!(shared_status, StatusCode::OK, "a shared room: {shared}");
    assert_eq!(shared["presence"], "unavailable", "bob's state");
}

#[tokio::test]
async fn presence_needs_an_access_token() {
    let db = test_db().await.expect("test database slot");
    let state = app_state(db.pool(), true).await;
    let alice = signed(&state, "alice").await;

    let (status, body) = send(&state, Method::GET, &alice.path_id, None, None).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "no token: {body}");
    assert_eq!(body["errcode"], "M_MISSING_TOKEN", "the errcode");
}

#[tokio::test]
async fn with_presence_off_get_is_offline_and_put_is_ignored() {
    let db = test_db().await.expect("test database slot");
    let state = app_state(db.pool(), false).await;
    let alice = signed(&state, "alice").await;
    let bob = signed(&state, "bob").await;

    let (status, body) = put(
        &state,
        &alice,
        &alice.path_id,
        json!({ "presence": "online" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "the PUT is accepted: {body}");
    assert_eq!(body, json!({}), "and answers an empty object");
    let stored = matrix_presence::get(db.pool(), &alice.user_id)
        .await
        .expect("the row reads");
    assert!(stored.is_none(), "but nothing is stored");

    let (other_status, other) = put(
        &state,
        &alice,
        &bob.path_id,
        json!({ "presence": "online" }),
    )
    .await;
    assert_eq!(
        other_status,
        StatusCode::FORBIDDEN,
        "another user's presence is still not the caller's to set: {other}"
    );

    for path_id in [&alice.path_id, &bob.path_id] {
        let (read_status, read) = get(&state, &alice, path_id).await;
        assert_eq!(read_status, StatusCode::OK, "the GET answers: {read}");
        assert_eq!(read, json!({ "presence": "offline" }), "offline for all");
    }
}
