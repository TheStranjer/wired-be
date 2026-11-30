//! Tests of sharing one fetch between callers, and of remembering a failure.

use std::{sync::Arc, time::Duration};

use super::support::{FAR, FakeTransport, KEY_ID, ORIGIN, is_key_of, key_of, own_document, ring};
use crate::matrix::federation::keyring::KeyRingError;

/// The most a test waits for something that should happen at once.
const PATIENCE: Duration = Duration::from_secs(10);

/// Concurrent callers for one server share a single request.
#[tokio::test]
async fn concurrent_fetches_share_one_request() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(ORIGIN, 1);
    let (transport, release) = FakeTransport::holding();
    let transport = Arc::new(transport);
    transport.serve_origin(ORIGIN, own_document(&remote, FAR));
    let (ring, _clock) = ring(db.pool(), &transport);

    let first = tokio::spawn({
        let ring = ring.clone();
        async move { ring.get(ORIGIN, KEY_ID, 0).await }
    });
    let second = tokio::spawn({
        let ring = ring.clone();
        async move { ring.get(ORIGIN, KEY_ID, 0).await }
    });
    // Both callers hold the fetch (and the ring's map does too) before it is let go.
    tokio::time::timeout(PATIENCE, async {
        while ring.fetch_handles(ORIGIN) < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("both callers join the fetch");
    release.notify_one();

    for caller in [first, second] {
        let key = caller.await.expect("the task").expect("the key");
        assert!(is_key_of(&key, &remote), "each caller gets the key");
    }
    assert_eq!(transport.origin_requests(ORIGIN), 1, "one request in all");
    assert_eq!(ring.fetch_handles(ORIGIN), 0, "the fetch is forgotten");
}

/// A failed fetch is remembered for a minute, then tried again.
#[tokio::test]
async fn a_failed_fetch_is_remembered_for_a_minute() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let transport = Arc::new(FakeTransport::default());
    let (ring, clock) = ring(db.pool(), &transport);

    let first = ring.get(ORIGIN, KEY_ID, 0).await;
    assert!(matches!(first, Err(KeyRingError::Fetch(_))), "{first:?}");
    let origin_and_notary = transport.log().len();
    assert_eq!(origin_and_notary, 2, "the origin, then the notary");

    clock.advance(Duration::from_secs(59));
    let second = ring.get(ORIGIN, KEY_ID, 0).await;
    assert_eq!(
        second,
        Err(KeyRingError::RecentlyFailed(ORIGIN.to_owned())),
        "inside the minute"
    );
    assert_eq!(transport.log().len(), origin_and_notary, "nothing was sent");

    let remote = key_of(ORIGIN, 1);
    transport.serve_origin(ORIGIN, own_document(&remote, FAR));
    clock.advance(Duration::from_secs(2));
    let third = ring.get(ORIGIN, KEY_ID, 0).await.expect("tried again");
    assert!(is_key_of(&third, &remote), "the server is back");
}

/// A failure is remembered per server.
#[tokio::test]
async fn a_failure_does_not_block_other_servers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let healthy = key_of("healthy.example", 5);
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin("healthy.example", own_document(&healthy, FAR));
    let (ring, _clock) = ring(db.pool(), &transport);

    assert!(ring.get(ORIGIN, KEY_ID, 0).await.is_err(), "a dead server");
    let key = ring
        .get("healthy.example", KEY_ID, 0)
        .await
        .expect("another server is unaffected");
    assert!(is_key_of(&key, &healthy), "its key");
}
