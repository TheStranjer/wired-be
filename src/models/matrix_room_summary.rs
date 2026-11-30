//! The numbers behind a room's `/sync` `summary`: member counts and heroes.
//!
//! They are read from `matrix_memberships`, where each member has one row
//! stamped with the `stream_ordering` of their latest `m.room.member` event.

use sqlx::PgExecutor;

use crate::error::AppResult;

/// How many heroes a summary names, at most.
pub const MAX_HEROES: i64 = 5;

/// [`counts`]: the joined and invited members of a room.
const COUNTS_SQL: &str = "SELECT count(*) FILTER (WHERE membership = 'join'),
       count(*) FILTER (WHERE membership = 'invite')
  FROM matrix_memberships
 WHERE room_id = $1";

/// [`heroes`]: members other than `$2`, joined or invited ones first, oldest membership first.
///
/// Members who left or were banned fill the places the others leave.
const HEROES_SQL: &str = "SELECT user_id FROM matrix_memberships
 WHERE room_id = $1 AND user_id <> $2 AND membership IN ('join', 'invite', 'leave', 'ban')
 ORDER BY (membership IN ('join', 'invite')) DESC, stream_ordering ASC, user_id ASC
 LIMIT $3";

/// [`membership_changed`]: whether a membership row was written in `($2, $3]`.
const CHANGED_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM matrix_memberships
     WHERE room_id = $1 AND stream_ordering > $2 AND stream_ordering <= $3
)";

/// The number of joined and invited members of a room.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberCounts {
    /// Members whose membership is `join`.
    pub joined: i64,
    /// Members whose membership is `invite`.
    pub invited: i64,
}

/// The joined and invited member counts of the room.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn counts<'e, E: PgExecutor<'e>>(executor: E, room_id: &str) -> AppResult<MemberCounts> {
    let (joined, invited) = sqlx::query_as::<_, (i64, i64)>(COUNTS_SQL)
        .bind(room_id)
        .fetch_one(executor)
        .await?;
    Ok(MemberCounts { joined, invited })
}

/// Up to [`MAX_HEROES`] members of the room other than `user_id`, to name the room by.
///
/// Joined and invited members come first, each group ordered by the stream
/// ordering of their membership event.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn heroes<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    user_id: &str,
) -> AppResult<Vec<String>> {
    let found = sqlx::query_scalar::<_, String>(HEROES_SQL)
        .bind(room_id)
        .bind(user_id)
        .bind(MAX_HEROES)
        .fetch_all(executor)
        .await?;
    Ok(found)
}

/// Whether a member of the room had their membership written in `(after, up_to]`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn membership_changed<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    after: i64,
    up_to: i64,
) -> AppResult<bool> {
    let changed = sqlx::query_scalar::<_, bool>(CHANGED_SQL)
        .bind(room_id)
        .bind(after)
        .bind(up_to)
        .fetch_one(executor)
        .await?;
    Ok(changed)
}
