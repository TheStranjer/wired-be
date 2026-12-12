//! Only a row a discovery ingest creates is marked `discovery_only`.

use super::*;
use crate::{test_db::test_db, test_support::broken_state};

/// The thread-fetch depth the discovery ingests are built with.
const LIMIT: usize = 5;

/// The stored discovery flag of status `id`.
async fn discovery_only(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar::<_, bool>("SELECT discovery_only FROM statuses WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("the flag reads")
}

/// The row a first ingest of `object` by `author` at `depth` creates.
async fn created(state: &AppState, author: &User, object: &Value, depth: IngestDepth) -> Status {
    let outcome = ingest_note_with(state, author, object, depth)
        .await
        .expect("the note ingests");
    let IngestOutcome::Created(row) = outcome else {
        panic!("a first-seen note must be created, got {outcome:?}");
    };
    row
}

/// A new post a discovery fetch stores is flagged.
#[tokio::test]
async fn a_discovery_ingest_marks_the_new_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;

    let row = created(
        &state,
        &bob,
        &note("discovered"),
        IngestDepth::discovery(LIMIT),
    )
    .await;

    assert!(discovery_only(&pool, row.id).await, "flagged");
}

/// A delivered post is never flagged.
#[tokio::test]
async fn a_federated_ingest_never_marks() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;

    let row = created(&state, &bob, &note("delivered"), IngestDepth::walk(0)).await;

    assert!(!discovery_only(&pool, row.id).await, "not flagged");
}

/// A discovery sight of a stored ordinary post does not turn the flag on.
#[tokio::test]
async fn an_existing_post_keeps_its_flag_on_a_discovery_resolve() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let row = created(&state, &bob, &note("already-here"), IngestDepth::walk(0)).await;

    let outcome = ingest_note_with(
        &state,
        &bob,
        &note("already-here"),
        IngestDepth::discovery(LIMIT),
    )
    .await
    .expect("the restatement is not an error");

    assert!(
        matches!(outcome, IngestOutcome::Existing(_)),
        "a repeat restates the row"
    );
    assert!(
        !discovery_only(&pool, row.id).await,
        "still an ordinary post"
    );
}

/// A database that cannot take the flag does not fail the ingest.
#[tokio::test]
async fn a_failed_mark_is_swallowed() {
    let state = broken_state().await;

    mark_discovered(&state, Uuid::now_v7(), Provenance::Discovery).await;
}
