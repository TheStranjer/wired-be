//! Only a row a discovery ingest creates is marked `discovery_only`, and a
//! federated sight of it, or of an object linking to it, clears the mark.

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

/// A stored discovery-only post of `author` under the object name `n`.
async fn discovery_post(state: &AppState, author: &User, n: &str) -> Status {
    let row = created(state, author, &note(n), IngestDepth::discovery(LIMIT)).await;
    assert!(discovery_only(&state.db, row.id).await, "starts flagged");
    row
}

/// The note `n` carrying `value` under `key`.
fn linking_note(n: &str, key: &str, value: &str) -> Value {
    let mut object = note(n);
    object[key] = json!(value);
    object
}

/// A delivery of a post discovery stored keeps it.
#[tokio::test]
async fn a_redelivered_create_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let row = discovery_post(&state, &bob, "redelivered").await;

    let outcome = ingest_note(&state, &bob, &note("redelivered"))
        .await
        .expect("the redelivery is not an error");

    assert!(
        matches!(outcome, IngestOutcome::Existing(_)),
        "a repeat restates the row"
    );
    assert!(!discovery_only(&pool, row.id).await, "kept");
}

/// A delivered reply keeps the post it answers.
#[tokio::test]
async fn a_delivered_reply_keeps_its_parent() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let parent = discovery_post(&state, &bob, "parent").await;

    let object = linking_note("answer", "inReplyTo", &parent.uri);
    let reply = created(&state, &bob, &object, IngestDepth::walk(0)).await;

    assert_eq!(reply.in_reply_to_id, Some(parent.id), "linked");
    assert!(!discovery_only(&pool, parent.id).await, "kept");
}

/// A delivered quote keeps the post it quotes.
#[tokio::test]
async fn a_delivered_quote_keeps_its_target() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let target = discovery_post(&state, &bob, "quoted").await;

    let object = linking_note("quoting", "quoteUrl", &target.uri);
    let quoting = created(&state, &bob, &object, IngestDepth::walk(0)).await;

    assert_eq!(quoting.quote_of_id, Some(target.id), "linked");
    assert!(!discovery_only(&pool, target.id).await, "kept");
}

/// The backfill a profile view triggers keeps a post it walks over.
#[tokio::test]
async fn an_outbox_backfill_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let row = discovery_post(&state, &bob, "walked").await;

    let outcome = ingest_note_with(&state, &bob, &note("walked"), IngestDepth::history(LIMIT))
        .await
        .expect("the walk is not an error");

    assert!(
        matches!(outcome, IngestOutcome::Existing(_)),
        "a repeat restates the row"
    );
    assert!(!discovery_only(&pool, row.id).await, "kept");
}

/// Discovery seeing its own post again is no local audience.
#[tokio::test]
async fn a_discovery_restatement_does_not_keep_it() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let row = discovery_post(&state, &bob, "seen-again").await;

    let outcome = ingest_note_with(
        &state,
        &bob,
        &note("seen-again"),
        IngestDepth::discovery(LIMIT),
    )
    .await
    .expect("the restatement is not an error");

    assert!(
        matches!(outcome, IngestOutcome::Existing(_)),
        "a repeat restates the row"
    );
    assert!(discovery_only(&pool, row.id).await, "still flagged");
}

/// A delivery that loses the insert race keeps the winner's row.
#[tokio::test]
async fn a_lost_race_keeps_the_winner() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let row = discovery_post(&state, &bob, "raced").await;

    let outcome = raced_outcome(&state, &row.uri, Provenance::Federated)
        .await
        .expect("the winner reads back");

    assert!(
        matches!(outcome, IngestOutcome::Existing(_)),
        "the winner's row"
    );
    assert!(!discovery_only(&pool, row.id).await, "kept");
}

/// A database that cannot clear the flag asks for a retry.
#[tokio::test]
async fn a_failed_clear_is_transient() {
    let state = broken_state().await;

    let failed = keep_touched(&state, Provenance::Federated, [Some(Uuid::now_v7())]).await;

    assert!(
        matches!(failed, Err(FederationError::Transient(_))),
        "retried"
    );
}

/// A database that cannot take the flag does not fail the ingest.
#[tokio::test]
async fn a_failed_mark_is_swallowed() {
    let state = broken_state().await;

    mark_discovered(&state, Uuid::now_v7(), Provenance::Discovery).await;
}
