//! The `connected_show_less` table: posts a viewer asked to see less of in
//! the Connected feed.
//!
//! A row is not an interaction that keeps a post: it goes when the post's row
//! does.

use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    error::AppResult,
    models::{affinity, status::Status},
};

/// Author points a show-less subtracts.
pub const SHOW_LESS_AUTHOR_POINTS: f64 = -3.0;

/// Points a show-less subtracts from each hashtag of the post.
pub const SHOW_LESS_TAG_POINTS: f64 = -2.0;

/// The write behind [`record`], which affects no row on a repeat.
const INSERT_SQL: &str = "INSERT INTO connected_show_less (viewer_id, status_id) VALUES ($1, $2) \
     ON CONFLICT DO NOTHING";

/// The read behind [`exists`].
const EXISTS_SQL: &str =
    "SELECT EXISTS (SELECT 1 FROM connected_show_less WHERE viewer_id = $1 AND status_id = $2)";

/// Records that `viewer_id` wants less of `status`, and lowers their affinity for its author and tags.
///
/// The row and the points are one transaction. A repeat changes nothing.
///
/// # Errors
///
/// Any database failure (connection, constraint, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn record(pool: &PgPool, viewer_id: Uuid, status: &Status) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    let inserted = sqlx::query(INSERT_SQL)
        .bind(viewer_id)
        .bind(status.id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if inserted == 1 {
        affinity::add_author_points(&mut tx, viewer_id, status.user_id, SHOW_LESS_AUTHOR_POINTS)
            .await?;
        affinity::add_tag_points(&mut tx, viewer_id, status.id, SHOW_LESS_TAG_POINTS).await?;
    }
    tx.commit().await?;
    Ok(())
}

/// Whether `viewer_id` asked to see less of `status_id`.
///
/// # Errors
///
/// Those of [`record`].
pub async fn exists(pool: &PgPool, viewer_id: Uuid, status_id: Uuid) -> AppResult<bool> {
    Ok(sqlx::query_scalar(EXISTS_SQL)
        .bind(viewer_id)
        .bind(status_id)
        .fetch_one(pool)
        .await?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::TEST_BASE_URL,
        models::{
            status::{NewStatus, insert},
            user::User,
        },
        test_fixtures::local_user,
    };

    /// A public post with `#frieren` by the local account `author`.
    async fn post(pool: &PgPool, author: &User) -> Status {
        insert(
            pool,
            TEST_BASE_URL,
            &NewStatus::local(author, "watching #frieren"),
        )
        .await
        .expect("the fixture status inserts")
    }

    /// `viewer`'s author rows for `author`, as `(is today, points)`.
    async fn author_rows(pool: &PgPool, viewer: &User, author: &User) -> Vec<(bool, f64)> {
        sqlx::query_as(
            "SELECT day = current_date, points FROM viewer_author_affinity
              WHERE viewer_id = $1 AND author_id = $2",
        )
        .bind(viewer.id)
        .bind(author.id)
        .fetch_all(pool)
        .await
        .expect("the author rows read")
    }

    /// `viewer`'s tag rows, as `(tag name, is today, points)`.
    async fn tag_rows(pool: &PgPool, viewer: &User) -> Vec<(String, bool, f64)> {
        sqlx::query_as(
            "SELECT h.name, a.day = current_date, a.points
               FROM viewer_tag_affinity a
               JOIN hashtags h ON h.id = a.hashtag_id
              WHERE a.viewer_id = $1",
        )
        .bind(viewer.id)
        .fetch_all(pool)
        .await
        .expect("the tag rows read")
    }

    /// A show-less takes points from the post's author and its hashtag.
    #[tokio::test]
    async fn record_lowers_author_and_tag_affinity() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let status = post(&pool, &bob).await;

        record(&pool, alice.id, &status)
            .await
            .expect("the show-less records");

        assert_eq!(
            author_rows(&pool, &alice, &bob).await,
            vec![(true, SHOW_LESS_AUTHOR_POINTS)],
            "bob loses three points today"
        );
        assert_eq!(
            tag_rows(&pool, &alice).await,
            vec![("frieren".to_owned(), true, SHOW_LESS_TAG_POINTS)],
            "the hashtag loses two points today"
        );
    }

    /// A second show-less of the same post subtracts nothing more.
    #[tokio::test]
    async fn a_repeat_changes_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let status = post(&pool, &bob).await;

        record(&pool, alice.id, &status)
            .await
            .expect("the first show-less records");
        record(&pool, alice.id, &status)
            .await
            .expect("the repeat is accepted");

        assert_eq!(
            author_rows(&pool, &alice, &bob).await,
            vec![(true, SHOW_LESS_AUTHOR_POINTS)],
            "the author points moved once"
        );
        assert_eq!(
            tag_rows(&pool, &alice).await,
            vec![("frieren".to_owned(), true, SHOW_LESS_TAG_POINTS)],
            "the tag points moved once"
        );
    }

    /// Only the viewer who asked has a row for the post.
    #[tokio::test]
    async fn exists_reports_the_row() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let status = post(&pool, &bob).await;
        let before = exists(&pool, alice.id, status.id)
            .await
            .expect("the read runs");

        record(&pool, alice.id, &status)
            .await
            .expect("the show-less records");

        assert!(!before, "nothing before the show-less");
        assert!(
            exists(&pool, alice.id, status.id)
                .await
                .expect("the read runs"),
            "alice's row is there"
        );
        assert!(
            !exists(&pool, bob.id, status.id)
                .await
                .expect("the read runs"),
            "and it is hers alone"
        );
    }

    /// A hard delete of the post takes the row with it.
    #[tokio::test]
    async fn the_row_goes_with_its_status() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let status = post(&pool, &bob).await;
        record(&pool, alice.id, &status)
            .await
            .expect("the show-less records");

        let erased = sqlx::query("DELETE FROM statuses WHERE id = $1")
            .bind(status.id)
            .execute(&pool)
            .await
            .expect("the delete runs")
            .rows_affected();

        assert_eq!(erased, 1, "the post is gone");
        assert!(
            !exists(&pool, alice.id, status.id)
                .await
                .expect("the read runs"),
            "and so is the row"
        );
    }
}
