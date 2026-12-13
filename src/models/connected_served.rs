//! The `connected_served` table: what the Connected feed showed readers who
//! opted in to learning.
//!
//! Each row is one training example: a post, its reader and the features it
//! was ranked on. Impression reports add how long it was looked at and what
//! was opened. A row is kept [`SERVED_TTL_DAYS`], goes with its reader or
//! post, and goes when the reader leaves the learning tier.

use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    error::AppResult,
    models::connected_mode,
    services::connected::{features::SCHEMA_VERSION, score::Ranked},
};

/// How many days a row is kept.
pub const SERVED_TTL_DAYS: i32 = 30;

/// The most dwell time a row holds, in milliseconds: one hour.
pub const MAX_DWELL_MS: i32 = 3_600_000;

/// What a reader did with one served post, as an app reports it.
#[derive(Clone, Copy, Debug)]
pub struct Impression {
    /// The post that was on screen.
    pub status_id: Uuid,
    /// How long it was on screen, in milliseconds.
    pub dwell_ms: i32,
    /// Whether its thread, media, profile and link were opened, in that order.
    pub opened: [bool; 4],
}

/// [`report`]: one impression, added to a row served in the last 48 hours.
const REPORT_SQL: &str = "UPDATE connected_served SET \
     dwell_ms = LEAST(COALESCE(dwell_ms, 0) + $3, $4), \
     opened_thread = opened_thread OR $5, opened_media = opened_media OR $6, \
     opened_profile = opened_profile OR $7, opened_link = opened_link OR $8 \
     WHERE user_id = $1 AND status_id = $2 AND served_at > now() - interval '48 hours'";

/// [`record_page`]: one served post, unless it was served before.
const INSERT_SQL: &str = "INSERT INTO connected_served \
     (user_id, status_id, schema_version, features, score, exploration) \
     VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (user_id, status_id) DO NOTHING";

/// [`delete_for_user`]: everything logged about one reader.
const DELETE_USER_SQL: &str = "DELETE FROM connected_served WHERE user_id = $1";

/// [`prune`]: the rows older than `$1` days.
const PRUNE_SQL: &str =
    "DELETE FROM connected_served WHERE served_at < now() - make_interval(days => $1)";

/// Logs the posts of `page` as served to `user_id`, answering the rows added.
///
/// A post already logged for the reader keeps its first row: the first time it
/// was shown is the example. The page is one transaction.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError), including for a
/// `status_id` that names no status.
pub async fn record_page(pool: &PgPool, user_id: Uuid, page: &[Ranked]) -> AppResult<u64> {
    // Every writer takes rows in id order, so two pages cannot deadlock.
    let mut ordered: Vec<&Ranked> = page.iter().collect();
    ordered.sort_unstable_by_key(|post| post.status_id);
    let mut tx = pool.begin().await?;
    let mut recorded = 0_u64;
    for post in ordered {
        let inserted = sqlx::query(INSERT_SQL)
            .bind(user_id)
            .bind(post.status_id)
            .bind(SCHEMA_VERSION)
            .bind(post.features.to_vec())
            .bind(post.score)
            .bind(post.is_exploration)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        recorded = recorded.saturating_add(inserted);
    }
    tx.commit().await?;
    Ok(recorded)
}

/// Adds `impressions` to the rows served to `user_id`, answering how many matched.
///
/// An impression of a post not served to the reader in the last 48 hours is
/// ignored. Dwell time accumulates up to [`MAX_DWELL_MS`] and an opened flag
/// stays set. All of them are one transaction, and while the Connected mode is
/// off none is applied.
///
/// # Errors
///
/// Any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn report(pool: &PgPool, user_id: Uuid, impressions: &[Impression]) -> AppResult<u64> {
    // Rows are taken in id order, as in `record_page`, so writers cannot deadlock.
    let mut ordered: Vec<&Impression> = impressions.iter().collect();
    ordered.sort_unstable_by_key(|impression| impression.status_id);
    let mut tx = pool.begin().await?;
    if !connected_mode::is_on(&mut tx).await? {
        return Ok(0);
    }
    let mut accepted = 0_u64;
    for impression in ordered {
        let [thread, media, profile, link] = impression.opened;
        let updated = sqlx::query(REPORT_SQL)
            .bind(user_id)
            .bind(impression.status_id)
            .bind(impression.dwell_ms)
            .bind(MAX_DWELL_MS)
            .bind(thread)
            .bind(media)
            .bind(profile)
            .bind(link)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        accepted = accepted.saturating_add(updated);
    }
    tx.commit().await?;
    Ok(accepted)
}

/// Deletes every row logged for `user_id`, answering how many went.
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

/// Deletes the rows older than [`SERVED_TTL_DAYS`], answering how many went.
///
/// # Errors
///
/// Those of [`delete_for_user`].
pub async fn prune(pool: &PgPool) -> AppResult<u64> {
    Ok(sqlx::query(PRUNE_SQL)
        .bind(SERVED_TTL_DAYS)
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
        services::connected::features::FEATURE_COUNT,
        test_fixtures::local_user,
    };

    /// A public post by the local account `author`, answering its id.
    async fn post(pool: &PgPool, author: &User) -> Uuid {
        insert(pool, TEST_BASE_URL, &NewStatus::local(author, "hello"))
            .await
            .expect("the fixture status inserts")
            .id
    }

    /// `status_id` as ranked with `score`.
    fn placed(status_id: Uuid, score: f64) -> Ranked {
        Ranked {
            status_id,
            reasons: Vec::new(),
            features: [0.5; FEATURE_COUNT],
            is_exploration: true,
            score,
        }
    }

    /// The posts logged for `user`, oldest id first.
    async fn logged(pool: &PgPool, user: &User) -> Vec<Uuid> {
        sqlx::query_scalar(
            "SELECT status_id FROM connected_served WHERE user_id = $1 ORDER BY status_id",
        )
        .bind(user.id)
        .fetch_all(pool)
        .await
        .expect("the rows read")
    }

    /// Every column of an example is stored, and a repeat changes nothing.
    #[tokio::test]
    async fn record_page_keeps_the_first_example() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let first = post(&pool, &alice).await;
        let second = post(&pool, &alice).await;

        let added = record_page(&pool, alice.id, &[placed(second, 2.0), placed(first, 1.0)])
            .await
            .expect("the page records");
        let repeated = record_page(&pool, alice.id, &[placed(first, 9.0)])
            .await
            .expect("the repeat is accepted");

        assert_eq!((added, repeated), (2, 0), "one row per post");
        assert_eq!(logged(&pool, &alice).await, [first, second], "both posts");
        let (version, features, score, exploration): (i16, Vec<f64>, f64, bool) = sqlx::query_as(
            "SELECT schema_version, features, score, exploration FROM connected_served
              WHERE status_id = $1",
        )
        .bind(first)
        .fetch_one(&pool)
        .await
        .expect("the row reads");
        assert_eq!(version, 1, "the schema version");
        assert_eq!(features.len(), FEATURE_COUNT, "every feature");
        assert!(
            features.iter().all(|value| (value - 0.5).abs() < 1e-9),
            "as ranked: {features:?}"
        );
        assert!((score - 1.0).abs() < 1e-9, "the first score: {score}");
        assert!(exploration, "the exploration flag");
    }

    /// Deleting one reader's rows leaves another's.
    #[tokio::test]
    async fn delete_for_user_takes_only_that_reader() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let bob = local_user(&pool, "bob").await;
        let shown = post(&pool, &bob).await;
        for reader in [&alice, &bob] {
            let added = record_page(&pool, reader.id, &[placed(shown, 1.0)])
                .await
                .expect("the page records");
            assert_eq!(added, 1, "a row each");
        }

        let deleted = delete_for_user(&pool, alice.id)
            .await
            .expect("the delete runs");

        assert_eq!(deleted, 1, "alice's row");
        assert!(logged(&pool, &alice).await.is_empty(), "alice's is gone");
        assert_eq!(logged(&pool, &bob).await, [shown], "bob's stays");
    }

    /// Only rows older than thirty days are pruned.
    #[tokio::test]
    async fn prune_drops_rows_older_than_thirty_days() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let old = post(&pool, &alice).await;
        let recent = post(&pool, &alice).await;
        let added = record_page(&pool, alice.id, &[placed(old, 1.0), placed(recent, 1.0)])
            .await
            .expect("the page records");
        assert_eq!(added, 2, "two rows");
        for (status_id, days) in [(old, 31_i32), (recent, 29_i32)] {
            sqlx::query(
                "UPDATE connected_served SET served_at = now() - make_interval(days => $2)
                  WHERE status_id = $1",
            )
            .bind(status_id)
            .bind(days)
            .execute(&pool)
            .await
            .map(drop)
            .expect("the row back-dates");
        }

        let pruned = prune(&pool).await.expect("the prune runs");

        assert_eq!(pruned, 1, "the old row");
        assert_eq!(
            logged(&pool, &alice).await,
            [recent],
            "the recent one stays"
        );
    }

    /// A hard delete of the post takes the row with it.
    #[tokio::test]
    async fn the_row_goes_with_its_status() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let shown = post(&pool, &alice).await;
        let added = record_page(&pool, alice.id, &[placed(shown, 1.0)])
            .await
            .expect("the page records");
        assert_eq!(added, 1, "one row");

        let erased = sqlx::query("DELETE FROM statuses WHERE id = $1")
            .bind(shown)
            .execute(&pool)
            .await
            .expect("the delete runs")
            .rows_affected();

        assert_eq!(erased, 1, "the post is gone");
        assert!(logged(&pool, &alice).await.is_empty(), "and so is the row");
    }
}
