//! Tests of the forwarded-activity job: what it reads of the claim, which
//! answers of the origin drop it, confirm it or retry it. The whole route
//! from the inbox is `tests/api/forwarded_activities.rs`.

use axum::{
    Router,
    extract::{Path, State},
    http::{StatusCode, header},
    response::{IntoResponse as _, Response},
    routing::get,
};
use sqlx::PgPool;
use tokio::task::JoinHandle;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    services::ingest,
    test_server::{bind, origin, spawn},
    test_support::app_state,
    util::keys::FIXTURE_PUBLIC_PKCS1_PEM,
};

/// A body labelled as `ActivityPub` JSON.
fn activity_json(document: &Value) -> Response {
    (
        [(header::CONTENT_TYPE, "application/activity+json")],
        document.to_string(),
    )
        .into_response()
}

/// The public note `name` on `base`, by its actor `nick`.
fn note(base: &str, name: &str, nick: &str) -> Value {
    json!({
        "@context": "https://www.w3.org/ns/activitystreams",
        "id": format!("{base}/objects/{name}"),
        "type": "Note",
        "attributedTo": format!("{base}/users/{nick}"),
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "content": format!("<p>{name}</p>"),
        "published": "2026-11-02T00:00:00Z",
    })
}

/// `/users/{name}`: `boom` fails, `gone` is 410, any other name is an actor.
async fn actor(State(base): State<String>, Path(name): Path<String>) -> Response {
    let id = format!("{base}/users/{name}");
    match name.as_str() {
        "boom" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        "gone" => StatusCode::GONE.into_response(),
        _ => activity_json(&json!({
            "@context": "https://www.w3.org/ns/activitystreams",
            "type": "Person",
            "id": id,
            "preferredUsername": name,
            "inbox": format!("{id}/inbox"),
            "publicKey": {
                "id": format!("{id}#main-key"),
                "owner": id,
                "publicKeyPem": FIXTURE_PUBLIC_PKCS1_PEM,
            },
        })),
    }
}

/// `/objects/{name}`: `boom` fails, `html` is no `ActivityPub` answer,
/// `tombstone` is a `Tombstone`, `by-{nick}` is that actor's note and
/// anything else is 404.
async fn object(State(base): State<String>, Path(name): Path<String>) -> Response {
    match name.as_str() {
        "boom" => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        "html" => ([(header::CONTENT_TYPE, "text/html")], "<p></p>").into_response(),
        "tombstone" => activity_json(&json!({
            "id": format!("{base}/objects/{name}"),
            "type": "Tombstone",
        })),
        _ => name.strip_prefix("by-").map_or_else(
            || StatusCode::NOT_FOUND.into_response(),
            |nick| activity_json(&note(&base, &name, nick)),
        ),
    }
}

/// The origin the claims below are about.
async fn serve() -> (String, JoinHandle<()>) {
    let listener = bind().await;
    let base = origin(&listener);
    let app = Router::new()
        .route("/users/{name}", get(actor))
        .route("/objects/{name}", get(object))
        .with_state(base.clone());
    (base, spawn(listener, app))
}

/// The job args of a forwarded `kind` by `base`'s actor `nick` about
/// `base`'s object `name`.
fn args(base: &str, kind: &str, nick: &str, name: &str) -> Value {
    json!({
        "activity": {
            "id": format!("{base}/activities/{kind}-{name}"),
            "type": kind,
            "actor": format!("{base}/users/{nick}"),
            "object": format!("{base}/objects/{name}"),
        },
        "inbox_owner": null,
    })
}

/// Stores the note `name` of `base`'s `bob`, and answers its uri.
async fn stored(state: &AppState, base: &str, name: &str) -> String {
    let author = get_or_fetch_by_ap_id(state, &format!("{base}/users/bob"))
        .await
        .expect("bob resolves");
    let _outcome = ingest::ingest_note(state, &author, &note(base, name, "bob"))
        .await
        .expect("the note is ingested");
    format!("{base}/objects/{name}")
}

/// Whether the stored status `uri` is a tombstone, `None` when not stored.
async fn deleted(pool: &PgPool, uri: &str) -> Option<bool> {
    status::get_by_uri(pool, uri)
        .await
        .expect("the status read runs")
        .map(|row| row.deleted_at.is_some())
}

#[test]
fn a_claim_needs_the_id_actor_and_object_on_one_host() {
    let good = json!({
        "id": "https://a.example/activities/1",
        "type": ["Delete"],
        "actor": {"id": "https://a.example/users/x"},
        "object": {"id": "https://a.example/objects/1", "type": "Tombstone"},
    });
    let claim = Claim::read(&good).expect("one host throughout");
    assert_eq!(claim.kind, "Delete", "the first type");
    assert_eq!(claim.actor, "https://a.example/users/x", "the actor's id");
    assert_eq!(claim.object, "https://a.example/objects/1", "the object id");
    assert_eq!(claim.host, "a.example", "the shared host");

    for (field, value) in [
        ("id", json!("https://b.example/activities/1")),
        ("id", Value::Null),
        ("actor", json!("https://b.example/users/x")),
        ("actor", json!("urn:uuid:1234")),
        ("object", json!("https://b.example/objects/1")),
        ("object", json!(["https://a.example/objects/1"])),
        ("object", json!({"type": "Note"})),
        ("type", Value::Null),
    ] {
        let mut broken = good.clone();
        broken[field] = value.clone();
        assert!(Claim::read(&broken).is_none(), "{field} = {value}");
    }
}

#[tokio::test]
async fn args_without_an_activity_are_discarded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let outcome = handle_forwarded(app_state(db.pool()), json!({})).await;
    assert!(
        matches!(outcome, Err(JobError::Discard(_))),
        "no retry can add one: {outcome:?}"
    );
}

#[tokio::test]
async fn a_failing_origin_retries_the_job() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let (base, server) = serve().await;
    let doomed = stored(&state, &base, "boom").await;

    for job in [
        args(&base, "Create", "bob", "boom"),
        args(&base, "Delete", "bob", "boom"),
        args(&base, "Create", "boom", "by-boom"),
    ] {
        let outcome = handle_forwarded(state.clone(), job.clone()).await;
        assert!(
            matches!(outcome, Err(JobError::Retry(_))),
            "{job}: {outcome:?}"
        );
    }
    assert_eq!(deleted(&pool, &doomed).await, Some(false), "untouched");
    server.abort();
}

#[tokio::test]
async fn an_unconfirmable_claim_completes_and_changes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let (base, server) = serve().await;
    let kept = stored(&state, &base, "html").await;

    for job in [
        args(&base, "Delete", "bob", "html"),
        args(&base, "Create", "bob", "html"),
        args(&base, "Update", "bob", "missing"),
        args(&base, "Create", "gone", "by-gone"),
        args(&base, "Follow", "bob", "by-bob"),
        args(TEST_BASE_URL, "Create", "alice", "by-alice"),
    ] {
        let outcome = handle_forwarded(state.clone(), job.clone()).await;
        assert_eq!(outcome, Ok(()), "{job}");
    }
    assert_eq!(deleted(&pool, &kept).await, Some(false), "still live");
    for name in ["by-gone", "by-bob"] {
        let uri = format!("{base}/objects/{name}");
        assert_eq!(deleted(&pool, &uri).await, None, "{name} was not stored");
    }
    server.abort();
}

#[tokio::test]
async fn a_tombstone_or_a_404_confirms_a_deletion() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let (base, server) = serve().await;

    for name in ["tombstone", "missing"] {
        let uri = stored(&state, &base, name).await;
        let outcome = handle_forwarded(state.clone(), args(&base, "Delete", "bob", name)).await;
        assert_eq!(outcome, Ok(()), "{name}");
        assert_eq!(deleted(&pool, &uri).await, Some(true), "{name} is deleted");
    }
    server.abort();
}
