//! The `presence` events of a sync response.
//!
//! They are the presence changes, after the client's `presence` position, of
//! the user and of the users who share a room with them. There are none when
//! presence is off. The filter's `presence` applies to each event.

use chrono::{DateTime, Utc};
use serde_json::Value;

use super::context::SyncContext;
use crate::matrix::{
    ephemeral::presence::Presence, error::MatrixError, ignored_users::sender_ignored,
};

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
    let events = presence.presence_since(ctx.user_id, since, now).await?.0;
    let visible: Vec<Value> = events
        .into_iter()
        .filter(|event| {
            !event
                .get("sender")
                .and_then(Value::as_str)
                .is_some_and(|sender| sender_ignored(ctx.ignored, ctx.user_id, sender))
        })
        .collect();
    Ok(ctx.filter.presence.filter_events(visible))
}
