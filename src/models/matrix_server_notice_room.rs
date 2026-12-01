//! The `matrix_server_notice_rooms` table: each local user's server-notices room.
//!
//! [`get`] finds the room a user's notices go to, [`insert`] records the room
//! the first notice made (the first writer of a user wins), and
//! [`is_notice_room`] tells whether a room is that user's notices room, which
//! the leave endpoint asks before it lets the user reject an invite.

use sqlx::PgExecutor;
use uuid::Uuid;

use crate::error::AppResult;

/// [`get`]: the room of one user.
const GET_SQL: &str = "SELECT room_id FROM matrix_server_notice_rooms WHERE user_id = $1";

/// [`insert`]: stores the room unless the user (or the room) has a row.
const INSERT_SQL: &str = "INSERT INTO matrix_server_notice_rooms (user_id, room_id)
     VALUES ($1, $2)
ON CONFLICT DO NOTHING";

/// [`is_notice_room`]: whether the row exists.
const IS_NOTICE_ROOM_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM matrix_server_notice_rooms WHERE user_id = $1 AND room_id = $2)";

/// The ID of the server-notices room of `user_id`, or `None` before the first notice.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E: PgExecutor<'e>>(executor: E, user_id: Uuid) -> AppResult<Option<String>> {
    let room = sqlx::query_scalar::<_, String>(GET_SQL)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(room)
}

/// Records `room_id` as the server-notices room of `user_id`.
///
/// Returns whether it wrote: `false` when the user already has a notices room.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: Uuid,
    room_id: &str,
) -> AppResult<bool> {
    let written = sqlx::query(INSERT_SQL)
        .bind(user_id)
        .bind(room_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(written > 0)
}

/// Whether `room_id` is the server-notices room of `user_id`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn is_notice_room<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: Uuid,
    room_id: &str,
) -> AppResult<bool> {
    let found = sqlx::query_scalar::<_, bool>(IS_NOTICE_ROOM_SQL)
        .bind(user_id)
        .bind(room_id)
        .fetch_one(executor)
        .await?;
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{test_db::test_db, test_fixtures::local_user};

    #[tokio::test]
    async fn the_first_room_recorded_for_a_user_stays() {
        let db = test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "noticed").await;
        assert_eq!(get(db.pool(), user.id).await.unwrap(), None);
        assert!(
            insert(db.pool(), user.id, "!one:test.example")
                .await
                .unwrap()
        );
        assert!(
            !insert(db.pool(), user.id, "!two:test.example")
                .await
                .unwrap()
        );
        assert_eq!(
            get(db.pool(), user.id).await.unwrap().as_deref(),
            Some("!one:test.example")
        );
    }

    #[tokio::test]
    async fn a_room_is_the_notice_room_of_its_user_only() {
        let db = test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "noticed").await;
        let other = local_user(db.pool(), "bystander").await;
        assert!(
            insert(db.pool(), user.id, "!one:test.example")
                .await
                .unwrap()
        );
        assert!(
            is_notice_room(db.pool(), user.id, "!one:test.example")
                .await
                .unwrap()
        );
        assert!(
            !is_notice_room(db.pool(), other.id, "!one:test.example")
                .await
                .unwrap()
        );
        assert!(
            !is_notice_room(db.pool(), user.id, "!two:test.example")
                .await
                .unwrap()
        );
    }
}
