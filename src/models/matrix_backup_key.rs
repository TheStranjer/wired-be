//! The `matrix_backup_keys` table: the encrypted session keys of a backup.
//!
//! Each row is one Megolm session key of one room in one backup version. The
//! `session_data` is opaque to the server. Shape follows Synapse's
//! `e2e_room_keys`.
//!
//! [`store`] uploads keys, replacing a stored key only by the spec's rules,
//! [`fetch`] reads keys at the account, room or session level, and [`delete`]
//! removes them. [`store`] and [`delete`] both report the version's new
//! [`Summary`] and bump its `etag` as they go.

use serde_json::Value;
use sqlx::{Executor, PgConnection, PgPool, Postgres, types::Json};
use uuid::Uuid;

use crate::error::AppResult;

/// [`lock_version`]: locks an undeleted version so concurrent writers queue.
const LOCK_VERSION_SQL: &str = "SELECT etag FROM matrix_backup_versions
  WHERE user_id = $1 AND version = $2 AND NOT deleted
  FOR UPDATE";

/// [`upsert`]: inserts a key, or replaces the stored one only when the new key wins.
///
/// The new key wins when it is verified and the stored one is not, or, with
/// equal `is_verified`, when its `first_message_index` is lower, or, with that
/// equal too, when its `forwarded_count` is lower.
const UPSERT_SQL: &str = "INSERT INTO matrix_backup_keys
     (user_id, version, room_id, session_id, first_message_index,
      forwarded_count, is_verified, session_data)
  VALUES ($1, $2, $3, $4, $5, $6, $7, $8)
  ON CONFLICT (user_id, version, room_id, session_id) DO UPDATE SET
     first_message_index = EXCLUDED.first_message_index,
     forwarded_count = EXCLUDED.forwarded_count,
     is_verified = EXCLUDED.is_verified,
     session_data = EXCLUDED.session_data
  WHERE (EXCLUDED.is_verified AND NOT matrix_backup_keys.is_verified)
     OR (EXCLUDED.is_verified = matrix_backup_keys.is_verified
         AND (EXCLUDED.first_message_index < matrix_backup_keys.first_message_index
              OR (EXCLUDED.first_message_index = matrix_backup_keys.first_message_index
                  AND EXCLUDED.forwarded_count < matrix_backup_keys.forwarded_count)))";

/// [`fetch`]: the keys of a version, narrowed by an optional room and session.
const FETCH_SQL: &str = "SELECT room_id, session_id, first_message_index,
     forwarded_count, is_verified, session_data
  FROM matrix_backup_keys
  WHERE user_id = $1 AND version = $2
    AND ($3::text IS NULL OR room_id = $3)
    AND ($4::text IS NULL OR session_id = $4)
  ORDER BY room_id, session_id";

/// [`delete`]: removes the keys of a version, narrowed by an optional room and session.
const DELETE_SQL: &str = "DELETE FROM matrix_backup_keys
  WHERE user_id = $1 AND version = $2
    AND ($3::text IS NULL OR room_id = $3)
    AND ($4::text IS NULL OR session_id = $4)";

/// [`summarize`]: adds `$3` to the version's `etag` and reads it with the key count.
const SUMMARIZE_SQL: &str = "UPDATE matrix_backup_versions SET etag = etag + $3
  WHERE user_id = $1 AND version = $2
  RETURNING etag,
     (SELECT count(*) FROM matrix_backup_keys k
       WHERE k.user_id = $1 AND k.version = $2) AS count";

/// One backed-up session key.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct BackupKey {
    /// The room the session belongs to.
    pub room_id: String,
    /// The Megolm session the key is for.
    pub session_id: String,
    /// The first message index the key can decrypt.
    pub first_message_index: i64,
    /// How many times the key was forwarded before it reached the backup.
    pub forwarded_count: i64,
    /// Whether the uploading client verified the device the key came from.
    pub is_verified: bool,
    /// The encrypted key, opaque to the server.
    pub session_data: Json<Value>,
}

/// A version's `etag` and key count after a change.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct Summary {
    /// The version's `etag`.
    pub etag: i64,
    /// How many keys the version holds.
    pub count: i64,
}

/// Locks the undeleted version; `false` when there is none.
async fn lock_version(conn: &mut PgConnection, user_id: Uuid, version: i64) -> AppResult<bool> {
    let found = sqlx::query_scalar::<_, i64>(LOCK_VERSION_SQL)
        .bind(user_id)
        .bind(version)
        .fetch_optional(conn)
        .await?;
    Ok(found.is_some())
}

/// Inserts `key`, or replaces the stored key when `key` wins; whether a row changed.
async fn upsert(
    conn: &mut PgConnection,
    user_id: Uuid,
    version: i64,
    key: &BackupKey,
) -> AppResult<bool> {
    let changed = sqlx::query(UPSERT_SQL)
        .bind(user_id)
        .bind(version)
        .bind(&key.room_id)
        .bind(&key.session_id)
        .bind(key.first_message_index)
        .bind(key.forwarded_count)
        .bind(key.is_verified)
        .bind(&key.session_data)
        .execute(conn)
        .await?
        .rows_affected();
    Ok(changed > 0)
}

/// Bumps the version's `etag` by `bump` and reads its `etag` and key count.
async fn summarize(
    conn: &mut PgConnection,
    user_id: Uuid,
    version: i64,
    bump: i64,
) -> AppResult<Summary> {
    let summary = sqlx::query_as::<_, Summary>(SUMMARIZE_SQL)
        .bind(user_id)
        .bind(version)
        .bind(bump)
        .fetch_one(conn)
        .await?;
    Ok(summary)
}

/// Uploads `keys` into the undeleted version and bumps its `etag` if any changed.
///
/// A key replaces a stored one only if it is verified and the stored one is
/// not, or, with equal `is_verified`, has a lower `first_message_index`, or,
/// with that equal too, a lower `forwarded_count`. Returns the version's
/// summary, or `None` when it does not exist (nothing is stored then).
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn store(
    pool: &PgPool,
    user_id: Uuid,
    version: i64,
    keys: &[BackupKey],
) -> AppResult<Option<Summary>> {
    let mut tx = pool.begin().await?;
    if !lock_version(&mut tx, user_id, version).await? {
        return Ok(None);
    }
    let mut changed = false;
    for key in keys {
        changed |= upsert(&mut tx, user_id, version, key).await?;
    }
    let summary = summarize(&mut tx, user_id, version, i64::from(changed)).await?;
    tx.commit().await?;
    Ok(Some(summary))
}

/// The keys of a version, in room and session order.
///
/// `room_id` and `session_id` narrow the result when given. Whether the
/// version exists is not checked here.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn fetch<'e, E>(
    executor: E,
    user_id: Uuid,
    version: i64,
    room_id: Option<&str>,
    session_id: Option<&str>,
) -> AppResult<Vec<BackupKey>>
where
    E: Executor<'e, Database = Postgres>,
{
    let keys = sqlx::query_as::<_, BackupKey>(FETCH_SQL)
        .bind(user_id)
        .bind(version)
        .bind(room_id)
        .bind(session_id)
        .fetch_all(executor)
        .await?;
    Ok(keys)
}

/// Deletes keys of the undeleted version and bumps its `etag`.
///
/// `room_id` and `session_id` narrow what is deleted when given. Returns the
/// version's summary, or `None` when it does not exist.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete(
    pool: &PgPool,
    user_id: Uuid,
    version: i64,
    room_id: Option<&str>,
    session_id: Option<&str>,
) -> AppResult<Option<Summary>> {
    let mut tx = pool.begin().await?;
    if !lock_version(&mut tx, user_id, version).await? {
        return Ok(None);
    }
    sqlx::query(DELETE_SQL)
        .bind(user_id)
        .bind(version)
        .bind(room_id)
        .bind(session_id)
        .execute(&mut *tx)
        .await
        .map(drop)?;
    let summary = summarize(&mut tx, user_id, version, 1).await?;
    tx.commit().await?;
    Ok(Some(summary))
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{models::matrix_backup_version, test_fixtures::local_user};

    /// The algorithm the tests back up with.
    const ALGORITHM: &str = "m.megolm_backup.v1.curve25519-aes-sha2";

    /// A key of `!r:example.org` / `s1` with the given metadata and `data` as its payload.
    fn key(first: i64, forwarded: i64, verified: bool, data: &str) -> BackupKey {
        BackupKey {
            room_id: "!r:example.org".to_owned(),
            session_id: "s1".to_owned(),
            first_message_index: first,
            forwarded_count: forwarded,
            is_verified: verified,
            session_data: Json(json!({ "d": data })),
        }
    }

    /// A key's `(first_message_index, forwarded_count, is_verified)`.
    type Rank = (i64, i64, bool);

    /// Stores `incoming` over `stored` and returns the payload that survives.
    async fn survivor(pool: &PgPool, nickname: &str, stored: Rank, incoming: Rank) -> String {
        let stored = key(stored.0, stored.1, stored.2, "old");
        let incoming = key(incoming.0, incoming.1, incoming.2, "new");
        let user = local_user(pool, nickname).await;
        let version = matrix_backup_version::create(pool, user.id, ALGORITHM, &json!({}))
            .await
            .expect("version");
        let first = store(pool, user.id, version, std::slice::from_ref(&stored))
            .await
            .expect("first store")
            .expect("version exists");
        assert_eq!((first.etag, first.count), (1, 1), "first insert bumps");
        let _second = store(pool, user.id, version, std::slice::from_ref(&incoming))
            .await
            .expect("second store");
        let keys = fetch(pool, user.id, version, None, None)
            .await
            .expect("fetch");
        assert_eq!(keys.len(), 1, "still one key");
        keys.first().expect("key").session_data.0["d"]
            .as_str()
            .expect("payload")
            .to_owned()
    }

    /// A verified key beats an unverified one whatever the indexes say, and not the reverse.
    #[tokio::test]
    async fn verified_keys_win() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let won = survivor(pool, "bk_verified_a", (5, 5, false), (9, 9, true)).await;
        assert_eq!(won, "new", "verified replaces unverified");
        let kept = survivor(pool, "bk_verified_b", (9, 9, true), (0, 0, false)).await;
        assert_eq!(kept, "old", "unverified never replaces verified");
    }

    /// With equal verification the lower `first_message_index` wins.
    #[tokio::test]
    async fn lower_first_message_index_wins() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let won = survivor(pool, "bk_index_a", (5, 0, false), (4, 9, false)).await;
        assert_eq!(won, "new", "lower index replaces");
        let kept = survivor(pool, "bk_index_b", (4, 9, false), (5, 0, false)).await;
        assert_eq!(kept, "old", "higher index is dropped");
    }

    /// With equal verification and index the lower `forwarded_count` wins; a tie keeps the old key.
    #[tokio::test]
    async fn lower_forwarded_count_wins() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let won = survivor(pool, "bk_count_a", (5, 3, true), (5, 2, true)).await;
        assert_eq!(won, "new", "lower count replaces");
        let kept = survivor(pool, "bk_count_b", (5, 2, true), (5, 3, true)).await;
        assert_eq!(kept, "old", "higher count is dropped");
        let tie = survivor(pool, "bk_count_c", (5, 2, true), (5, 2, true)).await;
        assert_eq!(tie, "old", "an identical rank is dropped");
    }

    /// A dropped upload leaves the `etag` alone; a missing version stores nothing.
    #[tokio::test]
    async fn etag_moves_only_when_something_changed() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "backup_key_etag").await;
        let version = matrix_backup_version::create(db.pool(), user.id, ALGORITHM, &json!({}))
            .await
            .expect("version");
        let stored = key(1, 0, false, "a");
        let _first = store(db.pool(), user.id, version, std::slice::from_ref(&stored))
            .await
            .expect("store");
        let dropped = key(2, 0, false, "b");
        let same = store(db.pool(), user.id, version, std::slice::from_ref(&dropped))
            .await
            .expect("store")
            .expect("summary");
        assert_eq!((same.etag, same.count), (1, 1), "no change, no bump");

        let missing = store(db.pool(), user.id, version + 1000, &[stored])
            .await
            .expect("store");
        assert_eq!(missing, None, "no such version");
    }

    /// `fetch` and `delete` narrow by room and session, and `delete` bumps the `etag`.
    #[tokio::test]
    async fn fetch_and_delete_narrow_by_room_and_session() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "backup_key_levels").await;
        let version = matrix_backup_version::create(db.pool(), user.id, ALGORITHM, &json!({}))
            .await
            .expect("version");
        let keys: Vec<BackupKey> = [("!a:x", "s1"), ("!a:x", "s2"), ("!b:x", "s1")]
            .iter()
            .map(|&(room, session)| BackupKey {
                room_id: room.to_owned(),
                session_id: session.to_owned(),
                ..key(0, 0, false, "d")
            })
            .collect();
        let stored = store(db.pool(), user.id, version, &keys)
            .await
            .expect("store")
            .expect("summary");
        assert_eq!((stored.etag, stored.count), (1, 3), "three keys");

        let room = fetch(db.pool(), user.id, version, Some("!a:x"), None)
            .await
            .expect("room");
        assert_eq!(room.len(), 2, "two keys in the room");
        let one = fetch(db.pool(), user.id, version, Some("!a:x"), Some("s2"))
            .await
            .expect("session");
        assert_eq!(one.len(), 1, "one session");

        let after_session = delete(db.pool(), user.id, version, Some("!a:x"), Some("s2"))
            .await
            .expect("delete")
            .expect("summary");
        assert_eq!((after_session.etag, after_session.count), (2, 2), "session");
        let after_room = delete(db.pool(), user.id, version, Some("!a:x"), None)
            .await
            .expect("delete")
            .expect("summary");
        assert_eq!((after_room.etag, after_room.count), (3, 1), "room");
        let after_all = delete(db.pool(), user.id, version, None, None)
            .await
            .expect("delete")
            .expect("summary");
        assert_eq!((after_all.etag, after_all.count), (4, 0), "all");
        let gone = delete(db.pool(), user.id, version + 1000, None, None)
            .await
            .expect("delete");
        assert_eq!(gone, None, "no such version");
    }
}
