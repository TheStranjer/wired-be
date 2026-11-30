//! Account data storage and its `/sync` stream.
//!
//! Clients keep arbitrary JSON per user (`m.direct`, `m.ignored_user_list`,
//! secret storage, ...) and per room (`m.fully_read`, tags). Both live in
//! `matrix_account_data`, a global entry having an empty room ID. Every write
//! takes a fresh `stream_id`, which is the `account_data` position of a
//! [`StreamToken`](super::token::StreamToken), and wakes the user's waiting
//! `/sync` requests through the [`MatrixNotifier`](super::notifier::MatrixNotifier).
//!
//! The client endpoints are in [`crate::matrix::client::account_data`]. Server
//! components that own an account data type (read markers, push rules) write
//! it with [`set_account_data`]. A room's tags are its `m.tag` entry, changed
//! with [`update_tags`].

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};
use sqlx::{PgExecutor, PgPool};

use super::notifier::Wakeup;
use crate::state::AppState;

/// The `room_id` stored for global account data.
const GLOBAL_ROOM: &str = "";
/// The event type of a room's tags.
pub const TAG_TYPE: &str = "m.tag";

/// [`stored_content`]: one entry's content.
const FETCH_SQL: &str = "SELECT content FROM matrix_account_data
  WHERE user_id = $1 AND room_id = $2 AND type = $3";

/// [`set_account_data`]: writes an entry and moves it to a fresh stream position.
///
/// The proposed row's `stream_id` default is evaluated even when the row
/// conflicts, so `EXCLUDED.stream_id` is the new position.
const UPSERT_SQL: &str = "INSERT INTO matrix_account_data (user_id, room_id, type, content)
     VALUES ($1, $2, $3, $4)
ON CONFLICT (user_id, room_id, type)
  DO UPDATE SET content = EXCLUDED.content, stream_id = EXCLUDED.stream_id";

/// [`update_tags`]: serializes concurrent changes of one entry.
const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";

/// [`account_data_since`]: a user's entries newer than a position, oldest first.
const SINCE_SQL: &str = "SELECT room_id, type AS event_type, content, stream_id
  FROM matrix_account_data
  WHERE user_id = $1 AND stream_id > $2
  ORDER BY stream_id";

/// Which account data entry: a user's, global or in one room, of one type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccountDataKey<'a> {
    /// The full Matrix user ID (`@alice:example.org`).
    pub user_id: &'a str,
    /// The room, or `None` for global account data.
    pub room_id: Option<&'a str>,
    /// The account data event type.
    pub event_type: &'a str,
}

impl AccountDataKey<'_> {
    /// The stored `room_id`: empty for global account data.
    fn room(&self) -> &str {
        self.room_id.unwrap_or(GLOBAL_ROOM)
    }
}

/// What changed in a user's account data since a position.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountDataChanges {
    /// Global account data events: `{"type": ..., "content": ...}`.
    pub global: Vec<Value>,
    /// Per-room account data events, by room ID.
    pub per_room: BTreeMap<String, Vec<Value>>,
    /// The `account_data` stream position the changes reach: the newest
    /// returned entry's, or the `since` given when there are none.
    pub position: u64,
}

/// One row of [`SINCE_SQL`].
#[derive(Debug, sqlx::FromRow)]
struct ChangedRow {
    /// The room, empty for global account data.
    room_id: String,
    /// The account data event type.
    event_type: String,
    /// The entry's content.
    content: Value,
    /// The entry's stream position.
    stream_id: i64,
}

/// The content stored under `key`, or `None` when nothing is.
///
/// # Errors
///
/// Returns the database error if the query fails.
pub async fn stored_content<'e, E>(
    executor: E,
    key: &AccountDataKey<'_>,
) -> Result<Option<Value>, sqlx::Error>
where
    E: PgExecutor<'e>,
{
    sqlx::query_scalar::<_, Value>(FETCH_SQL)
        .bind(key.user_id)
        .bind(key.room())
        .bind(key.event_type)
        .fetch_optional(executor)
        .await
}

/// Writes `key`'s entry to `executor`, without waking anyone.
async fn upsert<'e, E>(
    executor: E,
    key: &AccountDataKey<'_>,
    content: &Value,
) -> Result<(), sqlx::Error>
where
    E: PgExecutor<'e>,
{
    sqlx::query(UPSERT_SQL)
        .bind(key.user_id)
        .bind(key.room())
        .bind(key.event_type)
        .bind(content)
        .execute(executor)
        .await
        .map(drop)
}

/// Wakes `user_id`'s waiting `/sync` requests, when Matrix is running.
pub fn notify_user(state: &AppState, user_id: &str) {
    if let Some(matrix) = state.matrix.as_ref() {
        matrix.notifier.notify(Wakeup {
            users: vec![user_id.to_owned()],
            rooms: Vec::new(),
        });
    }
}

/// Stores `content` under `key` and wakes the user's `/sync` requests.
///
/// The one writer for server components that own an account data type, such
/// as read markers and push rules, and the one the client endpoints use.
///
/// # Errors
///
/// Returns the database error if the write fails; nobody is woken then.
pub async fn set_account_data(
    state: &AppState,
    key: &AccountDataKey<'_>,
    content: &Value,
) -> Result<(), sqlx::Error> {
    upsert(&state.db, key, content).await?;
    notify_user(state, key.user_id);
    Ok(())
}

/// The tags in an `m.tag` content: its `tags` object, empty if it has none.
#[must_use]
pub fn tags_of(content: &Value) -> Map<String, Value> {
    content
        .get("tags")
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default()
}

/// Changes a room's tags with `change`, then stores them as its `m.tag` entry.
///
/// The read and the write happen under one lock, so two clients changing
/// different tags of a room at once both keep their change. The user's
/// `/sync` requests are woken.
///
/// # Errors
///
/// Returns the database error if any query fails; nothing is stored then.
pub async fn update_tags<F>(
    state: &AppState,
    user_id: &str,
    room_id: &str,
    change: F,
) -> Result<(), sqlx::Error>
where
    F: FnOnce(&mut Map<String, Value>),
{
    let key = AccountDataKey {
        user_id,
        room_id: Some(room_id),
        event_type: TAG_TYPE,
    };
    let mut tx = state.db.begin().await?;
    sqlx::query(LOCK_SQL)
        .bind(format!("{user_id}\n{room_id}\n{TAG_TYPE}"))
        .execute(&mut *tx)
        .await
        .map(drop)?;
    let stored = stored_content(&mut *tx, &key).await?;
    let mut tags = stored.as_ref().map_or_default(tags_of);
    change(&mut tags);
    upsert(&mut *tx, &key, &json!({ "tags": tags })).await?;
    tx.commit().await?;
    notify_user(state, user_id);
    Ok(())
}

/// What `user_id`'s account data gained or changed after `since`.
///
/// `since` is the `account_data` position of the client's last stream token;
/// 0 returns everything. A key written again after `since` is returned once,
/// with its latest content.
///
/// # Errors
///
/// Returns the database error if the query fails.
pub async fn account_data_since(
    db: &PgPool,
    user_id: &str,
    since: u64,
) -> Result<AccountDataChanges, sqlx::Error> {
    let rows = sqlx::query_as::<_, ChangedRow>(SINCE_SQL)
        .bind(user_id)
        .bind(i64::try_from(since).unwrap_or(i64::MAX))
        .fetch_all(db)
        .await?;
    let mut changes = AccountDataChanges {
        global: Vec::new(),
        per_room: BTreeMap::new(),
        position: since,
    };
    for row in rows {
        changes.position = changes
            .position
            .max(u64::try_from(row.stream_id).unwrap_or(0));
        let event = json!({ "type": row.event_type, "content": row.content });
        if row.room_id == GLOBAL_ROOM {
            changes.global.push(event);
        } else {
            changes.per_room.entry(row.room_id).or_default().push(event);
        }
    }
    Ok(changes)
}

#[cfg(test)]
mod tests;
