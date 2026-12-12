//! Tests of the background fetches over a loopback mock peer.

use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::State,
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::*;
use crate::{
    config::Config,
    http_client::HttpClient,
    test_server::{bind, origin, refused, spawn},
};

/// What the mock's one route answers, and the hits it counts.
#[derive(Clone, Debug)]
struct Served {
    /// Requests the route answered.
    hits: Arc<AtomicUsize>,
    /// The status of the answer.
    status: StatusCode,
    /// The body of the answer.
    body: String,
}

/// Counts the hit and answers the fixed document.
async fn serve_doc(State(served): State<Served>) -> Response {
    let _hits = served.hits.fetch_add(1, Ordering::SeqCst);
    (
        served.status,
        [(header::CONTENT_TYPE, "application/activity+json")],
        served.body,
    )
        .into_response()
}

/// A mock peer answering `status` and `body(url)` at one `url`.
///
/// Returns that url and the route's hit counter.
async fn mock_peer<F>(status: StatusCode, body: F) -> (String, Arc<AtomicUsize>)
where
    F: FnOnce(&str) -> String,
{
    let listener = bind().await;
    let url = format!("{}/doc", origin(&listener));
    let hits = Arc::new(AtomicUsize::new(0));
    let served = Served {
        hits: Arc::clone(&hits),
        status,
        body: body(&url),
    };
    let app = Router::new()
        .route("/doc", get(serve_doc))
        .with_state(served);
    let _server = spawn(listener, app);
    (url, hits)
}

/// The state under test: `pool` on the test config, with a loopback client.
fn test_state(pool: PgPool) -> AppState {
    AppState {
        http_client: HttpClient::new_for_tests("Wired (https://test.example)"),
        ..AppState::for_tests(pool, Config::for_tests())
    }
}

/// A `Note` document that names `url` as its id.
fn note_at(url: &str) -> String {
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "type": "Note",
        "id": url,
        "content": "<p>hello</p>",
    })
    .to_string()
}

#[tokio::test]
async fn a_saturated_semaphore_answers_busy_without_fetching() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (url, hits) = mock_peer(StatusCode::OK, note_at).await;
    let _held = Arc::clone(&state.background_fetches)
        .try_acquire_many_owned(2)
        .expect("both permits are free");

    let list = background_get_json::<Value>(&state, &url).await;
    let object = background_object(&state, &url).await;

    assert!(
        matches!(list, Err(BackgroundFetchError::Busy)),
        "the plain GET is refused"
    );
    assert!(
        matches!(object, Err(BackgroundFetchError::Busy)),
        "the object fetch is refused"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing was sent");
}

#[tokio::test]
async fn user_fetches_are_not_blocked_by_background_permits() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (url, _hits) = mock_peer(StatusCode::OK, note_at).await;
    let _held = Arc::clone(&state.background_fetches)
        .try_acquire_many_owned(2)
        .expect("both permits are free");

    let fetched = tokio::time::timeout(Duration::from_secs(5), fetch_object_json(&state, &url))
        .await
        .expect("a user fetch does not wait for a background permit")
        .expect("the note fetches");

    assert_eq!(fetched["type"], "Note", "the document is answered");
}

#[tokio::test]
async fn background_object_answers_the_document_and_frees_its_permit() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (url, _hits) = mock_peer(StatusCode::OK, note_at).await;

    let fetched = background_object(&state, &url)
        .await
        .expect("the note fetches");

    assert_eq!(fetched["id"], url.as_str(), "the document is answered");
    assert_eq!(
        state.background_fetches.available_permits(),
        BACKGROUND_FETCH_PERMITS,
        "the permit is returned"
    );
}

#[tokio::test]
async fn background_object_reports_the_fetchers_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (url, _hits) = mock_peer(StatusCode::NOT_FOUND, note_at).await;

    let outcome = background_object(&state, &url).await;

    assert!(
        matches!(
            outcome,
            Err(BackgroundFetchError::Object(FetchError::NotFound))
        ),
        "a 404 is the fetcher's not-found"
    );
}

#[tokio::test]
async fn background_get_json_decodes_a_list() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (url, _hits) = mock_peer(StatusCode::OK, |_url| {
        json!(["a.example", "b.example"]).to_string()
    })
    .await;

    let peers = background_get_json::<Vec<String>>(&state, &url)
        .await
        .expect("the list decodes");

    assert_eq!(peers, ["a.example", "b.example"], "both hosts, in order");
}

#[tokio::test]
async fn a_non_success_status_is_reported() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (url, _hits) = mock_peer(StatusCode::NOT_FOUND, note_at).await;

    let outcome = background_get_json::<Value>(&state, &url).await;

    assert!(
        matches!(outcome, Err(BackgroundFetchError::Status(404))),
        "the status is carried"
    );
}

#[tokio::test]
async fn a_body_that_is_not_the_asked_json_is_an_http_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let (url, _hits) = mock_peer(StatusCode::OK, |_url| "not json".to_owned()).await;

    let outcome = background_get_json::<Value>(&state, &url).await;

    assert!(
        matches!(outcome, Err(BackgroundFetchError::Http(_))),
        "an undecodable body is reported"
    );
}

#[tokio::test]
async fn a_transport_failure_is_an_http_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = test_state(db.pool().clone());
    let dead = refused();

    let outcome = background_get_json::<Value>(&state, &dead.origin()).await;

    assert!(
        matches!(outcome, Err(BackgroundFetchError::Http(_))),
        "a refused connection is reported"
    );
}
