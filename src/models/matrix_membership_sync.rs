//! Membership rows that changed within a stream range, for `/sync`.
//!
//! `rooms.invite` and `rooms.leave` list the rooms where the user's current
//! membership event was persisted after the client's position. A room the user
//! forgot is never listed: forgetting hides it from every sync.

use sqlx::PgExecutor;

use super::matrix_room_state::MatrixMembership;
use crate::error::AppResult;

/// [`changed_in_range`]: the user's unforgotten memberships set in `($3, $4]`.
const CHANGED_SQL: &str = "SELECT * FROM matrix_memberships
     WHERE user_id = $1 AND membership = ANY($2::text[]) AND NOT forgotten
       AND stream_ordering > $3 AND stream_ordering <= $4
  ORDER BY stream_ordering, room_id";

/// Which membership rows [`changed_in_range`] reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MembershipRange<'a> {
    /// The user's full Matrix user ID.
    pub user_id: &'a str,
    /// The memberships wanted, such as `invite` or `leave` and `ban`.
    pub memberships: &'a [&'a str],
    /// The stream position the range starts after.
    pub after: i64,
    /// The last stream position of the range.
    pub up_to: i64,
}

/// The user's memberships of the wanted kinds whose event is in the range, oldest first.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn changed_in_range<'e, E: PgExecutor<'e>>(
    executor: E,
    range: &MembershipRange<'_>,
) -> AppResult<Vec<MatrixMembership>> {
    let rows = sqlx::query_as::<_, MatrixMembership>(CHANGED_SQL)
        .bind(range.user_id)
        .bind(range.memberships)
        .bind(range.after)
        .bind(range.up_to)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{models::matrix_room_state::forget_room, test_db::test_db};

    /// Inserts a membership row of `@bob:example.test` in `room`.
    async fn insert(pool: &sqlx::PgPool, room: &str, membership: &str, position: i64) {
        sqlx::query(
            "INSERT INTO matrix_memberships
               (room_id, user_id, membership, event_id, stream_ordering, sender)
             VALUES ($1, '@bob:example.test', $2, $3, $4, '@alice:example.test')",
        )
        .bind(room)
        .bind(membership)
        .bind(format!("${room}-{position}"))
        .bind(position)
        .execute(pool)
        .await
        .map(drop)
        .expect("the membership inserts");
    }

    /// The room IDs of the memberships in the range.
    async fn rooms(pool: &sqlx::PgPool, wanted: &[&str], after: i64, up_to: i64) -> Vec<String> {
        let range = MembershipRange {
            user_id: "@bob:example.test",
            memberships: wanted,
            after,
            up_to,
        };
        changed_in_range(pool, &range)
            .await
            .expect("the range reads")
            .into_iter()
            .map(|row| row.room_id)
            .collect()
    }

    /// Only the wanted memberships inside the range, oldest first, and not forgotten ones.
    #[tokio::test]
    async fn the_range_holds_wanted_unforgotten_memberships_oldest_first() {
        let db = test_db().await.expect("test database slot");
        let pool = db.pool();
        insert(pool, "!late:example.test", "invite", 30).await;
        insert(pool, "!early:example.test", "invite", 10).await;
        insert(pool, "!left:example.test", "leave", 20).await;
        insert(pool, "!joined:example.test", "join", 25).await;
        insert(pool, "!forgotten:example.test", "leave", 26).await;
        let forgot = forget_room(pool, "!forgotten:example.test", "@bob:example.test")
            .await
            .expect("forgets");
        assert!(forgot, "the left room was forgotten");

        assert_eq!(
            rooms(pool, &["invite"], 0, 100).await,
            ["!early:example.test", "!late:example.test"],
            "invites by position"
        );
        assert_eq!(
            rooms(pool, &["leave", "ban"], 0, 100).await,
            ["!left:example.test"],
            "the forgotten room is left out"
        );
        assert_eq!(
            rooms(pool, &["invite"], 10, 29).await,
            Vec::<String>::new(),
            "the start is exclusive and the end inclusive"
        );
        assert_eq!(
            rooms(pool, &["invite"], 10, 30).await,
            ["!late:example.test"],
            "the end position is included"
        );
    }
}
