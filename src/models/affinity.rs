//! The `viewer_author_affinity` and `viewer_tag_affinity` tables: how much a
//! local viewer engages with an author and with a hashtag, which the
//! Connected feed sums over [`AFFINITY_WINDOW_DAYS`].
//!
//! The rows are aggregates per viewer, target and day, recorded at the moment
//! of engagement: none names a status, so none keeps a status alive. Only
//! local viewers get rows, because remote users never read this instance's
//! feed. Undoing an engagement subtracts nothing: this is a memory of
//! engagement, not a live count. Every write is one statement, because it runs
//! inline in user requests and in inbox processing.

use sqlx::PgConnection;
use uuid::Uuid;

use crate::{
    error::AppResult,
    models::{connected_mode, connected_preferences},
};

/// How long affinity counts, in days.
pub const AFFINITY_WINDOW_DAYS: i32 = 90;

/// Points a hashtag of an engaged post earns.
pub const TAG_POINTS: f64 = 1.0;

/// The write behind [`add_author_points`].
const ADD_AUTHOR_SQL: &str =
    "INSERT INTO viewer_author_affinity (viewer_id, author_id, day, points)
SELECT $1, $2, current_date, $3
 WHERE $1 <> $2 AND EXISTS (SELECT 1 FROM users WHERE id = $1 AND local)
ON CONFLICT (viewer_id, author_id, day)
DO UPDATE SET points = viewer_author_affinity.points + EXCLUDED.points";

/// The write behind [`add_tag_points`]: one row per hashtag of the status.
const ADD_TAG_SQL: &str = "INSERT INTO viewer_tag_affinity (viewer_id, hashtag_id, day, points)
SELECT $1, sh.hashtag_id, current_date, $3
  FROM status_hashtags sh
 WHERE sh.status_id = $2 AND EXISTS (SELECT 1 FROM users WHERE id = $1 AND local)
ON CONFLICT (viewer_id, hashtag_id, day)
DO UPDATE SET points = viewer_tag_affinity.points + EXCLUDED.points";

/// The author half of [`record_engagement`], which reads the author off the status.
const ENGAGED_AUTHOR_SQL: &str =
    "INSERT INTO viewer_author_affinity (viewer_id, author_id, day, points)
SELECT $1, s.user_id, current_date, $3
  FROM statuses s
 WHERE s.id = $2 AND s.user_id <> $1
   AND EXISTS (SELECT 1 FROM users WHERE id = $1 AND local)
ON CONFLICT (viewer_id, author_id, day)
DO UPDATE SET points = viewer_author_affinity.points + EXCLUDED.points";

/// A kind of engagement and the author points it earns.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Engagement {
    /// A favourite (1 point).
    Favourite,
    /// An emoji reaction (1 point).
    Reaction,
    /// A reblog (2 points).
    Reblog,
    /// A reply (3 points).
    Reply,
    /// A quote (3 points).
    Quote,
}

impl Engagement {
    /// The author points this engagement earns.
    #[must_use]
    pub const fn points(self) -> f64 {
        match self {
            Self::Favourite | Self::Reaction => 1.0,
            Self::Reblog => 2.0,
            Self::Reply | Self::Quote => 3.0,
        }
    }
}

/// Whether affinity is recorded for `viewer_id`: the mode is on and they have not opted out.
async fn records_for(conn: &mut PgConnection, viewer_id: Uuid) -> AppResult<bool> {
    Ok(connected_mode::is_on(&mut *conn).await?
        && !connected_preferences::has_opted_out(conn, viewer_id).await?)
}

/// Adds `points` to `viewer_id`'s affinity for `author_id` today; no-op for a remote viewer or oneself.
///
/// Negative `points` are allowed. Does nothing while the Connected mode is off.
/// Does nothing for a viewer who opted out of Connected.
///
/// # Errors
///
/// Any database failure (connection, constraint, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn add_author_points(
    conn: &mut PgConnection,
    viewer_id: Uuid,
    author_id: Uuid,
    points: f64,
) -> AppResult<()> {
    if !records_for(conn, viewer_id).await? {
        return Ok(());
    }
    sqlx::query(ADD_AUTHOR_SQL)
        .bind(viewer_id)
        .bind(author_id)
        .bind(points)
        .execute(conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Adds `points` to `viewer_id`'s affinity for every hashtag of `status_id` today; no-op for a remote viewer.
///
/// Negative `points` are allowed. Does nothing while the Connected mode is off.
/// Does nothing for a viewer who opted out of Connected.
///
/// # Errors
///
/// Those of [`add_author_points`].
pub async fn add_tag_points(
    conn: &mut PgConnection,
    viewer_id: Uuid,
    status_id: Uuid,
    points: f64,
) -> AppResult<()> {
    if !records_for(conn, viewer_id).await? {
        return Ok(());
    }
    write_tag_points(conn, viewer_id, status_id, points).await
}

/// The write of [`add_tag_points`], for callers that already ran [`records_for`].
async fn write_tag_points(
    conn: &mut PgConnection,
    viewer_id: Uuid,
    status_id: Uuid,
    points: f64,
) -> AppResult<()> {
    sqlx::query(ADD_TAG_SQL)
        .bind(viewer_id)
        .bind(status_id)
        .bind(points)
        .execute(conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Records `viewer_id` engaging with status `status_id`: author points by kind, `TAG_POINTS` per tag.
///
/// A viewer's own status earns no author points. Does nothing while the Connected mode is off.
/// Does nothing for a viewer who opted out of Connected.
///
/// # Errors
///
/// Those of [`add_author_points`].
pub async fn record_engagement(
    conn: &mut PgConnection,
    viewer_id: Uuid,
    status_id: Uuid,
    kind: Engagement,
) -> AppResult<()> {
    if !records_for(conn, viewer_id).await? {
        return Ok(());
    }
    sqlx::query(ENGAGED_AUTHOR_SQL)
        .bind(viewer_id)
        .bind(status_id)
        .bind(kind.points())
        .execute(&mut *conn)
        .await
        .map(drop)?;
    write_tag_points(conn, viewer_id, status_id, TAG_POINTS).await
}

#[cfg(test)]
mod tests;
