//! Cached signing keys of other Matrix servers, and this server's retired keys.
//!
//! `matrix_server_keys` holds one row per `(server_name, key_id)` with the
//! whole signed `/_matrix/key/v2/server` response it came from, which the
//! notary endpoints re-serve. [`upsert`] writes a row, [`latest_document`]
//! reads the newest response that still covers a time, [`public_key`] one key. `matrix_old_signing_keys`
//! (see [`crate::matrix::signing_key`]) is read by [`old_signing_keys`], for
//! `old_verify_keys`.

use serde_json::Value;
use sqlx::PgPool;

use crate::error::AppResult;

/// [`upsert`]: a first write inserts, a later one for the same key replaces it.
const UPSERT_SQL: &str = "INSERT INTO matrix_server_keys
     (server_name, key_id, public_key, valid_until_ts, key_json)
 VALUES ($1, $2, $3, $4, $5)
 ON CONFLICT (server_name, key_id) DO UPDATE SET
     public_key = EXCLUDED.public_key,
     valid_until_ts = EXCLUDED.valid_until_ts,
     fetched_at = now(),
     key_json = EXCLUDED.key_json";

/// [`latest_document`]: the newest response, optionally for one key, valid long enough.
const LATEST_SQL: &str = "SELECT key_json FROM matrix_server_keys
 WHERE server_name = $1
   AND ($2::text IS NULL OR key_id = $2)
   AND valid_until_ts >= $3
 ORDER BY fetched_at DESC, valid_until_ts DESC, key_id
 LIMIT 1";

/// [`public_key`]: one key's base64, valid long enough.
const PUBLIC_KEY_SQL: &str = "SELECT public_key FROM matrix_server_keys
 WHERE server_name = $1 AND key_id = $2 AND valid_until_ts >= $3";

/// [`old_signing_keys`]: every retired key, oldest first.
const OLD_KEYS_SQL: &str = "SELECT key_id, public_key, expired_ts
 FROM matrix_old_signing_keys
 ORDER BY expired_ts, key_id";

/// A key to cache for a remote server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewServerKey<'a> {
    /// The server the key belongs to.
    pub server_name: &'a str,
    /// The full key id, `ed25519:<id>`.
    pub key_id: &'a str,
    /// The unpadded standard base64 of the public key.
    pub public_key: &'a str,
    /// Milliseconds since the Unix epoch the origin said the key is valid until.
    pub valid_until_ts: i64,
    /// The whole signed response the key came from.
    pub key_json: &'a Value,
}

/// A retired signing key of this server.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct OldSigningKey {
    /// The full key id, `ed25519:<id>`.
    pub key_id: String,
    /// The unpadded standard base64 of the public key.
    pub public_key: String,
    /// Milliseconds since the Unix epoch the key stopped being used.
    pub expired_ts: i64,
}

/// Caches `key`, replacing an earlier row for the same server and key id.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn upsert(pool: &PgPool, key: &NewServerKey<'_>) -> AppResult<()> {
    sqlx::query(UPSERT_SQL)
        .bind(key.server_name)
        .bind(key.key_id)
        .bind(key.public_key)
        .bind(key.valid_until_ts)
        .bind(key.key_json)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// The newest cached response of `server_name` that is valid until at least
/// `minimum_valid_until_ts`, for `key_id` when given and for any key when not.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn latest_document(
    pool: &PgPool,
    server_name: &str,
    key_id: Option<&str>,
    minimum_valid_until_ts: i64,
) -> AppResult<Option<Value>> {
    let document = sqlx::query_scalar::<_, Value>(LATEST_SQL)
        .bind(server_name)
        .bind(key_id)
        .bind(minimum_valid_until_ts)
        .fetch_optional(pool)
        .await?;
    Ok(document)
}

/// The unpadded base64 public key cached for `server_name` and `key_id`,
/// if it is valid until at least `minimum_valid_until_ts`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn public_key(
    pool: &PgPool,
    server_name: &str,
    key_id: &str,
    minimum_valid_until_ts: i64,
) -> AppResult<Option<String>> {
    let key = sqlx::query_scalar::<_, String>(PUBLIC_KEY_SQL)
        .bind(server_name)
        .bind(key_id)
        .bind(minimum_valid_until_ts)
        .fetch_optional(pool)
        .await?;
    Ok(key)
}

/// Every key this server has retired.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn old_signing_keys(pool: &PgPool) -> AppResult<Vec<OldSigningKey>> {
    let keys = sqlx::query_as::<_, OldSigningKey>(OLD_KEYS_SQL)
        .fetch_all(pool)
        .await?;
    Ok(keys)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A key row of `server` with `valid_until_ts` and the document `doc`.
    fn key<'a>(server: &'a str, key_id: &'a str, valid: i64, doc: &'a Value) -> NewServerKey<'a> {
        NewServerKey {
            server_name: server,
            key_id,
            public_key: "cHVibGlj",
            valid_until_ts: valid,
            key_json: doc,
        }
    }

    /// A second write for the same key replaces the first.
    #[tokio::test]
    async fn upsert_replaces_the_same_key() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let first = json!({"v": 1});
        let second = json!({"v": 2});
        upsert(pool, &key("a.org", "ed25519:k", 100, &first))
            .await
            .expect("first write");
        upsert(pool, &key("a.org", "ed25519:k", 200, &second))
            .await
            .expect("second write");
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_server_keys")
            .fetch_one(pool)
            .await
            .expect("count");
        assert_eq!(count, 1, "one row per server and key");
        let got = latest_document(pool, "a.org", None, 0)
            .await
            .expect("lookup");
        assert_eq!(got, Some(second), "the replacement is served");
    }

    /// The lookup filters by validity, server and key id, and prefers the newest fetch.
    #[tokio::test]
    async fn latest_document_filters_and_prefers_the_newest() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let older = json!({"v": "older"});
        let newer = json!({"v": "newer"});
        upsert(pool, &key("a.org", "ed25519:one", 1000, &older))
            .await
            .expect("older");
        upsert(pool, &key("a.org", "ed25519:two", 1000, &newer))
            .await
            .expect("newer");
        let any = latest_document(pool, "a.org", None, 1000)
            .await
            .expect("lookup");
        assert_eq!(any, Some(newer.clone()), "the newest fetch wins");
        let one = latest_document(pool, "a.org", Some("ed25519:one"), 0)
            .await
            .expect("lookup");
        assert_eq!(one, Some(older), "a key id selects its own row");
        let late = latest_document(pool, "a.org", None, 1001)
            .await
            .expect("lookup");
        assert_eq!(late, None, "too short a validity is not served");
        let other = latest_document(pool, "b.org", None, 0)
            .await
            .expect("lookup");
        assert_eq!(other, None, "another server has no rows");
        let missing = latest_document(pool, "a.org", Some("ed25519:none"), 0)
            .await
            .expect("lookup");
        assert_eq!(missing, None, "an unknown key id has no row");
    }

    /// The key lookup honours server, key id and validity.
    #[tokio::test]
    async fn public_key_filters_by_key_and_validity() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let doc = json!({});
        upsert(pool, &key("a.org", "ed25519:k", 1000, &doc))
            .await
            .expect("write");
        let found = public_key(pool, "a.org", "ed25519:k", 1000)
            .await
            .expect("lookup");
        assert_eq!(found.as_deref(), Some("cHVibGlj"), "the stored key");
        for (server, id, min) in [
            ("a.org", "ed25519:k", 1001),
            ("b.org", "ed25519:k", 0),
            ("a.org", "ed25519:z", 0),
        ] {
            let missing = public_key(pool, server, id, min).await.expect("lookup");
            assert_eq!(missing, None, "{server} {id} {min} is not served");
        }
    }

    /// Retired keys come back oldest first.
    #[tokio::test]
    async fn old_signing_keys_are_listed_oldest_first() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        for (id, ts) in [("ed25519:late", 20_i64), ("ed25519:early", 10)] {
            sqlx::query("INSERT INTO matrix_old_signing_keys VALUES ($1, 'cHVi', $2)")
                .bind(id)
                .bind(ts)
                .execute(pool)
                .await
                .map(drop)
                .expect("insert");
        }
        let keys = old_signing_keys(pool).await.expect("list");
        let ids: Vec<&str> = keys.iter().map(|k| k.key_id.as_str()).collect();
        assert_eq!(ids, ["ed25519:early", "ed25519:late"], "by expired_ts");
        assert_eq!(keys.first().map(|k| k.expired_ts), Some(10), "the ts");
    }
}
