//! The `m.typing` EDU: a user starts or stops typing.
//!
//! Outbound, [`send`] queues `{room_id, user_id, typing}` for every other
//! server in the room when a local user starts or stops typing. Inbound,
//! [`TypingHandler`] stores a remote user's typing state in the typing table,
//! where `/sync` reads it like a local one's, and wakes the room.
//!
//! The EDU has no timeout field, so a remote user counts as typing for
//! [`REMOTE_TIMEOUT`] unless a later EDU stops them first.
//!
//! Spec: Server-Server API, "Typing Notifications".

use std::time::Duration;

use chrono::Utc;
use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::debug;

use super::{EduHandler, applies_to, queue_to_room};
use crate::{
    error::AppResult,
    matrix::{
        appservice::ephemeral::typing_changed,
        ephemeral::typing::{MAX_TIMEOUT, start_typing, stop_typing, wake_rooms},
    },
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The `edu_type` this handler takes.
pub const EDU_TYPE: &str = "m.typing";

/// How long a remote user counts as typing after an EDU says so: 30 seconds.
pub const REMOTE_TIMEOUT: Duration = MAX_TIMEOUT;

/// The `content` of an `m.typing` EDU.
#[derive(Debug, Deserialize)]
struct TypingContent {
    /// The room the user types in.
    room_id: String,
    /// The user who started or stopped typing.
    user_id: String,
    /// Whether they are typing now.
    typing: bool,
}

/// The `m.typing` EDU for `user_id` in `room_id`.
fn edu(room_id: &str, user_id: &str, typing: bool) -> Value {
    json!({
        "edu_type": EDU_TYPE,
        "content": {
            "room_id": room_id,
            "user_id": user_id,
            "typing": typing,
        },
    })
}

/// Tells the other servers in `room_id` that the local user `user_id` is, or is no longer, typing.
///
/// Nothing is sent for a user who is not local.
///
/// # Errors
///
/// Any database failure.
pub async fn send(state: &AppState, room_id: &str, user_id: &str, typing: bool) -> AppResult<()> {
    queue_to_room(state, room_id, user_id, &edu(room_id, user_id, typing)).await
}

/// Takes `m.typing` EDUs and stores the typing state they carry.
#[derive(Clone, Copy, Debug)]
pub struct TypingHandler;

impl EduHandler for TypingHandler {
    fn handle_edu<'a>(
        &'a self,
        state: &'a AppState,
        origin: &'a str,
        content: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(receive(state, origin, content))
    }
}

/// Applies one `m.typing` EDU from `origin`.
///
/// An EDU about a user who is not on the origin or not in the room, or for a
/// room this server is not in, is ignored.
async fn receive(state: &AppState, origin: &str, content: &Value) -> Result<(), String> {
    let typing = TypingContent::deserialize(content)
        .map_err(|error| format!("malformed {EDU_TYPE} EDU from {origin}: {error}"))?;
    if !applies_to(state, origin, &typing.room_id, &typing.user_id).await? {
        return Ok(());
    }
    let now = Utc::now();
    let changed = if typing.typing {
        start_typing(
            &state.db,
            &typing.room_id,
            &typing.user_id,
            REMOTE_TIMEOUT,
            now,
        )
        .await
    } else {
        stop_typing(&state.db, &typing.room_id, &typing.user_id, now).await
    }
    .map_err(|error| error.to_string())?;
    debug!(
        origin,
        room_id = %typing.room_id,
        user_id = %typing.user_id,
        typing = typing.typing,
        changed,
        "stored a remote typing state"
    );
    if changed && let Some(matrix) = state.matrix.as_deref() {
        typing_changed(state, &typing.room_id).await;
        wake_rooms(&matrix.notifier, vec![typing.room_id]);
    }
    Ok(())
}
