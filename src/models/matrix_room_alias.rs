//! The `matrix_room_aliases` table: local room aliases `#localpart:server` and the rooms they name.
//!
//! Only aliases on this server's name are stored. Which aliases a room
//! publishes is its `m.room.canonical_alias` event; this table is the
//! directory behind `/directory/room/{roomAlias}`.

use chrono::{DateTime, Utc};
use sqlx::{FromRow, PgExecutor};

use crate::error::AppResult;

/// [`insert`]: records an alias unless it exists.
const INSERT_SQL: &str = "INSERT INTO matrix_room_aliases (alias, room_id, creator)
     VALUES ($1, $2, $3)
     ON CONFLICT (alias) DO NOTHING";

/// [`get`]: the row of one alias.
const GET_SQL: &str = "SELECT alias, room_id, creator, inserted_at
       FROM matrix_room_aliases WHERE alias = $1";

/// [`delete`]: removes one alias.
const DELETE_SQL: &str = "DELETE FROM matrix_room_aliases WHERE alias = $1";

/// [`for_room`]: the aliases of one room.
const FOR_ROOM_SQL: &str = "SELECT alias FROM matrix_room_aliases
      WHERE room_id = $1 ORDER BY alias COLLATE \"C\"";

/// [`move_all`]: points every alias of one room at another, returning the moved aliases.
const MOVE_ALL_SQL: &str = "UPDATE matrix_room_aliases SET room_id = $2
      WHERE room_id = $1 RETURNING alias";

/// One row of `matrix_room_aliases`.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct MatrixRoomAlias {
    /// The full alias, `#localpart:server_name`.
    pub alias: String,
    /// The room it names.
    pub room_id: String,
    /// The user ID of whoever created it.
    pub creator: String,
    /// When it was created.
    pub inserted_at: DateTime<Utc>,
}

/// Records `alias` for `room_id`; `false` when the alias exists already.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert<'e, E: PgExecutor<'e>>(
    executor: E,
    alias: &str,
    room_id: &str,
    creator: &str,
) -> AppResult<bool> {
    let written = sqlx::query(INSERT_SQL)
        .bind(alias)
        .bind(room_id)
        .bind(creator)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(written > 0)
}

/// The row of `alias`, or `None` when it is not recorded.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E: PgExecutor<'e>>(
    executor: E,
    alias: &str,
) -> AppResult<Option<MatrixRoomAlias>> {
    let row = sqlx::query_as::<_, MatrixRoomAlias>(GET_SQL)
        .bind(alias)
        .fetch_optional(executor)
        .await?;
    Ok(row)
}

/// Removes `alias`; `false` when it was not recorded.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete<'e, E: PgExecutor<'e>>(executor: E, alias: &str) -> AppResult<bool> {
    let removed = sqlx::query(DELETE_SQL)
        .bind(alias)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(removed > 0)
}

/// The aliases of `room_id`, sorted.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn for_room<'e, E: PgExecutor<'e>>(executor: E, room_id: &str) -> AppResult<Vec<String>> {
    let aliases = sqlx::query_scalar::<_, String>(FOR_ROOM_SQL)
        .bind(room_id)
        .fetch_all(executor)
        .await?;
    Ok(aliases)
}

/// Points every alias of `from` at `to`; the moved aliases, sorted.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn move_all<'e, E: PgExecutor<'e>>(
    executor: E,
    from: &str,
    to: &str,
) -> AppResult<Vec<String>> {
    let mut moved = sqlx::query_scalar::<_, String>(MOVE_ALL_SQL)
        .bind(from)
        .bind(to)
        .fetch_all(executor)
        .await?;
    moved.sort();
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn move_all_repoints_only_the_aliases_of_one_room() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        for (alias, room) in [
            ("#b:x.test", "!r:x.test"),
            ("#a:x.test", "!r:x.test"),
            ("#c:x.test", "!s:x.test"),
        ] {
            let _wrote = insert(pool, alias, room, "@u:x.test")
                .await
                .expect("insert");
        }

        let moved = move_all(pool, "!r:x.test", "!t:x.test")
            .await
            .expect("move");

        assert_eq!(moved, ["#a:x.test", "#b:x.test"], "both, sorted");
        assert_eq!(
            for_room(pool, "!t:x.test").await.expect("list"),
            ["#a:x.test", "#b:x.test"],
            "now the new room's"
        );
        assert!(
            for_room(pool, "!r:x.test").await.expect("list").is_empty(),
            "none left behind"
        );
        assert_eq!(
            for_room(pool, "!s:x.test").await.expect("list"),
            ["#c:x.test"],
            "another room's alias is untouched"
        );
        assert!(
            move_all(pool, "!r:x.test", "!t:x.test")
                .await
                .expect("move again")
                .is_empty(),
            "nothing to move twice"
        );
    }

    #[tokio::test]
    async fn an_alias_is_recorded_once_and_removed() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();

        let first = insert(pool, "#a:x.test", "!r:x.test", "@u:x.test")
            .await
            .expect("insert");
        let again = insert(pool, "#a:x.test", "!other:x.test", "@v:x.test")
            .await
            .expect("insert again");
        let row = get(pool, "#a:x.test").await.expect("get").expect("a row");

        assert!(first, "the first insert writes");
        assert!(!again, "a taken alias is not overwritten");
        assert_eq!(
            (row.room_id.as_str(), row.creator.as_str()),
            ("!r:x.test", "@u:x.test"),
            "the first claim stands"
        );
        assert!(delete(pool, "#a:x.test").await.expect("delete"), "removed");
        assert!(
            !delete(pool, "#a:x.test").await.expect("delete again"),
            "nothing left to remove"
        );
        assert!(get(pool, "#a:x.test").await.expect("get").is_none(), "gone");
    }

    #[tokio::test]
    async fn aliases_of_a_room_are_sorted() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        for alias in ["#b:x.test", "#a:x.test"] {
            let _wrote = insert(pool, alias, "!r:x.test", "@u:x.test")
                .await
                .expect("insert");
        }
        let _elsewhere = insert(pool, "#c:x.test", "!s:x.test", "@u:x.test")
            .await
            .expect("insert");

        let found = for_room(pool, "!r:x.test").await.expect("list");

        assert_eq!(
            found,
            ["#a:x.test", "#b:x.test"],
            "only this room's, sorted"
        );
    }
}
