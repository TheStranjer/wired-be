//! Tests of `PUT /rooms/{roomId}/typing/{userId}`, through the area's router.

use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use chrono::{DateTime, TimeDelta, Utc};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::time::timeout;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::router;
use crate::{
    matrix::{
        ephemeral::typing::typing_since,
        state_handle::MatrixState,
        sync::notifier::{MatrixNotifier, WakeReason},
    },
    models::{
        matrix_account, matrix_device,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state,
};

/// The room the tests type in.
const ROOM: &str = "!room:test";
/// How long a test lets a waiter wait for a wakeup that should come: a failsafe.
const FAILSAFE: Duration = Duration::from_secs(30);

/// A Matrix account with a token, as the extractor wants it.
struct Member {
    /// The Matrix user ID.
    user_id: String,
    /// The access token.
    token: String,
}

/// The state with a Matrix notifier, over `db`.
async fn matrix_state(db: &PgPool) -> AppState {
    let state = app_state(db);
    let matrix = MatrixState::load(db, &state.config.matrix, &state.http_client)
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..state
    }
}

/// A Matrix account named `nickname` with a device and a token bound to it.
async fn account(state: &AppState, nickname: &str) -> Member {
    let pool = &state.db;
    let user = local_user(pool, nickname).await;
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
            user_id: Some(user.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Member {
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
        token: token.token,
    }
}

/// Makes `member` a joined member of [`ROOM`].
async fn join(pool: &PgPool, member: &Member) {
    let event_id = format!("${}", Uuid::now_v7());
    let wrote = sqlx::query(
        "INSERT INTO matrix_memberships
            (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, 'join', $3, 1, $2)",
    )
    .bind(ROOM)
    .bind(&member.user_id)
    .bind(event_id)
    .execute(pool)
    .await
    .expect("the membership is written")
    .rows_affected();
    assert_eq!(wrote, 1, "one membership row");
}

/// Sends `PUT /v3/rooms/{room}/typing/{user}` with `body`, authenticated by `token` when given.
async fn put_typing(
    state: &AppState,
    token: Option<&str>,
    user_id: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let mut builder = Request::put(format!("/v3/rooms/{ROOM}/typing/{user_id}"))
        .header(CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder.body(Body::from(body.to_string())).unwrap();
    let response = router()
        .with_state(state.clone())
        .oneshot(request)
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The user IDs typing in [`ROOM`] now, read as `/sync` reads them.
async fn typers(pool: &PgPool) -> Vec<Value> {
    let (events, _position) = typing_since(pool, &[ROOM.to_owned()], 0, Utc::now())
        .await
        .expect("the read succeeds");
    events
        .into_iter()
        .flat_map(|(_room, event)| {
            event["content"]["user_ids"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .collect()
}

/// When `user_id`'s typing in [`ROOM`] ends.
async fn expires_at(pool: &PgPool, user_id: &str) -> DateTime<Utc> {
    sqlx::query_scalar("SELECT expires_at FROM matrix_typing WHERE room_id = $1 AND user_id = $2")
        .bind(ROOM)
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("the typing row exists")
}

/// Starts a wait of `notifier` for a watcher of [`ROOM`], returning once it is parked.
async fn parked(notifier: &MatrixNotifier) -> tokio::task::JoinHandle<WakeReason> {
    let notifier = notifier.clone();
    let waiter = tokio::spawn(async move {
        notifier
            .wait_for_change("@watcher:test", &[ROOM.to_owned()], Duration::from_secs(60))
            .await
    });
    tokio::task::yield_now().await;
    waiter
}

#[tokio::test]
async fn a_joined_user_starts_and_stops_typing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let alice = account(&state, "typing_alice").await;
    join(db.pool(), &alice).await;
    let token = Some(alice.token.as_str());

    let started = put_typing(
        &state,
        token,
        &alice.user_id,
        &json!({ "typing": true, "timeout": 5000 }),
    )
    .await;
    assert_eq!(started, (StatusCode::OK, json!({})), "started");
    assert_eq!(typers(db.pool()).await, [json!(alice.user_id)], "typing");

    let stopped = put_typing(&state, token, &alice.user_id, &json!({ "typing": false })).await;
    assert_eq!(stopped, (StatusCode::OK, json!({})), "stopped");
    assert!(typers(db.pool()).await.is_empty(), "no longer typing");
}

#[tokio::test]
async fn the_timeout_is_capped_and_defaults_to_thirty_seconds() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let alice = account(&state, "typing_cap").await;
    join(db.pool(), &alice).await;
    let token = Some(alice.token.as_str());
    let far = Utc::now() + TimeDelta::seconds(31);
    let near = Utc::now() + TimeDelta::seconds(25);

    let (status, body) = put_typing(
        &state,
        token,
        &alice.user_id,
        &json!({ "typing": true, "timeout": 3_600_000 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let capped = expires_at(db.pool(), &alice.user_id).await;
    assert!(capped < far, "capped at 30 s: {capped}");
    assert!(capped > near, "but the cap is used: {capped}");

    let (default_status, default_body) =
        put_typing(&state, token, &alice.user_id, &json!({ "typing": true })).await;
    assert_eq!(default_status, StatusCode::OK, "{default_body}");
    let default = expires_at(db.pool(), &alice.user_id).await;
    assert!(default < far, "the default is at most 30 s: {default}");
    assert!(default > near, "and about 30 s: {default}");
}

#[tokio::test]
async fn a_user_who_is_not_in_the_room_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let outsider = account(&state, "typing_outsider").await;

    let (status, body) = put_typing(
        &state,
        Some(&outsider.token),
        &outsider.user_id,
        &json!({ "typing": true, "timeout": 5000 }),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
    assert!(typers(db.pool()).await.is_empty(), "nothing was stored");
}

#[tokio::test]
async fn a_user_who_left_the_room_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let leaver = account(&state, "typing_leaver").await;
    join(db.pool(), &leaver).await;
    let left = sqlx::query("UPDATE matrix_memberships SET membership = 'leave' WHERE room_id = $1")
        .bind(ROOM)
        .execute(db.pool())
        .await
        .expect("the membership changes")
        .rows_affected();
    assert_eq!(left, 1, "one membership left");

    let (status, body) = put_typing(
        &state,
        Some(&leaver.token),
        &leaver.user_id,
        &json!({ "typing": true }),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
}

#[tokio::test]
async fn another_users_typing_state_cannot_be_set() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let alice = account(&state, "typing_mallory").await;
    let bob = account(&state, "typing_victim").await;
    join(db.pool(), &alice).await;
    join(db.pool(), &bob).await;

    let (status, body) = put_typing(
        &state,
        Some(&alice.token),
        &bob.user_id,
        &json!({ "typing": true, "timeout": 5000 }),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "{body}");
    assert!(typers(db.pool()).await.is_empty(), "bob is not typing");
}

#[tokio::test]
async fn a_request_without_a_token_is_m_missing_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;

    let (status, body) = put_typing(&state, None, "@a:test", &json!({ "typing": true })).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["errcode"], "M_MISSING_TOKEN", "{body}");
}

#[tokio::test]
async fn a_body_without_typing_is_m_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let alice = account(&state, "typing_bad_body").await;
    join(db.pool(), &alice).await;

    let (status, body) = put_typing(
        &state,
        Some(&alice.token),
        &alice.user_id,
        &json!({ "timeout": 5000 }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_BAD_JSON", "{body}");
}

#[tokio::test]
async fn without_the_matrix_state_the_request_fails_as_m_unknown() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(&state, "typing_no_state").await;
    join(db.pool(), &alice).await;

    let (status, body) = put_typing(
        &state,
        Some(&alice.token),
        &alice.user_id,
        &json!({ "typing": true }),
    )
    .await;

    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
    assert_eq!(body["errcode"], "M_UNKNOWN", "{body}");
}

#[tokio::test]
async fn starting_and_stopping_wake_the_rooms_waiters() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let notifier = state.matrix.as_deref().unwrap().notifier.clone();
    let alice = account(&state, "typing_waker").await;
    join(db.pool(), &alice).await;
    let token = Some(alice.token.as_str());

    let start_waiter = parked(&notifier).await;
    let (start_status, start_body) =
        put_typing(&state, token, &alice.user_id, &json!({ "typing": true })).await;
    assert_eq!(start_status, StatusCode::OK, "{start_body}");
    let start_woken = timeout(FAILSAFE, start_waiter).await.unwrap().unwrap();
    assert_eq!(start_woken, WakeReason::Woken, "starting woke the room");

    let stop_waiter = parked(&notifier).await;
    let (stop_status, stop_body) =
        put_typing(&state, token, &alice.user_id, &json!({ "typing": false })).await;
    assert_eq!(stop_status, StatusCode::OK, "{stop_body}");
    let stop_woken = timeout(FAILSAFE, stop_waiter).await.unwrap().unwrap();
    assert_eq!(stop_woken, WakeReason::Woken, "stopping woke the room");
}

#[tokio::test]
async fn a_refused_request_wakes_nobody() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_state(db.pool()).await;
    let notifier = state.matrix.as_deref().unwrap().notifier.clone();
    let outsider = account(&state, "typing_quiet").await;
    let waiter = parked(&notifier).await;

    let (status, _body) = put_typing(
        &state,
        Some(&outsider.token),
        &outsider.user_id,
        &json!({ "typing": true }),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "refused");
    assert!(!waiter.is_finished(), "the waiter is still parked");
    waiter.abort();
}
