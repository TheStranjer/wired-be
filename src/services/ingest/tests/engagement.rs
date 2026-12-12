//! The engagement totals an ingested document states are stored on the remote
//! row, and only when its own author states them.

use chrono::Utc;

use super::*;
use crate::{models::post_rank, test_db::test_db};

/// A recent note named `n` stating `likes` favourites, the Mastodon way.
fn liked_note(n: &str, likes: i32) -> Value {
    let mut object = note(n);
    object["published"] = json!(Utc::now().to_rfc3339());
    object["likes"] = json!({
        "id": format!("https://remote.example/objects/{n}/likes"),
        "type": "Collection",
        "totalItems": likes,
    });
    object
}

/// The stored remote favourite total of status `id`.
async fn remote_favourites(pool: &PgPool, id: Uuid) -> Option<i32> {
    sqlx::query_scalar::<_, Option<i32>>(
        "SELECT remote_favourites_count FROM statuses WHERE id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
    .expect("the remote total reads")
}

/// The row a first ingest of `object` by `author` creates.
async fn created(state: &AppState, author: &User, object: &Value) -> Status {
    let outcome = ingest_note(state, author, object)
        .await
        .expect("the note ingests");
    let IngestOutcome::Created(row) = outcome else {
        panic!("a first-seen note must be created, got {outcome:?}");
    };
    row
}

/// A new post keeps the totals of its document and ranks by them.
#[tokio::test]
async fn a_created_note_stores_its_totals() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;

    let row = created(&state, &bob, &liked_note("engaged-new", 12)).await;

    assert_eq!(remote_favourites(&pool, row.id).await, Some(12), "stored");
    let rank = post_rank::get(&pool, row.id)
        .await
        .expect("the rank read")
        .expect("a recent public post is ranked");
    assert_eq!(rank.likes, 12, "ranked");
}

/// A redelivered document moves the stored totals.
#[tokio::test]
async fn a_restated_note_updates_its_totals() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let row = created(&state, &bob, &liked_note("engaged-again", 12)).await;

    let outcome = ingest_note(&state, &bob, &liked_note("engaged-again", 30))
        .await
        .expect("the restatement is not an error");

    assert!(
        matches!(outcome, IngestOutcome::Existing(_)),
        "a repeat restates the row"
    );
    assert_eq!(remote_favourites(&pool, row.id).await, Some(30), "moved");
}

/// Another account's document says nothing about the post.
#[tokio::test]
async fn another_authors_document_is_ignored() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let row = created(&state, &bob, &liked_note("engaged-other", 12)).await;
    let erin = crate::test_fixtures::remote_user(&pool, "erin").await;
    let mut forged = liked_note("engaged-other", 99);
    forged["attributedTo"] = json!(erin.ap_id);

    let outcome = ingest_note(&state, &erin, &forged)
        .await
        .expect("the document parses");

    assert!(
        matches!(outcome, IngestOutcome::Existing(_)),
        "the id names the stored row"
    );
    assert_eq!(
        remote_favourites(&pool, row.id).await,
        Some(12),
        "unchanged"
    );
}
