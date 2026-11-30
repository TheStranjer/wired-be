//! The `matrix_profiles` table: the Matrix-side profile of a local account.
//!
//! A local account's Matrix display name is its own `users.name`; its avatar
//! is a Matrix `mxc://` URI, which is stored here because `WiredBE`'s avatars
//! are https URLs. A row exists only once an avatar was set: [`avatar_mxc`]
//! reads it (`None` for no row or no avatar) and [`set_avatar_mxc`] upserts
//! it. Deleting the user deletes the row (the foreign key cascades).

use sqlx::{Executor, Postgres};
use uuid::Uuid;

use crate::error::AppResult;

/// [`avatar_mxc`]: the stored avatar URI of one account.
const AVATAR_SQL: &str = "SELECT avatar_mxc FROM matrix_profiles WHERE user_id = $1";

/// [`set_avatar_mxc`]: stores the avatar URI, replacing any earlier one.
const SET_AVATAR_SQL: &str = "INSERT INTO matrix_profiles (user_id, avatar_mxc)
     VALUES ($1, $2)
ON CONFLICT (user_id) DO UPDATE SET avatar_mxc = EXCLUDED.avatar_mxc";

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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::local_user;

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
}
