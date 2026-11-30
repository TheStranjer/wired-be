//! The `matrix_pushers` table: where a Matrix account's notifications go.
//!
//! A pusher is registered by a client (`POST /pushers/set`) and read by the
//! job that sends to push gateways. Rows are keyed by `(user_id, app_id,
//! pushkey)`. Each remembers the device that registered it, and deleting that
//! device deletes the pusher (the foreign key cascades), as does deleting the
//! account. A pusher of kind `email` is stored but nothing sends to it.
//!
//! [`set`] creates or updates a pusher, [`delete`] removes one, and
//! [`list_for_user`] reads an account's pushers.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{Executor, PgPool, Postgres};
use uuid::Uuid;

use crate::error::AppResult;

/// The pusher kind that sends HTTP pokes to a push gateway.
pub const KIND_HTTP: &str = "http";

/// The pusher kind that emails notifications; stored, never sent.
pub const KIND_EMAIL: &str = "email";

/// [`set`]: drops other accounts' pushers with the same app id and pushkey.
const REMOVE_OTHERS_SQL: &str = "DELETE FROM matrix_pushers
  WHERE app_id = $1 AND pushkey = $2 AND user_id <> $3";

/// [`set`]: creates the pusher, or replaces everything but its creation time.
const UPSERT_SQL: &str = "INSERT INTO matrix_pushers
     (user_id, app_id, pushkey, kind, app_display_name, device_display_name,
      profile_tag, lang, data, device_id)
     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10)
ON CONFLICT (user_id, app_id, pushkey) DO UPDATE
        SET kind = EXCLUDED.kind,
            app_display_name = EXCLUDED.app_display_name,
            device_display_name = EXCLUDED.device_display_name,
            profile_tag = EXCLUDED.profile_tag,
            lang = EXCLUDED.lang,
            data = EXCLUDED.data,
            device_id = EXCLUDED.device_id";

/// [`delete`]: one account's pusher.
const DELETE_SQL: &str = "DELETE FROM matrix_pushers
  WHERE user_id = $1 AND app_id = $2 AND pushkey = $3";

/// [`list_for_user`]: an account's pushers, oldest first.
const LIST_SQL: &str = "SELECT user_id, app_id, pushkey, kind, app_display_name,
     device_display_name, profile_tag, lang, data, device_id, inserted_at
  FROM matrix_pushers WHERE user_id = $1
  ORDER BY inserted_at, app_id, pushkey";

/// One row of `matrix_pushers`.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct MatrixPusher {
    /// The account the pusher belongs to.
    pub user_id: Uuid,
    /// The application's reverse-DNS identifier.
    pub app_id: String,
    /// The routing address of the notification.
    pub pushkey: String,
    /// [`KIND_HTTP`] or [`KIND_EMAIL`].
    pub kind: String,
    /// What the user sees as the owning application.
    pub app_display_name: String,
    /// What the user sees as the owning device.
    pub device_display_name: String,
    /// Which set of device-specific push rules the pusher runs.
    pub profile_tag: Option<String>,
    /// The preferred language of notifications.
    pub lang: String,
    /// Data for the pusher implementation; for `http`, holds `url`.
    pub data: Value,
    /// The device that registered the pusher.
    pub device_id: String,
    /// When the row was first written.
    pub inserted_at: DateTime<Utc>,
}

/// A pusher to store with [`set`].
#[derive(Clone, Copy, Debug)]
pub struct NewPusher<'a> {
    /// The application's reverse-DNS identifier.
    pub app_id: &'a str,
    /// The routing address of the notification.
    pub pushkey: &'a str,
    /// [`KIND_HTTP`] or [`KIND_EMAIL`].
    pub kind: &'a str,
    /// What the user sees as the owning application.
    pub app_display_name: &'a str,
    /// What the user sees as the owning device.
    pub device_display_name: &'a str,
    /// Which set of device-specific push rules the pusher runs.
    pub profile_tag: Option<&'a str>,
    /// The preferred language of notifications.
    pub lang: &'a str,
    /// Data for the pusher implementation.
    pub data: &'a Value,
    /// The device registering the pusher.
    pub device_id: &'a str,
}

/// Stores `pusher` for the account, replacing its pusher with that app id and pushkey.
///
/// Unless `append` is set, any other account's pusher with the same app id
/// and pushkey is removed in the same transaction, as the spec requires.
///
/// # Errors
///
/// A `user_id` and device that name no `matrix_devices` row fail the foreign
/// key; any database failure arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn set(
    pool: &PgPool,
    user_id: Uuid,
    pusher: &NewPusher<'_>,
    append: bool,
) -> AppResult<()> {
    let mut tx = pool.begin().await?;
    if !append {
        sqlx::query(REMOVE_OTHERS_SQL)
            .bind(pusher.app_id)
            .bind(pusher.pushkey)
            .bind(user_id)
            .execute(&mut *tx)
            .await
            .map(drop)?;
    }
    sqlx::query(UPSERT_SQL)
        .bind(user_id)
        .bind(pusher.app_id)
        .bind(pusher.pushkey)
        .bind(pusher.kind)
        .bind(pusher.app_display_name)
        .bind(pusher.device_display_name)
        .bind(pusher.profile_tag)
        .bind(pusher.lang)
        .bind(pusher.data)
        .bind(pusher.device_id)
        .execute(&mut *tx)
        .await
        .map(drop)?;
    tx.commit().await?;
    Ok(())
}

/// Deletes the account's pusher with `app_id` and `pushkey`; returns whether there was one.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn delete<'e, E>(
    executor: E,
    user_id: Uuid,
    app_id: &str,
    pushkey: &str,
) -> AppResult<bool>
where
    E: Executor<'e, Database = Postgres>,
{
    let removed = sqlx::query(DELETE_SQL)
        .bind(user_id)
        .bind(app_id)
        .bind(pushkey)
        .execute(executor)
        .await?
        .rows_affected();
    Ok(removed > 0)
}

/// Every pusher of the account, oldest first.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn list_for_user<'e, E>(executor: E, user_id: Uuid) -> AppResult<Vec<MatrixPusher>>
where
    E: Executor<'e, Database = Postgres>,
{
    let pushers = sqlx::query_as::<_, MatrixPusher>(LIST_SQL)
        .bind(user_id)
        .fetch_all(executor)
        .await?;
    Ok(pushers)
}
