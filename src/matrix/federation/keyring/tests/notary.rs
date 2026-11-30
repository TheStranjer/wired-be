//! Tests of the notary path: when the origin fails, and what a notary must prove.

use std::sync::Arc;

use serde_json::json;

use super::support::{
    FAR, FakeTransport, KEY_ID, NOTARY, ORIGIN, answer, bare_document, is_key_of, key_of,
    own_document, ring, signed,
};
use crate::matrix::federation::keyring::KeyRingError;

/// With the origin down, a notary's document, signed by it and the origin, is accepted.
#[tokio::test]
async fn a_notary_answers_when_the_origin_is_down() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(ORIGIN, 1);
    let notary = key_of(NOTARY, 2);
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin(NOTARY, own_document(&notary, FAR));
    let notarised = signed(&own_document(&remote, FAR), &notary);
    transport.serve_notary(NOTARY, answer(&[notarised]));
    let (ring, _clock) = ring(db.pool(), &transport);

    let key = ring.get(ORIGIN, KEY_ID, 1234).await.expect("the key");

    assert!(is_key_of(&key, &remote), "the origin's key via the notary");
    assert_eq!(
        transport.log(),
        [
            format!("origin {ORIGIN}"),
            format!("notary {NOTARY} {ORIGIN} {KEY_ID} 1234"),
            format!("origin {NOTARY}"),
        ],
        "the origin, then the notary, then the notary's own key"
    );
}

/// A notary's document the origin did not sign is refused.
#[tokio::test]
async fn a_notary_document_missing_the_origin_signature_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(ORIGIN, 1);
    let notary = key_of(NOTARY, 2);
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin(NOTARY, own_document(&notary, FAR));
    // Signed by the notary alone: it vouches for a document the origin never signed.
    let forged = signed(&bare_document(&remote, FAR), &notary);
    transport.serve_notary(NOTARY, answer(&[forged]));
    let (ring, _clock) = ring(db.pool(), &transport);

    let result = ring.get(ORIGIN, KEY_ID, 0).await;

    assert!(
        matches!(&result, Err(KeyRingError::Fetch(why)) if why.contains("not signed by remote.example")),
        "the missing origin signature is refused, got {result:?}"
    );
}

/// A document the notary did not sign is refused, even if the origin did.
#[tokio::test]
async fn a_notary_document_without_the_notary_signature_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(ORIGIN, 1);
    let notary = key_of(NOTARY, 2);
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin(NOTARY, own_document(&notary, FAR));
    transport.serve_notary(NOTARY, answer(&[own_document(&remote, FAR)]));
    let (ring, _clock) = ring(db.pool(), &transport);

    let result = ring.get(ORIGIN, KEY_ID, 0).await;

    assert!(
        matches!(&result, Err(KeyRingError::Fetch(why)) if why.contains("not signed by notary.example")),
        "the missing notary signature is refused, got {result:?}"
    );
}

/// A notary answer that is not a `server_keys` list is refused.
#[tokio::test]
async fn a_malformed_notary_answer_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let transport = Arc::new(FakeTransport::default());
    transport.serve_notary(NOTARY, json!({"unexpected": true}));
    let (ring, _clock) = ring(db.pool(), &transport);

    let result = ring.get(ORIGIN, KEY_ID, 0).await;

    assert!(
        matches!(&result, Err(KeyRingError::Fetch(why)) if why.contains("server_keys")),
        "a malformed answer is refused, got {result:?}"
    );
}

/// The notary is not asked when the origin answers.
#[tokio::test]
async fn the_origin_is_preferred_to_the_notary() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let remote = key_of(ORIGIN, 1);
    let transport = Arc::new(FakeTransport::default());
    transport.serve_origin(ORIGIN, own_document(&remote, FAR));
    let (ring, _clock) = ring(db.pool(), &transport);

    drop(ring.get(ORIGIN, KEY_ID, 0).await.expect("the key"));

    assert_eq!(transport.log(), [format!("origin {ORIGIN}")], "origin only");
}
