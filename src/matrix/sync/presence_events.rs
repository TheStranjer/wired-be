//! The `presence` events of a sync response.
//!
//! They are the presence changes, after the client's `presence` position, of
//! the user and of the users who share a room with them. An incremental sync
//! also carries, once, the current presence of the users who began to share a
//! room with the user since `since`, in both directions (the user joined a
//! room, or someone joined a room the user is in), changed or not, as Synapse
//! does for newly joined rooms. There are none when presence is off. The
//! filter's `presence` applies to each event.

use std::collections::HashSet;

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::{context::SyncContext, joined_rooms::position};
use crate::matrix::{
    ephemeral::presence::Presence, error::MatrixError, ignored_users::sender_ignored,
};

/// The sender of a presence event.
fn sender_of(event: &Value) -> Option<&str> {
    event.get("sender").and_then(Value::as_str)
}

/// The `presence` events.
///
/// # Errors
///
/// [`MatrixError`] `M_UNKNOWN` (500) when the database fails.
pub async fn build_presence_events(ctx: &SyncContext<'_>) -> Result<Vec<Value>, MatrixError> {
    let Some(presence) = Presence::from_state(ctx.state) else {
        return Ok(Vec::new());
    };
    let since = ctx.since.map_or(0, |token| token.presence);
    let now = DateTime::from_timestamp_millis(ctx.now_ms).unwrap_or_else(Utc::now);
    let mut events = presence.presence_since(ctx.user_id, since, now).await?.0;
    if let Some(token) = ctx.since {
        let range = (position(token.rooms), position(ctx.now.rooms));
        let known: HashSet<String> = events
            .iter()
            .filter_map(|event| sender_of(event).map(str::to_owned))
            .collect();
        let newcomers = presence.newly_shared_since(ctx.user_id, range, now).await?;
        events.extend(
            newcomers
                .into_iter()
                .filter(|event| sender_of(event).is_some_and(|sender| !known.contains(sender))),
        );
    }
    let visible: Vec<Value> = events
        .into_iter()
        .filter(|event| {
            !sender_of(event).is_some_and(|sender| sender_ignored(ctx.ignored, ctx.user_id, sender))
        })
        .collect();
    Ok(ctx.filter.presence.filter_events(visible))
}
