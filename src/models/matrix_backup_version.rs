//! The `matrix_backup_versions` table: versions of an account's key backup.
//!
//! A version has an `algorithm` and its `auth_data`, and holds keys in
//! `matrix_backup_keys` (a separate area). Shape follows Synapse's
//! `e2e_room_keys_versions`. A deleted version keeps its row, so its number is
//! never handed out again, but every reader here ignores it.
//!
//! [`create`] makes a version, [`latest`] and [`get`] read one with its key
//! count, [`update_auth_data`] changes its `auth_data`, and [`delete`] marks it
//! deleted and removes its keys.

use serde_json::Value;
use sqlx::{Executor, PgPool, Postgres, types::Json};
use uuid::Uuid;

use crate::error::AppResult;

/// [`create`]: a new version, numbered by the sequence.
const CREATE_SQL: &str = "INSERT INTO matrix_backup_versions (user_id, algorithm, auth_data)
     VALUES ($1, $2, $3)
  RETURNING version";

/// [`latest`]: the account's newest undeleted version, with its key count.
const LATEST_SQL: &str = "SELECT v.version, v.algorithm, v.auth_data, v.etag,
     (SELECT count(*) FROM matrix_backup_keys k
       WHERE k.user_id = v.user_id AND k.version = v.version) AS count
  FROM matrix_backup_versions v
  WHERE v.user_id = $1 AND NOT v.deleted
  ORDER BY v.version DESC LIMIT 1";

/// [`get`]: one undeleted version of the account, with its key count.
const GET_SQL: &str = "SELECT v.version, v.algorithm, v.auth_data, v.etag,
     (SELECT count(*) FROM matrix_backup_keys k
       WHERE k.user_id = v.user_id AND k.version = v.version) AS count
  FROM matrix_backup_versions v
  WHERE v.user_id = $1 AND v.version = $2 AND NOT v.deleted";

/// [`update_auth_data`]: replaces the `auth_data` of an undeleted version.
const UPDATE_AUTH_DATA_SQL: &str = "UPDATE matrix_backup_versions SET auth_data = $3
  WHERE user_id = $1 AND version = $2 AND NOT deleted";

/// [`delete`]: marks an undeleted version deleted.
const MARK_DELETED_SQL: &str = "UPDATE matrix_backup_versions SET deleted = true
  WHERE user_id = $1 AND version = $2 AND NOT deleted";

/// [`delete`]: removes the keys of the version.
const DELETE_KEYS_SQL: &str = "DELETE FROM matrix_backup_keys
  WHERE user_id = $1 AND version = $2";

/// One undeleted version of a key backup, with the number of keys in it.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct BackupVersion {
    /// The version number.
    pub version: i64,
    /// The backup algorithm, fixed when the version is created.
    pub algorithm: String,
    /// The algorithm's public parameters, opaque to the server.
    pub auth_data: Json<Value>,
    /// Changes whenever the version's keys change.
    pub etag: i64,
    /// How many keys the version holds.
    pub count: i64,
}

/// Creates a version for the account and returns its number.
///
/// # Errors
///
/// A `user_id` that names no `users` row fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn create<'e, E>(
    executor: E,
    user_id: Uuid,
    algorithm: &str,
    auth_data: &Value,
) -> AppResult<i64>
where
    E: Executor<'e, Database = Postgres>,
{
    let version = sqlx::query_scalar::<_, i64>(CREATE_SQL)
        .bind(user_id)
        .bind(algorithm)
        .bind(Json(auth_data))
        .fetch_one(executor)
        .await?;
    Ok(version)
}

/// The account's newest undeleted version, or `None` when it has none.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn latest<'e, E>(executor: E, user_id: Uuid) -> AppResult<Option<BackupVersion>>
where
    E: Executor<'e, Database = Postgres>,
{
    let found = sqlx::query_as::<_, BackupVersion>(LATEST_SQL)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(found)
}

/// The account's undeleted version `version`, or `None` when there is none.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E>(
    executor: E,
    user_id: Uuid,
    version: i64,
) -> AppResult<Option<BackupVersion>>
where
    E: Executor<'e, Database = Postgres>,
{
    let found = sqlx::query_as::<_, BackupVersion>(GET_SQL)
        .bind(user_id)
        .bind(version)
        .fetch_optional(executor)
        .await?;
    Ok(found)
}

/// Replaces the `auth_data` of an undeleted version.
///
/// Returns whether the version exists; when it does not, nothing changes.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn update_auth_data<'e, E>(
    executor: E,
    user_id: Uuid,
    version: i64,
    auth_data: &Value,
) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let changed = sqlx::query(UPDATE_AUTH_DATA_SQL)
        .bind(user_id)
        .bind(version)
        .bind(Json(auth_data))
        .execute(executor)
        .await?
        .rows_affected();
    Ok(changed > 0)
}

/// Marks an undeleted version deleted and removes its keys.
///
/// Returns whether the version existed; when it did not, nothing changes.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete(pool: &PgPool, user_id: Uuid, version: i64) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    let marked = sqlx::query(MARK_DELETED_SQL)
        .bind(user_id)
        .bind(version)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if marked == 0 {
        tx.rollback().await?;
        return Ok(false);
    }
    sqlx::query(DELETE_KEYS_SQL)
        .bind(user_id)
        .bind(version)
        .execute(&mut *tx)
        .await
        .map(drop)?;
    tx.commit().await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::test_fixtures::local_user;

    /// The algorithm the tests back up with.
    const ALGORITHM: &str = "m.megolm_backup.v1.curve25519-aes-sha2";

    /// Inserts one key of `version` straight into the table.
    async fn add_key(pool: &PgPool, user_id: Uuid, version: i64, session_id: &str) {
        sqlx::query(
            "INSERT INTO matrix_backup_keys (user_id, version, room_id, session_id,
                 first_message_index, forwarded_count, is_verified, session_data)
             VALUES ($1, $2, '!room:example.org', $3, 0, 0, false, '{}')",
        )
        .bind(user_id)
        .bind(version)
        .bind(session_id)
        .execute(pool)
        .await
        .map(drop)
        .expect("key");
    }

    /// A created version reads back with its fields, no keys and etag 0.
    #[tokio::test]
    async fn a_created_version_reads_back() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "backup_model_create").await;

        let version = create(db.pool(), user.id, ALGORITHM, &json!({"k": 1}))
            .await
            .expect("create");
        let found = get(db.pool(), user.id, version)
            .await
            .expect("get")
            .expect("version");

        assert_eq!(found.version, version, "number");
        assert_eq!(found.algorithm, ALGORITHM, "algorithm");
        assert_eq!(found.auth_data.0, json!({"k": 1}), "auth data");
        assert_eq!((found.etag, found.count), (0, 0), "etag and count");
    }

    /// Versions get increasing numbers, and `latest` is the newest.
    #[tokio::test]
    async fn latest_is_the_newest_undeleted_version() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "backup_model_latest").await;
        assert!(
            latest(db.pool(), user.id).await.expect("empty").is_none(),
            "no version yet"
        );

        let first = create(db.pool(), user.id, ALGORITHM, &json!({}))
            .await
            .expect("first");
        let second = create(db.pool(), user.id, ALGORITHM, &json!({}))
            .await
            .expect("second");
        assert!(second > first, "numbers increase");
        let newest = latest(db.pool(), user.id).await.expect("latest");
        assert_eq!(newest.map(|v| v.version), Some(second), "newest");

        assert!(
            delete(db.pool(), user.id, second).await.expect("delete"),
            "deleted"
        );
        let fallback = latest(db.pool(), user.id).await.expect("latest");
        assert_eq!(fallback.map(|v| v.version), Some(first), "falls back");
    }

    /// `count` is the number of keys in the version.
    #[tokio::test]
    async fn count_is_the_number_of_keys() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "backup_model_count").await;
        let version = create(db.pool(), user.id, ALGORITHM, &json!({}))
            .await
            .expect("create");
        add_key(db.pool(), user.id, version, "s1").await;
        add_key(db.pool(), user.id, version, "s2").await;

        let found = get(db.pool(), user.id, version)
            .await
            .expect("get")
            .expect("version");
        assert_eq!(found.count, 2, "two keys");
    }

    /// Updating changes `auth_data` only for the owner's undeleted version.
    #[tokio::test]
    async fn update_changes_auth_data_of_a_live_version() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "backup_model_update").await;
        let other = local_user(db.pool(), "backup_model_update_other").await;
        let version = create(db.pool(), user.id, ALGORITHM, &json!({"k": 1}))
            .await
            .expect("create");

        let foreign = update_auth_data(db.pool(), other.id, version, &json!({"k": 9}))
            .await
            .expect("foreign update");
        assert!(!foreign, "another account's version is not found");
        let changed = update_auth_data(db.pool(), user.id, version, &json!({"k": 2}))
            .await
            .expect("update");
        assert!(changed, "the owner's version changed");
        let found = get(db.pool(), user.id, version)
            .await
            .expect("get")
            .expect("version");
        assert_eq!(found.auth_data.0, json!({"k": 2}), "new auth data");

        assert!(
            delete(db.pool(), user.id, version).await.expect("delete"),
            "deleted"
        );
        let gone = update_auth_data(db.pool(), user.id, version, &json!({}))
            .await
            .expect("update deleted");
        assert!(!gone, "a deleted version is not found");
    }

    /// Deleting hides the version, removes its keys and is not repeatable.
    #[tokio::test]
    async fn delete_hides_the_version_and_removes_its_keys() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "backup_model_delete").await;
        let other = local_user(db.pool(), "backup_model_delete_other").await;
        let version = create(db.pool(), user.id, ALGORITHM, &json!({}))
            .await
            .expect("create");
        add_key(db.pool(), user.id, version, "s1").await;

        let foreign = delete(db.pool(), other.id, version).await.expect("foreign");
        assert!(!foreign, "another account cannot delete it");
        assert!(
            delete(db.pool(), user.id, version).await.expect("delete"),
            "deleted"
        );
        assert!(
            get(db.pool(), user.id, version)
                .await
                .expect("get")
                .is_none(),
            "hidden"
        );
        let keys = sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM matrix_backup_keys WHERE user_id = $1",
        )
        .bind(user.id)
        .fetch_one(db.pool())
        .await
        .expect("count");
        assert_eq!(keys, 0, "keys removed");
        let again = delete(db.pool(), user.id, version).await.expect("again");
        assert!(!again, "already deleted");
    }
}
