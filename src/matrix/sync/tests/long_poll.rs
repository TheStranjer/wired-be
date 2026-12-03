//! Tests of the wait for news: wakeups, the timeout and the requests that never wait.

use std::time::Duration;

use axum::{
    Router,
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::postgres::PgPoolOptions;
use tokio::time::timeout;
use tower::ServiceExt as _;

use super::support::{DEVICE, ids, next_batch, ok_sync, sync, world};
use crate::{
    matrix::{
        client::sync::router,
        ephemeral::presence::PresenceState,
        events::render::Requester,
        filter::Filter,
        sync::{
            long_poll::{Waiter, compute},
            notifier::{MatrixNotifier, WakeReason},
            request::SyncParams,
        },
    },
    middleware,
};

/// The wait a request that should be woken is given: a failsafe only.
const LONG: Duration = Duration::from_secs(60);
/// The real-time ceiling on a test that waits for a wakeup to arrive.
const FAILSAFE: Duration = Duration::from_secs(10);

/// The parameters of a request that syncs from the token `since`.
fn params(since: &str, wait: Duration) -> SyncParams {
    SyncParams {
        since: Some(since.parse().expect("a token")),
        timeout: wait,
        filter: Filter::default(),
        full_state: false,
        set_presence: PresenceState::Online,
    }
}

#[tokio::test]
async fn a_send_wakes_the_wait_and_the_recomputed_answer_has_the_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let notifier = &world
        .state
        .matrix
        .as_deref()
        .expect("Matrix is enabled")
        .notifier;
    let rooms = vec![room.id.clone()];
    let requester = Requester {
        user_id: &alice,
        device_id: DEVICE,
    };

    let waiter = Waiter::register(notifier, &alice, &rooms, LONG);
    let first = compute(
        &world.state,
        world.alice.id,
        requester,
        &params(&since, LONG),
    )
    .await
    .expect("the answer computes");
    assert!(first.is_empty(), "nothing is new before the send");
    let message = world.message(&room, &alice, "wake up").await;

    let reason = timeout(FAILSAFE, waiter.wake())
        .await
        .expect("the send woke the wait");
    assert_eq!(reason, WakeReason::Woken, "woken, not timed out");
    let second = compute(
        &world.state,
        world.alice.id,
        requester,
        &params(&since, LONG),
    )
    .await
    .expect("the answer computes");
    let entry = second
        .joined_rooms
        .get(&room.id)
        .expect("the room is in it");
    assert_eq!(
        ids(&entry["timeline"]["events"]),
        vec![message],
        "the recomputed answer carries the event"
    );
}

#[tokio::test]
async fn a_request_parked_before_a_send_answers_with_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let alice = world.alice.mxid.clone();
    let room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let request = {
        let state = world.state.clone();
        let user = world.alice.clone();
        let query = format!("timeout=30000&since={since}");
        tokio::spawn(async move { sync(&state, &user, &query).await })
    };

    let message = world.message(&room, &alice, "wake up").await;

    let (status, body) = timeout(FAILSAFE, request)
        .await
        .expect("the request answered once the event was sent")
        .expect("the request task finished");
    assert_eq!(status, StatusCode::OK, "answered {body}");
    assert_eq!(
        ids(&body["rooms"]["join"][room.id.as_str()]["timeline"]["events"]),
        vec![message],
        "the answer carries the event"
    );
}

#[tokio::test(start_paused = true)]
async fn a_wait_times_out_when_nothing_wakes_it() {
    let pool = PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .expect("a lazy pool needs no database");
    let notifier = MatrixNotifier::new(&pool);
    let waiter = Waiter::register(&notifier, "@alice:test", &[], Duration::from_secs(30));

    tokio::time::advance(Duration::from_secs(31)).await;

    assert_eq!(waiter.wake().await, WakeReason::TimedOut, "no wakeup came");
}

#[tokio::test]
async fn a_request_that_times_out_gets_an_empty_sync() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let _room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);

    // The shortest real timeout; the paused-clock test above covers the timer itself.
    let body = ok_sync(&world.state, &world.alice, Some(&since), "timeout=1").await;

    assert_eq!(body["rooms"]["join"], json!({}), "no room has news");
    assert_eq!(
        body["to_device"],
        json!({"events": []}),
        "no to-device events"
    );
    assert_eq!(next_batch(&body), since, "the position holds");
}

#[tokio::test]
async fn an_idle_30_s_long_poll_outlasts_the_middleware_and_answers_200() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;
    let _room = world.room().await;
    let since = next_batch(&ok_sync(&world.state, &world.alice, None, "").await);
    let app = middleware::apply(
        Router::new()
            .nest("/_matrix/client", router())
            .with_state(world.state.clone()),
    );
    let request = Request::get(format!(
        "/_matrix/client/v3/sync?timeout=30000&since={since}"
    ))
    .header(AUTHORIZATION, format!("Bearer {}", world.alice.token))
    .body(Body::empty())
    .expect("the request is valid");
    let answer = tokio::spawn(app.oneshot(request));
    let notifier = &world
        .state
        .matrix
        .as_deref()
        .expect("Matrix is enabled")
        .notifier;
    timeout(FAILSAFE, notifier.parked().notified())
        .await
        .expect("the request parked");

    // Skip the whole wait, then let the clock run again for the queries after it.
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(31)).await;
    tokio::time::resume();

    let response = timeout(FAILSAFE, answer)
        .await
        .expect("the request answered")
        .expect("the request task finished")
        .expect("the router answers");
    assert_eq!(response.status(), StatusCode::OK, "not cut off");
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body collects")
        .to_bytes();
    let body: Value = serde_json::from_slice(&bytes).expect("a JSON answer");
    assert_eq!(body["rooms"]["join"], json!({}), "no room has news");
    assert_eq!(next_batch(&body), since, "the position holds");
}

#[tokio::test]
async fn requests_that_cannot_find_news_in_the_future_do_not_wait() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let world = world(db.pool()).await;

    let initial = timeout(
        FAILSAFE,
        ok_sync(&world.state, &world.bob, None, "timeout=30000"),
    )
    .await
    .expect("an initial sync does not wait");
    let since = next_batch(&initial);
    let no_timeout = timeout(
        FAILSAFE,
        ok_sync(&world.state, &world.bob, Some(&since), ""),
    )
    .await
    .expect("a request without a timeout does not wait");

    assert_eq!(initial["rooms"]["join"], json!({}), "Bob has no rooms");
    assert_eq!(
        no_timeout["rooms"]["join"],
        json!({}),
        "and nothing happened"
    );
}
