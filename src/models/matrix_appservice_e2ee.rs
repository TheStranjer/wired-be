//! What application service transactions read and queue for end-to-end encryption.
//!
//! The rows go into `matrix_appservice_outbox`, which
//! [`matrix_appservice_outbox`](super::matrix_appservice_outbox) sends.

use serde_json::Value;
use sqlx::{PgConnection, PgPool};

use crate::error::AppResult;

/// [`queue_to_device`]: copies the unqueued inbox messages of the service's users.
const QUEUE_TO_DEVICE_SQL: &str = "INSERT INTO matrix_appservice_outbox
       (appservice_id, kind, payload, inbox_stream_id)
SELECT $1, 'to_device',
       inbox.message_json || jsonb_build_object(
           'to_user_id', '@' || account.localpart || ':' || $3::text,
           'to_device_id', inbox.device_id),
       inbox.stream_id
  FROM matrix_device_inbox inbox
  JOIN matrix_accounts account ON account.user_id = inbox.user_id
 WHERE account.appservice_id = $1 AND account.localpart = ANY($2)
 ORDER BY inbox.stream_id
ON CONFLICT (appservice_id, inbox_stream_id) WHERE inbox_stream_id IS NOT NULL DO NOTHING";

/// [`queue_device_lists`]: one row per user.
const QUEUE_DEVICE_LISTS_SQL: &str = "INSERT INTO matrix_appservice_outbox
       (appservice_id, kind, payload)
SELECT $1, 'device_list', jsonb_build_object('user_id', changed.user_id, 'left', $3::boolean)
  FROM unnest($2::text[]) AS changed (user_id)";

/// [`local_room_mates`]: the users of server `$2` in a room with one of `$1`.
const LOCAL_ROOM_MATES_SQL: &str = "SELECT DISTINCT mine.user_id, theirs.user_id
  FROM matrix_memberships mine
  JOIN matrix_memberships theirs ON theirs.room_id = mine.room_id
 WHERE mine.user_id = ANY($1) AND mine.membership = 'join'
   AND theirs.membership = 'join'
   AND substr(theirs.user_id, strpos(theirs.user_id, ':') + 1) = $2";

/// [`joined_before`]: the membership the user's previous member event gave them.
const PREVIOUS_MEMBERSHIP_SQL: &str = "SELECT json -> 'content' ->> 'membership'
  FROM matrix_events
 WHERE room_id = $1 AND \"type\" = 'm.room.member' AND state_key = $2
   AND rejected_reason IS NULL AND NOT soft_failed
   AND stream_ordering < (SELECT stream_ordering FROM matrix_events WHERE event_id = $3)
 ORDER BY stream_ordering DESC
 LIMIT 1";

/// [`key_states`]: every device of the service's users among `$2`.
const KEY_STATES_SQL: &str = "SELECT account.localpart, device.device_id,
       COALESCE((SELECT jsonb_object_agg(pool.algorithm, pool.remaining)
                   FROM (SELECT algorithm, COUNT(*) AS remaining
                           FROM matrix_one_time_keys key
                          WHERE key.user_id = device.user_id
                            AND key.device_id = device.device_id
                          GROUP BY algorithm) pool), '{}'::jsonb) AS one_time,
       ARRAY(SELECT algorithm FROM matrix_fallback_keys fallback
              WHERE fallback.user_id = device.user_id
                AND fallback.device_id = device.device_id AND NOT fallback.used
              ORDER BY algorithm) AS unused_fallback
  FROM matrix_accounts account
  JOIN matrix_devices device ON device.user_id = account.user_id
 WHERE account.appservice_id = $1 AND account.localpart = ANY($2)";

/// What a device of an application service's user has left of its keys.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct KeyState {
    /// The localpart of the device's user.
    pub localpart: String,
    /// The device.
    pub device_id: String,
    /// The unclaimed one-time keys per algorithm, an object.
    pub one_time: Value,
    /// The algorithms whose fallback key is unused.
    pub unused_fallback: Vec<String>,
}

/// Queues the waiting to-device messages of the service's own users among `localparts`.
///
/// Only accounts the service `id` created are read: an ordinary account its
/// namespaces match keeps its messages. A message already queued is skipped.
/// Returns how many were queued.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn queue_to_device(
    conn: &mut PgConnection,
    id: &str,
    localparts: &[String],
    server_name: &str,
) -> AppResult<u64> {
    let queued = sqlx::query(QUEUE_TO_DEVICE_SQL)
        .bind(id)
        .bind(localparts)
        .bind(server_name)
        .execute(conn)
        .await?
        .rows_affected();
    Ok(queued)
}

/// Queues for the service `id` that the device lists of `users` changed, or that they `left`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn queue_device_lists(
    pool: &PgPool,
    id: &str,
    users: &[String],
    left: bool,
) -> AppResult<()> {
    sqlx::query(QUEUE_DEVICE_LISTS_SQL)
        .bind(id)
        .bind(users)
        .bind(left)
        .execute(pool)
        .await
        .map(drop)?;
    Ok(())
}

/// Pairs of one of `users` and a user of `server_name` joined to a room with them.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn local_room_mates(
    pool: &PgPool,
    users: &[String],
    server_name: &str,
) -> AppResult<Vec<(String, String)>> {
    let pairs = sqlx::query_as::<_, (String, String)>(LOCAL_ROOM_MATES_SQL)
        .bind(users)
        .bind(server_name)
        .fetch_all(pool)
        .await?;
    Ok(pairs)
}

/// Whether `user_id` was joined to `room_id` just before the member event `event_id`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn joined_before(
    pool: &PgPool,
    room_id: &str,
    user_id: &str,
    event_id: &str,
) -> AppResult<bool> {
    let previous = sqlx::query_scalar::<_, Option<String>>(PREVIOUS_MEMBERSHIP_SQL)
        .bind(room_id)
        .bind(user_id)
        .bind(event_id)
        .fetch_optional(pool)
        .await?
        .flatten();
    Ok(previous.as_deref() == Some("join"))
}

/// The keys left on each device of the service's own users among `localparts`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn key_states(
    pool: &PgPool,
    id: &str,
    localparts: &[String],
) -> AppResult<Vec<KeyState>> {
    let states = sqlx::query_as::<_, KeyState>(KEY_STATES_SQL)
        .bind(id)
        .bind(localparts)
        .fetch_all(pool)
        .await?;
    Ok(states)
}
