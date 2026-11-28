//! History ingest: a post read out of an outbox is stored, but is not a
//! delivery. It notifies no one, passes the unsolicited gate, queues no
//! backfill and takes an id that sorts by its `published` time.

use super::*;
use crate::test_db::test_db;

/// The depth limit the history tests ingest under.
const LIMIT: usize = 20;

/// The notifications stored for `user_id`, of any type.
async fn notifications_of(pool: &PgPool, user_id: Uuid) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM notifications WHERE user_id = $1")
        .bind(user_id)
        .fetch_one(pool)
        .await
        .expect("the notification count reads")
}

/// The number of live jobs of `kind`.
async fn jobs_of(pool: &PgPool, kind: &str) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM jobs WHERE kind = $1")
        .bind(kind)
        .fetch_one(pool)
        .await
        .expect("the job count reads")
}

#[tokio::test]
async fn a_history_note_passes_the_unsolicited_gate_that_drops_a_live_one() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = gating_state(&pool);
    let bob = author(&pool).await;

    let live = ingest_note(&state, &bob, &note("history-live"))
        .await
        .expect("the live note is refused, not failed");
    let history = ingest_note_with(
        &state,
        &bob,
        &note("history-gate"),
        IngestDepth::history(LIMIT),
    )
    .await
    .expect("the history note ingests");

    assert_eq!(
        live,
        IngestOutcome::Ignored("unsolicited public"),
        "a live delivery is still gated"
    );
    assert!(
        matches!(history, IngestOutcome::Created(_)),
        "a history note is stored: {history:?}"
    );
    assert_eq!(rows_for(&pool, "history-gate").await, 1, "one row");
}

#[tokio::test]
async fn a_history_note_mentioning_a_local_user_notifies_no_one_and_queues_nothing() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let alice = local_user(&state, "alice").await;
    let mut object = note("history-mention");
    object["tag"] = json!([{ "type": "Mention", "href": alice.ap_id.clone(), "name": "@alice" }]);
    object["inReplyTo"] = json!("https://remote.example/objects/history-parent");

    let outcome = ingest_note_with(&state, &bob, &object, IngestDepth::history(LIMIT))
        .await
        .expect("the history note ingests");

    let IngestOutcome::Created(row) = outcome else {
        panic!("the note is stored");
    };
    assert_eq!(
        mention_rows(&pool, row.id).await,
        vec![alice.id],
        "the mention link is kept"
    );
    assert_eq!(
        notifications_of(&pool, alice.id).await,
        0,
        "no notification"
    );
    assert_eq!(
        jobs_of(&pool, KIND_BACKFILL).await,
        0,
        "no thread backfill for the unresolved parent"
    );
}

#[tokio::test]
async fn a_history_note_sorts_by_its_published_time_and_a_live_one_does_not() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let mut old = note("history-old");
    old["published"] = json!("2020-01-01T00:00:00.000Z");
    let mut live_old = note("history-live-old");
    live_old["published"] = json!("2020-01-01T00:00:00.000Z");

    let IngestOutcome::Created(stored_first) = ingest_note(&state, &bob, &note("history-first"))
        .await
        .expect("the live note ingests")
    else {
        panic!("the note is stored");
    };
    let IngestOutcome::Created(backfilled) =
        ingest_note_with(&state, &bob, &old, IngestDepth::history(LIMIT))
            .await
            .expect("the history note ingests")
    else {
        panic!("the note is stored");
    };
    let IngestOutcome::Created(delivered) = ingest_note(&state, &bob, &live_old)
        .await
        .expect("the live note ingests")
    else {
        panic!("the note is stored");
    };

    assert!(
        backfilled.id < stored_first.id,
        "the backfilled 2020 post sorts below a post stored earlier"
    );
    assert!(
        delivered.id > stored_first.id,
        "a live delivery keeps its insert-time id, whatever it says it published"
    );
}
