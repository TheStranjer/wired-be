//! The `rooms.knock` section of a sync response: the rooms the user knocked on.
//!
//! A room is listed when the user's membership is `knock` and the knock event
//! was persisted after the client's position (every knock on an initial
//! sync). Its `knock_state.events` are the stripped state the knocker needs to
//! show the pending knock:
//!
//! - for a room this server holds, the create, join rules, name, avatar,
//!   canonical alias, encryption and topic events of the state at the knock,
//!   then the knock's own `m.room.member` event;
//! - for a knock on a room on another server, the `knock_room_state` that
//!   server answered `send_knock` with (kept in `matrix_knock_room_state`),
//!   plus the knock event unless that state already holds it.
//!
//! A knock that is accepted (an invite arrives) moves to `rooms.invite` and
//! one that is denied or rescinded to `rooms.leave`, since the membership is
//! no longer `knock`.

use serde_json::{Map, Value, json};

use super::{
    context::SyncContext,
    invited_rooms::{has_member_event, invite_event, local_state, stripped_list},
    joined_rooms::position,
};
use crate::{
    matrix::error::MatrixError,
    models::{
        matrix_knock_room_state,
        matrix_membership_sync::{MembershipRange, changed_in_range},
        matrix_room_state::MatrixMembership,
    },
};

/// The `knock_state` of one knock.
async fn knock_entry(ctx: &SyncContext<'_>, row: &MatrixMembership) -> Result<Value, MatrixError> {
    let remote = matrix_knock_room_state::get(&ctx.state.db, &row.room_id, ctx.user_id).await?;
    let mut events = match &remote {
        Some(knock) => stripped_list(&knock.knock_room_state),
        None => local_state(ctx, &row.event_id).await?,
    };
    if !has_member_event(&events, ctx.user_id) {
        events.push(invite_event(ctx, row).await?);
    }
    Ok(json!({"knock_state": {"events": events}}))
}

/// The `rooms.knock` section: room ID to knock.
///
/// # Errors
///
/// [`MatrixError`] `M_UNKNOWN` (500) when the database fails or a stored event
/// cannot be served.
pub async fn build_knocked_rooms(ctx: &SyncContext<'_>) -> Result<Map<String, Value>, MatrixError> {
    let range = MembershipRange {
        user_id: ctx.user_id,
        memberships: &["knock"],
        after: ctx.since.map_or(0, |since| position(since.rooms)),
        up_to: position(ctx.now.rooms),
        include_forgotten: false,
    };
    let mut rooms = Map::new();
    for row in changed_in_range(&ctx.state.db, &range).await? {
        if !ctx.filter.room.matches_room(&row.room_id) {
            continue;
        }
        let entry = knock_entry(ctx, &row).await?;
        drop(rooms.insert(row.room_id, entry));
    }
    Ok(rooms)
}
