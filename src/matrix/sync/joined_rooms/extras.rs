//! The ephemeral events and the account data of the joined rooms of a sync.
//!
//! [`gather_extras`] reads, for all the rooms of a sync at once:
//!
//! - `m.typing`: the current typers of each room whose typers changed after
//!   the client's typing position. An initial sync only gets the rooms where
//!   somebody is typing;
//! - `m.receipt`: the receipts written after the client's receipts position,
//!   the user's own private ones included and other users' left out;
//! - the room account data (tags, `m.fully_read`) changed after the client's
//!   account data position.
//!
//! The filters `room.ephemeral` and `room.account_data` apply to each event.
//! A room that has any of them is part of an incremental answer even when it
//! has no new timeline events.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        ephemeral::{receipts::receipts_since, typing::typing_since},
        error::MatrixError,
        filter::EventFilter,
        ignored_users::{receipts_content, typing_content},
        sync::{account_data::account_data_since, context::SyncContext},
    },
};

/// What a room gains besides its timeline and state.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct RoomExtra {
    /// The room's `ephemeral.events`.
    pub(super) ephemeral: Vec<Value>,
    /// The room's `account_data.events`.
    pub(super) account_data: Vec<Value>,
}

impl RoomExtra {
    /// Whether there is nothing to send.
    pub(super) const fn is_empty(&self) -> bool {
        self.ephemeral.is_empty() && self.account_data.is_empty()
    }
}

/// The [`RoomExtra`] of every room that has any.
#[derive(Clone, Debug, Default)]
pub(super) struct Extras {
    /// By room ID; no entry is empty.
    rooms: BTreeMap<String, RoomExtra>,
}

impl Extras {
    /// Whether `room_id` has anything to send.
    pub(super) fn has(&self, room_id: &str) -> bool {
        self.rooms.contains_key(room_id)
    }

    /// Removes and returns what `room_id` has; empty when it has nothing.
    pub(super) fn take(&mut self, room_id: &str) -> RoomExtra {
        self.rooms.remove(room_id).unwrap_or_default()
    }
}

/// Whether `event` of `room_id` passes `filter`.
///
/// The events are stored without their room, which the filter's `rooms` and
/// `not_rooms` look at, so it is put back for the test.
fn passes(filter: &EventFilter, room_id: &str, event: &Value) -> bool {
    let mut probe = event.clone();
    if let Some(fields) = probe.as_object_mut() {
        drop(fields.insert("room_id".to_owned(), json!(room_id)));
    }
    filter.matches(&probe)
}

/// The instant of the computation.
fn instant(ctx: &SyncContext<'_>) -> DateTime<Utc> {
    DateTime::from_timestamp_millis(ctx.now_ms).unwrap_or_else(Utc::now)
}

/// Whether `event` is an `m.typing` event that names nobody.
fn nobody_typing(event: &Value) -> bool {
    event
        .pointer("/content/user_ids")
        .and_then(Value::as_array)
        .is_none_or(Vec::is_empty)
}

/// `event` with its content run through `prune`.
fn with_content<F: FnOnce(Value) -> Value>(mut event: Value, prune: F) -> Value {
    if let Some(content) = event.get_mut("content") {
        *content = prune(content.take());
    }
    event
}

/// Whether `event` is an `m.receipt` event that names no receipt.
fn no_receipts(event: &Value) -> bool {
    event
        .get("content")
        .and_then(Value::as_object)
        .is_some_and(serde_json::Map::is_empty)
}

/// The `m.typing` and `m.receipt` events of `rooms`, by room.
///
/// Typers and receipts of ignored users are left out.
async fn ephemeral_events(
    ctx: &SyncContext<'_>,
    rooms: &[String],
) -> Result<BTreeMap<String, Vec<Value>>, MatrixError> {
    let since = ctx.since.unwrap_or_default();
    let typing = typing_since(&ctx.state.db, rooms, since.typing, instant(ctx))
        .await
        .map_err(AppError::from)?
        .0;
    let mut found = receipts_since(&ctx.state.db, ctx.user_id, rooms, since.receipts)
        .await?
        .0;
    for events in found.values_mut() {
        *events = std::mem::take(events)
            .into_iter()
            .map(|event| {
                with_content(event, |content| {
                    receipts_content(ctx.ignored, ctx.user_id, content)
                })
            })
            .filter(|event| !no_receipts(event))
            .collect();
    }
    found.retain(|_room_id, events| !events.is_empty());
    for (room_id, event) in typing {
        let event = with_content(event, |content| {
            typing_content(ctx.ignored, ctx.user_id, content)
        });
        if ctx.since.is_none() && nobody_typing(&event) {
            continue;
        }
        found.entry(room_id).or_default().insert(0, event);
    }
    Ok(found)
}

/// The room account data events of `rooms`, by room.
async fn room_account_data(
    ctx: &SyncContext<'_>,
    rooms: &[String],
) -> Result<BTreeMap<String, Vec<Value>>, MatrixError> {
    let since = ctx.since.map_or(0, |token| token.account_data);
    let changes = account_data_since(&ctx.state.db, ctx.user_id, since)
        .await
        .map_err(AppError::from)?;
    Ok(changes
        .per_room
        .into_iter()
        .filter(|(room_id, _events)| rooms.contains(room_id))
        .collect())
}

/// Keeps the events of each room that pass `filter`, and the rooms left with any.
fn filtered(
    filter: &EventFilter,
    by_room: BTreeMap<String, Vec<Value>>,
) -> BTreeMap<String, Vec<Value>> {
    by_room
        .into_iter()
        .map(|(room_id, events)| {
            let kept: Vec<Value> = events
                .into_iter()
                .filter(|event| passes(filter, &room_id, event))
                .collect();
            (room_id, kept)
        })
        .filter(|(_room_id, events)| !events.is_empty())
        .collect()
}

/// The ephemeral events and room account data of `rooms` for the sync `ctx`.
///
/// # Errors
///
/// [`MatrixError`] `M_UNKNOWN` (500) when the database fails.
pub(super) async fn gather_extras(
    ctx: &SyncContext<'_>,
    rooms: &[String],
) -> Result<Extras, MatrixError> {
    let ephemeral = filtered(
        &ctx.filter.room.ephemeral,
        ephemeral_events(ctx, rooms).await?,
    );
    let account_data = filtered(
        &ctx.filter.room.account_data,
        room_account_data(ctx, rooms).await?,
    );
    let mut extras = Extras::default();
    for (room_id, events) in ephemeral {
        extras.rooms.entry(room_id).or_default().ephemeral = events;
    }
    for (room_id, events) in account_data {
        extras.rooms.entry(room_id).or_default().account_data = events;
    }
    Ok(extras)
}
