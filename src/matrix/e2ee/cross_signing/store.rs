//! The SQL over the cross-signing tables.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use super::KeyType;
use crate::matrix::{e2ee::keys::db_error, error::MatrixError};

/// [`lock_user`]: serialises the writers of one user's cross-signing state.
const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock(hashtext($1))";

/// [`user_keys`]: a user's stored keys.
const USER_KEYS_SQL: &str = "SELECT key_type, key_json FROM matrix_cross_signing_keys
  WHERE user_id = $1";

/// [`device_keys`]: the device keys an account's devices uploaded.
const DEVICE_KEYS_SQL: &str = "SELECT device_id, key_json FROM matrix_device_keys
  WHERE user_id = $1";

/// [`keys_of`]: the stored keys of several users.
const KEYS_OF_SQL: &str = "SELECT user_id, key_type, key_json FROM matrix_cross_signing_keys
  WHERE user_id = ANY($1::text[]) ORDER BY user_id, key_type";

/// [`put_key`]: stores or replaces a key and moves its stream position.
const PUT_KEY_SQL: &str = "INSERT INTO matrix_cross_signing_keys (user_id, key_type, key_json)
     VALUES ($1, $2, $3)
ON CONFLICT (user_id, key_type) DO UPDATE
        SET key_json = EXCLUDED.key_json,
            stream_id = nextval('matrix_cross_signing_stream_seq')";

/// [`put_signature`]: stores or replaces one signature.
const PUT_SIGNATURE_SQL: &str = "INSERT INTO matrix_e2e_signatures
     (signer_user, signer_key_id, target_user, target_key_id, signature)
     VALUES ($1, $2, $3, $4, $5)
ON CONFLICT (signer_user, signer_key_id, target_user, target_key_id)
  DO UPDATE SET signature = EXCLUDED.signature";

/// [`forget_signatures`]: drops what a replaced key signed and what signed it.
const FORGET_SIGNATURES_SQL: &str = "DELETE FROM matrix_e2e_signatures
 WHERE (signer_user = $1 AND signer_key_id = $2)
    OR (target_user = $1 AND target_key_id = $3)";

/// [`signatures_on`]: the signatures a viewer may see on the keys of some users.
///
/// A key's own user's signatures are public; of another user's, only the
/// viewer's own (their user-signing key over a master key).
const SIGNATURES_ON_SQL: &str = "SELECT target_user, target_key_id, signer_user, signer_key_id,
       signature
  FROM matrix_e2e_signatures
 WHERE target_user = ANY($1::text[]) AND (signer_user = target_user OR signer_user = $2)
 ORDER BY target_user, target_key_id, signer_user, signer_key_id";

/// [`reset_approved`]: whether a reset is approved at `$2`.
const RESET_APPROVED_SQL: &str = "SELECT EXISTS (
    SELECT 1 FROM matrix_cross_signing_reset_approvals
     WHERE user_id = $1 AND expires_at > $2)";

/// [`consume_reset`]: uses up the approval.
const CONSUME_RESET_SQL: &str =
    "DELETE FROM matrix_cross_signing_reset_approvals WHERE user_id = $1";

/// A stored key: its owner, kind and JSON.
type StoredRow = (String, String, Value);

/// One stored signature, as `/keys/query` merges it into a key.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub(super) struct SignatureRow {
    /// The user whose key was signed.
    pub(super) target_user: String,
    /// The device id or bare cross-signing key id that was signed.
    pub(super) target_key_id: String,
    /// The user who signed.
    pub(super) signer_user: String,
    /// The signing key, `ed25519:ID`.
    pub(super) signer_key_id: String,
    /// The unpadded base64 signature.
    pub(super) signature: String,
}

/// Waits for, then holds until commit, the lock on `user_id`'s cross-signing state.
pub(super) async fn lock_user(conn: &mut PgConnection, user_id: &str) -> Result<(), MatrixError> {
    sqlx::query(LOCK_SQL)
        .bind(user_id)
        .execute(&mut *conn)
        .await
        .map(drop)
        .map_err(db_error)
}

/// The stored cross-signing keys of `user_id`, by kind.
pub(super) async fn user_keys(
    conn: &mut PgConnection,
    user_id: &str,
) -> Result<BTreeMap<KeyType, Value>, MatrixError> {
    let rows: Vec<(String, Value)> = sqlx::query_as(USER_KEYS_SQL)
        .bind(user_id)
        .fetch_all(&mut *conn)
        .await
        .map_err(db_error)?;
    Ok(rows
        .into_iter()
        .filter_map(|(name, key)| KeyType::from_name(&name).map(|kind| (kind, key)))
        .collect())
}

/// The device keys of the account `account`, by device id.
pub(super) async fn device_keys(
    conn: &mut PgConnection,
    account: Uuid,
) -> Result<BTreeMap<String, Value>, MatrixError> {
    let rows: Vec<(String, Value)> = sqlx::query_as(DEVICE_KEYS_SQL)
        .bind(account)
        .fetch_all(&mut *conn)
        .await
        .map_err(db_error)?;
    Ok(rows.into_iter().collect())
}

/// The stored cross-signing keys of each of `users` that has any.
pub(super) async fn keys_of(
    pool: &PgPool,
    users: &[String],
) -> Result<Vec<(String, KeyType, Value)>, MatrixError> {
    let rows: Vec<StoredRow> = sqlx::query_as(KEYS_OF_SQL)
        .bind(users)
        .fetch_all(pool)
        .await
        .map_err(db_error)?;
    Ok(rows
        .into_iter()
        .filter_map(|(user, name, key)| KeyType::from_name(&name).map(|kind| (user, kind, key)))
        .collect())
}

/// Stores `key` as `user_id`'s key of kind `kind`, replacing the one there.
pub(super) async fn put_key(
    conn: &mut PgConnection,
    user_id: &str,
    kind: KeyType,
    key: &Value,
) -> Result<(), MatrixError> {
    sqlx::query(PUT_KEY_SQL)
        .bind(user_id)
        .bind(kind.name())
        .bind(key)
        .execute(&mut *conn)
        .await
        .map(drop)
        .map_err(db_error)
}

/// A signature to store: who made it, and over which key of whom.
#[derive(Clone, Copy, Debug)]
pub(super) struct SignatureRef<'a> {
    /// The signing user.
    pub(super) signer_user: &'a str,
    /// The signing key, `ed25519:ID`.
    pub(super) signer_key_id: &'a str,
    /// The user whose key is signed.
    pub(super) target_user: &'a str,
    /// The device id or bare cross-signing key id that is signed.
    pub(super) target_key_id: &'a str,
}

/// Stores `signature` under `at`, replacing one already there.
pub(super) async fn put_signature(
    conn: &mut PgConnection,
    at: &SignatureRef<'_>,
    signature: &str,
) -> Result<(), MatrixError> {
    sqlx::query(PUT_SIGNATURE_SQL)
        .bind(at.signer_user)
        .bind(at.signer_key_id)
        .bind(at.target_user)
        .bind(at.target_key_id)
        .bind(signature)
        .execute(&mut *conn)
        .await
        .map(drop)
        .map_err(db_error)
}

/// Drops the signatures made by the key `full_id` of `user_id` and those over it.
///
/// `bare_id` is the same key without its `ed25519:` prefix, as a target is stored.
pub(super) async fn forget_signatures(
    conn: &mut PgConnection,
    user_id: &str,
    full_id: &str,
    bare_id: &str,
) -> Result<(), MatrixError> {
    sqlx::query(FORGET_SIGNATURES_SQL)
        .bind(user_id)
        .bind(full_id)
        .bind(bare_id)
        .execute(&mut *conn)
        .await
        .map(drop)
        .map_err(db_error)
}

/// The signatures `viewer` may see over the keys of `users`.
pub(super) async fn signatures_on(
    pool: &PgPool,
    users: &[String],
    viewer: &str,
) -> Result<Vec<SignatureRow>, MatrixError> {
    sqlx::query_as(SIGNATURES_ON_SQL)
        .bind(users)
        .bind(viewer)
        .fetch_all(pool)
        .await
        .map_err(db_error)
}

/// Whether `user_id` may replace its keys without authenticating at `now`.
pub(super) async fn reset_approved(
    conn: &mut PgConnection,
    user_id: &str,
    now: DateTime<Utc>,
) -> Result<bool, MatrixError> {
    sqlx::query_scalar(RESET_APPROVED_SQL)
        .bind(user_id)
        .bind(now)
        .fetch_one(&mut *conn)
        .await
        .map_err(db_error)
}

/// Uses up the reset approval of `user_id`, if it has one.
pub(super) async fn consume_reset(
    conn: &mut PgConnection,
    user_id: &str,
) -> Result<(), MatrixError> {
    sqlx::query(CONSUME_RESET_SQL)
        .bind(user_id)
        .execute(&mut *conn)
        .await
        .map(drop)
        .map_err(db_error)
}
