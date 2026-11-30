//! The stored keys of a device: device keys, one-time keys and fallback keys.
//!
//! The write functions take a connection so [`super::upload`] can run them in
//! one transaction. [`one_time_key_counts`] and [`unused_fallback_key_types`]
//! are what `/sync` reports to the device.

use std::collections::BTreeMap;

use axum::http::StatusCode;
use serde_json::Value;
use sqlx::{Executor, PgConnection, Postgres};
use uuid::Uuid;

use crate::{
    error::{AppError, AppResult},
    matrix::error::MatrixError,
};

/// [`store_device_keys`]: stores the keys unless the device already has some.
const INSERT_DEVICE_KEYS_SQL: &str = "INSERT INTO matrix_device_keys (user_id, device_id, key_json)
     VALUES ($1, $2, $3)
ON CONFLICT (user_id, device_id) DO NOTHING";

/// [`store_device_keys`]: the stored keys, locked against a concurrent upload.
const SELECT_DEVICE_KEYS_SQL: &str = "SELECT key_json FROM matrix_device_keys
  WHERE user_id = $1 AND device_id = $2 FOR UPDATE";

/// [`store_device_keys`]: replaces the stored keys.
const UPDATE_DEVICE_KEYS_SQL: &str = "UPDATE matrix_device_keys SET key_json = $3
  WHERE user_id = $1 AND device_id = $2";

/// [`store_one_time_key`]: stores the key unless its id is taken.
const INSERT_ONE_TIME_KEY_SQL: &str = "INSERT INTO matrix_one_time_keys
     (user_id, device_id, algorithm, key_id, key_json)
     VALUES ($1, $2, $3, $4, $5)
ON CONFLICT (user_id, device_id, algorithm, key_id) DO NOTHING";

/// [`store_one_time_key`]: the key already stored under the id.
const SELECT_ONE_TIME_KEY_SQL: &str = "SELECT key_json FROM matrix_one_time_keys
  WHERE user_id = $1 AND device_id = $2 AND algorithm = $3 AND key_id = $4";

/// [`replace_fallback_key`]: sets the algorithm's fallback key, unused.
const UPSERT_FALLBACK_KEY_SQL: &str = "INSERT INTO matrix_fallback_keys
     (user_id, device_id, algorithm, key_id, key_json, used)
     VALUES ($1, $2, $3, $4, $5, false)
ON CONFLICT (user_id, device_id, algorithm) DO UPDATE
        SET key_id = EXCLUDED.key_id, key_json = EXCLUDED.key_json, used = false";

/// [`one_time_key_counts`]: unclaimed keys per algorithm.
const COUNT_ONE_TIME_KEYS_SQL: &str = "SELECT algorithm, COUNT(*) FROM matrix_one_time_keys
  WHERE user_id = $1 AND device_id = $2 GROUP BY algorithm";

/// [`unused_fallback_key_types`]: algorithms whose fallback key is unused.
const UNUSED_FALLBACK_SQL: &str = "SELECT algorithm FROM matrix_fallback_keys
  WHERE user_id = $1 AND device_id = $2 AND NOT used ORDER BY algorithm";

/// What storing a device's keys did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceKeysChange {
    /// The device had no keys; these are its first.
    Stored,
    /// The device had different keys; these replaced them.
    Replaced,
    /// The device already had exactly these keys.
    Unchanged,
}

impl DeviceKeysChange {
    /// Whether the account's device list changed.
    #[must_use]
    pub const fn changed(self) -> bool {
        !matches!(self, Self::Unchanged)
    }
}

/// A database failure in the shape a handler answers with.
pub(super) fn db_error(err: sqlx::Error) -> MatrixError {
    MatrixError::from(AppError::from(err))
}

/// Strips what the server, not the device, owns, so two uploads compare fairly.
fn comparable(keys: &Value) -> Value {
    let mut keys = keys.clone();
    if let Some(object) = keys.as_object_mut() {
        let _removed = object.remove("unsigned");
    }
    keys
}

/// Stores `keys` as the device keys of the device.
///
/// A first upload is stored, an identical one changes nothing, and a different
/// one replaces the stored keys; the result says which. `unsigned` is never
/// stored or compared.
///
/// # Errors
///
/// A device that does not exist fails the foreign key; any database failure
/// arrives as a 500 `M_UNKNOWN`.
pub async fn store_device_keys(
    conn: &mut PgConnection,
    user_id: Uuid,
    device_id: &str,
    keys: &Value,
) -> Result<DeviceKeysChange, MatrixError> {
    let keys = comparable(keys);
    let inserted = sqlx::query(INSERT_DEVICE_KEYS_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(&keys)
        .execute(&mut *conn)
        .await
        .map_err(db_error)?
        .rows_affected();
    if inserted > 0 {
        return Ok(DeviceKeysChange::Stored);
    }
    let (stored,): (Value,) = sqlx::query_as(SELECT_DEVICE_KEYS_SQL)
        .bind(user_id)
        .bind(device_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(db_error)?;
    if stored == keys {
        return Ok(DeviceKeysChange::Unchanged);
    }
    sqlx::query(UPDATE_DEVICE_KEYS_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(&keys)
        .execute(&mut *conn)
        .await
        .map(drop)
        .map_err(db_error)?;
    Ok(DeviceKeysChange::Replaced)
}

/// Adds the one-time key `algorithm:key_id` to the device's pool.
///
/// Uploading a key again with the content it already has changes nothing.
///
/// # Errors
///
/// The id already stored with different content is a 400 `M_UNKNOWN`, as in
/// Synapse; any database failure arrives as a 500 `M_UNKNOWN`.
pub async fn store_one_time_key(
    conn: &mut PgConnection,
    user_id: Uuid,
    device_id: &str,
    full_id: (&str, &str),
    key: &Value,
) -> Result<(), MatrixError> {
    let (algorithm, key_id) = full_id;
    let inserted = sqlx::query(INSERT_ONE_TIME_KEY_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(algorithm)
        .bind(key_id)
        .bind(key)
        .execute(&mut *conn)
        .await
        .map_err(db_error)?
        .rows_affected();
    if inserted > 0 {
        return Ok(());
    }
    let (stored,): (Value,) = sqlx::query_as(SELECT_ONE_TIME_KEY_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(algorithm)
        .bind(key_id)
        .fetch_one(&mut *conn)
        .await
        .map_err(db_error)?;
    if stored == *key {
        return Ok(());
    }
    Err(MatrixError::new(
        StatusCode::BAD_REQUEST,
        "M_UNKNOWN",
        &format!("One time key {algorithm}:{key_id} already exists with different content"),
    ))
}

/// Makes `algorithm:key_id` the device's fallback key for `algorithm`, unused.
///
/// # Errors
///
/// Any database failure arrives as a 500 `M_UNKNOWN`.
pub async fn replace_fallback_key(
    conn: &mut PgConnection,
    user_id: Uuid,
    device_id: &str,
    full_id: (&str, &str),
    key: &Value,
) -> Result<(), MatrixError> {
    let (algorithm, key_id) = full_id;
    sqlx::query(UPSERT_FALLBACK_KEY_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(algorithm)
        .bind(key_id)
        .bind(key)
        .execute(&mut *conn)
        .await
        .map(drop)
        .map_err(db_error)
}

/// The unclaimed one-time keys of the device, counted per algorithm.
///
/// An algorithm with none left is absent from the map.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
pub async fn one_time_key_counts<'e, E>(
    executor: E,
    user_id: Uuid,
    device_id: &str,
) -> AppResult<BTreeMap<String, i64>>
where
    E: Executor<'e, Database = Postgres>,
{
    let rows: Vec<(String, i64)> = sqlx::query_as(COUNT_ONE_TIME_KEYS_SQL)
        .bind(user_id)
        .bind(device_id)
        .fetch_all(executor)
        .await?;
    Ok(rows.into_iter().collect())
}

/// The algorithms for which the device has a fallback key nobody has used yet.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`].
pub async fn unused_fallback_key_types<'e, E>(
    executor: E,
    user_id: Uuid,
    device_id: &str,
) -> AppResult<Vec<String>>
where
    E: Executor<'e, Database = Postgres>,
{
    let rows: Vec<(String,)> = sqlx::query_as(UNUSED_FALLBACK_SQL)
        .bind(user_id)
        .bind(device_id)
        .fetch_all(executor)
        .await?;
    Ok(rows.into_iter().map(|(algorithm,)| algorithm).collect())
}
