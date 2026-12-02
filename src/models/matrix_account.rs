//! The `matrix_accounts` table: Matrix's own data about a local account.
//!
//! One row per account that has claimed a Matrix ID, under the
//! `<protocol id>_...` naming rule: `users` holds what every protocol shares
//! and each protocol keeps the rest in tables named after it. The row holds
//! the ID's localpart (the part of `@localpart:server_name` before the
//! colon; the server name is configuration, not data), its status, and when
//! the account was deactivated and whether it was erased.
//!
//! [`get`] and [`get_by_localpart`] read; [`insert_new`] writes the row of a
//! new claim with `ON CONFLICT DO NOTHING` and reports whether it wrote, so
//! two racing claims of one localpart cannot both win. [`insert_appservice`]
//! does the same for an application service's account, tagging the row with
//! the service's ID (`appservice_id`). Deleting the user deletes the row (the
//! foreign key cascades).

use chrono::{DateTime, Utc};
use sqlx::{Executor, Postgres};
use uuid::Uuid;

use crate::error::AppResult;

/// [`get`]: one account's row, or none without a Matrix identity.
const GET_SQL: &str = "SELECT user_id, localpart, status, deactivated_at, erased, suspended_at,
     inserted_at, updated_at
  FROM matrix_accounts WHERE user_id = $1";

/// [`get_by_localpart`]: the row that holds a localpart, or none.
const GET_BY_LOCALPART_SQL: &str = "SELECT user_id, localpart, status, deactivated_at, erased,
     suspended_at, inserted_at, updated_at
  FROM matrix_accounts WHERE localpart = $1";

/// [`insert_new`]: inserts the row unless the account or the localpart already has one.
const INSERT_NEW_SQL: &str = "INSERT INTO matrix_accounts (user_id, localpart, status)
     VALUES ($1, $2, $3)
ON CONFLICT DO NOTHING";

/// [`insert_appservice`]: [`INSERT_NEW_SQL`] for an application service's account.
const INSERT_APPSERVICE_SQL: &str =
    "INSERT INTO matrix_accounts (user_id, localpart, status, appservice_id)
     VALUES ($1, $2, $3, $4)
ON CONFLICT DO NOTHING";

/// [`deactivate`]: stamps the deactivation time once and keeps `erased` once it is set.
const DEACTIVATE_SQL: &str = "UPDATE matrix_accounts
   SET deactivated_at = COALESCE(deactivated_at, now()),
       erased = erased OR $2,
       updated_at = now()
 WHERE user_id = $1";

/// [`reactivate`]: clears the deactivation of an account that was not erased.
const REACTIVATE_SQL: &str = "UPDATE matrix_accounts
   SET deactivated_at = NULL, updated_at = now()
 WHERE user_id = $1 AND NOT erased";

/// [`set_suspended`]: stamps the suspension time once, or clears it.
const SET_SUSPENDED_SQL: &str = "UPDATE matrix_accounts
   SET suspended_at = CASE WHEN $2 THEN COALESCE(suspended_at, now()) ELSE NULL END,
       updated_at = now()
 WHERE user_id = $1";

/// Whether an account's Matrix identity is claimed (the `matrix_accounts.status` column).
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum MatrixAccountStatus {
    /// The account's Matrix identity is awaiting setup.
    Pending,
    /// The account's Matrix identity is claimed. The column default.
    Active,
}

/// One row of `matrix_accounts`: an account's Matrix identity.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct MatrixAccount {
    /// The account this row belongs to: the primary key, and the `users` row
    /// whose deletion removes this one.
    pub user_id: Uuid,
    /// The lowercase localpart of the account's Matrix user ID; unique.
    pub localpart: String,
    /// Whether the account's Matrix identity is claimed.
    pub status: MatrixAccountStatus,
    /// When the Matrix account was deactivated; `None` while it is not.
    pub deactivated_at: Option<DateTime<Utc>>,
    /// Whether the account's data was erased on deactivation.
    pub erased: bool,
    /// When the account was suspended; `None` while it is not.
    pub suspended_at: Option<DateTime<Utc>>,
    /// When the row was first written.
    pub inserted_at: DateTime<Utc>,
    /// When the row was last written.
    pub updated_at: DateTime<Utc>,
}

/// The Matrix row of `user_id`, or `None` when the account has none.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E>(executor: E, user_id: Uuid) -> AppResult<Option<MatrixAccount>>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = sqlx::query_as::<_, MatrixAccount>(GET_SQL)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(row)
}

/// The Matrix row that holds `localpart`, or `None` when it is free.
///
/// The match is exact: callers pass the lowercase localpart.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn get_by_localpart<'e, E>(
    executor: E,
    localpart: &str,
) -> AppResult<Option<MatrixAccount>>
where
    E: Executor<'e, Database = Postgres>,
{
    let row = sqlx::query_as::<_, MatrixAccount>(GET_BY_LOCALPART_SQL)
        .bind(localpart)
        .fetch_optional(executor)
        .await?;
    Ok(row)
}

/// Writes an active row giving `user_id` the Matrix `localpart`, unless either is already taken.
///
/// Returns whether it wrote: `false` when the account already has a row or
/// another account holds the localpart. The conflict is answered by the
/// table's own constraints, so there is no check-then-write race.
///
/// # Errors
///
/// A `user_id` that names no `users` row fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert_new<'e, E>(executor: E, user_id: Uuid, localpart: &str) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let inserted = sqlx::query(INSERT_NEW_SQL)
        .bind(user_id)
        .bind(localpart)
        .bind(MatrixAccountStatus::Active)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(inserted == 1)
}

/// [`insert_new`] for the account of the application service `appservice_id`.
///
/// # Errors
///
/// As [`insert_new`].
pub async fn insert_appservice<'e, E>(
    executor: E,
    user_id: Uuid,
    localpart: &str,
    appservice_id: &str,
) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let inserted = sqlx::query(INSERT_APPSERVICE_SQL)
        .bind(user_id)
        .bind(localpart)
        .bind(MatrixAccountStatus::Active)
        .bind(appservice_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(inserted == 1)
}

/// Marks the account's Matrix identity deactivated, and erased too when `erase` is set.
///
/// The deactivation time is stamped by the first call and kept by later ones;
/// `erased` never goes back to `false`. Returns whether the account has a row.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn deactivate<'e, E>(executor: E, user_id: Uuid, erase: bool) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let updated = sqlx::query(DEACTIVATE_SQL)
        .bind(user_id)
        .bind(erase)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(updated == 1)
}

/// Clears the deactivation of the account's Matrix identity, unless it was erased.
///
/// An erased account stays deactivated: its data is gone. Returns whether a
/// row was written; `false` for an account without a row or an erased one.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn reactivate<'e, E>(executor: E, user_id: Uuid) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let updated = sqlx::query(REACTIVATE_SQL)
        .bind(user_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(updated == 1)
}

/// Marks the account's Matrix identity suspended, or clears the mark when `suspended` is false.
///
/// The suspension time is stamped by the first call and kept by later ones.
/// Returns whether the account has a row.
///
/// # Errors
///
/// Any database failure (connection, encoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn set_suspended<'e, E>(executor: E, user_id: Uuid, suspended: bool) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let updated = sqlx::query(SET_SUSPENDED_SQL)
        .bind(user_id)
        .bind(suspended)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(updated == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_fixtures::local_user;

    /// A claim writes an active, live row that both lookups find.
    #[tokio::test]
    async fn insert_new_writes_an_active_row() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_model_user").await;

        let wrote = insert_new(db.pool(), user.id, "model-user").await;
        let by_user = get(db.pool(), user.id).await;
        let by_localpart = get_by_localpart(db.pool(), "model-user").await;

        assert!(wrote.expect("insert"), "the row was written");
        let row = by_user.expect("read").expect("the row exists");
        assert_eq!(row.localpart, "model-user", "localpart");
        assert_eq!(row.status, MatrixAccountStatus::Active, "status");
        assert_eq!(row.deactivated_at, None, "not deactivated");
        assert!(!row.erased, "not erased");
        assert_eq!(by_localpart.expect("read"), Some(row), "same row");
    }

    /// A second claim by the account, or of the localpart, writes nothing.
    #[tokio::test]
    async fn insert_new_reports_a_conflict_without_writing() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let first = local_user(db.pool(), "matrix_model_first").await;
        let second = local_user(db.pool(), "matrix_model_second").await;
        let wrote = insert_new(db.pool(), first.id, "held").await;

        let same_account = insert_new(db.pool(), first.id, "other").await;
        let same_localpart = insert_new(db.pool(), second.id, "held").await;

        assert!(wrote.expect("insert"), "the first claim wrote");
        assert!(!same_account.expect("insert"), "the account has a row");
        assert!(!same_localpart.expect("insert"), "the localpart is held");
        let kept = get(db.pool(), first.id)
            .await
            .expect("read")
            .expect("the row exists");
        assert_eq!(kept.localpart, "held", "the first claim stands");
        assert_eq!(get(db.pool(), second.id).await.expect("read"), None);
    }

    /// Lookups answer `None` for an account or localpart with no row.
    #[tokio::test]
    async fn lookups_miss_without_a_row() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_model_none").await;

        let by_user = get(db.pool(), user.id).await;
        let by_localpart = get_by_localpart(db.pool(), "nobody").await;

        assert_eq!(by_user.expect("read"), None, "no row for the account");
        assert_eq!(
            by_localpart.expect("read"),
            None,
            "no row for the localpart"
        );
    }

    /// Deactivating stamps the time once, and erasing sticks.
    #[tokio::test]
    async fn deactivate_stamps_once_and_erase_sticks() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_model_deactivate").await;
        let wrote = insert_new(db.pool(), user.id, "deactivate").await;
        assert!(wrote.expect("insert"), "the row was written");

        let first = deactivate(db.pool(), user.id, false).await;
        let kept = get(db.pool(), user.id).await.expect("read").expect("row");
        let second = deactivate(db.pool(), user.id, true).await;
        let erased = get(db.pool(), user.id).await.expect("read").expect("row");
        let third = deactivate(db.pool(), user.id, false).await;
        let still = get(db.pool(), user.id).await.expect("read").expect("row");
        let missing = deactivate(db.pool(), Uuid::now_v7(), true).await;

        assert!(first.expect("deactivate"), "the row was updated");
        assert!(kept.deactivated_at.is_some(), "deactivated");
        assert!(!kept.erased, "not erased without the flag");
        assert!(second.expect("deactivate"), "the row was updated again");
        assert_eq!(
            erased.deactivated_at, kept.deactivated_at,
            "the time is kept"
        );
        assert!(erased.erased, "erased");
        assert!(
            third.expect("deactivate"),
            "the row was updated a third time"
        );
        assert!(still.erased, "erasing never goes back");
        assert!(!missing.expect("deactivate"), "no row, nothing updated");
    }

    /// Suspending stamps the time once, and clearing the mark removes it.
    #[tokio::test]
    async fn set_suspended_stamps_once_and_clears() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_model_suspend").await;
        let wrote = insert_new(db.pool(), user.id, "suspend").await;
        assert!(wrote.expect("insert"), "the row was written");

        let first = set_suspended(db.pool(), user.id, true).await;
        let stamped = get(db.pool(), user.id).await.expect("read").expect("row");
        let again = set_suspended(db.pool(), user.id, true).await;
        let kept = get(db.pool(), user.id).await.expect("read").expect("row");
        let cleared = set_suspended(db.pool(), user.id, false).await;
        let after = get(db.pool(), user.id).await.expect("read").expect("row");
        let missing = set_suspended(db.pool(), Uuid::now_v7(), true).await;

        assert!(first.expect("suspend"), "the row was updated");
        assert!(stamped.suspended_at.is_some(), "suspended");
        assert!(again.expect("suspend"), "the row was updated again");
        assert_eq!(kept.suspended_at, stamped.suspended_at, "the time is kept");
        assert!(cleared.expect("unsuspend"), "the row was updated");
        assert_eq!(after.suspended_at, None, "unsuspended");
        assert!(!missing.expect("suspend"), "no row, nothing updated");
    }

    /// Reactivating clears the deactivation, but not of an erased account.
    #[tokio::test]
    async fn reactivate_clears_unless_erased() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_model_react").await;
        let erased = local_user(db.pool(), "matrix_model_react_erased").await;
        for (account, localpart, erase) in [(&user, "react", false), (&erased, "gone", true)] {
            let wrote = insert_new(db.pool(), account.id, localpart).await;
            assert!(wrote.expect("insert"), "the row was written");
            let done = deactivate(db.pool(), account.id, erase).await;
            assert!(done.expect("deactivate"), "deactivated");
        }

        let live = reactivate(db.pool(), user.id).await;
        let dead = reactivate(db.pool(), erased.id).await;

        assert!(live.expect("reactivate"), "the row was written");
        assert!(!dead.expect("reactivate"), "an erased account stays");
        let live_row = get(db.pool(), user.id).await.expect("read").expect("row");
        let dead_row = get(db.pool(), erased.id).await.expect("read").expect("row");
        assert_eq!(live_row.deactivated_at, None, "reactivated");
        assert!(dead_row.deactivated_at.is_some(), "still deactivated");
    }

    /// Deleting the user removes the row.
    #[tokio::test]
    async fn deleting_the_user_cascades() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_model_cascade").await;
        let wrote = insert_new(db.pool(), user.id, "cascade").await;
        let deleted = sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user.id)
            .execute(db.pool())
            .await
            .expect("delete")
            .rows_affected();

        let after = get_by_localpart(db.pool(), "cascade").await;

        assert!(wrote.expect("insert"), "the row was written");
        assert_eq!(deleted, 1, "the user was deleted");
        assert_eq!(after.expect("read"), None, "the row went with it");
    }
}
