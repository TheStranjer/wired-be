//! Device-list change tracking.
//!
//! A client that encrypts to a user must learn when that user adds or removes
//! a device or changes a device's keys, so it queries their keys again.
//! Every such change is a row of `matrix_device_list_stream`, whose
//! `stream_id` is the `device_lists` position of a
//! [`StreamToken`].
//!
//! [`record_device_list_change`] writes the row (on the caller's connection,
//! so it commits with the change itself) and [`notify_device_list_change`]
//! wakes the `/sync` requests of the local users who share a room with the
//! changed user, and of the user. [`mark_device_list_changed`] does both for
//! a caller without a transaction. [`device_list_changes`] reads what changed
//! between two tokens for one viewer, and backs `/keys/changes`. The `join`
//! module tells the servers a user's join brings in about the user's devices.
//!
//! Spec: "Tracking the device list for a user". Reference: Synapse
//! `DeviceHandler.notify_device_update` and
//! `DeviceWorkerHandler.get_user_ids_changed`.

use std::collections::BTreeSet;

use sqlx::{PgExecutor, PgPool};
use tracing::warn;
use uuid::Uuid;

use crate::{
    error::AppResult,
    matrix::{
        appservice,
        sync::{notifier::Wakeup, token::StreamToken},
    },
    models::{matrix_account, matrix_device, matrix_room_state},
    oauth::scopes::Scopes,
    protocols::matrix::matrix_user_id,
    state::AppState,
};

pub mod federation;
pub mod join;

#[cfg(test)]
mod tests;

/// [`record_device_list_change`]: appends a change of the user to the stream.
const RECORD_SQL: &str = "INSERT INTO matrix_device_list_stream (user_id) VALUES ($1)";

/// [`record_device_update`]: appends a change of one device of the user.
const RECORD_DEVICE_SQL: &str =
    "INSERT INTO matrix_device_list_stream (user_id, device_id, deleted)
     VALUES ($1, $2, $3)";

/// [`device_list_changes`]: the candidates with a stream row after `$1` up to `$2`.
const STREAMED_SQL: &str = "SELECT DISTINCT user_id FROM matrix_device_list_stream
  WHERE stream_id > $1 AND stream_id <= $2 AND user_id = ANY($3::text[])
  ORDER BY user_id";

/// [`sharing_users`]: who shared a joined room with `$1` after the events up to `$2`.
///
/// A member's state in a room is the membership of their latest member event
/// at or before the position. Rejected and soft-failed events do not count.
const SHARING_SQL: &str = "WITH viewer_rooms AS (
    SELECT DISTINCT room_id FROM matrix_events
     WHERE \"type\" = 'm.room.member' AND state_key = $1
       AND stream_ordering <= $2 AND rejected_reason IS NULL AND NOT soft_failed
), latest AS (
    SELECT DISTINCT ON (e.room_id, e.state_key)
           e.room_id, e.state_key, e.json -> 'content' ->> 'membership' AS membership
      FROM matrix_events e
      JOIN viewer_rooms r ON r.room_id = e.room_id
     WHERE e.\"type\" = 'm.room.member' AND e.state_key IS NOT NULL
       AND e.stream_ordering <= $2 AND e.rejected_reason IS NULL AND NOT e.soft_failed
  ORDER BY e.room_id, e.state_key, e.stream_ordering DESC
)
SELECT DISTINCT other.state_key
  FROM latest mine
  JOIN latest other ON other.room_id = mine.room_id
 WHERE mine.state_key = $1 AND mine.membership = 'join'
   AND other.membership = 'join' AND other.state_key <> $1
 ORDER BY other.state_key";

/// The users whose device lists changed for a viewer, and who dropped out of view.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeviceListChanges {
    /// Users whose device lists changed, or who newly share a room with the viewer.
    pub changed: BTreeSet<String>,
    /// Users who no longer share any room with the viewer.
    pub left: BTreeSet<String>,
}

/// A stream token position as the `bigint` the stream tables hold.
fn position(token: u64) -> i64 {
    i64::try_from(token).unwrap_or(i64::MAX)
}

/// Appends a device-list change of `user_id` to the stream.
///
/// Runs on the caller's connection, so a transaction makes the change and
/// its record commit together. Call [`notify_device_list_change`] after the
/// commit.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn record_device_list_change<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
) -> AppResult<()> {
    sqlx::query(RECORD_SQL)
        .bind(user_id)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// Appends a change of the device `device_id` of `user_id` to the stream.
///
/// As [`record_device_list_change`], and the change also names the device, so
/// [`notify_device_list_change`] can tell other servers which device changed.
/// `deleted` says the device was removed.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn record_device_update<'e, E: PgExecutor<'e>>(
    executor: E,
    user_id: &str,
    device_id: &str,
    deleted: bool,
) -> AppResult<()> {
    sqlx::query(RECORD_DEVICE_SQL)
        .bind(user_id)
        .bind(device_id)
        .bind(deleted)
        .execute(executor)
        .await
        .map(drop)?;
    Ok(())
}

/// The local users sharing a joined room with `user_id`, and `user_id` itself.
async fn local_sharers(state: &AppState, user_id: &str) -> AppResult<Vec<String>> {
    let suffix = format!(":{}", state.config.matrix.server_name);
    let mut users = BTreeSet::from([user_id.to_owned()]);
    for room in matrix_room_state::rooms_for_user(&state.db, user_id, "join").await? {
        for member in matrix_room_state::members(&state.db, &room, "join").await? {
            if member.user_id.ends_with(&suffix) {
                let _new = users.insert(member.user_id);
            }
        }
    }
    Ok(users.into_iter().collect())
}

/// Wakes the `/sync` requests of `user_id` and of the local users sharing a room with them.
///
/// For a local user it also queues the change for the other servers that
/// share a room with them, as `m.device_list_update` EDUs (see [`federation`]).
/// Application services with `org.matrix.msc3202` that follow the user are
/// told in their next transaction.
/// Does nothing when Matrix is not running. A failure costs a log line: the
/// change is already recorded, and the next sync finds it.
pub async fn notify_device_list_change(state: &AppState, user_id: &str) {
    let Some(matrix) = state.matrix.as_ref() else {
        return;
    };
    match local_sharers(state, user_id).await {
        Ok(users) => matrix.notifier.notify(Wakeup {
            users,
            rooms: Vec::new(),
        }),
        Err(err) => warn!(%err, "could not find who to wake for a device list change"),
    }
    appservice::e2ee::device_list_changed(state, user_id).await;
    if let Err(err) = federation::send_device_list_updates(state, user_id).await {
        warn!(%err, user_id, "could not queue a device list update for federation");
    }
}

/// Records that `user_id`'s device list, or one of its devices' keys, changed.
///
/// Writes the stream row, then wakes the user and everyone local who shares
/// a room with them.
///
/// # Errors
///
/// Any database failure while recording arrives as
/// [`AppError::Database`](crate::error::AppError); nobody is woken then.
pub async fn mark_device_list_changed(state: &AppState, user_id: &str) -> AppResult<()> {
    record_device_list_change(&state.db, user_id).await?;
    notify_device_list_change(state, user_id).await;
    Ok(())
}

/// The Matrix ID of `user` when signing in with `scopes` creates a new device.
///
/// `None` when the token is not a user's Matrix token, the user has no Matrix
/// account, or the device the scopes name already exists.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn new_device_owner(
    state: &AppState,
    user: Option<Uuid>,
    scopes: &Scopes,
) -> AppResult<Option<String>> {
    let Some(owner) = user.filter(|_| scopes.has_matrix_api()) else {
        return Ok(None);
    };
    if let Some(device_id) = scopes.matrix_device()
        && matrix_device::get(&state.db, owner, device_id)
            .await?
            .is_some()
    {
        return Ok(None);
    }
    let Some(account) = matrix_account::get(&state.db, owner).await? else {
        return Ok(None);
    };
    Ok(matrix_user_id(&state.config.matrix, &account.localpart).map(|id| id.as_str().to_owned()))
}

/// The users sharing a joined room with `viewer` after the events up to `at`.
async fn sharing_users(db: &PgPool, viewer: &str, at: u64) -> AppResult<BTreeSet<String>> {
    let users: Vec<String> = sqlx::query_scalar(SHARING_SQL)
        .bind(viewer)
        .bind(position(at))
        .fetch_all(db)
        .await?;
    Ok(users.into_iter().collect())
}

/// What changed for `viewer`'s view of other users' device lists between two tokens.
///
/// `changed` holds the users who share a room with the viewer at `until` and
/// have a device-list change in `(since.device_lists, until.device_lists]`,
/// the users who share one at `until` and did not at `since` (they newly
/// joined a common room, or the viewer joined theirs), and the viewer's own
/// changes. `left` holds the users who shared a room at `since` and share
/// none at `until`. Sharing is read from the member events up to each
/// token's room position.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn device_list_changes(
    db: &PgPool,
    viewer: &str,
    since: StreamToken,
    until: StreamToken,
) -> AppResult<DeviceListChanges> {
    let before = sharing_users(db, viewer, since.rooms).await?;
    let after = sharing_users(db, viewer, until.rooms).await?;
    let mut changed: BTreeSet<String> = after.difference(&before).cloned().collect();
    let left = before.difference(&after).cloned().collect();
    let mut candidates: Vec<&str> = after.iter().map(String::as_str).collect();
    candidates.push(viewer);
    let streamed: Vec<String> = sqlx::query_scalar(STREAMED_SQL)
        .bind(position(since.device_lists))
        .bind(position(until.device_lists))
        .bind(&candidates)
        .fetch_all(db)
        .await?;
    changed.extend(streamed);
    Ok(DeviceListChanges { changed, left })
}
