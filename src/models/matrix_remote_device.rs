//! Cached device lists of users on other servers.
//!
//! `matrix_remote_devices` holds each remote user's devices and their keys,
//! `matrix_remote_cross_signing` their master and self-signing keys, and
//! `matrix_remote_device_stream` how fresh the copy is: the `stream_id` of
//! the last update applied, and whether an update was missed (`stale`).
//! [`replace`] swaps a user's whole copy for a snapshot, [`upsert_device`],
//! [`rename_device`] and [`delete_device`] change one device in place, and
//! [`tracked_among`] says which users share a room with a local user, the
//! ones whose copy is kept.
//!
//! The writes take a connection so a caller can run them in one transaction.

use serde_json::Value;
use sqlx::{FromRow, PgConnection, PgExecutor};

use crate::error::AppResult;

/// [`tracked_among`]: the users of `$1` joined to a room with a local user.
///
/// `$2` is the `:server_name` suffix of local user IDs.
const TRACKED_SQL: &str = "SELECT DISTINCT theirs.user_id
  FROM matrix_memberships theirs
  JOIN matrix_memberships ours ON ours.room_id = theirs.room_id
 WHERE theirs.user_id = ANY($1::text[]) AND theirs.membership = 'join'
   AND ours.membership = 'join'
   AND right(ours.user_id, char_length($2)) = $2
 ORDER BY theirs.user_id";

/// [`stream_row`]: how fresh the copy of one user is.
const STREAM_SQL: &str = "SELECT stream_id, stale FROM matrix_remote_device_stream
 WHERE user_id = $1";

/// [`stream_row_for_update`]: as [`STREAM_SQL`], locking the row.
const STREAM_LOCK_SQL: &str = "SELECT stream_id, stale FROM matrix_remote_device_stream
 WHERE user_id = $1 FOR UPDATE";

/// [`devices`]: the cached devices of one user.
const DEVICES_SQL: &str = "SELECT device_id, keys, display_name FROM matrix_remote_devices
 WHERE user_id = $1 ORDER BY device_id";

/// [`cross_signing_keys`]: the cached cross-signing keys of one user.
const CROSS_SIGNING_SQL: &str = "SELECT key_type, key_json FROM matrix_remote_cross_signing
 WHERE user_id = $1 ORDER BY key_type";

/// [`replace`]: forgets the devices of one user.
const DELETE_DEVICES_SQL: &str = "DELETE FROM matrix_remote_devices WHERE user_id = $1";

/// [`replace`]: forgets the cross-signing keys of one user.
const DELETE_CROSS_SIGNING_SQL: &str = "DELETE FROM matrix_remote_cross_signing
 WHERE user_id = $1";

/// [`replace`]: stores one cross-signing key.
const INSERT_CROSS_SIGNING_SQL: &str = "INSERT INTO matrix_remote_cross_signing
     (user_id, key_type, key_json) VALUES ($1, $2, $3)
ON CONFLICT (user_id, key_type) DO UPDATE SET key_json = EXCLUDED.key_json";

/// [`upsert_device`]: stores a device, replacing what was cached.
const UPSERT_DEVICE_SQL: &str = "INSERT INTO matrix_remote_devices
     (user_id, device_id, keys, display_name) VALUES ($1, $2, $3, $4)
ON CONFLICT (user_id, device_id) DO UPDATE
        SET keys = EXCLUDED.keys, display_name = EXCLUDED.display_name";

/// [`rename_device`]: changes the display name of a cached device.
const RENAME_DEVICE_SQL: &str = "UPDATE matrix_remote_devices SET display_name = $3
 WHERE user_id = $1 AND device_id = $2";

/// [`delete_device`]: forgets one device.
const DELETE_DEVICE_SQL: &str = "DELETE FROM matrix_remote_devices
 WHERE user_id = $1 AND device_id = $2";

/// [`set_stream`]: records the id last applied and that the copy is current.
const SET_STREAM_SQL: &str = "INSERT INTO matrix_remote_device_stream (user_id, stream_id, stale)
     VALUES ($1, $2, false)
ON CONFLICT (user_id) DO UPDATE SET stream_id = EXCLUDED.stream_id, stale = false";

/// [`mark_stale`]: says an update was missed, keeping the id.
const STALE_SQL: &str = "INSERT INTO matrix_remote_device_stream (user_id, stream_id, stale)
     VALUES ($1, NULL, true)
ON CONFLICT (user_id) DO UPDATE SET stale = true";

/// [`mark_stale_all`]: says an update was missed for each user of `$1`, keeping the ids.
const STALE_ALL_SQL: &str = "INSERT INTO matrix_remote_device_stream (user_id, stream_id, stale)
     SELECT member, NULL, true FROM unnest($1::text[]) AS tracked(member)
ON CONFLICT (user_id) DO UPDATE SET stale = true";

/// [`tracked_elsewhere`]: the users of `$1` joined to a room other than `$3` with a local user.
///
/// `$2` is the `:server_name` suffix of local user IDs.
const TRACKED_ELSEWHERE_SQL: &str = "SELECT DISTINCT theirs.user_id
  FROM matrix_memberships theirs
  JOIN matrix_memberships ours ON ours.room_id = theirs.room_id
 WHERE theirs.user_id = ANY($1::text[]) AND theirs.membership = 'join'
   AND ours.membership = 'join'
   AND right(ours.user_id, char_length($2)) = $2
   AND theirs.room_id <> $3
 ORDER BY theirs.user_id";

/// How fresh the cached copy of a user is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, FromRow)]
pub struct StreamRow {
    /// The id of the last update applied; `None` when the copy came from a
    /// snapshot that carries none.
    pub stream_id: Option<i64>,
    /// Whether an update was missed, so the copy must not be served.
    pub stale: bool,
}

/// A cached device.
#[derive(Clone, Debug, PartialEq, Eq, FromRow)]
pub struct CachedDevice {
    /// The device's ID.
    pub device_id: String,
    /// The device's `device_keys` object.
    pub keys: Value,
    /// The device's display name, when it has one.
    pub display_name: Option<String>,
}

/// A user's whole copy, to store with [`replace`].
#[derive(Clone, Copy, Debug)]
pub struct Snapshot<'a> {
    /// The id the snapshot is current as of, when its server said.
    pub stream_id: Option<i64>,
    /// Every device of the user.
    pub devices: &'a [CachedDevice],
    /// The user's master key, if they have one.
    pub master: Option<&'a Value>,
    /// The user's self-signing key, if they have one.
    pub self_signing: Option<&'a Value>,
}

/// The users among `users` who share a joined room with a local user.
///
/// `local_suffix` is `:` and the server name, which every local user ID ends
/// with.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn tracked_among<'e, E: PgExecutor<'e>>(
    executor: E,
    users: &[String],
    local_suffix: &str,
) -> AppResult<Vec<String>> {
    let tracked = sqlx::query_scalar::<_, String>(TRACKED_SQL)
        .bind(users)
        .bind(local_suffix)
        .fetch_all(executor)
        .await?;
    Ok(tracked)
}

/// The users among `users` who share a joined room other than `room_id` with a local user.
///
/// These were tracked before a join of `room_id` made a room they share with
/// a local user. `local_suffix` is as for [`tracked_among`].
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn tracked_elsewhere<'e, E: PgExecutor<'e>>(
    executor: E,
    users: &[String],
    local_suffix: &str,
    room_id: &str,
) -> AppResult<Vec<String>> {
    let tracked = sqlx::query_scalar::<_, String>(TRACKED_ELSEWHERE_SQL)
        .bind(users)
        .bind(local_suffix)
        .bind(room_id)
        .fetch_all(executor)
        .await?;
    Ok(tracked)
}

/// Records that updates of each of `users` were missed, so their copies are not served.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn mark_stale_all<'e, E: PgExecutor<'e>>(executor: E, users: &[String]) -> AppResult<()> {
    sqlx::query(STALE_ALL_SQL)
        .bind(users)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// How fresh the copy of `user_id` is; `None` when nothing is cached.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn stream_row<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
) -> AppResult<Option<StreamRow>> {
    let row = sqlx::query_as::<_, StreamRow>(STREAM_SQL)
        .bind(user_id)
        .fetch_optional(executor)
        .await?;
    Ok(row)
}

/// As [`stream_row`], locking the row until the transaction ends.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn stream_row_for_update(
    conn: &mut PgConnection,
    user_id: &str,
) -> AppResult<Option<StreamRow>> {
    let row = sqlx::query_as::<_, StreamRow>(STREAM_LOCK_SQL)
        .bind(user_id)
        .fetch_optional(conn)
        .await?;
    Ok(row)
}

/// The cached devices of `user_id`, sorted by device ID.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn devices<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
) -> AppResult<Vec<CachedDevice>> {
    let rows = sqlx::query_as::<_, CachedDevice>(DEVICES_SQL)
        .bind(user_id)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// The cached cross-signing keys of `user_id` as `(key_type, key)` pairs.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn cross_signing_keys<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
) -> AppResult<Vec<(String, Value)>> {
    let rows = sqlx::query_as::<_, (String, Value)>(CROSS_SIGNING_SQL)
        .bind(user_id)
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// Stores one cross-signing key of `user_id`, replacing the one cached for `key_type`.
///
/// `key_type` is `master` or `self_signing`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert_cross_signing(
    conn: &mut PgConnection,
    user_id: &str,
    key_type: &str,
    key: &Value,
) -> AppResult<()> {
    sqlx::query(INSERT_CROSS_SIGNING_SQL)
        .bind(user_id)
        .bind(key_type)
        .bind(key)
        .execute(conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Replaces everything cached for `user_id` by `snapshot`, which is current.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn replace(
    conn: &mut PgConnection,
    user_id: &str,
    snapshot: &Snapshot<'_>,
) -> AppResult<()> {
    sqlx::query(DELETE_DEVICES_SQL)
        .bind(user_id)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    sqlx::query(DELETE_CROSS_SIGNING_SQL)
        .bind(user_id)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    for device in snapshot.devices {
        upsert_device(
            conn,
            user_id,
            &device.device_id,
            (&device.keys, device.display_name.as_deref()),
        )
        .await?;
    }
    if let Some(key) = snapshot.master {
        insert_cross_signing(conn, user_id, "master", key).await?;
    }
    if let Some(key) = snapshot.self_signing {
        insert_cross_signing(conn, user_id, "self_signing", key).await?;
    }
    sqlx::query(SET_STREAM_SQL)
        .bind(user_id)
        .bind(snapshot.stream_id)
        .execute(conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Stores a device of `user_id`, replacing the copy cached.
///
/// `content` is the device's keys and its display name.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn upsert_device(
    conn: &mut PgConnection,
    user_id: &str,
    device_id: &str,
    content: (&Value, Option<&str>),
) -> AppResult<()> {
    let (keys, display_name) = content;
    sqlx::query(UPSERT_DEVICE_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(keys)
        .bind(display_name)
        .execute(conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Changes the display name of a cached device; a device not cached is left out.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn rename_device(
    conn: &mut PgConnection,
    user_id: &str,
    device_id: &str,
    display_name: Option<&str>,
) -> AppResult<()> {
    sqlx::query(RENAME_DEVICE_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(display_name)
        .execute(conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Forgets one device of `user_id`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete_device(
    conn: &mut PgConnection,
    user_id: &str,
    device_id: &str,
) -> AppResult<()> {
    sqlx::query(DELETE_DEVICE_SQL)
        .bind(user_id)
        .bind(device_id)
        .execute(conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Records that the copy of `user_id` is current as of `stream_id`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn set_stream(conn: &mut PgConnection, user_id: &str, stream_id: i64) -> AppResult<()> {
    sqlx::query(SET_STREAM_SQL)
        .bind(user_id)
        .bind(stream_id)
        .execute(conn)
        .await
        .map(drop)?;
    Ok(())
}

/// Records that an update of `user_id` was missed, so their copy is not served.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn mark_stale<'e, E: PgExecutor<'e>>(executor: E, user_id: &str) -> AppResult<()> {
    sqlx::query(STALE_SQL)
        .bind(user_id)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}
