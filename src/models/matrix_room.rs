//! Writes of the `matrix_rooms` table: the row that names a room, its version and its creator.
//!
//! The event pipeline never writes this row; whoever makes a room does,
//! before the room's first event is persisted.

use sqlx::PgExecutor;

use crate::error::AppResult;

/// [`insert`]: records a new room.
const INSERT_SQL: &str = "INSERT INTO matrix_rooms (room_id, room_version, creator, is_public)
     VALUES ($1, $2, $3, $4)";

/// [`insert_if_absent`]: records a room unless it is recorded already.
const INSERT_IF_ABSENT_SQL: &str =
    "INSERT INTO matrix_rooms (room_id, room_version, creator, is_public)
     VALUES ($1, $2, $3, $4)
     ON CONFLICT (room_id) DO NOTHING";

/// [`is_public`]: whether the room is published in the room directory.
const IS_PUBLIC_SQL: &str = "SELECT is_public FROM matrix_rooms WHERE room_id = $1";

/// [`set_public`]: publishes or unpublishes the room.
const SET_PUBLIC_SQL: &str = "UPDATE matrix_rooms SET is_public = $2 WHERE room_id = $1";

/// [`delete`]: forgets a room's record.
const DELETE_SQL: &str = "DELETE FROM matrix_rooms WHERE room_id = $1";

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

/// Records a room another server hosts, unless it is recorded already.
///
/// Returns whether a row was written. A join retried after a failure finds
/// the room recorded and leaves it as it is.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert_if_absent<'e, E: PgExecutor<'e>>(
    executor: E,
    room: &NewMatrixRoom<'_>,
) -> AppResult<bool> {
    let written = sqlx::query(INSERT_IF_ABSENT_SQL)
        .bind(room.room_id)
        .bind(room.room_version)
        .bind(room.creator)
        .bind(room.is_public)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(written > 0)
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

/// Publishes the room in the directory or takes it out; `false` for an unknown room.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn set_public<'e, E: PgExecutor<'e>>(
    executor: E,
    room_id: &str,
    public: bool,
) -> AppResult<bool> {
    let changed = sqlx::query(SET_PUBLIC_SQL)
        .bind(room_id)
        .bind(public)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(changed > 0)
}

/// Forgets the record of a room; `true` when there was one.
///
/// Only for a room whose first events never made it in: the room's events
/// and state are left alone.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete<'e, E: PgExecutor<'e>>(executor: E, room_id: &str) -> AppResult<bool> {
    let removed = sqlx::query(DELETE_SQL)
        .bind(room_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(removed > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn set_public_flips_the_flag_of_known_rooms_only() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let room = NewMatrixRoom {
            room_id: "!flip:example.test",
            room_version: "11",
            creator: "@alice:example.test",
            is_public: false,
        };
        insert(db.pool(), &room).await.expect("the room inserts");

        let known = set_public(db.pool(), room.room_id, true)
            .await
            .expect("updates");
        let unknown = set_public(db.pool(), "!none:example.test", true)
            .await
            .expect("updates");

        assert!(known, "a known room");
        assert!(!unknown, "an unknown room");
        assert_eq!(
            is_public(db.pool(), room.room_id).await.expect("reads"),
            Some(true),
            "published"
        );
    }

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
    async fn insert_if_absent_records_a_room_once_and_keeps_the_first() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let room = NewMatrixRoom {
            room_id: "!remote:example.test",
            room_version: "10",
            creator: "@alice:example.test",
            is_public: false,
        };
        let other = NewMatrixRoom {
            room_version: "11",
            ..room
        };

        let first = insert_if_absent(db.pool(), &room).await.expect("inserts");
        let second = insert_if_absent(db.pool(), &other).await.expect("no error");

        let version: String =
            sqlx::query_scalar("SELECT room_version FROM matrix_rooms WHERE room_id = $1")
                .bind(room.room_id)
                .fetch_one(db.pool())
                .await
                .expect("the row reads");
        assert!(first, "the first call writes");
        assert!(!second, "the second finds the room");
        assert_eq!(version, "10", "the first version stays");
    }

    #[tokio::test]
    async fn delete_forgets_a_recorded_room_only() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let room = NewMatrixRoom {
            room_id: "!gone:example.test",
            room_version: "11",
            creator: "@alice:example.test",
            is_public: false,
        };
        insert(db.pool(), &room).await.expect("the room inserts");

        let first = delete(db.pool(), room.room_id).await.expect("deletes");
        let second = delete(db.pool(), room.room_id).await.expect("deletes");

        assert!(first, "the room was recorded");
        assert!(!second, "and now it is not");
        assert_eq!(
            is_public(db.pool(), room.room_id).await.expect("reads"),
            None,
            "unknown"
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
