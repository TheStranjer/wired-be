//! An inbound `Update` of a discovery-only post clears the flag.

use serde_json::json;
use sqlx::PgPool;

use super::super::test_support::{app_state, author, author_again, mirrored, note, view_of};
use super::super::update_note;
use crate::{
    federation::dispatch::Outcome,
    models::{
        status::{Status, mark_discovery_only},
        user::User,
    },
    test_db::test_db,
};

/// A stored discovery-only post of `author` at `uri`.
async fn discovery_post(pool: &PgPool, author: &User, uri: &str) -> Status {
    let row = mirrored(pool, author, uri, "first words").await;
    let marked = mark_discovery_only(pool, row.id)
        .await
        .expect("the mark runs");
    assert!(marked, "an untouched remote post is a discovery");
    row
}

/// An `Update` delivered here keeps the post.
#[tokio::test]
async fn an_inbound_update_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let state = app_state(&pool);
    let bob = author(&pool).await;
    let uri = "https://remote.example/users/bob/statuses/discovered-1";
    let row = discovery_post(&pool, &bob, uri).await;
    let edit = note(
        uri,
        json!({
            "content": "<p>second words</p>",
            "updated": "2024-05-01T12:00:00.000Z",
        }),
    );

    let outcome = update_note(
        state,
        view_of("Update", edit, None),
        author_again(&pool).await,
    )
    .await
    .expect("the fold completes");

    assert_eq!(outcome, Outcome::Handled, "the edit is folded");
    let flagged: bool = sqlx::query_scalar("SELECT discovery_only FROM statuses WHERE id = $1")
        .bind(row.id)
        .fetch_one(&pool)
        .await
        .expect("the flag reads");
    assert!(!flagged, "kept");
}
