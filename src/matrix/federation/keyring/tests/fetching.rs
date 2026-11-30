//! Tests of the origin path: the cache, a fetch, and the documents refused.

use std::sync::Arc;

use serde_json::json;

use super::support::{
    FAR, FakeTransport, KEY_ID, ORIGIN, bare_document, is_key_of, key_of, own_document, ring,
    signed,
};
use crate::{
    matrix::federation::keyring::KeyRingError,
    models::matrix_server_key::{self, NewServerKey},
};

/// A cached key valid long enough is answered without any request.
#[tokio::test]
async fn a_cached_key_is_used_directly() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(ORIGIN, 1);
    let document = own_document(&remote, FAR);
    matrix_server_key::upsert(
        db.pool(),
        &NewServerKey {
            server_name: ORIGIN,
            key_id: KEY_ID,
            public_key: &remote.public_key_base64(),
            valid_until_ts: FAR,
            key_json: &document,
        },
    )
    .await
    .expect("the key is cached");
    let transport = Arc::new(FakeTransport::default());
    let (ring, _clock) = ring(db.pool(), &transport);

    let key = ring
        .get(ORIGIN, KEY_ID, 1000)
        .await
        .expect("the cached key");

    assert!(is_key_of(&key, &remote), "the cached key is returned");
    assert!(transport.log().is_empty(), "no request is made");
}

/// A key missing from the cache is fetched from the origin and cached.
#[tokio::test]
async fn a_missing_key_is_fetched_and_cached() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(ORIGIN, 1);
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin(ORIGIN, own_document(&remote, FAR));
    let (ring, _clock) = ring(db.pool(), &transport);

    let key = ring.get(ORIGIN, KEY_ID, 1000).await.expect("the key");
    assert!(is_key_of(&key, &remote), "the origin's key is returned");

    let again = ring.get(ORIGIN, KEY_ID, 1000).await.expect("the key again");
    assert!(is_key_of(&again, &remote), "and again, from the cache");
    assert_eq!(transport.origin_requests(ORIGIN), 1, "fetched once");
    let stored = matrix_server_key::latest_document(db.pool(), ORIGIN, Some(KEY_ID), 0)
        .await
        .expect("lookup");
    assert_eq!(
        stored,
        Some(own_document(&remote, FAR)),
        "the document is kept"
    );
}

/// A cached key that expires too soon is fetched again.
#[tokio::test]
async fn a_cached_key_valid_too_briefly_is_refetched() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(ORIGIN, 1);
    let stale = own_document(&remote, 5000);
    matrix_server_key::upsert(
        db.pool(),
        &NewServerKey {
            server_name: ORIGIN,
            key_id: KEY_ID,
            public_key: &remote.public_key_base64(),
            valid_until_ts: 5000,
            key_json: &stale,
        },
    )
    .await
    .expect("the key is cached");
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin(ORIGIN, own_document(&remote, FAR));
    let (ring, _clock) = ring(db.pool(), &transport);

    let key = ring.get(ORIGIN, KEY_ID, 6000).await.expect("the key");

    assert!(is_key_of(&key, &remote), "the key is returned");
    assert_eq!(transport.origin_requests(ORIGIN), 1, "the origin was asked");
}

/// Retired keys are cached too, good until their `expired_ts`.
#[tokio::test]
async fn old_verify_keys_are_stored_with_their_expiry() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let current = key_of(ORIGIN, 1);
    let retired = key_of(ORIGIN, 2);
    let mut document = bare_document(&current, FAR);
    document["old_verify_keys"] = json!({
        "ed25519:a_old1": {"key": retired.public_key_base64(), "expired_ts": 7000}
    });
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin(ORIGIN, signed(&document, &current));
    let (ring, _clock) = ring(db.pool(), &transport);

    let old = ring
        .get(ORIGIN, "ed25519:a_old1", 7000)
        .await
        .expect("the retired key, for an event before it expired");
    assert!(is_key_of(&old, &retired), "the retired key is returned");

    let late = ring.get(ORIGIN, "ed25519:a_old1", 7001).await;
    assert!(
        matches!(late, Err(KeyRingError::NotFound { .. })),
        "not for an event after it expired, got {late:?}"
    );
    let live = ring
        .get(ORIGIN, KEY_ID, 8000)
        .await
        .expect("the current key");
    assert!(is_key_of(&live, &current), "the current key is cached too");
}

/// A document naming another server is refused and caches nothing.
#[tokio::test]
async fn a_document_for_another_server_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let impostor = key_of("other.example", 3);
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin(ORIGIN, own_document(&impostor, FAR));
    let (ring, _clock) = ring(db.pool(), &transport);

    let result = ring.get(ORIGIN, KEY_ID, 0).await;

    assert!(
        matches!(&result, Err(KeyRingError::Fetch(why)) if why.contains("other.example")),
        "a wrong server_name is refused, got {result:?}"
    );
    let stored = matrix_server_key::latest_document(db.pool(), "other.example", None, 0)
        .await
        .expect("lookup");
    assert_eq!(stored, None, "nothing is cached");
}

/// A document not signed by a key it lists is refused.
#[tokio::test]
async fn a_bad_self_signature_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let listed = key_of(ORIGIN, 1);
    // The same key id with another seed: the listed key did not make this signature.
    let forger = key_of(ORIGIN, 9);
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin(ORIGIN, signed(&bare_document(&listed, FAR), &forger));
    let (ring, _clock) = ring(db.pool(), &transport);

    let result = ring.get(ORIGIN, KEY_ID, 0).await;

    assert!(
        matches!(&result, Err(KeyRingError::Fetch(why)) if why.contains("not signed")),
        "a bad signature is refused, got {result:?}"
    );
    let stored = matrix_server_key::latest_document(db.pool(), ORIGIN, None, 0)
        .await
        .expect("lookup");
    assert_eq!(stored, None, "nothing is cached");
}

/// A document altered after signing is refused, and so is an unsigned one.
#[tokio::test]
async fn a_tampered_or_unsigned_document_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(ORIGIN, 1);
    let mut tampered = own_document(&remote, FAR);
    tampered["valid_until_ts"] = json!(FAR + 1);
    let transport = Arc::new(FakeTransport::default());
    let (ring, _clock) = ring(db.pool(), &transport);

    transport.serve_origin(ORIGIN, tampered);
    assert!(ring.get(ORIGIN, KEY_ID, 0).await.is_err(), "tampered");

    let other = "unsigned.example";
    transport.serve_origin(other, bare_document(&key_of(other, 4), FAR));
    assert!(ring.get(other, KEY_ID, 0).await.is_err(), "unsigned");
}

/// A fetch that does not yield the asked key id is `NotFound`.
#[tokio::test]
async fn an_unlisted_key_id_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(ORIGIN, 1);
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin(ORIGIN, own_document(&remote, FAR));
    let (ring, _clock) = ring(db.pool(), &transport);

    let result = ring.get(ORIGIN, "ed25519:a_nope", 0).await;

    assert_eq!(
        result,
        Err(KeyRingError::NotFound {
            server: ORIGIN.to_owned(),
            key_id: "ed25519:a_nope".to_owned(),
        }),
        "the key is not listed"
    );
}
