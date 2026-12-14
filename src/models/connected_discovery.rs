//! The `connected_discoveries` table: follows that started from Connected.
//!
//! A follow counts when a recent Connected ranking of the follower held a post
//! by the followee. Admins read the count of the last 30 days, older rows are
//! pruned, and an account's rows go when it is deleted.

use sqlx::PgPool;
use uuid::Uuid;

use crate::error::AppResult;

/// How many days a row counts and is kept.
pub const DISCOVERY_TTL_DAYS: i32 = 30;

/// The write behind [`record_if_discovered`].
const RECORD_SQL: &str = "INSERT INTO connected_discoveries (follower_id, followee_id)
SELECT $1, $2
 WHERE EXISTS (
       SELECT 1 FROM connected_snapshots cs
         JOIN statuses s ON s.id = ANY (cs.status_ids)
        WHERE cs.user_id = $1 AND s.user_id = $2
          AND cs.created_at > now() - interval '2 hours')
ON CONFLICT DO NOTHING";

/// The read behind [`count_recent`].
const COUNT_SQL: &str = "SELECT count(*) FROM connected_discoveries
 WHERE followed_at > now() - make_interval(days => $1)";

/// [`delete_for_user`]: the rows naming one account on either side.
const DELETE_USER_SQL: &str =
    "DELETE FROM connected_discoveries WHERE follower_id = $1 OR followee_id = $1";

/// Records a follow that started from Connected.
///
/// It did when a recent ranking showed the follower a post by the followee.
/// Answers whether a row was added: a pair recorded before adds none.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn record_if_discovered(
    pool: &PgPool,
    follower_id: Uuid,
    target_id: Uuid,
) -> AppResult<bool> {
    let added = sqlx::query(RECORD_SQL)
        .bind(follower_id)
        .bind(target_id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(added > 0)
}

/// How many discoveries the last [`DISCOVERY_TTL_DAYS`] hold.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn count_recent(pool: &PgPool) -> AppResult<i64> {
    Ok(sqlx::query_scalar(COUNT_SQL)
        .bind(DISCOVERY_TTL_DAYS)
        .fetch_one(pool)
        .await?)
}

/// Deletes every row naming `user_id`, answering how many went.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn delete_for_user(pool: &PgPool, user_id: Uuid) -> AppResult<u64> {
    Ok(sqlx::query(DELETE_USER_SQL)
        .bind(user_id)
        .execute(pool)
        .await?
        .rows_affected())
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
        util::id::new_id,
    };

    /// Stores a ranking of `reader` made `minutes` ago holding `status_id`.
    async fn snapshot(pool: &PgPool, reader: &User, status_id: Uuid, minutes: i32) {
        sqlx::query(
            "INSERT INTO connected_snapshots (token, user_id, status_ids, reasons, created_at)
             VALUES ($1, $2, $3, '[]'::jsonb, now() - make_interval(mins => $4))",
        )
        .bind(new_id())
        .bind(reader.id)
        .bind(vec![status_id])
        .bind(minutes)
        .execute(pool)
        .await
        .map(drop)
        .expect("the snapshot inserts");
    }

    /// The id of a new post by `author`.
    async fn post(pool: &PgPool, author: &User) -> Uuid {
        insert(pool, TEST_BASE_URL, &NewStatus::local(author, "a post"))
            .await
            .expect("the post inserts")
            .id
    }

    /// Records `follower` following `target`.
    async fn record(pool: &PgPool, follower: &User, target: &User) -> bool {
        record_if_discovered(pool, follower.id, target.id)
            .await
            .expect("the record runs")
    }

    /// The recorded discoveries within the window.
    async fn count(pool: &PgPool) -> i64 {
        count_recent(pool).await.expect("the count reads")
    }

    /// A recent ranking with the followee's post makes one row, once.
    #[tokio::test]
    async fn a_ranked_author_is_recorded_once() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let shown = post(&pool, &bob).await;
        snapshot(&pool, &alice, shown, 10).await;

        assert!(record(&pool, &alice, &bob).await, "the first follow");
        assert!(!record(&pool, &alice, &bob).await, "the second follow");

        assert_eq!(count(&pool).await, 1, "one row");
    }

    /// No ranking, another reader's, or an old one records nothing.
    #[tokio::test]
    async fn without_a_recent_ranking_of_the_follower_nothing_is_recorded() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let carol = local_user(&pool, "carol").await;
        let shown = post(&pool, &bob).await;

        assert!(!record(&pool, &alice, &bob).await, "no ranking");
        snapshot(&pool, &carol, shown, 10).await;
        assert!(!record(&pool, &alice, &bob).await, "carol's ranking");
        snapshot(&pool, &alice, shown, 180).await;
        assert!(!record(&pool, &alice, &bob).await, "three hours old");
        let unshown = post(&pool, &carol).await;
        snapshot(&pool, &alice, unshown, 10).await;
        assert!(!record(&pool, &alice, &bob).await, "another author's post");

        assert_eq!(count(&pool).await, 0, "no rows");
    }

    /// Rows older than the window are not counted.
    #[tokio::test]
    async fn the_count_covers_thirty_days() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let carol = local_user(&pool, "carol").await;
        for (followee, days) in [(&bob, 29_i32), (&carol, 31_i32)] {
            sqlx::query(
                "INSERT INTO connected_discoveries (follower_id, followee_id, followed_at)
                 VALUES ($1, $2, now() - make_interval(days => $3))",
            )
            .bind(alice.id)
            .bind(followee.id)
            .bind(days)
            .execute(&pool)
            .await
            .map(drop)
            .expect("the row inserts");
        }

        assert_eq!(count(&pool).await, 1, "the 29-day-old one");
    }

    /// Deleting an account's rows takes both sides and leaves the others.
    #[tokio::test]
    async fn delete_for_user_takes_both_sides() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let carol = local_user(&pool, "carol").await;
        for (from, to) in [(&alice, &bob), (&bob, &alice), (&bob, &carol)] {
            sqlx::query(
                "INSERT INTO connected_discoveries (follower_id, followee_id) VALUES ($1, $2)",
            )
            .bind(from.id)
            .bind(to.id)
            .execute(&pool)
            .await
            .map(drop)
            .expect("the row inserts");
        }

        let deleted = delete_for_user(&pool, alice.id)
            .await
            .expect("the delete runs");

        assert_eq!(deleted, 2, "both of alice's rows");
        assert_eq!(count(&pool).await, 1, "bob's follow of carol stays");
    }
}
