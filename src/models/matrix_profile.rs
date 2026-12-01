//! The `matrix_profiles` table: the Matrix-side profile of a local account.
//!
//! A local account's Matrix display name is its own `users.name`; its avatar
//! is a Matrix `mxc://` URI, which is stored here because `WiredBE`'s avatars
//! are https URLs. A row exists only once an avatar was set: [`avatar_mxc`]
//! reads it (`None` for no row or no avatar) and [`set_avatar_mxc`] upserts
//! it. [`set_synced_avatar`] also records which `WiredBE` avatar URL the
//! `mxc://` is in step with (see `crate::matrix::avatar_sync`), and [`get`]
//! reads both back. Deleting the user deletes the row (the foreign key cascades).

use sqlx::{Executor, Postgres};
use uuid::Uuid;

use crate::error::AppResult;

/// [`avatar_mxc`]: the stored avatar URI of one account.
const AVATAR_SQL: &str = "SELECT avatar_mxc FROM matrix_profiles WHERE user_id = $1";

/// [`set_avatar_mxc`]: stores the avatar URI, replacing any earlier one.
const SET_AVATAR_SQL: &str = "INSERT INTO matrix_profiles (user_id, avatar_mxc)
     VALUES ($1, $2)
ON CONFLICT (user_id) DO UPDATE SET avatar_mxc = EXCLUDED.avatar_mxc";

/// [`get`]: the whole profile row of one account.
const GET_SQL: &str =
    "SELECT avatar_mxc, avatar_synced_url FROM matrix_profiles WHERE user_id = $1";

/// [`set_synced_avatar`]: stores both avatar columns, replacing any earlier ones.
const SET_SYNCED_SQL: &str = "INSERT INTO matrix_profiles (user_id, avatar_mxc, avatar_synced_url)
     VALUES ($1, $2, $3)
ON CONFLICT (user_id) DO UPDATE
   SET avatar_mxc = EXCLUDED.avatar_mxc,
       avatar_synced_url = EXCLUDED.avatar_synced_url";

/// The Matrix-side avatar columns of one account.
#[derive(Clone, Debug, Default, PartialEq, Eq, sqlx::FromRow)]
pub struct MatrixProfile {
    /// The `mxc://` avatar clients see, if any.
    pub avatar_mxc: Option<String>,
    /// The `WiredBE` avatar URL the Matrix avatar is in step with, if any.
    pub avatar_synced_url: Option<String>,
}

/// The profile row of `user_id`, or `None` when it has none.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E>(executor: E, user_id: Uuid) -> AppResult<Option<MatrixProfile>>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = sqlx::query_as::<_, MatrixProfile>(GET_SQL)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(row)
}

/// Stores `avatar_mxc` as the avatar of `user_id`, marked as in step with `synced_url`.
///
/// `None` for either clears that column. `synced_url` is the `WiredBE` avatar
/// URL the Matrix avatar was copied from or adopted into, so a later profile
/// change that leaves the `WiredBE` avatar there has nothing to sync.
///
/// # Errors
///
/// A `user_id` that names no `users` row fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn set_synced_avatar<'e, E>(
    executor: E,
    user_id: Uuid,
    avatar_mxc: Option<&str>,
    synced_url: Option<&str>,
) -> AppResult<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query(SET_SYNCED_SQL)
        .bind(user_id)
        .bind(avatar_mxc)
        .bind(synced_url)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// The `mxc://` avatar of `user_id`, or `None` when it has none.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn avatar_mxc<'e, E>(executor: E, user_id: Uuid) -> AppResult<Option<String>>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = sqlx::query_scalar::<_, Option<String>>(AVATAR_SQL)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(row.flatten())
}

/// Stores `avatar_mxc` as the avatar of `user_id`, replacing any earlier one.
///
/// # Errors
///
/// A `user_id` that names no `users` row fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn set_avatar_mxc<'e, E>(executor: E, user_id: Uuid, avatar_mxc: &str) -> AppResult<()>
where
    E: Executor<'e, Database = Postgres>,
{
    sqlx::query(SET_AVATAR_SQL)
        .bind(user_id)
        .bind(avatar_mxc)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Deletes the profile row of `user_id`, avatar and sync marker both.
///
/// Returns whether a row went. Used when an account is erased.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn clear<'e, E>(executor: E, user_id: Uuid) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let removed = sqlx::query("DELETE FROM matrix_profiles WHERE user_id = $1")
        .bind(user_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(removed == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::local_user;

    /// Clearing removes the row, and clearing again reports nothing removed.
    #[tokio::test]
    async fn clear_removes_the_row() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_profile_clear").await;
        set_avatar_mxc(db.pool(), user.id, "mxc://test.example/one")
            .await
            .expect("set");

        let first = clear(db.pool(), user.id).await.expect("clear");
        let second = clear(db.pool(), user.id).await.expect("clear again");

        assert!(first, "a row went");
        assert!(!second, "nothing left to remove");
        assert_eq!(get(db.pool(), user.id).await.expect("read"), None, "gone");
    }

    /// No row reads as no avatar; a set avatar reads back and is replaced by the next.
    #[tokio::test]
    async fn avatar_round_trips_and_is_replaced() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_profile_model").await;

        let none = avatar_mxc(db.pool(), user.id).await.expect("read");
        assert_eq!(none, None, "no row, no avatar");

        set_avatar_mxc(db.pool(), user.id, "mxc://test.example/one")
            .await
            .expect("set");
        let first = avatar_mxc(db.pool(), user.id).await.expect("read");
        assert_eq!(first.as_deref(), Some("mxc://test.example/one"), "stored");

        set_avatar_mxc(db.pool(), user.id, "mxc://test.example/two")
            .await
            .expect("set again");
        let second = avatar_mxc(db.pool(), user.id).await.expect("read");
        assert_eq!(
            second.as_deref(),
            Some("mxc://test.example/two"),
            "replaced"
        );
    }

    /// The synced avatar round-trips, is cleared by `None`, and is kept by a plain avatar write.
    #[tokio::test]
    async fn synced_avatar_round_trips() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_profile_synced").await;

        let none = get(db.pool(), user.id).await.expect("read");
        assert_eq!(none, None, "no row");

        set_synced_avatar(
            db.pool(),
            user.id,
            Some("mxc://test.example/one"),
            Some("https://test.example/media/a.png"),
        )
        .await
        .expect("set");
        set_avatar_mxc(db.pool(), user.id, "mxc://elsewhere.example/two")
            .await
            .expect("a Matrix-only write");
        let kept = get(db.pool(), user.id).await.expect("read");
        assert_eq!(
            kept,
            Some(MatrixProfile {
                avatar_mxc: Some("mxc://elsewhere.example/two".to_owned()),
                avatar_synced_url: Some("https://test.example/media/a.png".to_owned()),
            }),
            "a plain avatar write leaves the synced URL"
        );

        set_synced_avatar(db.pool(), user.id, None, None)
            .await
            .expect("clear");
        let cleared = get(db.pool(), user.id).await.expect("read");
        assert_eq!(cleared, Some(MatrixProfile::default()), "both cleared");
    }
}
