//! Tests of Matrix's reaction to account events.
//!
//! The shared helpers live here. The profile fan-out tests are in `profile`
//! and the deactivation and deletion tests are in `departure`.

mod departure;
mod profile;

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{
    config::{Config, Toggle},
    jobs::{AttemptInfo, HandlerFn, JobError},
    matrix::{
        client::router,
        ephemeral::fixtures::{Signed, signed},
        media::test_rig::with_matrix,
    },
    models::{
        matrix_account, matrix_room_state,
        user::{self, User},
    },
    protocols::{adapter::ProtocolAdapter as _, events::AccountEvent, matrix::Matrix},
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// Test state with Matrix on and the rate limiter off.
fn quiet_state(pool: &PgPool) -> AppState {
    with_matrix(
        app_state_with(pool, |config: &mut Config| {
            config.rate_limit.enabled = Toggle::new(false);
        }),
        pool,
    )
}

/// Sends one request to the client router as `who`, reporting status and JSON body.
async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    who: &Signed,
    body: &Value,
) -> (StatusCode, Value) {
    let response = router(state)
        .with_state(state.clone())
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header(CONTENT_TYPE, "application/json")
                .header(AUTHORIZATION, format!("Bearer {}", who.token))
                .body(Body::from(body.to_string()))
                .expect("a request"),
        )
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

/// `room_id` as a path segment: its `!` and `:` percent-encoded.
fn path_of(room_id: &str) -> String {
    room_id.replace('!', "%21").replace(':', "%3A")
}

/// A public room made by `who`.
async fn make_room(state: &AppState, who: &Signed) -> String {
    let body = json!({"preset": "public_chat"});
    let (status, answer) = call(state, "POST", "/v3/createRoom", who, &body).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"]
        .as_str()
        .expect("the answer has a room_id")
        .to_owned()
}

/// Makes `who` join `room_id`.
async fn join_room(state: &AppState, who: &Signed, room_id: &str) {
    let uri = format!("/v3/rooms/{}/join", path_of(room_id));
    let (status, answer) = call(state, "POST", &uri, who, &json!({})).await;
    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
}

/// Has `from` invite `target` to `room_id`.
async fn invite(state: &AppState, from: &Signed, room_id: &str, target: &Signed) {
    let uri = format!("/v3/rooms/{}/invite", path_of(room_id));
    let body = json!({"user_id": target.user_id});
    let (status, answer) = call(state, "POST", &uri, from, &body).await;
    assert_eq!(status, StatusCode::OK, "invite answers: {answer}");
}

/// The account behind the signed-in `nickname`.
async fn account(state: &AppState, nickname: &str) -> User {
    let row = matrix_account::get_by_localpart(&state.db, nickname)
        .await
        .expect("the account reads")
        .expect("the account exists");
    user::get_by_id(&state.db, row.user_id)
        .await
        .expect("the user reads")
        .expect("the user exists")
}

/// A signed-in user with their account row.
async fn member(state: &AppState, nickname: &str) -> (Signed, User) {
    let who = signed(&state.db, state, nickname).await;
    let row = account(state, nickname).await;
    (who, row)
}

/// Gives `user` the display name `name` and returns the stored row.
async fn rename(state: &AppState, user: &User, name: &str) -> User {
    let changed = sqlx::query("UPDATE users SET name = $2 WHERE id = $1")
        .bind(user.id)
        .bind(name)
        .execute(&state.db)
        .await
        .expect("the rename writes")
        .rows_affected();
    assert_eq!(changed, 1, "the user was renamed");
    user::get_by_id(&state.db, user.id)
        .await
        .expect("the user reads")
        .expect("the user exists")
}

/// The arguments of every queued job of `kind`, oldest first.
async fn queued(pool: &PgPool, kind: &str) -> Vec<Value> {
    sqlx::query_scalar::<_, Value>("SELECT args FROM jobs WHERE kind = $1 ORDER BY inserted_at, id")
        .bind(kind)
        .fetch_all(pool)
        .await
        .expect("jobs read")
}

/// Runs `handler` once with `args`, as the first attempt of a job.
async fn run(handler: HandlerFn, state: &AppState, args: Value) -> Result<(), JobError> {
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 5,
    };
    handler(state.clone(), attempt, args).await
}

/// Tells the Matrix adapter that `event` happened to `user`.
async fn fire(state: &AppState, user: &User, event: AccountEvent) {
    Matrix
        .on_account_event(state, user, event)
        .await
        .expect("the hook succeeds");
}

/// The membership of `user_id` in `room_id`, as `/sync` reads it.
async fn membership_of(
    state: &AppState,
    room_id: &str,
    user_id: &str,
) -> Option<matrix_room_state::MatrixMembership> {
    matrix_room_state::membership_of(&state.db, room_id, user_id)
        .await
        .expect("the membership reads")
}

/// How many member events of `user_id` the room holds.
async fn member_events(state: &AppState, room_id: &str, user_id: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM matrix_events
          WHERE room_id = $1 AND \"type\" = 'm.room.member' AND state_key = $2",
    )
    .bind(room_id)
    .bind(user_id)
    .fetch_one(&state.db)
    .await
    .expect("the events count")
}

/// How many jobs the hook queues for `event`; a new event must be added here.
const fn expected_jobs(event: AccountEvent) -> usize {
    match event {
        AccountEvent::Registered
        | AccountEvent::PasswordChanged
        | AccountEvent::Suspended
        | AccountEvent::Unsuspended
        | AccountEvent::Reactivated => 0,
        AccountEvent::ProfileChanged | AccountEvent::Deactivated | AccountEvent::Deleted => 1,
    }
}

/// How many jobs sit on `matrix_background`.
async fn background_jobs(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM jobs WHERE queue = $1")
        .bind(crate::jobs::QUEUE_MATRIX_BACKGROUND)
        .fetch_one(pool)
        .await
        .expect("count")
}

/// Every event is handled without error, and queues work only when it calls for some.
#[tokio::test]
async fn every_event_is_handled() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (_alice, alice) = member(&state, "ae_every").await;
    let events = [
        AccountEvent::Registered,
        AccountEvent::PasswordChanged,
        AccountEvent::ProfileChanged,
        AccountEvent::Suspended,
        AccountEvent::Unsuspended,
        AccountEvent::Deactivated,
        AccountEvent::Reactivated,
        AccountEvent::Deleted,
    ];

    for event in events {
        let before = background_jobs(&state.db).await;
        Matrix
            .on_account_event(&state, &alice, event)
            .await
            .expect("every event is handled without error");
        let after = background_jobs(&state.db).await;
        // The account has no stale avatar, so a profile change queues only the fan-out.
        let wanted = i64::try_from(expected_jobs(event)).expect("a small count");
        assert_eq!(after - before, wanted, "jobs queued by {event:?}");
    }
}

/// An account without a Matrix identity is left alone by every event.
#[tokio::test]
async fn an_account_without_matrix_is_ignored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let plain = local_user(db.pool(), "ae_plain").await;

    for event in [
        AccountEvent::ProfileChanged,
        AccountEvent::Suspended,
        AccountEvent::Unsuspended,
        AccountEvent::Deactivated,
        AccountEvent::Reactivated,
        AccountEvent::Deleted,
    ] {
        fire(&state, &plain, event).await;
    }

    let jobs: i64 = sqlx::query_scalar("SELECT count(*) FROM jobs")
        .fetch_one(&state.db)
        .await
        .expect("count");
    assert_eq!(jobs, 0, "no job for an account without a Matrix identity");
}

/// Suspension sets `suspended_at` and unsuspension clears it, and nothing else changes.
#[tokio::test]
async fn suspending_and_unsuspending_set_and_clear_the_flag() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let (_alice, alice) = member(&state, "ae_suspend").await;
    let read = || async {
        matrix_account::get(&state.db, alice.id)
            .await
            .expect("the account reads")
            .expect("the account exists")
    };

    let before = read().await;
    fire(&state, &alice, AccountEvent::Suspended).await;
    let suspended = read().await;
    fire(&state, &alice, AccountEvent::Suspended).await;
    let again = read().await;
    fire(&state, &alice, AccountEvent::Unsuspended).await;
    let after = read().await;

    assert_eq!(before.suspended_at, None, "not suspended to begin with");
    assert!(suspended.suspended_at.is_some(), "suspended");
    assert_eq!(
        again.suspended_at, suspended.suspended_at,
        "a second suspension keeps the time"
    );
    assert_eq!(after.suspended_at, None, "unsuspended");
    assert_eq!(suspended.deactivated_at, None, "still not deactivated");
    assert!(!suspended.erased, "not erased");
}
