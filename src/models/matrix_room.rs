//! Writes of the `matrix_rooms` table: the row that names a room, its version and its creator.
//!
//! The event pipeline never writes this row; whoever makes a room does,
//! before the room's first event is persisted.

use sqlx::PgExecutor;

use crate::error::AppResult;

/// [`insert`]: records a new room.
const INSERT_SQL: &str = "INSERT INTO matrix_rooms (room_id, room_version, creator, is_public)
     VALUES ($1, $2, $3, $4)";

/// [`is_public`]: whether the room is published in the room directory.
const IS_PUBLIC_SQL: &str = "SELECT is_public FROM matrix_rooms WHERE room_id = $1";

/// A room to record.
#[derive(Clone, Copy, Debug)]
pub struct NewMatrixRoom<'a> {
    /// The room ID.
    pub room_id: &'a str,
    /// The room version, e.g. `11`.
    pub room_version: &'a str,
    /// The user ID of the creator.
    pub creator: &'a str,
    /// Whether the room is published in the room directory.
    pub is_public: bool,
}

/// Records a new room.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError),
/// including a room that is recorded already.
pub async fn insert<'e, E: PgExecutor<'e>>(executor: E, room: &NewMatrixRoom<'_>) -> AppResult<()> {
    sqlx::query(INSERT_SQL)
        .bind(room.room_id)
        .bind(room.room_version)
        .bind(room.creator)
        .bind(room.is_public)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Whether the room is published in the directory, or `None` for an unknown room.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn is_public<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
) -> AppResult<Option<bool>> {
    let public = sqlx::query_scalar::<_, bool>(IS_PUBLIC_SQL)
        .bind(room_id)
        .fetch_optional(executor)
        .await?;
    Ok(public)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn is_public_reads_the_flag_and_knows_unknown_rooms() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let room = NewMatrixRoom {
            room_id: "!listed:example.test",
            room_version: "11",
            creator: "@alice:example.test",
            is_public: true,
        };
        insert(db.pool(), &room).await.expect("the room inserts");

        assert_eq!(
            is_public(db.pool(), room.room_id).await.expect("reads"),
            Some(true),
            "a listed room"
        );
        assert_eq!(
            is_public(db.pool(), "!other:example.test")
                .await
                .expect("reads"),
            None,
            "an unknown room"
        );
    }

    #[tokio::test]
    async fn insert_records_the_room_once() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let room = NewMatrixRoom {
            room_id: "!room:example.test",
            room_version: "11",
            creator: "@alice:example.test",
            is_public: true,
        };

        insert(db.pool(), &room).await.expect("the room inserts");
        let again = insert(db.pool(), &room).await;

        let (version, public): (String, bool) =
            sqlx::query_as("SELECT room_version, is_public FROM matrix_rooms WHERE room_id = $1")
                .bind(room.room_id)
                .fetch_one(db.pool())
                .await
                .expect("the row reads");
        assert_eq!(
            (version.as_str(), public),
            ("11", true),
            "the row is stored"
        );
        assert!(again.is_err(), "a room is recorded once");
    }
}
