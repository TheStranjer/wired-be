//! The `rooms.leave` section of a sync response: the rooms the user left.
//!
//! A room is listed when the user's membership is `leave` (they left, were
//! kicked or rejected an invite) or `ban` and the member event was persisted
//! after the client's position. An initial sync lists them only when the
//! filter asks for `include_leave`, and leave out the rooms the user forgot;
//! an incremental sync lists a leave in its range whether or not the room was
//! forgotten since.
//!
//! Each room has the `timeline` up to and including the member event, in
//! stream order (a left room's timeline is never topological), and the
//! `state` at that point as [`build_joined_rooms`] would
//! send it (the changes since the client's position when it had the room, the
//! whole state otherwise). A user who was not joined just before the member
//! event, such as one who rejected an invite, gets no state: the room's state
//! was never theirs to see. A rejected invite to a room this server is not in
//! has no history here; its timeline is the leave event alone.
//!
//! A joined room that is now left is only here: [`build_joined_rooms`]
//! lists the rooms whose membership is `join`.
//!
//! [`build_joined_rooms`]: super::joined_rooms::build_joined_rooms

use serde_json::{Map, Value, json};

use super::{
    context::SyncContext,
    joined_rooms::{
        finish, position, render,
        state::{StateRequest, state_around, state_at, state_events},
        timeline::{Order, Timeline, gather},
        timeline_json, was_joined,
    },
};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::client_format::{SerializeContext, to_sync_event},
        room_version::SupportedRoomVersion,
        signing,
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_event_stream::StreamRange,
        matrix_membership_sync::{MembershipRange, changed_in_range},
        matrix_room_state::MatrixMembership,
        matrix_state_group::StateAt,
    },
};

/// The `state` events of a left room, oldest first.
///
/// Empty unless the user was joined just before the leave event.
async fn left_state(
    ctx: &SyncContext<'_>,
    leave: &MatrixEvent,
    after: i64,
    timeline: &Timeline,
) -> Result<Vec<Value>, MatrixError> {
    let before = state_around(ctx, &leave.event_id, StateAt::Before).await?;
    if !was_joined(ctx, &before).await? {
        return Ok(Vec::new());
    }
    let mut since_state = None;
    if ctx.since.is_some() && !ctx.full_state {
        let at_since = state_at(ctx, &leave.room_id, after).await?;
        if was_joined(ctx, &at_since).await? {
            since_state = Some(at_since);
        }
    }
    let request = StateRequest {
        room_id: &leave.room_id,
        since_state: since_state.as_ref(),
        timeline,
        up_to: leave.stream_ordering,
    };
    let rows = state_events(ctx, &request).await?;
    Ok(finish(ctx, render(ctx, &rows).await?, |event| {
        ctx.filter.room.state.matches(event)
    }))
}

/// The room entry for a leave event held as an outlier: the event alone.
fn outlier_room(ctx: &SyncContext<'_>, leave: &MatrixEvent) -> Result<Value, MatrixError> {
    let pdu = signing::to_canonical_object(&leave.json).map_err(|err| {
        AppError::Internal(format!("event {} is not a PDU: {err}", leave.event_id))
    })?;
    let event = to_sync_event(
        &pdu,
        SerializeContext {
            event_id: &leave.event_id,
            room_id: &leave.room_id,
            room_version: SupportedRoomVersion::DEFAULT,
            now_ms: ctx.now_ms,
            requesting_device: Some(ctx.device_id),
            transaction: None,
            previous_state: None,
            membership: leave
                .json
                .pointer("/content/membership")
                .and_then(Value::as_str),
            redaction: None,
            bundled_aggregations: None,
        },
    );
    let events = finish(ctx, vec![event], |_event| true);
    Ok(json!({
        "timeline": {"events": events, "limited": false},
        "state": {"events": []},
        "account_data": {"events": []},
    }))
}

/// The entry of one left room, or `None` when its member event is not stored.
async fn left_room(
    ctx: &SyncContext<'_>,
    row: &MatrixMembership,
) -> Result<Option<Value>, MatrixError> {
    let Some(leave) = matrix_event::get(&ctx.state.db, &row.event_id).await? else {
        return Ok(None);
    };
    if leave.outlier {
        return outlier_room(ctx, &leave).map(Some);
    }
    let after = ctx.since.map_or(0, |since| position(since.rooms));
    let range = StreamRange {
        room_id: &row.room_id,
        after,
        up_to: leave.stream_ordering,
    };
    let timeline = gather(ctx, &range, Order::Stream).await?;
    let state = left_state(ctx, &leave, after, &timeline).await?;
    let events = finish(ctx, render(ctx, &timeline.events).await?, |_event| true);
    let timeline_section = timeline_json(ctx, &timeline, events);
    Ok(Some(json!({
        "timeline": timeline_section,
        "state": {"events": state},
        "account_data": {"events": []},
    })))
}

/// The `rooms.leave` section: room ID to left room.
///
/// # Errors
///
/// [`MatrixError`] `M_UNKNOWN` (500) when the database fails or a stored event
/// cannot be served.
pub async fn build_left_rooms(ctx: &SyncContext<'_>) -> Result<Map<String, Value>, MatrixError> {
    let mut rooms = Map::new();
    if ctx.since.is_none() && !ctx.filter.room.include_leave {
        return Ok(rooms);
    }
    let range = MembershipRange {
        user_id: ctx.user_id,
        memberships: &["leave", "ban"],
        after: ctx.since.map_or(0, |since| position(since.rooms)),
        up_to: position(ctx.now.rooms),
        include_forgotten: ctx.since.is_some(),
    };
    for row in changed_in_range(&ctx.state.db, &range).await? {
        if !ctx.filter.room.matches_room(&row.room_id) {
            continue;
        }
        if let Some(entry) = left_room(ctx, &row).await? {
            drop(rooms.insert(row.room_id, entry));
        }
    }
    Ok(rooms)
}
