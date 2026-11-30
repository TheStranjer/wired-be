//! The `to_device` events of a sync response.
//!
//! A request whose `since` carries a to-device position first acknowledges
//! it: the device has seen everything up to there, so [`ack_up_to`] deletes
//! those inbox rows. It then delivers the messages after that position, at
//! most [`SYNC_LIMIT`] of them. A full batch leaves the position at the last
//! message sent, so the rest arrive in the next request; a short batch leaves
//! it at the current position of the stream. An initial sync delivers
//! whatever the device has waiting.

use serde_json::Value;

use super::context::SyncContext;
use crate::matrix::{
    e2ee::to_device::{SYNC_LIMIT, ack_up_to, to_device_since},
    error::MatrixError,
};

/// The to-device events of one sync, and the position they leave the client at.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToDeviceBatch {
    /// The messages for the requesting device, oldest first.
    pub events: Vec<Value>,
    /// The `to_device` position of `next_batch`.
    pub position: u64,
}

/// The to-device events for the requesting device since `ctx.since`.
///
/// # Errors
///
/// `M_UNKNOWN` (500) on a database failure.
pub async fn build_to_device_events(ctx: &SyncContext<'_>) -> Result<ToDeviceBatch, MatrixError> {
    let since = ctx.since.map_or(0, |token| token.to_device);
    if since > 0 {
        let _deleted = ack_up_to(&ctx.state.db, ctx.user, ctx.device_id, since).await?;
    }
    let (events, last) =
        to_device_since(&ctx.state.db, ctx.user, ctx.device_id, since, SYNC_LIMIT).await?;
    let full = events.len() >= usize::try_from(SYNC_LIMIT).unwrap_or(usize::MAX);
    let position = if full {
        last
    } else {
        last.max(ctx.now.to_device).max(since)
    };
    Ok(ToDeviceBatch { events, position })
}
