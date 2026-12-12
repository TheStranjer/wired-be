//! The `statuses.discovery_only` provenance flag: a remote post stored only
//! because a Connected background fetch pulled it.
//!
//! The flag and `discovered_at` are not fields of
//! [`Status`](crate::models::status::Status): only the SQL here and the
//! discovery prune read or write them. A post that saw any local interaction
//! loses the flag for good, so no Connected job may ever delete it.

use sqlx::{Executor, PgPool, Postgres};
use uuid::Uuid;

use crate::error::AppResult;

/// The write behind [`mark_discovery_only`]: it matches no row when anything local is involved.
const MARK_SQL: &str = "UPDATE statuses s
   SET discovery_only = true, discovered_at = now()
 WHERE s.id = $1
   AND s.local = false
   AND NOT EXISTS (SELECT 1 FROM follows f JOIN users l ON l.id = f.follower_id
                    WHERE f.followee_id = s.user_id AND l.local
                      AND f.state IN ('pending', 'accepted'))
   AND NOT EXISTS (SELECT 1 FROM status_mentions m JOIN users l ON l.id = m.user_id
                    WHERE m.status_id = s.id AND l.local)
   AND NOT EXISTS (SELECT 1 FROM statuses o
                    WHERE (o.in_reply_to_id = s.id OR o.reblog_of_id = s.id OR o.quote_of_id = s.id))";

/// Clears the discovery-only flag of status `id`, for good.
///
/// One row, cheap; a no-op when the flag is not set.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn clear_discovery_only<'e, E>(executor: E, id: Uuid) -> AppResult<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query("UPDATE statuses SET discovery_only = false WHERE id = $1 AND discovery_only")
        .bind(id)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Clears the flag on every discovery-only post of `author_id`.
///
/// For when a local account follows the author.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn clear_discovery_only_for_author<'e, E>(executor: E, author_id: Uuid) -> AppResult<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query("UPDATE statuses SET discovery_only = false WHERE user_id = $1 AND discovery_only")
        .bind(author_id)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Marks the just-created remote status `id` discovery-only, unless anything local is involved.
///
/// Answers whether it did. A local post, a post whose author a local account
/// follows or has asked to follow, one that mentions or silently addresses a
/// local account, and one a stored status answers, reblogs or quotes are all
/// left alone. This is the only statement in the codebase that sets
/// `discovery_only = true`.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn mark_discovery_only(pool: &PgPool, id: Uuid) -> AppResult<bool> {
    let marked = sqlx::query(MARK_SQL)
        .bind(id)
        .execute(pool)
        .await?
        .rows_affected();
    Ok(marked == 1)
}

#[cfg(test)]
mod keep_tests;

#[cfg(test)]
mod tests {
    use chrono::{DateTime, Utc};

    use super::super::test_support::{BASE, mirrored, post, remote_user, reply, user};
    use super::*;
    use crate::{
        models::{
            follow,
            status::{NewStatus, Status, insert},
            user::User,
        },
        test_db::test_db,
    };

    /// The stored flag and discovery time of status `id`.
    async fn flag(pool: &PgPool, id: Uuid) -> (bool, Option<DateTime<Utc>>) {
        sqlx::query_as("SELECT discovery_only, discovered_at FROM statuses WHERE id = $1")
            .bind(id)
            .fetch_one(pool)
            .await
            .expect("the flag reads")
    }

    /// A stored remote post of `author` under the object name `n`.
    async fn remote_post(pool: &PgPool, author: &User, n: &str) -> Status {
        let uri = format!("https://remote.example/objects/{n}");
        insert(pool, BASE, &mirrored(author, &uri))
            .await
            .expect("a mirrored post inserts")
    }

    /// Whether marking `id` answered yes.
    async fn mark(pool: &PgPool, id: Uuid) -> bool {
        mark_discovery_only(pool, id).await.expect("the mark runs")
    }

    /// A remote post nothing local touches is flagged and dated.
    #[tokio::test]
    async fn mark_flags_an_untouched_remote_post() {
        let db = test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let bob = remote_user(&pool, "bob").await;
        let row = remote_post(&pool, &bob, "untouched").await;

        assert!(mark(&pool, row.id).await, "marked");

        let (discovery_only, discovered_at) = flag(&pool, row.id).await;
        assert!(discovery_only, "the flag is set");
        assert!(discovered_at.is_some(), "the discovery is dated");
    }

    /// A local post is never a discovery.
    #[tokio::test]
    async fn mark_refuses_a_local_post() {
        let db = test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = user(&pool, "alice").await;
        let row = post(&pool, &alice, "mine").await;

        assert!(!mark(&pool, row.id).await, "refused");
        assert_eq!(flag(&pool, row.id).await, (false, None), "untouched");
    }

    /// A local follow of the author, pending or accepted, keeps the post.
    #[tokio::test]
    async fn mark_refuses_a_post_whose_author_a_local_user_follows() {
        let db = test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = user(&pool, "alice").await;
        for (name, state) in [("asked", "pending"), ("followed", "accepted")] {
            let author = remote_user(&pool, name).await;
            let relationship = follow::follow(&pool, BASE, &alice, &author)
                .await
                .expect("the follow writes");
            let _updated = sqlx::query("UPDATE follows SET state = $2 WHERE id = $1")
                .bind(relationship.id)
                .bind(state)
                .execute(&pool)
                .await
                .expect("the follow state writes");
            let row = remote_post(&pool, &author, name).await;

            assert!(!mark(&pool, row.id).await, "{name}: refused");
            assert_eq!(flag(&pool, row.id).await, (false, None), "{name}: kept");
        }
    }

    /// A post naming a local account is kept.
    #[tokio::test]
    async fn mark_refuses_a_post_mentioning_a_local_user() {
        let db = test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = user(&pool, "alice").await;
        let bob = remote_user(&pool, "bob").await;
        let row = insert(
            &pool,
            BASE,
            &NewStatus {
                mentioned_user_ids: vec![alice.id],
                ..mirrored(&bob, "https://remote.example/objects/mention")
            },
        )
        .await
        .expect("a mirrored mention inserts");

        assert!(!mark(&pool, row.id).await, "refused");
        assert_eq!(flag(&pool, row.id).await, (false, None), "kept");
    }

    /// A post something already answers is kept.
    #[tokio::test]
    async fn mark_refuses_a_post_something_replies_to() {
        let db = test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = user(&pool, "alice").await;
        let bob = remote_user(&pool, "bob").await;
        let row = remote_post(&pool, &bob, "answered").await;
        let _answer = reply(&pool, &alice, &row, "an answer").await;

        assert!(!mark(&pool, row.id).await, "refused");
        assert_eq!(flag(&pool, row.id).await, (false, None), "kept");
    }

    /// Clearing drops the flag, and clearing again is no error.
    #[tokio::test]
    async fn clear_sets_false_and_is_idempotent() {
        let db = test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let bob = remote_user(&pool, "bob").await;
        let row = remote_post(&pool, &bob, "cleared").await;
        assert!(mark(&pool, row.id).await, "marked");

        for _attempt in 0..2 {
            clear_discovery_only(&pool, row.id)
                .await
                .expect("the clear runs");
            assert!(!flag(&pool, row.id).await.0, "cleared");
        }
    }

    /// Following an author clears all of their posts and nobody else's.
    #[tokio::test]
    async fn clear_for_author_clears_all_their_posts() {
        let db = test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let bob = remote_user(&pool, "bob").await;
        let erin = remote_user(&pool, "erin").await;
        let first = remote_post(&pool, &bob, "first").await;
        let second = remote_post(&pool, &bob, "second").await;
        let other = remote_post(&pool, &erin, "other").await;
        for id in [first.id, second.id, other.id] {
            assert!(mark(&pool, id).await, "marked");
        }

        clear_discovery_only_for_author(&pool, bob.id)
            .await
            .expect("the clear runs");

        assert!(!flag(&pool, first.id).await.0, "bob's first");
        assert!(!flag(&pool, second.id).await.0, "bob's second");
        assert!(flag(&pool, other.id).await.0, "erin's stays");
    }
}
