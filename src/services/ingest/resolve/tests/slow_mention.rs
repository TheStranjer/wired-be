//! A mention of an unknown actor whose peer answers slower than the lookup
//! timeout: the mention drops from the current note, yet the fetch finishes
//! in the background and stores the actor.

use std::time::Duration;

use axum::{
    Router,
    extract::State,
    http::header::CONTENT_TYPE,
    response::{IntoResponse as _, Response},
    routing::get,
};
use serde_json::json;
use sqlx::PgPool;

use super::{resolve_mentions_within, user};
use crate::{
    http_client::HttpClient,
    services::ingest::test_support::app_state,
    state::AppState,
    test_server::{bind, origin, spawn},
};

/// How long the mock actor holds its answer: far past the injected timeout.
const ACTOR_DELAY: Duration = Duration::from_millis(600);

/// The injected lookup timeout, small enough that no test waits on it.
const TEST_TIMEOUT: Duration = Duration::from_millis(40);

/// The mock peer's state: its own origin.
#[derive(Clone)]
struct Peer {
    /// The `http://{addr}` origin the peer answers on.
    base: String,
}

/// The actor arm: a valid `Person` document, served after [`ACTOR_DELAY`].
async fn slow_actor(State(peer): State<Peer>) -> Response {
    tokio::time::sleep(ACTOR_DELAY).await;
    let id = format!("{}/users/dave", peer.base);
    let document = json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "type": "Person",
        "id": id,
        "preferredUsername": "dave",
        "name": "Dave",
        "inbox": format!("{id}/inbox"),
        "publicKey": {
            "id": format!("{id}#main-key"),
            "owner": id,
            "publicKeyPem": "-----BEGIN PUBLIC KEY-----\nPEM\n-----END PUBLIC KEY-----\n",
        },
    });
    (
        [(CONTENT_TYPE, "application/activity+json")],
        document.to_string(),
    )
        .into_response()
}

/// The test state with a client whose SSRF guard is off, so it reaches the
/// loopback mock.
fn loopback_state(pool: &PgPool) -> AppState {
    AppState {
        http_client: HttpClient::new_for_tests("Wired (https://test.example)"),
        ..app_state(pool)
    }
}

/// Waits until a `users` row with `ap_id` exists, polling briefly.
async fn mirror_appears(pool: &PgPool, ap_id: &str) -> user::User {
    loop {
        if let Some(found) = user::get_by_ap_id(pool, ap_id)
            .await
            .expect("the mirror reads")
        {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[tokio::test]
async fn a_slow_mention_drops_from_the_note_but_the_actor_is_stored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = loopback_state(&pool);
    let listener = bind().await;
    let base = origin(&listener);
    let server = spawn(
        listener,
        Router::new()
            .route("/users/dave", get(slow_actor))
            .with_state(Peer { base: base.clone() }),
    );
    let href = format!("{base}/users/dave");

    let found = resolve_mentions_within(&state, std::slice::from_ref(&href), TEST_TIMEOUT)
        .await
        .expect("a slow mention is no ingestion failure");
    assert!(found.is_empty(), "the mention dropped: {found:?}");

    let stored = tokio::time::timeout(Duration::from_secs(20), mirror_appears(&pool, &href))
        .await
        .expect("the detached fetch stored the actor");
    assert!(!stored.local.get(), "a remote mirror, not a local row");

    let again = resolve_mentions_within(&state, std::slice::from_ref(&href), TEST_TIMEOUT)
        .await
        .expect("the stored actor resolves");
    assert_eq!(
        again.iter().map(|account| account.id).collect::<Vec<_>>(),
        vec![stored.id],
        "the next note resolves the mention from the stored row"
    );
    server.abort();
}
