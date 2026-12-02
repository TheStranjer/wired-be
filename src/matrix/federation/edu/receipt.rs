//! The `m.receipt` EDU: a user's public read receipts.
//!
//! Outbound, [`send`] queues a local user's `m.read` receipt for every other
//! server in the room. Private receipts (`m.read.private`) and the fully-read
//! marker never leave this server. Inbound, [`ReceiptHandler`] stores the
//! receipts of the origin's users who are joined to a room this server is in,
//! never moving one backwards, and wakes the room.
//!
//! The content is
//! `{room_id: {"m.read": {user_id: {event_ids, data: {ts, thread_id?}}}}}`.
//!
//! Spec: Server-Server API, "Receipts".

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::debug;

use super::{EduHandler, applies_to, queue_to_room};
use crate::{
    error::AppResult,
    matrix::{
        appservice::ephemeral::{ReadReceipt, receipt_changed},
        ephemeral::{receipts::ReceiptRequest, typing::wake_rooms},
    },
    models::matrix_receipt::{self, NewReceipt, READ},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The `edu_type` this handler takes.
pub const EDU_TYPE: &str = "m.receipt";

/// One user's receipt in the content of an EDU.
#[derive(Debug, Deserialize)]
struct UserReceipt {
    /// The events read; each is a receipt of its own.
    event_ids: Vec<String>,
    /// When, and in which thread.
    data: ReceiptData,
}

/// The `data` of a [`UserReceipt`].
#[derive(Debug, Deserialize)]
struct ReceiptData {
    /// When the user read, in milliseconds since the epoch.
    ts: i64,
    /// The thread the receipt is for, if it is threaded.
    #[serde(default)]
    thread_id: Option<String>,
}

/// The `m.receipt` EDU for the public read receipt `request`, made at `ts`.
fn edu(request: &ReceiptRequest<'_>, ts: i64) -> Value {
    let data = request
        .thread_id
        .filter(|thread_id| !thread_id.is_empty())
        .map_or_else(
            || json!({ "ts": ts }),
            |thread_id| json!({ "ts": ts, "thread_id": thread_id }),
        );
    let room_id = request.room_id;
    let user_id = request.user_id;
    json!({
        "edu_type": EDU_TYPE,
        "content": {
            room_id: {
                READ: {
                    user_id: { "event_ids": [request.event_id], "data": data },
                },
            },
        },
    })
}

/// Tells the other servers in the room that the local user of `request` read an event.
///
/// Only a public `m.read` receipt is sent; any other type, and a user who is
/// not local, send nothing.
///
/// # Errors
///
/// Any database failure.
pub async fn send(state: &AppState, request: &ReceiptRequest<'_>, ts: i64) -> AppResult<()> {
    if request.receipt_type != READ {
        return Ok(());
    }
    queue_to_room(state, request.room_id, request.user_id, &edu(request, ts)).await
}

/// Takes `m.receipt` EDUs and stores the receipts they carry.
#[derive(Clone, Copy, Debug)]
pub struct ReceiptHandler;

impl EduHandler for ReceiptHandler {
    fn handle_edu<'a>(
        &'a self,
        state: &'a AppState,
        origin: &'a str,
        content: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(receive(state, origin, content))
    }
}

/// Applies one `m.receipt` EDU from `origin`.
///
/// A receipt of a user who is not on the origin or not in the room, or for a
/// room this server is not in, is ignored, and so is any type but `m.read`.
async fn receive(state: &AppState, origin: &str, content: &Value) -> Result<(), String> {
    let rooms = content
        .as_object()
        .ok_or_else(|| format!("malformed {EDU_TYPE} EDU from {origin}"))?;
    for (room_id, by_type) in rooms {
        let Some(readers) = by_type.get(READ).and_then(Value::as_object) else {
            debug!(origin, %room_id, "ignoring an EDU room entry with no public read receipts");
            continue;
        };
        let mut changed = false;
        for (user_id, receipt) in readers {
            changed |= apply_user(state, origin, room_id, user_id, receipt).await?;
        }
        if changed && let Some(matrix) = state.matrix.as_deref() {
            wake_rooms(&matrix.notifier, vec![room_id.clone()]);
        }
    }
    Ok(())
}

/// Stores the receipt of one user, if the user counts; whether any receipt moved.
async fn apply_user(
    state: &AppState,
    origin: &str,
    room_id: &str,
    user_id: &str,
    receipt: &Value,
) -> Result<bool, String> {
    if !applies_to(state, origin, room_id, user_id).await? {
        return Ok(false);
    }
    let Ok(receipt) = UserReceipt::deserialize(receipt) else {
        debug!(origin, room_id, user_id, "ignoring a malformed receipt");
        return Ok(false);
    };
    let thread_id = receipt.data.thread_id.unwrap_or_default();
    let ts = receipt.data.ts;
    let mut changed = false;
    for event_id in &receipt.event_ids {
        let new = NewReceipt {
            room_id,
            user_id,
            receipt_type: READ,
            thread_id: &thread_id,
            event_id,
            ts,
        };
        let moved = matrix_receipt::advance(&state.db, &new)
            .await
            .map_err(|error| error.to_string())?;
        if moved.is_some() {
            let pushed = ReadReceipt {
                room_id,
                user_id,
                event_id,
                thread_id: Some(&thread_id),
                ts,
            };
            receipt_changed(state, pushed).await;
            changed = true;
        }
    }
    Ok(changed)
}
