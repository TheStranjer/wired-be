//! The `post_rank_base` table: the decay-free engagement of each recent
//! public original post, which the Connected feed and the trends endpoints
//! divide by an age decay when they read it.
//!
//! A row is recomputed inline, with one single-row statement, by every write
//! that moves a count it depends on ([`refresh_conn`], [`refresh`]), because
//! those writes run in user requests and in inbox processing. The peer
//! columns are not derived from counts: the trend puller writes the peer
//! boosts, and a recompute leaves them alone.

use chrono::{DateTime, Utc};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{error::AppResult, models::connected_mode};

/// One row of `post_rank_base`: the memoized, decay-free rank inputs of one post.
#[derive(Clone, Debug, PartialEq, sqlx::FromRow)]
pub struct PostRankBase {
    /// The ranked status.
    pub status_id: Uuid,
    /// Its author.
    pub author_id: Uuid,
    /// When it was posted, which is what the age decay is measured from.
    pub posted_at: DateTime<Utc>,
    /// Whether this instance owns the post.
    pub local: bool,
    /// The author's instance; `None` for a local author.
    pub domain: Option<String>,
    /// Favourites: the larger of the local count and the home server's.
    pub likes: i32,
    /// Emoji reactions stored here.
    pub reactions: i32,
    /// Reblogs: the larger of the local count and the home server's.
    pub boosts: i32,
    /// Replies (the larger of the local count and the home server's) plus quotes.
    pub talk: i32,
    /// `likes + reactions + 2 * boosts + 2 * talk`, computed by the database.
    pub base: f64,
    /// The extra weight peers' trends give the post; written by the trend puller.
    pub peer_boost: f64,
    /// The peer [`peer_boost`](Self::peer_boost) came from.
    pub peer_domain: Option<String>,
    /// When the row was last recomputed.
    pub updated_at: DateTime<Utc>,
    /// When the engagement refresh may re-read this remote post next.
    ///
    /// `None` until the first re-read; written by
    /// [`connected_refresh`](crate::jobs::connected_refresh) only.
    pub next_refresh_at: Option<DateTime<Utc>>,
}

/// How long a post stays rankable.
pub const RANK_WINDOW_HOURS: i32 = 48;

/// The recompute of one row, which affects no row for an ineligible status.
///
/// Eligible is live, public, original and inside [`RANK_WINDOW_HOURS`]. The
/// peer columns are never touched.
const UPSERT_SQL: &str = "INSERT INTO post_rank_base AS r
       (status_id, author_id, posted_at, local, domain,
        likes, reactions, boosts, talk, updated_at)
SELECT s.id, s.user_id, s.inserted_at, s.local, u.domain,
       GREATEST(s.favourites_count, COALESCE(s.remote_favourites_count, 0)),
       (SELECT count(*)::int FROM emoji_reactions er WHERE er.status_id = s.id),
       GREATEST(s.reblogs_count, COALESCE(s.remote_reblogs_count, 0)),
       GREATEST(s.replies_count, COALESCE(s.remote_replies_count, 0)) + s.quotes_count,
       now()
  FROM statuses s
  JOIN users u ON u.id = s.user_id
 WHERE s.id = $1
   AND s.deleted_at IS NULL
   AND s.visibility = 'public'
   AND s.reblog_of_id IS NULL
   AND s.in_reply_to_id IS NULL
   AND s.inserted_at > now() - interval '48 hours'
ON CONFLICT (status_id) DO UPDATE
   SET likes = EXCLUDED.likes,
       reactions = EXCLUDED.reactions,
       boosts = EXCLUDED.boosts,
       talk = EXCLUDED.talk,
       updated_at = now()";

/// Drops the row of a status that is no longer eligible.
const DELETE_SQL: &str = "DELETE FROM post_rank_base WHERE status_id = $1";

/// The read behind [`get`].
const GET_SQL: &str = "SELECT * FROM post_rank_base WHERE status_id = $1";

/// The write behind [`set_peer_boost`]; both assignments read the old boost.
const PEER_BOOST_SQL: &str = "UPDATE post_rank_base
   SET peer_domain = CASE WHEN $2 >= peer_boost THEN $3 ELSE peer_domain END,
       peer_boost = GREATEST(peer_boost, $2)
 WHERE status_id = $1";

/// Recomputes the row of status `id` on `conn`: upserts it while the status is eligible, deletes it otherwise.
///
/// An unknown id has no row afterwards either. Does nothing while the Connected mode is off.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn refresh_conn(conn: &mut PgConnection, id: Uuid) -> AppResult<()> {
    if !connected_mode::is_on(conn).await? {
        return Ok(());
    }
    let upserted = sqlx::query(UPSERT_SQL)
        .bind(id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    if upserted == 0 {
        sqlx::query(DELETE_SQL)
            .bind(id)
            .execute(&mut *conn)
            .await
            .map(drop)?;
    }
    Ok(())
}

/// [`refresh_conn`] on a pooled connection.
///
/// Does nothing while the Connected mode is off.
///
/// # Errors
///
/// Those of [`refresh_conn`].
pub async fn refresh(pool: &PgPool, id: Uuid) -> AppResult<()> {
    let mut conn = pool.acquire().await?;
    refresh_conn(&mut conn, id).await
}

/// Raises status `id`'s peer boost to `boost` (keeping a higher one) and names `domain` when this boost is the strongest.
///
/// A status without a rank row is left alone. Does nothing while the Connected mode is off.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn set_peer_boost(pool: &PgPool, id: Uuid, boost: f64, domain: &str) -> AppResult<()> {
    let mut conn = pool.acquire().await?;
    if !connected_mode::is_on(&mut conn).await? {
        return Ok(());
    }
    sqlx::query(PEER_BOOST_SQL)
        .bind(id)
        .bind(boost)
        .bind(domain)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    Ok(())
}

/// The stored row of status `id`, if any.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn get(pool: &PgPool, id: Uuid) -> AppResult<Option<PostRankBase>> {
    let row = sqlx::query_as::<_, PostRankBase>(GET_SQL)
        .bind(id)
        .fetch_optional(pool)
        .await?;
    Ok(row)
}

#[cfg(test)]
mod tests;
