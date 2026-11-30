//! Ignored users: what a viewer's `m.ignored_user_list` hides from them.
//!
//! A user ignores others by setting the global account data
//! `m.ignored_user_list` (`{"ignored_users": {"@user:server": {}}}`). The
//! viewer then no longer sees those users' events, typing, receipts or
//! presence, nor their invites, though everything stays stored.
//!
//! [`ignored_users`] reads the list; a request reads it once and passes the
//! set on, so the answer is cached for the request. The rules, shared by
//! `/sync`, `/messages`, `/context` and `/event`:
//!
//! - an event whose sender is ignored is left out ([`hides_event`]);
//! - state events are kept, since the room needs them;
//! - the viewer's own events are kept, even if they ignore themselves;
//! - server notices (`msgtype` `m.server_notice`) are kept.
//!
//! [`sender_ignored`] is the same test on a bare user ID, for invites and
//! presence; [`typing_content`] and [`receipts_content`] prune ephemeral
//! events. [`list_changed`] tells `/sync` that the list changed since the
//! client's position.

use std::{collections::HashSet, hash::BuildHasher};

use ruma::{OwnedUserId, UserId};
use serde_json::{Map, Value};
use sqlx::PgExecutor;

use super::sync::account_data::{AccountDataKey, stored_content};
use crate::{
    error::{AppError, AppResult},
    models::matrix_event::MatrixEvent,
};

/// The account data type of the ignore list.
pub const IGNORED_USER_LIST: &str = "m.ignored_user_list";

/// The `msgtype` of a server notice.
const SERVER_NOTICE: &str = "m.server_notice";

/// [`list_changed`]: whether the global list was written in `(since, now]`.
const CHANGED_SQL: &str = "SELECT EXISTS (
  SELECT 1 FROM matrix_account_data
  WHERE user_id = $1 AND room_id = '' AND type = $2
    AND stream_id > $3 AND stream_id <= $4)";

/// The users in the content of an `m.ignored_user_list`; malformed IDs are skipped.
fn parse_list(content: &Value) -> HashSet<OwnedUserId> {
    content
        .get("ignored_users")
        .and_then(Value::as_object)
        .map_or_default(|users| {
            users
                .keys()
                .filter_map(|id| UserId::parse(id.as_str()).ok())
                .collect()
        })
}

/// The users `user_id` ignores; empty when they have no list.
///
/// # Errors
///
/// [`AppError::Database`] when the query fails.
pub async fn ignored_users<'e, E>(executor: E, user_id: &str) -> AppResult<HashSet<OwnedUserId>>
where
    E: PgExecutor<'e>,
{
    let key = AccountDataKey {
        user_id,
        room_id: None,
        event_type: IGNORED_USER_LIST,
    };
    let stored = stored_content(executor, &key)
        .await
        .map_err(AppError::from)?;
    Ok(stored.as_ref().map_or_default(parse_list))
}

/// Whether `user_id`'s ignore list was written after stream position `since` and up to `now`.
///
/// # Errors
///
/// [`AppError::Database`] when the query fails.
pub async fn list_changed<'e, E>(
    executor: E,
    user_id: &str,
    since: u64,
    now: u64,
) -> AppResult<bool>
where
    E: PgExecutor<'e>,
{
    sqlx::query_scalar::<_, bool>(CHANGED_SQL)
        .bind(user_id)
        .bind(IGNORED_USER_LIST)
        .bind(i64::try_from(since).unwrap_or(i64::MAX))
        .bind(i64::try_from(now).unwrap_or(i64::MAX))
        .fetch_one(executor)
        .await
        .map_err(AppError::from)
}

/// Whether `viewer` ignores `sender`: they are on the list and are not the viewer.
#[must_use]
pub fn sender_ignored<S: BuildHasher>(
    ignored: &HashSet<OwnedUserId, S>,
    viewer: &str,
    sender: &str,
) -> bool {
    !ignored.is_empty()
        && sender != viewer
        && UserId::parse(sender).is_ok_and(|id| ignored.contains(&id))
}

/// Whether `event` is a server notice.
fn is_server_notice(event: &MatrixEvent) -> bool {
    event
        .json
        .pointer("/content/msgtype")
        .and_then(Value::as_str)
        == Some(SERVER_NOTICE)
}

/// Whether `viewer`'s ignore list hides `event`.
///
/// State events, the viewer's own events and server notices are never hidden.
#[must_use]
pub fn hides_event<S: BuildHasher>(
    ignored: &HashSet<OwnedUserId, S>,
    viewer: &str,
    event: &MatrixEvent,
) -> bool {
    event.state_key.is_none()
        && sender_ignored(ignored, viewer, &event.sender)
        && !is_server_notice(event)
}

/// `events` without those `viewer`'s ignore list hides.
#[must_use]
pub fn retain_visible<S: BuildHasher>(
    ignored: &HashSet<OwnedUserId, S>,
    viewer: &str,
    mut events: Vec<MatrixEvent>,
) -> Vec<MatrixEvent> {
    events.retain(|event| !hides_event(ignored, viewer, event));
    events
}

/// The content of an `m.typing` event without the ignored users.
#[must_use]
pub fn typing_content<S: BuildHasher>(
    ignored: &HashSet<OwnedUserId, S>,
    viewer: &str,
    mut content: Value,
) -> Value {
    if let Some(Value::Array(users)) = content.get_mut("user_ids") {
        users.retain(|user| {
            !user
                .as_str()
                .is_some_and(|id| sender_ignored(ignored, viewer, id))
        });
    }
    content
}

/// One receipt type's users (`{user_id: data}`) without the ignored ones.
///
/// `None` when none is left.
fn prune_users<S: BuildHasher>(
    ignored: &HashSet<OwnedUserId, S>,
    viewer: &str,
    kind: String,
    users: Value,
) -> Option<(String, Value)> {
    let Value::Object(users) = users else {
        return Some((kind, users));
    };
    let kept: Map<String, Value> = users
        .into_iter()
        .filter(|(user, _data)| !sender_ignored(ignored, viewer, user))
        .collect();
    (!kept.is_empty()).then_some((kind, Value::Object(kept)))
}

/// The content of an `m.receipt` event without the ignored users' receipts.
///
/// Receipt types and events left with no user are dropped.
#[must_use]
pub fn receipts_content<S: BuildHasher>(
    ignored: &HashSet<OwnedUserId, S>,
    viewer: &str,
    content: Value,
) -> Value {
    let Value::Object(events) = content else {
        return content;
    };
    let kept: Map<String, Value> = events
        .into_iter()
        .filter_map(|(event_id, kinds)| {
            let Value::Object(kinds) = kinds else {
                return Some((event_id, kinds));
            };
            let left: Map<String, Value> = kinds
                .into_iter()
                .filter_map(|(kind, users)| prune_users(ignored, viewer, kind, users))
                .collect();
            (!left.is_empty()).then_some((event_id, Value::Object(left)))
        })
        .collect();
    Value::Object(kept)
}

#[cfg(test)]
mod tests;
