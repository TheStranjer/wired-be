//! The engagement totals a remote post's home server reports, kept in the
//! `statuses.remote_*_count` columns beside the local counters.
//!
//! [`record_remote_engagement`] is the one place they are written.

use sqlx::PgPool;
use uuid::Uuid;

use crate::{error::AppResult, models::post_rank};

/// Engagement totals a remote post's home server reports; `None` = not reported.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RemoteEngagement {
    /// `likes.totalItems`.
    pub favourites: Option<i32>,
    /// `shares.totalItems`.
    pub reblogs: Option<i32>,
    /// `replies.totalItems`.
    pub replies: Option<i32>,
}

/// The write behind [`record_remote_engagement`], answering whether a value moved.
///
/// A total the server did not report keeps the stored one. A local status
/// and an unknown id match no row.
const RECORD_SQL: &str = "WITH old AS (
    SELECT remote_favourites_count AS f, remote_reblogs_count AS b, remote_replies_count AS r
      FROM statuses WHERE id = $1 AND local = false
       FOR UPDATE
)
UPDATE statuses s
   SET remote_favourites_count = COALESCE($2, s.remote_favourites_count),
       remote_reblogs_count = COALESCE($3, s.remote_reblogs_count),
       remote_replies_count = COALESCE($4, s.remote_replies_count),
       remote_counts_fetched_at = now()
  FROM old
 WHERE s.id = $1
RETURNING (old.f IS DISTINCT FROM s.remote_favourites_count
        OR old.b IS DISTINCT FROM s.remote_reblogs_count
        OR old.r IS DISTINCT FROM s.remote_replies_count)";

/// Stores `counts` on remote status `id` and recomputes its rank row when a value changed.
///
/// Returns whether a stored value changed. A local status, an unknown id
/// and counts with all three `None` write nothing and answer `false`.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn record_remote_engagement(
    pool: &PgPool,
    id: Uuid,
    counts: &RemoteEngagement,
) -> AppResult<bool> {
    if *counts == RemoteEngagement::default() {
        return Ok(false);
    }
    let changed = sqlx::query_scalar::<_, bool>(RECORD_SQL)
        .bind(id)
        .bind(counts.favourites)
        .bind(counts.reblogs)
        .bind(counts.replies)
        .fetch_optional(pool)
        .await?
        .unwrap_or(false);
    if changed {
        post_rank::refresh(pool, id).await?;
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};

    use super::super::test_support::{BASE, mirrored, post, remote_user, user};
    use super::*;
    use crate::models::status::{Status, insert};

    /// The three stored remote totals and the fetch stamp of one status.
    #[derive(Debug, sqlx::FromRow)]
    struct Stored {
        /// `remote_favourites_count`.
        favourites: Option<i32>,
        /// `remote_reblogs_count`.
        reblogs: Option<i32>,
        /// `remote_replies_count`.
        replies: Option<i32>,
        /// `remote_counts_fetched_at`.
        fetched_at: Option<DateTime<Utc>>,
    }

    /// The remote columns of status `id`.
    async fn columns(pool: &PgPool, id: Uuid) -> Stored {
        sqlx::query_as::<_, Stored>(
            "SELECT remote_favourites_count AS favourites, remote_reblogs_count AS reblogs,
                    remote_replies_count AS replies, remote_counts_fetched_at AS fetched_at
               FROM statuses WHERE id = $1",
        )
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("the remote columns read")
    }

    /// A public post mirrored from a remote account.
    async fn remote_post(pool: &PgPool) -> Status {
        let bob = remote_user(pool, "bob").await;
        let new = mirrored(&bob, "https://remote.example/objects/engaged");
        insert(pool, BASE, &new)
            .await
            .expect("the mirrored post inserts")
    }

    /// The totals 12 likes, 3 shares and 4 replies.
    const fn totals() -> RemoteEngagement {
        RemoteEngagement {
            favourites: Some(12),
            reblogs: Some(3),
            replies: Some(4),
        }
    }

    /// A first report is written and reaches the rank row.
    #[tokio::test]
    async fn a_change_is_stored_and_ranked() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let status = remote_post(&pool).await;

        let changed = record_remote_engagement(&pool, status.id, &totals())
            .await
            .expect("the counts record");

        assert!(changed, "the values are new");
        let stored = columns(&pool, status.id).await;
        assert_eq!(stored.favourites, Some(12), "likes");
        assert_eq!(stored.reblogs, Some(3), "shares");
        assert_eq!(stored.replies, Some(4), "replies");
        assert!(stored.fetched_at.is_some(), "stamped");
        let rank = post_rank::get(&pool, status.id)
            .await
            .expect("the rank read")
            .expect("a recent public post is ranked");
        assert_eq!(rank.likes, 12, "the rank row was recomputed");
    }

    /// Restating the stored totals reports no change.
    #[tokio::test]
    async fn the_same_counts_again_change_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let status = remote_post(&pool).await;
        let first = record_remote_engagement(&pool, status.id, &totals())
            .await
            .expect("the first record");

        let second = record_remote_engagement(&pool, status.id, &totals())
            .await
            .expect("the second record");

        assert!(first, "the first call changes the row");
        assert!(!second, "the second call changes nothing");
    }

    /// An unreported total keeps what is stored.
    #[tokio::test]
    async fn none_keeps_the_stored_value() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let status = remote_post(&pool).await;
        let first = record_remote_engagement(&pool, status.id, &totals())
            .await
            .expect("the first record");
        let partial = RemoteEngagement {
            favourites: None,
            reblogs: Some(5),
            replies: None,
        };

        let second = record_remote_engagement(&pool, status.id, &partial)
            .await
            .expect("the partial record");

        assert!(first && second, "both calls move a value");
        let stored = columns(&pool, status.id).await;
        assert_eq!(stored.favourites, Some(12), "likes kept");
        assert_eq!(stored.reblogs, Some(5), "shares moved");
        assert_eq!(stored.replies, Some(4), "replies kept");
    }

    /// A local post takes no remote totals.
    #[tokio::test]
    async fn local_statuses_are_never_written() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = user(&pool, "alice").await;
        let status = post(&pool, &alice, "mine").await;

        let changed = record_remote_engagement(&pool, status.id, &totals())
            .await
            .expect("the call completes");

        assert!(!changed, "nothing changed");
        let stored = columns(&pool, status.id).await;
        assert_eq!(stored.favourites, None, "likes");
        assert_eq!(stored.reblogs, None, "shares");
        assert_eq!(stored.replies, None, "replies");
    }

    /// A document that reports nothing does not even stamp the row.
    #[tokio::test]
    async fn all_none_writes_nothing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let status = remote_post(&pool).await;

        let changed = record_remote_engagement(&pool, status.id, &RemoteEngagement::default())
            .await
            .expect("the call completes");

        assert!(!changed, "nothing changed");
        let stored = columns(&pool, status.id).await;
        assert_eq!(stored.fetched_at, None, "not stamped");
    }
}
