//! `pleroma:follow_relationships_update` over HTTP: a follow created pending,
//! granted on creation, authorized or rejected publishes the event to the
//! follower's own `user` stream and to nobody else's.

#![cfg(test)]

use std::sync::Arc;

use axum::http::StatusCode;
use serde_json::Value;
use sqlx::PgPool;
use tokio::sync::broadcast::Receiver;
use wired_be::{
    config::TEST_BASE_URL,
    models::{
        follow::{self, FollowState},
        user::{Flag, User},
    },
    streaming::hub::{Audience, StreamEvent},
};

use crate::common;

/// The event's name on the wire.
const EVENT: &str = "pleroma:follow_relationships_update";

/// A locked local account, whose followers wait for an answer.
async fn locked_user(pool: &PgPool, nickname: &str) -> User {
    common::create_local_user_with(pool, nickname, |mut new| {
        new.locked = Flag::new(true);
        new
    })
    .await
}

/// Every follow-relationship event `rx` holds, other events (the
/// notifications a follow tells) set aside.
fn follow_events(rx: &mut Receiver<Arc<StreamEvent>>) -> Vec<StreamEvent> {
    let mut found = Vec::new();
    while let Ok(event) = rx.try_recv() {
        if event.event == EVENT {
            found.push(Arc::unwrap_or_clone(event));
        }
    }
    found
}

/// Asserts `event` rides `follower`'s user stream alone, and returns its
/// parsed payload.
fn payload_to(event: &StreamEvent, follower: &User) -> Value {
    assert_eq!(
        event.streams,
        vec![format!("user:{}", follower.id)],
        "the follower's user stream only"
    );
    assert_eq!(
        event.audience,
        Audience::Users(vec![follower.id]),
        "the follower is the whole audience"
    );
    serde_json::from_str(event.payload.as_deref().expect("the event has a payload"))
        .expect("the payload is JSON")
}

/// `POST /api/v1/accounts/{target}/follow` as `token`.
async fn follow_over_http(app: &axum::Router, token: &str, target: &User) -> common::TestResponse {
    common::TestRequest::post(&format!("/api/v1/accounts/{}/follow", target.id))
        .bearer(token)
        .send(app)
        .await
}

/// A follow of a locked account reports `follow_pending`.
#[tokio::test]
async fn a_pending_follow_publishes_follow_pending() {
    let db = common::test_db().await;
    let state = common::test_app_state(db.pool().clone(), common::test_config());
    let app = wired_be::app(state.clone());
    let alice = common::create_local_user(&state.db, "alice").await;
    let carol = locked_user(&state.db, "carol").await;
    let token = common::create_app_and_token(&state.db, &alice, "write:follows").await;
    let mut rx = state.hub.subscribe();

    let response = follow_over_http(&app, &token, &carol).await;

    assert_eq!(response.status, StatusCode::OK, "the follow is recorded");
    let events = follow_events(&mut rx);
    assert_eq!(events.len(), 1, "one update, to the follower");
    let payload = payload_to(&events[0], &alice);
    assert_eq!(payload["state"], "follow_pending");
    assert_eq!(payload["follower"]["id"], alice.id.to_string());
    assert_eq!(payload["following"]["id"], carol.id.to_string());
    assert_eq!(payload["follower"]["following_count"], 0);
    assert_eq!(payload["following"]["follower_count"], 0);
}

/// A follow an unlocked account grants on the spot reports `follow_accept`
/// with the counts after the grant.
#[tokio::test]
async fn an_auto_accepted_follow_publishes_follow_accept() {
    let db = common::test_db().await;
    let state = common::test_app_state(db.pool().clone(), common::test_config());
    let app = wired_be::app(state.clone());
    let alice = common::create_local_user(&state.db, "alice").await;
    let bob = common::create_local_user(&state.db, "bob").await;
    let token = common::create_app_and_token(&state.db, &alice, "write:follows").await;
    let mut rx = state.hub.subscribe();

    let response = follow_over_http(&app, &token, &bob).await;

    assert_eq!(response.status, StatusCode::OK, "the follow is granted");
    let events = follow_events(&mut rx);
    assert_eq!(events.len(), 1, "one update, to the follower");
    let payload = payload_to(&events[0], &alice);
    assert_eq!(payload["state"], "follow_accept");
    assert_eq!(payload["follower"]["following_count"], 1);
    assert_eq!(payload["following"]["follower_count"], 1);
}

/// Authorizing a local follower's request tells that follower's socket.
#[tokio::test]
async fn authorizing_a_request_publishes_follow_accept_to_the_requester() {
    let db = common::test_db().await;
    let state = common::test_app_state(db.pool().clone(), common::test_config());
    let app = wired_be::app(state.clone());
    let alice = common::create_local_user(&state.db, "alice").await;
    let carol = locked_user(&state.db, "carol").await;
    let pending = follow::follow(&state.db, TEST_BASE_URL, &alice, &carol)
        .await
        .expect("the request records");
    assert_eq!(
        pending.state,
        FollowState::Pending,
        "a locked account waits"
    );
    let token = common::create_app_and_token(&state.db, &carol, "write:follows").await;
    let mut rx = state.hub.subscribe();

    let response =
        common::TestRequest::post(&format!("/api/v1/follow_requests/{}/authorize", alice.id))
            .bearer(&token)
            .send(&app)
            .await;

    assert_eq!(response.status, StatusCode::OK, "the request is granted");
    let events = follow_events(&mut rx);
    assert_eq!(events.len(), 1, "one update, to the requester only");
    let payload = payload_to(&events[0], &alice);
    assert_eq!(payload["state"], "follow_accept");
    assert_eq!(payload["follower"]["id"], alice.id.to_string());
    assert_eq!(payload["follower"]["following_count"], 1);
    assert_eq!(payload["following"]["id"], carol.id.to_string());
    assert_eq!(payload["following"]["follower_count"], 1);
}

/// Rejecting a local follower's request tells that follower's socket.
#[tokio::test]
async fn rejecting_a_request_publishes_follow_reject_to_the_requester() {
    let db = common::test_db().await;
    let state = common::test_app_state(db.pool().clone(), common::test_config());
    let app = wired_be::app(state.clone());
    let alice = common::create_local_user(&state.db, "alice").await;
    let carol = locked_user(&state.db, "carol").await;
    let _pending = follow::follow(&state.db, TEST_BASE_URL, &alice, &carol)
        .await
        .expect("the request records");
    let token = common::create_app_and_token(&state.db, &carol, "write:follows").await;
    let mut rx = state.hub.subscribe();

    let response =
        common::TestRequest::post(&format!("/api/v1/follow_requests/{}/reject", alice.id))
            .bearer(&token)
            .send(&app)
            .await;

    assert_eq!(response.status, StatusCode::OK, "the request is refused");
    let events = follow_events(&mut rx);
    assert_eq!(events.len(), 1, "one update, to the requester only");
    let payload = payload_to(&events[0], &alice);
    assert_eq!(payload["state"], "follow_reject");
    assert_eq!(payload["follower"]["following_count"], 0);
    assert_eq!(payload["following"]["follower_count"], 0);
}

/// A followee that hides its follower and follow counts reports zeros for
/// them, and its follower's own counts stay real.
#[tokio::test]
async fn a_followee_hiding_its_counts_is_reported_with_zeros() {
    let db = common::test_db().await;
    let state = common::test_app_state(db.pool().clone(), common::test_config());
    let app = wired_be::app(state.clone());
    let alice = common::create_local_user(&state.db, "alice").await;
    let dana = common::create_local_user_with(&state.db, "dana", |mut new| {
        new.hide_followers_count = Flag::new(true);
        new.hide_follows_count = Flag::new(true);
        new
    })
    .await;
    let token = common::create_app_and_token(&state.db, &alice, "write:follows").await;
    let mut rx = state.hub.subscribe();

    let response = follow_over_http(&app, &token, &dana).await;

    assert_eq!(response.status, StatusCode::OK, "the follow is granted");
    let events = follow_events(&mut rx);
    assert_eq!(events.len(), 1, "one update, to the follower");
    let payload = payload_to(&events[0], &alice);
    assert_eq!(payload["state"], "follow_accept");
    assert_eq!(payload["follower"]["following_count"], 1, "alice's own");
    assert_eq!(payload["following"]["follower_count"], 0, "hidden");
    assert_eq!(payload["following"]["following_count"], 0, "hidden");
}
