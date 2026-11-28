//! A remote `Accept` or `Reject` of a local user's follow tells the
//! follower's own `user` stream with `pleroma:follow_relationships_update`,
//! and nobody else's.

use std::sync::Arc;

use tokio::sync::broadcast::{Receiver, error::TryRecvError};

use super::*;
use crate::streaming::hub::{Audience, StreamEvent};

/// The remote followee fixture's actor id.
const CAROL: &str = "https://peer.example/users/carol";

/// The inner `Follow` an answer of `follower` to `CAROL` embeds.
fn inner_follow(follower: &User) -> Value {
    json!({"type": "Follow", "actor": follower.ap_id, "object": CAROL})
}

/// The next event on `rx`, which the handler under test already published.
async fn next_event(rx: &mut Receiver<Arc<StreamEvent>>) -> StreamEvent {
    Arc::unwrap_or_clone(rx.recv().await.expect("the handler published an event"))
}

/// The payload text of `event`, parsed.
fn payload_of(event: &StreamEvent) -> Value {
    serde_json::from_str(event.payload.as_deref().expect("the event has a payload"))
        .expect("the payload is JSON")
}

/// Asserts `rx` holds nothing more.
fn assert_quiet(rx: &mut Receiver<Arc<StreamEvent>>) {
    assert!(
        matches!(rx.try_recv(), Err(TryRecvError::Empty)),
        "the handler published an event it owed nothing"
    );
}

/// The remote Accept of a pending follow publishes `follow_accept` with the
/// post-change counts to the follower's user stream alone.
#[tokio::test]
async fn a_remote_accept_tells_the_followers_stream_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let alice = local(&pool, "stream-alice").await;
    let carol = mirror(&pool, "carol", CAROL).await;
    let pending = follow::follow(&pool, TEST_BASE_URL, &alice, &carol)
        .await
        .expect("the local follow records");
    assert_eq!(pending.state, FollowState::Pending, "a remote target waits");
    let mut rx = state.hub.subscribe();

    let outcome = handle_accept(
        state.clone(),
        view("Accept", "stream-1", CAROL, &inner_follow(&alice)),
        carol.clone(),
    )
    .await;

    assert!(matches!(outcome, Ok(Outcome::Handled)), "{outcome:?}");
    let event = next_event(&mut rx).await;
    assert_eq!(event.event, "pleroma:follow_relationships_update");
    assert_eq!(event.streams, vec![format!("user:{}", alice.id)]);
    assert_eq!(event.audience, Audience::Users(vec![alice.id]));
    assert_eq!(
        payload_of(&event),
        json!({
            "state": "follow_accept",
            "follower": {
                "id": alice.id.to_string(),
                "follower_count": 0,
                "following_count": 1,
            },
            "following": {
                "id": carol.id.to_string(),
                "follower_count": 1,
                "following_count": 0,
            },
        }),
        "Pleroma's payload with the counts after the grant"
    );
    assert_quiet(&mut rx);
    drop(state);
}

/// The remote Reject of a pending follow publishes `follow_reject` to the
/// follower's user stream alone, with nothing counted.
#[tokio::test]
async fn a_remote_reject_tells_the_followers_stream_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let alice = local(&pool, "stream-rej-alice").await;
    let carol = mirror(&pool, "carol", CAROL).await;
    let _pending = follow::follow(&pool, TEST_BASE_URL, &alice, &carol)
        .await
        .expect("the local follow records");
    let mut rx = state.hub.subscribe();

    let outcome = handle_reject(
        state.clone(),
        view("Reject", "stream-2", CAROL, &inner_follow(&alice)),
        carol.clone(),
    )
    .await;

    assert!(matches!(outcome, Ok(Outcome::Handled)), "{outcome:?}");
    let event = next_event(&mut rx).await;
    assert_eq!(event.streams, vec![format!("user:{}", alice.id)]);
    assert_eq!(event.audience, Audience::Users(vec![alice.id]));
    let payload = payload_of(&event);
    assert_eq!(payload["state"], "follow_reject");
    assert_eq!(payload["follower"]["id"], alice.id.to_string());
    assert_eq!(payload["follower"]["following_count"], 0);
    assert_eq!(payload["following"]["id"], carol.id.to_string());
    assert_eq!(payload["following"]["follower_count"], 0);
    assert_quiet(&mut rx);
    drop(state);
}

/// A Reject that revokes an accepted follow reports the counts stepped back
/// down.
#[tokio::test]
async fn a_remote_revocation_reports_the_counts_after_the_step_down() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let alice = local(&pool, "stream-rev-alice").await;
    let carol = mirror(&pool, "carol", CAROL).await;
    let pending = follow::follow(&pool, TEST_BASE_URL, &alice, &carol)
        .await
        .expect("the local follow records");
    let _granted = follow::accept(&pool, pending.id)
        .await
        .expect("the follow is granted");
    let mut rx = state.hub.subscribe();

    let outcome = handle_reject(
        state.clone(),
        view("Reject", "stream-3", CAROL, &inner_follow(&alice)),
        carol,
    )
    .await;

    assert!(matches!(outcome, Ok(Outcome::Handled)), "{outcome:?}");
    let payload = payload_of(&next_event(&mut rx).await);
    assert_eq!(payload["state"], "follow_reject");
    assert_eq!(payload["follower"]["following_count"], 0);
    assert_eq!(payload["following"]["follower_count"], 0);
    drop(state);
}

/// An answer from an account that is not the followee changes nothing and
/// publishes nothing.
#[tokio::test]
async fn an_ignored_answer_publishes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let alice = local(&pool, "stream-ign-alice").await;
    let carol = mirror(&pool, "carol", CAROL).await;
    let mallory = mirror(&pool, "mallory", MALLORY).await;
    let _pending = follow::follow(&pool, TEST_BASE_URL, &alice, &carol)
        .await
        .expect("the local follow records");
    let mut rx = state.hub.subscribe();

    let accepted = handle_accept(
        state.clone(),
        view("Accept", "stream-4", MALLORY, &inner_follow(&alice)),
        mallory.clone(),
    )
    .await;
    let rejected = handle_reject(
        state.clone(),
        view("Reject", "stream-5", MALLORY, &inner_follow(&alice)),
        mallory,
    )
    .await;

    assert!(matches!(accepted, Ok(Outcome::Ignored(_))), "{accepted:?}");
    assert!(matches!(rejected, Ok(Outcome::Ignored(_))), "{rejected:?}");
    assert_quiet(&mut rx);
    drop(state);
}
