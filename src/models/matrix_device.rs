//! The `matrix_devices` table: one row per signed-in Matrix client.
//!
//! Encryption keys, to-device messages and receipts attach to a device, and
//! every access token used on the Matrix API belongs to exactly one device:
//! the token is a row of `oauth_tokens`, referenced by `oauth_token_id`
//! (unique, set to `NULL` when the token is deleted). Shape follows Synapse's
//! `devices` table (`synapse/storage/databases/main/devices.py`).
//!
//! [`upsert`] creates or renames a device, [`rename`] only renames an
//! existing one, [`bind_token`] points it at a
//! token, [`get`], [`list_for_user`] and [`by_token`] read, [`delete`]
//! removes it and returns the token for the caller to revoke, and
//! [`touch_last_seen`] records activity at most once a minute.

use std::time::Duration;

use chrono::{DateTime, Utc};
use rand::Rng as _;
use sqlx::{Executor, PgConnection, PgPool, Postgres};
use uuid::Uuid;

use crate::error::AppResult;

/// Characters in a generated device id.
const DEVICE_ID_LEN: usize = 10;

/// The radix of the `A-Z0-9` alphabet generated device ids draw from.
const DEVICE_ID_RADIX: u32 = 36;

/// The shortest gap between two [`touch_last_seen`] writes for one device.
pub const LAST_SEEN_INTERVAL: Duration = Duration::from_mins(1);

/// [`get`]: one account's device by id.
const GET_SQL: &str = "SELECT user_id, device_id, display_name, oauth_token_id, last_seen_ts,
     last_seen_ip, last_seen_user_agent, inserted_at
  FROM matrix_devices WHERE user_id = $1 AND device_id = $2";

/// [`list_for_user`]: an account's devices, oldest first.
const LIST_SQL: &str = "SELECT user_id, device_id, display_name, oauth_token_id, last_seen_ts,
     last_seen_ip, last_seen_user_agent, inserted_at
  FROM matrix_devices WHERE user_id = $1
  ORDER BY inserted_at, device_id";

/// [`by_token`]: the device bound to a token.
const BY_TOKEN_SQL: &str = "SELECT user_id, device_id, display_name, oauth_token_id, last_seen_ts,
     last_seen_ip, last_seen_user_agent, inserted_at
  FROM matrix_devices WHERE oauth_token_id = $1";

/// [`upsert`]: creates the device, or keeps it and applies a new display name.
///
/// A `NULL` display name leaves the stored one alone.
const UPSERT_SQL: &str = "INSERT INTO matrix_devices (user_id, device_id, display_name)
     VALUES ($1, $2, $3)
ON CONFLICT (user_id, device_id) DO UPDATE
        SET display_name = COALESCE(EXCLUDED.display_name, matrix_devices.display_name)
  RETURNING user_id, device_id, display_name, oauth_token_id, last_seen_ts,
     last_seen_ip, last_seen_user_agent, inserted_at";

/// [`bind_token`]: takes the token off whichever other device holds it.
const UNBIND_OTHERS_SQL: &str = "UPDATE matrix_devices SET oauth_token_id = NULL
  WHERE oauth_token_id = $3 AND NOT (user_id = $1 AND device_id = $2)";

/// [`bind_token`]: points the device at the token, replacing an older one.
const BIND_SQL: &str = "UPDATE matrix_devices SET oauth_token_id = $3
  WHERE user_id = $1 AND device_id = $2";

/// [`rename`]: sets the display name of an existing device.
const RENAME_SQL: &str = "UPDATE matrix_devices SET display_name = $3
  WHERE user_id = $1 AND device_id = $2";

/// [`delete`]: removes the device and returns the token it held.
const DELETE_SQL: &str = "DELETE FROM matrix_devices
  WHERE user_id = $1 AND device_id = $2
  RETURNING oauth_token_id";

/// [`touch_last_seen`]: writes the activity unless the last write is recent.
///
/// `$6` is the newest `last_seen_ts` that still allows a write.
const TOUCH_SQL: &str = "UPDATE matrix_devices
     SET last_seen_ts = $3, last_seen_ip = $4, last_seen_user_agent = $5
   WHERE user_id = $1 AND device_id = $2
     AND (last_seen_ts IS NULL OR last_seen_ts <= $6)";

/// One row of `matrix_devices`: a signed-in Matrix client.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct MatrixDevice {
    /// The account the device belongs to.
    pub user_id: Uuid,
    /// The device id; unique within the account.
    pub device_id: String,
    /// The name the user gave the device, if any.
    pub display_name: Option<String>,
    /// The OAuth token the device signs in with; `None` once it is revoked.
    pub oauth_token_id: Option<Uuid>,
    /// When the device was last seen; `None` before its first request.
    pub last_seen_ts: Option<DateTime<Utc>>,
    /// The address of the device's last request.
    pub last_seen_ip: Option<String>,
    /// The `User-Agent` of the device's last request.
    pub last_seen_user_agent: Option<String>,
    /// When the row was first written.
    pub inserted_at: DateTime<Utc>,
}

/// What [`delete`] found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    /// The account had no such device.
    Missing,
    /// The device was removed; `token_id` is the token it held, for the caller to revoke.
    Deleted {
        /// The token the device was bound to, or `None` when it had none.
        token_id: Option<Uuid>,
    },
}

/// A fresh device id: ten characters from `A-Z` and `0-9`.
#[must_use]
pub fn generate_device_id() -> String {
    let mut rng = rand::rngs::OsRng;
    (0..DEVICE_ID_LEN)
        .filter_map(|_| {
            char::from_digit(rng.gen_range(0..DEVICE_ID_RADIX), DEVICE_ID_RADIX)
                .map(|digit| digit.to_ascii_uppercase())
        })
        .collect()
}

/// Creates the device, or returns the existing one with a new `display_name`.
///
/// A `None` display name keeps the stored one. The token binding and the
/// last-seen columns of an existing device are left alone.
///
/// # Errors
///
/// A `user_id` that names no `users` row fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn upsert<'e, E>(
    executor: E,
    user_id: Uuid,
    device_id: &str,
    display_name: Option<&str>,
) -> AppResult<MatrixDevice>
where
    E: Executor<'e, Database = Postgres>,
{
    let device = sqlx::query_as::<_, MatrixDevice>(UPSERT_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(display_name)
        .fetch_one(executor)
        .await?;
    Ok(device)
}

/// Sets the display name of the account's device, returning whether the device exists.
///
/// Unlike [`upsert`] this never creates a device.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn rename<'e, E>(
    executor: E,
    user_id: Uuid,
    device_id: &str,
    display_name: &str,
) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let renamed = sqlx::query(RENAME_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(display_name)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(renamed > 0)
}

/// Binds `token_id` to the device, moving the binding off any older token.
///
/// The device's previous token is replaced, and another device that held
/// `token_id` loses it, so a token is never bound twice. Returns whether the
/// device exists; when it does not, nothing changes.
///
/// # Errors
///
/// A `token_id` that names no token fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn bind_token(
    pool: &PgPool,
    user_id: Uuid,
    device_id: &str,
    token_id: Uuid,
) -> AppResult<bool> {
    let mut tx = pool.begin().await?;
    let bound = bind_token_on(&mut tx, user_id, device_id, token_id).await?;
    if bound {
        tx.commit().await?;
    } else {
        tx.rollback().await?;
    }
    Ok(bound)
}

/// [`bind_token`] on the caller's connection, for a caller that already runs
/// a transaction and whose token is not committed yet.
///
/// Both statements run on `conn`; the caller commits or rolls back.
///
/// # Errors
///
/// A `token_id` that names no token fails the foreign key; any database
/// failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn bind_token_on(
    conn: &mut PgConnection,
    user_id: Uuid,
    device_id: &str,
    token_id: Uuid,
) -> AppResult<bool> {
    let freed = sqlx::query(UNBIND_OTHERS_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(token_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    let bound = sqlx::query(BIND_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(token_id)
        .execute(&mut *conn)
        .await?
        .rows_affected();
    debug_assert!(freed <= 1, "the token column is unique");
    Ok(bound > 0)
}

/// The account's device `device_id`, or `None` when it has none.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn get<'e, E>(
    executor: E,
    user_id: Uuid,
    device_id: &str,
) -> AppResult<Option<MatrixDevice>>
where
    E: Executor<'e, Database = Postgres>,
{
    let device = sqlx::query_as::<_, MatrixDevice>(GET_SQL)
        .bind(user_id)
        .bind(device_id)
        .fetch_optional(executor)
        .await?;
    Ok(device)
}

/// Every device of the account, oldest first (ties by device id).
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn list_for_user<'e, E>(executor: E, user_id: Uuid) -> AppResult<Vec<MatrixDevice>>
where
    E: Executor<'e, Database = Postgres>,
{
    let devices = sqlx::query_as::<_, MatrixDevice>(LIST_SQL)
        .bind(user_id)
        .fetch_all(executor)
        .await?;
    Ok(devices)
}

/// The device bound to the OAuth token `token_id`, or `None` when none is.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn by_token<'e, E>(executor: E, token_id: Uuid) -> AppResult<Option<MatrixDevice>>
where
    E: Executor<'e, Database = Postgres>,
{
    let device = sqlx::query_as::<_, MatrixDevice>(BY_TOKEN_SQL)
        .bind(token_id)
        .fetch_optional(executor)
        .await?;
    Ok(device)
}

/// Deletes the device and reports the token it held.
///
/// The token itself is not touched: the caller revokes it.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete<'e, E>(executor: E, user_id: Uuid, device_id: &str) -> AppResult<DeleteOutcome>
where
    E: Executor<'e, Database = Postgres>,
{
    let removed = sqlx::query_scalar::<_, Option<Uuid>>(DELETE_SQL)
        .bind(user_id)
        .bind(device_id)
        .fetch_optional(executor)
        .await?;
    Ok(
        removed.map_or(DeleteOutcome::Missing, |token_id| DeleteOutcome::Deleted {
            token_id,
        }),
    )
}

/// Deletes every device of the account and reports how many went.
///
/// The tokens they held are not touched: the caller revokes them.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete_all_for_user<'e, E>(executor: E, user_id: Uuid) -> AppResult<u64>
where
    E: Executor<'e, Database = Postgres>,
{
    let removed = sqlx::query("DELETE FROM matrix_devices WHERE user_id = $1")
        .bind(user_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(removed)
}

/// Deletes every device of the account but `keep_device_id` and reports how many went.
///
/// The tokens they held are not touched: the caller revokes them.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete_all_for_user_except<'e, E>(
    executor: E,
    user_id: Uuid,
    keep_device_id: &str,
) -> AppResult<u64>
where
    E: Executor<'e, Database = Postgres>,
{
    let removed = sqlx::query("DELETE FROM matrix_devices WHERE user_id = $1 AND device_id <> $2")
        .bind(user_id)
        .bind(keep_device_id)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(removed)
}

/// What a request told us about the device, for [`touch_last_seen`].
#[derive(Clone, Copy, Debug)]
pub struct Seen<'a> {
    /// The address the request came from.
    pub ip: Option<&'a str>,
    /// The request's `User-Agent`.
    pub user_agent: Option<&'a str>,
    /// The time of the request, from the caller's clock.
    pub now: DateTime<Utc>,
}

/// Records that the device was seen, at most once a [`LAST_SEEN_INTERVAL`].
///
/// Returns whether it wrote: `false` when the device is unknown or its last
/// write is less than a minute before `seen.now`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn touch_last_seen<'e, E>(
    executor: E,
    user_id: Uuid,
    device_id: &str,
    seen: &Seen<'_>,
) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let interval = chrono::Duration::from_std(LAST_SEEN_INTERVAL).unwrap_or_default();
    let newest_allowed = seen.now - interval;
    let written = sqlx::query(TOUCH_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(seen.now)
        .bind(seen.ip)
        .bind(seen.user_agent)
        .bind(newest_allowed)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(written == 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        models::{
            oauth_app::{NewOauthApp, create as create_app},
            oauth_token::{NewToken, create_token},
        },
        test_fixtures::local_user,
    };

    /// Issues a token for `user_id` under a fresh app and returns its id.
    async fn token_for(pool: &PgPool, user_id: Uuid, app_name: &str) -> Uuid {
        let app = create_app(
            pool,
            &NewOauthApp {
                client_name: app_name.to_owned(),
                redirect_uris: "https://client.example/callback".to_owned(),
                scopes: "read".to_owned(),
                website: None,
                user_id: None,
            },
        )
        .await
        .expect("app");
        create_token(
            pool,
            &NewToken {
                user_id: Some(user_id),
                app_id: app.id,
                scopes: "read".to_owned(),
                ttl: None,
            },
        )
        .await
        .expect("token")
        .id
    }

    /// Generated ids are ten characters of `A-Z0-9`.
    #[test]
    fn generated_device_ids_have_the_matrix_shape() {
        for _ in 0..50 {
            let id = generate_device_id();
            assert_eq!(id.len(), 10, "length of {id}");
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()),
                "alphabet of {id}"
            );
        }
        assert_ne!(generate_device_id(), generate_device_id(), "ids vary");
    }

    /// A second upsert keeps one row, renames only when given a name.
    #[tokio::test]
    async fn upsert_twice_keeps_one_device() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_dev_upsert").await;

        let first = upsert(db.pool(), user.id, "ABC", Some("Phone")).await;
        let kept = upsert(db.pool(), user.id, "ABC", None).await;
        let renamed = upsert(db.pool(), user.id, "ABC", Some("Laptop")).await;
        let all = list_for_user(db.pool(), user.id).await;

        let first = first.expect("first");
        assert_eq!(first.display_name.as_deref(), Some("Phone"), "named");
        assert_eq!(first.oauth_token_id, None, "unbound");
        assert_eq!(first.last_seen_ts, None, "never seen");
        assert_eq!(
            kept.expect("kept").display_name.as_deref(),
            Some("Phone"),
            "None keeps the name"
        );
        assert_eq!(
            renamed.expect("renamed").display_name.as_deref(),
            Some("Laptop"),
            "a new name applies"
        );
        assert_eq!(all.expect("list").len(), 1, "one row");
    }

    /// Rebinding replaces the older token and `by_token` follows the move.
    #[tokio::test]
    async fn a_token_rebinds() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_dev_bind").await;
        let old = token_for(db.pool(), user.id, "old").await;
        let new = token_for(db.pool(), user.id, "new").await;
        let _a = upsert(db.pool(), user.id, "AAA", None).await.expect("a");
        let _b = upsert(db.pool(), user.id, "BBB", None).await.expect("b");

        let first = bind_token(db.pool(), user.id, "AAA", old).await;
        let second = bind_token(db.pool(), user.id, "AAA", new).await;
        let stolen = bind_token(db.pool(), user.id, "BBB", new).await;
        let missing = bind_token(db.pool(), user.id, "NOPE", old).await;

        assert!(first.expect("bind"), "first bind");
        assert!(second.expect("rebind"), "rebind");
        assert!(stolen.expect("steal"), "moved to another device");
        assert!(!missing.expect("missing"), "unknown device");
        let by_old = by_token(db.pool(), old).await.expect("by old");
        assert_eq!(by_old, None, "the old token binds nothing");
        let by_new = by_token(db.pool(), new).await.expect("by new");
        assert_eq!(by_new.expect("device").device_id, "BBB", "new token on B");
        let a = get(db.pool(), user.id, "AAA").await.expect("get");
        assert_eq!(a.expect("a").oauth_token_id, None, "A lost its token");
    }

    /// Delete returns the bound token; an unbound or unknown device says so.
    #[tokio::test]
    async fn delete_returns_the_token() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_dev_delete").await;
        let token = token_for(db.pool(), user.id, "app").await;
        let _bound = upsert(db.pool(), user.id, "BOUND", None).await.expect("up");
        let _free = upsert(db.pool(), user.id, "FREE", None).await.expect("up");
        let linked = bind_token(db.pool(), user.id, "BOUND", token).await;

        let bound = delete(db.pool(), user.id, "BOUND").await;
        let free = delete(db.pool(), user.id, "FREE").await;
        let gone = delete(db.pool(), user.id, "BOUND").await;

        assert!(linked.expect("bind"), "bound");
        assert_eq!(
            bound.expect("delete"),
            DeleteOutcome::Deleted {
                token_id: Some(token)
            }
        );
        assert_eq!(
            free.expect("delete"),
            DeleteOutcome::Deleted { token_id: None }
        );
        assert_eq!(gone.expect("delete"), DeleteOutcome::Missing);
        let after = get(db.pool(), user.id, "BOUND").await.expect("get");
        assert_eq!(after, None, "the row is gone");
    }

    /// `delete_all_for_user` removes the account's devices and no one else's.
    #[tokio::test]
    async fn delete_all_removes_only_the_accounts_devices() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let mine = local_user(db.pool(), "matrix_dev_all_mine").await;
        let theirs = local_user(db.pool(), "matrix_dev_all_theirs").await;
        for device in ["ONE", "TWO"] {
            let _row = upsert(db.pool(), mine.id, device, None).await.expect("up");
        }
        let _other = upsert(db.pool(), theirs.id, "ONE", None).await.expect("up");

        let removed = delete_all_for_user(db.pool(), mine.id).await.expect("del");

        assert_eq!(removed, 2, "both devices went");
        let left = list_for_user(db.pool(), mine.id).await.expect("list");
        assert!(left.is_empty(), "none left");
        let kept = list_for_user(db.pool(), theirs.id).await.expect("list");
        assert_eq!(kept.len(), 1, "the other account keeps its device");
    }

    /// `delete_all_for_user_except` spares the named device and everyone else's.
    #[tokio::test]
    async fn delete_all_except_keeps_one_device() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let mine = local_user(db.pool(), "matrix_dev_except_mine").await;
        let theirs = local_user(db.pool(), "matrix_dev_except_theirs").await;
        for device in ["KEEP", "TWO", "THREE"] {
            let _row = upsert(db.pool(), mine.id, device, None).await.expect("up");
        }
        let _other = upsert(db.pool(), theirs.id, "TWO", None).await.expect("up");

        let removed = delete_all_for_user_except(db.pool(), mine.id, "KEEP")
            .await
            .expect("del");

        assert_eq!(removed, 2, "the other two went");
        let left = list_for_user(db.pool(), mine.id).await.expect("list");
        let ids: Vec<&str> = left.iter().map(|d| d.device_id.as_str()).collect();
        assert_eq!(ids, ["KEEP"], "only the kept device is left");
        let kept = list_for_user(db.pool(), theirs.id).await.expect("list");
        assert_eq!(kept.len(), 1, "the other account keeps its device");
    }

    /// Devices list oldest first, and only the account's own.
    #[tokio::test]
    async fn list_is_oldest_first_and_per_account() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_dev_list").await;
        let other = local_user(db.pool(), "matrix_dev_list_other").await;
        for id in ["ZED", "MID", "ALPHA"] {
            let _row = upsert(db.pool(), user.id, id, None).await.expect("up");
        }
        let _foreign = upsert(db.pool(), other.id, "OTHER", None)
            .await
            .expect("up");

        let listed = list_for_user(db.pool(), user.id).await.expect("list");

        let ids: Vec<&str> = listed.iter().map(|d| d.device_id.as_str()).collect();
        assert_eq!(ids, ["ZED", "MID", "ALPHA"], "insertion order");
    }

    /// Last-seen writes at most once a minute, by the injected time.
    #[tokio::test]
    async fn last_seen_is_throttled_to_once_a_minute() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_dev_seen").await;
        let _row = upsert(db.pool(), user.id, "DEV", None).await.expect("up");
        let start = Utc::now();
        let at = |secs: i64, ip: &'static str| Seen {
            ip: Some(ip),
            user_agent: Some("Element"),
            now: start + chrono::Duration::seconds(secs),
        };

        let first = touch_last_seen(db.pool(), user.id, "DEV", &at(0, "10.0.0.1")).await;
        let soon = touch_last_seen(db.pool(), user.id, "DEV", &at(59, "10.0.0.2")).await;
        let later = touch_last_seen(db.pool(), user.id, "DEV", &at(60, "10.0.0.3")).await;
        let unknown = touch_last_seen(db.pool(), user.id, "NOPE", &at(120, "10.0.0.4")).await;

        assert!(first.expect("touch"), "first sighting writes");
        assert!(!soon.expect("touch"), "within a minute is skipped");
        assert!(later.expect("touch"), "a minute later writes");
        assert!(!unknown.expect("touch"), "unknown device");
        let row = get(db.pool(), user.id, "DEV")
            .await
            .expect("get")
            .expect("row");
        assert_eq!(row.last_seen_ip.as_deref(), Some("10.0.0.3"), "ip");
        assert_eq!(row.last_seen_user_agent.as_deref(), Some("Element"), "ua");
        let stamp = row.last_seen_ts.expect("stamped");
        assert_eq!(
            stamp.timestamp_micros(),
            (start + chrono::Duration::seconds(60)).timestamp_micros(),
            "the injected time is stored"
        );
    }

    /// Deleting the user removes its devices; deleting a token unbinds.
    #[tokio::test]
    async fn cascades_and_unbinds() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_dev_cascade").await;
        let token = token_for(db.pool(), user.id, "app").await;
        let _row = upsert(db.pool(), user.id, "DEV", None).await.expect("up");
        let linked = bind_token(db.pool(), user.id, "DEV", token).await;
        let revoked = sqlx::query("DELETE FROM oauth_tokens WHERE id = $1")
            .bind(token)
            .execute(db.pool())
            .await
            .expect("revoke")
            .rows_affected();

        let unbound = get(db.pool(), user.id, "DEV").await.expect("get");

        assert!(linked.expect("bind"), "bound");
        assert_eq!(revoked, 1, "token deleted");
        assert_eq!(unbound.expect("kept").oauth_token_id, None, "SET NULL");
        let removed = sqlx::query("DELETE FROM users WHERE id = $1")
            .bind(user.id)
            .execute(db.pool())
            .await
            .expect("delete user")
            .rows_affected();
        let after = list_for_user(db.pool(), user.id).await.expect("list");
        assert_eq!(removed, 1, "user deleted");
        assert!(after.is_empty(), "devices went with the user");
    }
}
