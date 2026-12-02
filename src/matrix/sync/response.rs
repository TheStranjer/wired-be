//! The sync response: one field per section, each built by its own function.
//!
//! [`build_response`] calls the `build_*` function of every section with the
//! same [`SyncContext`]; a section that is added later gets a field here and
//! a line in [`build_response`] and [`SyncResponse::is_empty`], and none of
//! the other sections changes. `next_batch` is the field-wise maximum of the
//! client's position and the current position of every stream, except for
//! `to_device`, which is the position [`build_to_device_events`] reports: a
//! full batch of messages stops short of the stream's end.

use serde_json::{Map, Value, json};

use super::{
    context::SyncContext,
    device_lists::{DeviceLists, build_device_lists},
    global_account_data::build_global_account_data,
    invited_rooms::build_invited_rooms,
    joined_rooms::build_joined_rooms,
    key_counts::{KeyCounts, build_key_counts},
    knocked_rooms::build_knocked_rooms,
    left_rooms::build_left_rooms,
    presence_events::build_presence_events,
    to_device_events::build_to_device_events,
    token::StreamToken,
};
use crate::matrix::error::MatrixError;

/// Everything a `/sync` answer says.
#[derive(Clone, Debug)]
pub struct SyncResponse {
    /// The position to sync from next.
    pub next_batch: StreamToken,
    /// `rooms.join`: the rooms the user is in, by room ID.
    pub joined_rooms: Map<String, Value>,
    /// `rooms.invite`: the rooms the user is invited to, by room ID.
    pub invited_rooms: Map<String, Value>,
    /// `rooms.leave`: the rooms the user has left, by room ID.
    pub left_rooms: Map<String, Value>,
    /// `rooms.knock`: the rooms the user has knocked on, by room ID.
    pub knocked_rooms: Map<String, Value>,
    /// `presence.events`.
    pub presence: Vec<Value>,
    /// `account_data.events`: the user's global account data.
    pub account_data: Vec<Value>,
    /// `to_device.events`.
    pub to_device: Vec<Value>,
    /// `device_lists`.
    pub device_lists: DeviceLists,
    /// `device_one_time_keys_count` and `device_unused_fallback_key_types`.
    pub key_counts: KeyCounts,
}

impl SyncResponse {
    /// Whether nothing is new: no room, no event and no device-list change.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.joined_rooms.is_empty()
            && self.invited_rooms.is_empty()
            && self.left_rooms.is_empty()
            && self.knocked_rooms.is_empty()
            && self.presence.is_empty()
            && self.account_data.is_empty()
            && self.to_device.is_empty()
            && self.device_lists.is_empty()
    }

    /// The JSON body of the answer.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "next_batch": self.next_batch.to_string(),
            "rooms": {
                "join": self.joined_rooms,
                "invite": self.invited_rooms,
                "leave": self.left_rooms,
                "knock": self.knocked_rooms,
            },
            "presence": {"events": self.presence},
            "account_data": {"events": self.account_data},
            "to_device": {"events": self.to_device},
            "device_lists": self.device_lists.to_json(),
            "device_one_time_keys_count": self.key_counts.one_time_json(),
            "device_unused_fallback_key_types": self.key_counts.unused_fallback_json(),
        })
    }
}

/// Builds every section of the answer for `ctx`.
///
/// # Errors
///
/// The error of the first section that fails.
pub async fn build_response(ctx: &SyncContext<'_>) -> Result<SyncResponse, MatrixError> {
    let to_device = build_to_device_events(ctx).await?;
    let mut next_batch = ctx.since.map_or(ctx.now, |since| since.max(ctx.now));
    next_batch.to_device = to_device.position;
    Ok(SyncResponse {
        next_batch,
        joined_rooms: build_joined_rooms(ctx).await?,
        invited_rooms: build_invited_rooms(ctx).await?,
        left_rooms: build_left_rooms(ctx).await?,
        knocked_rooms: build_knocked_rooms(ctx).await?,
        presence: build_presence_events(ctx).await?,
        account_data: build_global_account_data(ctx).await?,
        to_device: to_device.events,
        device_lists: build_device_lists(ctx).await?,
        key_counts: build_key_counts(ctx).await?,
    })
}
