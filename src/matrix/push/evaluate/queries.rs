//! The room membership reads behind [`evaluate_for_room`](super::evaluate_for_room).

use sqlx::{FromRow, PgPool};
use uuid::Uuid;

use crate::error::AppResult;

/// [`member_counts`]: the room's joined members, and how many of them are on this server.
///
/// A member's server is the part of the user ID after its first `:`.
const COUNTS_SQL: &str = "SELECT count(*),
    count(*) FILTER (WHERE substr(user_id, strpos(user_id, ':') + 1) = $2)
  FROM matrix_memberships
 WHERE room_id = $1 AND membership = 'join'";

/// [`local_members`]: the joined members of this server that have a live Matrix account.
///
/// The account's localpart is the user ID between the `@` and the first `:`.
const LOCAL_MEMBERS_SQL: &str = "SELECT m.user_id, m.display_name, a.user_id AS account_id
  FROM matrix_memberships m
  JOIN matrix_accounts a
    ON a.localpart = substr(m.user_id, 2, strpos(m.user_id, ':') - 2)
 WHERE m.room_id = $1
   AND m.membership = 'join'
   AND substr(m.user_id, strpos(m.user_id, ':') + 1) = $2
   AND m.user_id <> $3
   AND a.deactivated_at IS NULL
 ORDER BY m.user_id";

/// How many members a room has joined.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MemberCounts {
    /// Every joined member, local and remote.
    pub joined: i64,
    /// The joined members on this server.
    pub local: i64,
}

/// A local member who may be notified.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct LocalMember {
    /// The member's Matrix user ID.
    pub user_id: String,
    /// The `displayname` of their `m.room.member` event, if any.
    pub display_name: Option<String>,
    /// The account the ID belongs to.
    pub account_id: Uuid,
}

/// The joined and local joined member counts of `room_id` on `server_name`.
///
/// # Errors
///
/// A database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn member_counts(
    db: &PgPool,
    room_id: &str,
    server_name: &str,
) -> AppResult<MemberCounts> {
    let (joined, local) = sqlx::query_as::<_, (i64, i64)>(COUNTS_SQL)
        .bind(room_id)
        .bind(server_name)
        .fetch_one(db)
        .await?;
    Ok(MemberCounts { joined, local })
}

/// The joined local members of `room_id` on `server_name` other than `sender`, sorted.
///
/// # Errors
///
/// A database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn local_members(
    db: &PgPool,
    room_id: &str,
    server_name: &str,
    sender: &str,
) -> AppResult<Vec<LocalMember>> {
    let members = sqlx::query_as::<_, LocalMember>(LOCAL_MEMBERS_SQL)
        .bind(room_id)
        .bind(server_name)
        .bind(sender)
        .fetch_all(db)
        .await?;
    Ok(members)
}
