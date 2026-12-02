//! To-device messages: the per-device inbox `/sync` drains.
//!
//! A to-device message goes straight to one device, outside any room. Each
//! recipient device has an inbox, the `matrix_device_inbox` table, in
//! `stream_id` order; `/sync` delivers it in `to_device.events` through
//! [`to_device_since`] and deletes the rows with [`ack_up_to`] once a request's
//! `since` has passed them. The position a client holds is
//! `StreamToken.to_device`. [`claim_txn`] makes
//! `PUT /sendToDevice/{eventType}/{txnId}` idempotent.
//!
//! Messages for users of other servers go to [`queue_remote_to_device`],
//! which queues them as `m.direct_to_device` EDUs; the ones other servers
//! send arrive through `federation::edu::direct_to_device`. Synapse's equivalent is
//! `synapse/handlers/devicemessage.py` and the `DeviceInboxWorkerStore`.

use std::collections::BTreeMap;

use ruma::{OwnedUserId, ServerName};
use serde_json::{Map, Value, json};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{
    error::AppResult,
    matrix::{federation::sender::Sender, sync::notifier::Wakeup},
    models::{matrix_account, matrix_device},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// How many messages one `/sync` delivers from a device's inbox.
pub const SYNC_LIMIT: u32 = 100;

/// The device id that stands for every device of a user.
pub const ALL_DEVICES: &str = "*";

/// [`claim_txn`]: records the transaction id unless it was seen.
const CLAIM_TXN_SQL: &str = "INSERT INTO matrix_to_device_txns (user_id, device_id, txn_id)
     VALUES ($1, $2, $3)
ON CONFLICT DO NOTHING";

/// [`claim_txn`] without a device: the same, kept per user.
const CLAIM_DEVICELESS_TXN_SQL: &str = "INSERT INTO matrix_deviceless_to_device_txns
       (user_id, txn_id)
     VALUES ($1, $2)
ON CONFLICT DO NOTHING";

/// [`store`]: one inbox row per target device that exists, in target order.
const STORE_SQL: &str = "INSERT INTO matrix_device_inbox (user_id, device_id, message_json)
SELECT $1::uuid, target.device_id, target.message_json::jsonb
  FROM unnest($2::text[], $3::text[]) WITH ORDINALITY AS target (device_id, message_json, ord)
  JOIN matrix_devices device ON device.user_id = $1 AND device.device_id = target.device_id
 ORDER BY target.ord";

/// [`to_device_since`]: a device's undelivered messages after a position.
const SINCE_SQL: &str = "SELECT stream_id, message_json FROM matrix_device_inbox
 WHERE user_id = $1 AND device_id = $2 AND stream_id > $3
 ORDER BY stream_id
 LIMIT $4";

/// [`ack_up_to`]: removes a device's messages up to a position.
const ACK_SQL: &str = "DELETE FROM matrix_device_inbox
 WHERE user_id = $1 AND device_id = $2 AND stream_id <= $3";

/// The sender and type shared by every message of one send.
#[derive(Debug, Clone, Copy)]
pub struct Header<'a> {
    /// The sending user's Matrix ID.
    pub sender: &'a str,
    /// The event type, such as `m.room_key_request`.
    pub event_type: &'a str,
}

/// The content of one user's messages: a device id, or [`ALL_DEVICES`], to the content.
pub type DeviceContents = BTreeMap<String, Map<String, Value>>;

/// The `messages` of a send: a user ID to that user's [`DeviceContents`].
pub type Messages = BTreeMap<String, DeviceContents>;

/// The messages bound for users of one other server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteMessages {
    /// The sending user.
    pub sender: OwnedUserId,
    /// The event type.
    pub event_type: String,
    /// An id for the whole batch, the `message_id` of the federation EDU.
    pub message_id: String,
    /// The content for each device of each user, as the client sent it.
    pub messages: Messages,
}

/// The `edu_type` of the EDU that carries to-device messages between servers.
pub const DIRECT_TO_DEVICE: &str = "m.direct_to_device";

/// The `m.direct_to_device` EDU for `messages`.
///
/// Its content is `{sender, type, message_id, messages}`; the receiver
/// de-duplicates by `message_id`.
#[must_use]
pub fn direct_to_device_edu(messages: &RemoteMessages) -> Value {
    json!({
        "edu_type": DIRECT_TO_DEVICE,
        "content": {
            "sender": messages.sender,
            "type": messages.event_type,
            "message_id": messages.message_id,
            "messages": messages.messages,
        },
    })
}

/// Hands `messages` for users of `server` to federation.
///
/// They are queued for `server` as one `m.direct_to_device` EDU and sent by
/// the federation sender, which retries while the server is down.
///
/// # Errors
///
/// A database failure, or Matrix not running, arrives as an [`AppError`](crate::error::AppError).
pub async fn queue_remote_to_device(
    state: &AppState,
    server: &ServerName,
    messages: &RemoteMessages,
) -> AppResult<()> {
    Sender::of(state)?
        .queue_edu(server.as_str(), &direct_to_device_edu(messages))
        .await
}

/// Records that `device_id` of `user_id` sent transaction `txn_id`.
///
/// Returns `true` the first time and `false` for a repeat, which the caller
/// treats as already done. The check is the table's primary key, so two
/// concurrent requests with one id cannot both win. An empty `device_id` is an
/// application service's request without a device: its transaction ids are
/// kept per user.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn claim_txn(
    conn: &mut PgConnection,
    user_id: Uuid,
    device_id: &str,
    txn_id: &str,
) -> AppResult<bool> {
    let claim = if device_id.is_empty() {
        sqlx::query(CLAIM_DEVICELESS_TXN_SQL)
            .bind(user_id)
            .bind(txn_id)
    } else {
        sqlx::query(CLAIM_TXN_SQL)
            .bind(user_id)
            .bind(device_id)
            .bind(txn_id)
    };
    let claimed = claim.execute(conn).await?.rows_affected();
    Ok(claimed == 1)
}

/// Puts one message in the inbox of each target device of local user `user_id`.
///
/// `contents` maps a device id, or [`ALL_DEVICES`], to the message content. A
/// device named explicitly takes its own content over the wildcard's, and a
/// device the user does not have is skipped, as the spec says. Returns how
/// many inbox rows it wrote.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn store(
    conn: &mut PgConnection,
    user_id: Uuid,
    header: Header<'_>,
    contents: &DeviceContents,
) -> AppResult<u64> {
    let mut targets: Vec<(String, String)> = Vec::new();
    if let Some(content) = contents.get(ALL_DEVICES) {
        for device in matrix_device::list_for_user(&mut *conn, user_id).await? {
            if !contents.contains_key(&device.device_id) {
                targets.push((device.device_id, message_text(header, content)));
            }
        }
    }
    for (device_id, content) in contents {
        if device_id != ALL_DEVICES {
            targets.push((device_id.clone(), message_text(header, content)));
        }
    }
    let (device_ids, messages): (Vec<String>, Vec<String>) = targets.into_iter().unzip();
    let written = sqlx::query(STORE_SQL)
        .bind(user_id)
        .bind(device_ids)
        .bind(messages)
        .execute(conn)
        .await?
        .rows_affected();
    Ok(written)
}

/// Writes the inboxes of the local `recipients`, returning those that got a message.
///
/// A user this server has no Matrix account for is skipped, as is a device a
/// user lacks.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn store_for_users(
    conn: &mut PgConnection,
    recipients: &[(OwnedUserId, DeviceContents)],
    header: Header<'_>,
) -> AppResult<Vec<String>> {
    let mut woken = Vec::new();
    for (user_id, contents) in recipients {
        let Some(account) =
            matrix_account::get_by_localpart(&mut *conn, user_id.localpart()).await?
        else {
            continue;
        };
        if store(conn, account.user_id, header, contents).await? > 0 {
            woken.push(user_id.to_string());
        }
    }
    Ok(woken)
}

/// Wakes the `/sync` waiters of `users`, if Matrix is running.
pub fn wake(state: &AppState, users: Vec<String>) {
    if users.is_empty() {
        return;
    }
    if let Some(matrix) = &state.matrix {
        matrix.notifier.notify(Wakeup {
            users,
            rooms: Vec::new(),
        });
    }
}

/// The event JSON `/sync` delivers: `{sender, type, content}`.
fn message_text(header: Header<'_>, content: &Map<String, Value>) -> String {
    json!({
        "sender": header.sender,
        "type": header.event_type,
        "content": content,
    })
    .to_string()
}

/// The to-device events of a device after position `since`, and the new position.
///
/// At most `limit` events, oldest first. The position is the stream id of the
/// last event returned, or `since` when there is none; a client that holds it
/// has seen every event up to it.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn to_device_since(
    db: &PgPool,
    user_id: Uuid,
    device_id: &str,
    since: u64,
    limit: u32,
) -> AppResult<(Vec<Value>, u64)> {
    let rows = sqlx::query_as::<_, (i64, Value)>(SINCE_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(as_stream_id(since))
        .bind(i64::from(limit))
        .fetch_all(db)
        .await?;
    let position = rows
        .last()
        .map_or(since, |(stream_id, _message)| from_stream_id(*stream_id));
    let events = rows
        .into_iter()
        .map(|(_stream_id, message)| message)
        .collect();
    Ok((events, position))
}

/// Deletes the messages of a device up to and including `position`.
///
/// `/sync` calls it once a request's `since` has passed them, so a message is
/// delivered again until the client proves it saw it. Returns how many rows
/// it removed.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn ack_up_to(
    db: &PgPool,
    user_id: Uuid,
    device_id: &str,
    position: u64,
) -> AppResult<u64> {
    let deleted = sqlx::query(ACK_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(as_stream_id(position))
        .execute(db)
        .await?
        .rows_affected();
    Ok(deleted)
}

/// A stream position as the `bigint` the table stores, saturating.
fn as_stream_id(position: u64) -> i64 {
    i64::try_from(position).unwrap_or(i64::MAX)
}

/// A stored stream id as a stream position; ids are never negative.
fn from_stream_id(stream_id: i64) -> u64 {
    u64::try_from(stream_id).unwrap_or(0)
}
