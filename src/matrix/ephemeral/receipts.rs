//! Read receipts and the fully-read marker.
//!
//! A receipt says how far a user has read a room: `m.read` is shared with the
//! room, `m.read.private` is kept for its owner, and either can be scoped to
//! a thread. Sync delivers them as one `m.receipt` ephemeral event per room
//! ([`receipts_since`]); a receipt never moves backwards. The fully-read
//! marker `m.fully_read` is room account data, set through the same
//! endpoints ([`set_receipt`], [`set_read_markers`]).
//!
//! The marker is stored with [`set_account_data`] as the room's `m.fully_read`
//! entry, `{"event_id": ...}`, so sync delivers it with the room's account
//! data; it moves freely and is no receipt.
//!
//! Reference: client-server spec, "Receipts" and "Fully read markers".

use std::collections::BTreeMap;

use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;
use tracing::warn;

use crate::{
    error::{AppError, AppResult},
    matrix::{
        appservice::ephemeral::{ReadReceipt, receipt_changed},
        error::MatrixError,
        federation::edu::receipt::send as send_receipt,
        sync::{
            account_data::{AccountDataKey, set_account_data},
            notifier::Wakeup,
        },
    },
    models::{
        matrix_event,
        matrix_receipt::{self, FULLY_READ, MatrixReceipt, NewReceipt, READ, READ_PRIVATE},
        matrix_room_state,
    },
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The message of the `M_FORBIDDEN` answer for a caller outside the room.
const NOT_IN_ROOM_MESSAGE: &str = "You are not in this room";
/// The message of the `M_NOT_FOUND` answer for an event the room does not have.
const UNKNOWN_EVENT_MESSAGE: &str = "Event not found in this room";

/// The `ts` (and `thread_id`) of each reader of one event, by user ID.
type Readers<'a> = BTreeMap<&'a str, Value>;
/// The readers of one event, by receipt type.
type ByType<'a> = BTreeMap<&'a str, Readers<'a>>;
/// The content of an `m.receipt` event: receipt types by event ID.
type ByEvent<'a> = BTreeMap<&'a str, ByType<'a>>;

/// A receipt (or marker) to record for a user.
#[derive(Clone, Copy, Debug)]
pub struct ReceiptRequest<'a> {
    /// The room.
    pub room_id: &'a str,
    /// The reader's user ID.
    pub user_id: &'a str,
    /// `m.read`, `m.read.private` or `m.fully_read`.
    pub receipt_type: &'a str,
    /// The event read.
    pub event_id: &'a str,
    /// The thread the receipt is for; `None` for an unthreaded one.
    pub thread_id: Option<&'a str>,
}

/// The body of `POST /rooms/{roomId}/read_markers`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct ReadMarkers {
    /// The event the fully-read marker moves to.
    #[serde(default, rename = "m.fully_read")]
    pub fully_read: Option<String>,
    /// The event of a public read receipt.
    #[serde(default, rename = "m.read")]
    pub read: Option<String>,
    /// The event of a private read receipt.
    #[serde(default, rename = "m.read.private")]
    pub read_private: Option<String>,
}

/// Outbound hook: a local user's public read receipt changed, at `ts`.
///
/// Sends an `m.receipt` EDU to the room's other servers (see
/// [`federation::edu::receipt`](crate::matrix::federation::edu::receipt)) and
/// queues it for the application services that follow the room. It is not
/// called for private receipts or the fully-read marker, which are never sent
/// on. A failure is logged, never returned: the receipt is stored and the
/// client's request succeeds regardless.
pub async fn on_receipt(state: &AppState, request: &ReceiptRequest<'_>, ts: i64) {
    let pushed = ReadReceipt {
        room_id: request.room_id,
        user_id: request.user_id,
        event_id: request.event_id,
        thread_id: request.thread_id,
        ts,
    };
    receipt_changed(state, pushed).await;
    if let Err(error) = send_receipt(state, request, ts).await {
        warn!(
            room_id = request.room_id,
            user_id = request.user_id,
            %error,
            "could not queue a receipt EDU"
        );
    }
}

/// The `m.receipt` events `viewer` has not seen, per room, and the new position.
///
/// `rooms` are the rooms to read and `since` is the receipts position the
/// client has. A room with news gets one `m.receipt` event holding every
/// receipt written after `since` in the spec's shape,
/// `{event_id: {receipt_type: {user_id: {ts, thread_id?}}}}`. Private
/// receipts of other users are left out. The position is that of the newest
/// receipt returned, or `since` when there is none.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn receipts_since(
    db: &PgPool,
    viewer: &str,
    rooms: &[String],
    since: u64,
) -> AppResult<(BTreeMap<String, Vec<Value>>, u64)> {
    let after = i64::try_from(since).unwrap_or(i64::MAX);
    let rows = matrix_receipt::since(db, viewer, rooms, after).await?;
    let position = rows
        .iter()
        .map(|row| u64::try_from(row.stream_id).unwrap_or(0))
        .fold(since, u64::max);
    let mut by_room: BTreeMap<&str, Vec<&MatrixReceipt>> = BTreeMap::new();
    for row in &rows {
        by_room.entry(row.room_id.as_str()).or_default().push(row);
    }
    let events = by_room
        .into_iter()
        .map(|(room_id, receipts)| (room_id.to_owned(), vec![receipt_event(&receipts)]))
        .collect();
    Ok((events, position))
}

/// The `m.receipt` event for `receipts`, which all belong to one room.
///
/// When a user has an unthreaded and a threaded receipt on the same event, the
/// event lists the unthreaded one, whichever was written last (MSC4102).
fn receipt_event(receipts: &[&MatrixReceipt]) -> Value {
    let mut content: ByEvent<'_> = BTreeMap::new();
    for receipt in receipts {
        let threaded = !receipt.thread_id.is_empty();
        let readers = content
            .entry(receipt.event_id.as_str())
            .or_default()
            .entry(receipt.receipt_type.as_str())
            .or_default();
        if threaded && readers.contains_key(receipt.user_id.as_str()) {
            continue;
        }
        let mut data = json!({ "ts": receipt.ts });
        if threaded && let Some(fields) = data.as_object_mut() {
            let _previous: Option<Value> =
                fields.insert("thread_id".to_owned(), json!(receipt.thread_id));
        }
        let _replaced: Option<Value> = readers.insert(receipt.user_id.as_str(), data);
    }
    json!({ "type": "m.receipt", "content": content })
}

/// Records one receipt or marker for a user.
///
/// # Errors
///
/// - 400 `M_INVALID_PARAM` for an unknown receipt type;
/// - 403 `M_FORBIDDEN` when the user is not joined to the room;
/// - 404 `M_NOT_FOUND` when the room has no such event;
/// - 500 `M_UNKNOWN` for a database failure.
pub async fn set_receipt(
    state: &AppState,
    request: &ReceiptRequest<'_>,
) -> Result<(), MatrixError> {
    if ![READ, READ_PRIVATE, FULLY_READ].contains(&request.receipt_type) {
        return Err(MatrixError::invalid_param(&format!(
            "Receipt type must be {READ}, {READ_PRIVATE} or {FULLY_READ}"
        )));
    }
    authorize(state, request.room_id, request.user_id, &[request.event_id]).await?;
    apply(state, request).await
}

/// Records the receipts and the marker of a `read_markers` request.
///
/// Everything is checked before anything is stored, so a request naming an
/// unknown event changes nothing.
///
/// # Errors
///
/// As [`set_receipt`], minus the invalid type.
pub async fn set_read_markers(
    state: &AppState,
    room_id: &str,
    user_id: &str,
    markers: &ReadMarkers,
) -> Result<(), MatrixError> {
    let requested = [
        (FULLY_READ, markers.fully_read.as_deref()),
        (READ, markers.read.as_deref()),
        (READ_PRIVATE, markers.read_private.as_deref()),
    ];
    let events: Vec<&str> = requested.iter().filter_map(|(_, event)| *event).collect();
    authorize(state, room_id, user_id, &events).await?;
    for (receipt_type, event) in requested {
        if let Some(event_id) = event {
            let request = ReceiptRequest {
                room_id,
                user_id,
                receipt_type,
                event_id,
                thread_id: None,
            };
            apply(state, &request).await?;
        }
    }
    Ok(())
}

/// Checks that `user_id` is joined to the room and the room has every one of `event_ids`.
async fn authorize(
    state: &AppState,
    room_id: &str,
    user_id: &str,
    event_ids: &[&str],
) -> Result<(), MatrixError> {
    if !matrix_room_state::is_joined(&state.db, room_id, user_id).await? {
        return Err(MatrixError::forbidden(NOT_IN_ROOM_MESSAGE));
    }
    for event_id in event_ids {
        let in_room = matrix_event::get(&state.db, event_id)
            .await?
            .is_some_and(|event| event.room_id == room_id);
        if !in_room {
            return Err(MatrixError::not_found(UNKNOWN_EVENT_MESSAGE));
        }
    }
    Ok(())
}

/// Stores the room's `m.fully_read` marker; setting it wakes the user's syncs itself.
async fn apply_marker(state: &AppState, request: &ReceiptRequest<'_>) -> Result<(), MatrixError> {
    let key = AccountDataKey {
        user_id: request.user_id,
        room_id: Some(request.room_id),
        event_type: FULLY_READ,
    };
    set_account_data(state, &key, &json!({ "event_id": request.event_id }))
        .await
        .map_err(AppError::from)?;
    Ok(())
}

/// Stores a checked receipt, then runs the federation hook and wakes the waiting syncs.
///
/// A receipt that would move backwards changes nothing and wakes nobody.
async fn apply(state: &AppState, request: &ReceiptRequest<'_>) -> Result<(), MatrixError> {
    if request.receipt_type == FULLY_READ {
        return apply_marker(state, request).await;
    }
    let new = NewReceipt {
        room_id: request.room_id,
        user_id: request.user_id,
        receipt_type: request.receipt_type,
        thread_id: request.thread_id.unwrap_or(""),
        event_id: request.event_id,
        ts: Utc::now().timestamp_millis(),
    };
    if matrix_receipt::advance(&state.db, &new).await?.is_none() {
        return Ok(());
    }
    let public = request.receipt_type == READ;
    if public {
        on_receipt(state, request, new.ts).await;
    }
    if let Some(matrix) = &state.matrix {
        matrix.notifier.notify(if public {
            Wakeup {
                users: Vec::new(),
                rooms: vec![request.room_id.to_owned()],
            }
        } else {
            Wakeup {
                users: vec![request.user_id.to_owned()],
                rooms: Vec::new(),
            }
        });
    }
    Ok(())
}
