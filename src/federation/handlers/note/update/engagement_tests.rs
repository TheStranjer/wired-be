//! Tests of the engagement totals the edit fold records from an `Update`.

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::super::test_support::{app_state, author, author_again, mirrored, note, view_of};
use super::super::update_note;
use crate::{federation::dispatch::Outcome, state::AppState};

/// An `Update` of `uri` to `text` stamped `updated`, stating `likes` favourites.
fn edit_with(uri: &str, text: &str, updated: &str, likes: i32) -> Value {
    note(
        uri,
        json!({
            "content": format!("<p>{text}</p>"),
            "updated": updated,
            "likes": { "type": "Collection", "totalItems": likes },
        }),
    )
}

/// Delivers `object` as an `Update` signed by the fixture author.
async fn deliver(state: &AppState, pool: &PgPool, object: Value) -> Outcome {
    update_note(
        state.clone(),
        view_of("Update", object, None),
        author_again(pool).await,
    )
    .await
    .expect("the fold completes")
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

/// A newer document's totals replace the stored ones.
#[tokio::test]
async fn a_newer_update_refreshes_the_totals() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let author = author(&pool).await;
    let uri = "https://remote.example/users/bob/statuses/engagement-newer";
    let status = mirrored(&pool, &author, uri, "first words").await;

    let edit = edit_with(uri, "edit a", "2024-05-01T12:00:00.000Z", 12);
    let outcome = deliver(&state, &pool, edit).await;

    assert_eq!(outcome, Outcome::Handled, "the edit applies");
    assert_eq!(
        remote_favourites(&pool, status.id).await,
        Some(12),
        "the totals landed"
    );
}

/// An `Update` older than the stored version carries older totals.
#[tokio::test]
async fn a_stale_update_keeps_the_stored_totals() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let author = author(&pool).await;
    let uri = "https://remote.example/users/bob/statuses/engagement-stale";
    let status = mirrored(&pool, &author, uri, "first words").await;
    let newer = edit_with(uri, "edit b", "2024-05-01T12:00:05.000Z", 12);
    let first = deliver(&state, &pool, newer).await;

    let older = edit_with(uri, "edit b", "2024-05-01T12:00:00.000Z", 3);
    let late = deliver(&state, &pool, older).await;

    assert_eq!(first, Outcome::Handled, "the newer edit applies");
    assert_eq!(
        late,
        Outcome::Ignored("an Update no newer than the stored version"),
        "the older one is stale"
    );
    assert_eq!(
        remote_favourites(&pool, status.id).await,
        Some(12),
        "the stored totals stand"
    );
}
