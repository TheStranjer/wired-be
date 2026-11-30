//! The `rooms.join` section of a sync response: the rooms the user is in.
//!
//! [`build_joined_rooms`] gives each joined room its `timeline`, its `state`
//! and its `ephemeral` and `account_data` (typing, receipts, tags
//! and read markers), as Synapse's `_generate_room_entry` does:
//!
//! - An initial sync, a room the user joined since `since` and `full_state`
//!   send the room whole: the newest events up to the filter's `limit` as the
//!   timeline (`limited` when there are older ones, with a `prev_batch` to
//!   page back from) and the room's state at the start of the timeline, less
//!   the events of the timeline.
//! - An incremental sync sends the rooms that gained events in
//!   `(since.rooms, now.rooms]`: those events as the timeline, and the state
//!   changes between the state at `since` and the start of the timeline. A
//!   room whose timeline, state delta, ephemeral events and account data are
//!   all empty is left out.
//! - Events of ignored users are left out of timelines (state events stay).
//!   When the ignore list changed since `since`, every joined room is sent
//!   afresh as a `limited` timeline with its state, so events of users who
//!   were un-ignored appear and the client re-reads what it has.
//!
//! Each room also carries a `summary` (member counts and heroes) when it is
//! sent whole or its memberships or name changed. A device that loads
//! members lazily is not sent a member it already has again.
//!
//! Events carry `unsigned.transaction_id` when the requesting device sent
//! them. An event is positioned by its `stream_ordering`; the per-room
//! persist lock does not order rooms against each other, so an event that
//! commits after a later position was handed out and read can be missed.

mod extras;
mod lazy;
pub(super) mod state;
mod summary;
pub(super) mod timeline;

use std::collections::BTreeSet;

use ruma::events::StateEventType;
use serde_json::{Map, Value, json};

use self::{
    extras::{Extras, RoomExtra, gather_extras},
    lazy::reset_device,
    state::{StateRequest, state_at, state_events},
    summary::{SummaryRequest, build as build_summary},
    timeline::{Timeline, gather},
};
use super::{context::SyncContext, token::TopologicalToken};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::render::{Requester, render_events_for},
        state::StateMap,
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_event_stream::{StreamRange, rooms_with_events},
        matrix_room_state,
    },
};

/// How one joined room is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RoomPlan {
    /// The room.
    room_id: String,
    /// The stream position the room's events start after.
    after: i64,
    /// Whether the whole room is sent, with its full state, whatever the client has.
    full: bool,
    /// Whether the timeline is reported `limited` whatever its length.
    ///
    /// Set when the ignore list changed: the room is a fresh view of itself.
    limited: bool,
}

/// A stream position as the signed number the database stores.
pub(super) fn position(stream: u64) -> i64 {
    i64::try_from(stream).unwrap_or(i64::MAX)
}

/// The joined rooms of the sync and how each is sent.
async fn plan_rooms(
    ctx: &SyncContext<'_>,
    candidates: Vec<String>,
    extras: &Extras,
) -> Result<Vec<RoomPlan>, MatrixError> {
    let Some(since) = ctx.since else {
        return Ok(candidates
            .into_iter()
            .map(|room_id| RoomPlan {
                room_id,
                after: 0,
                full: true,
                limited: false,
            })
            .collect());
    };
    let refresh = ctx.ignore_list_changed;
    let after = position(since.rooms);
    let changed: BTreeSet<String> =
        rooms_with_events(&ctx.state.db, &candidates, after, position(ctx.now.rooms))
            .await?
            .into_iter()
            .collect();
    Ok(candidates
        .into_iter()
        .filter(|room_id| {
            ctx.full_state || refresh || changed.contains(room_id) || extras.has(room_id)
        })
        .map(|room_id| RoomPlan {
            room_id,
            after: if refresh { 0 } else { after },
            full: ctx.full_state || refresh,
            limited: refresh,
        })
        .collect())
}

/// Whether the user was joined to the room at the state `since`.
pub(super) async fn was_joined(
    ctx: &SyncContext<'_>,
    since: &StateMap,
) -> Result<bool, MatrixError> {
    let slot = (StateEventType::RoomMember, ctx.user_id.to_owned());
    let Some(member) = since.get(&slot) else {
        return Ok(false);
    };
    let stored = matrix_event::get(&ctx.state.db, member.as_str()).await?;
    Ok(stored.is_some_and(|event| {
        event
            .json
            .pointer("/content/membership")
            .and_then(Value::as_str)
            == Some("join")
    }))
}

/// `events` in the sync form: filtered by `keep`, without `room_id`, trimmed to `event_fields`.
pub(super) fn finish<F: Fn(&Value) -> bool>(
    ctx: &SyncContext<'_>,
    events: Vec<Value>,
    keep: F,
) -> Vec<Value> {
    events
        .into_iter()
        .filter(keep)
        .map(|mut event| {
            if let Some(object) = event.as_object_mut() {
                drop(object.remove("room_id"));
            }
            ctx.filter.project_event(event)
        })
        .collect()
}

/// The sync form of the stored `rows`, with the requesting device's transaction ids.
pub(super) async fn render(
    ctx: &SyncContext<'_>,
    rows: &[MatrixEvent],
) -> Result<Vec<Value>, MatrixError> {
    let mut conn = ctx.state.db.acquire().await.map_err(AppError::from)?;
    let requester = Requester {
        user_id: ctx.user_id,
        device_id: ctx.device_id,
    };
    Ok(render_events_for(&mut conn, requester, rows, ctx.now_ms).await?)
}

/// The `timeline` object of a room.
pub(super) fn timeline_json(timeline: &Timeline, events: Vec<Value>) -> Value {
    let mut object = Map::new();
    drop(object.insert("events".to_owned(), Value::Array(events)));
    drop(object.insert("limited".to_owned(), json!(timeline.limited)));
    if let Some(first) = timeline.events.first() {
        let before_first = TopologicalToken {
            topological: u64::try_from(first.topological_ordering).unwrap_or(0),
            stream: u64::try_from(first.stream_ordering).unwrap_or(0),
        };
        drop(object.insert("prev_batch".to_owned(), json!(before_first.to_string())));
    }
    Value::Object(object)
}

/// The plan for the room, sent whole when the user was not in it at `since`.
async fn settle(
    ctx: &SyncContext<'_>,
    plan: RoomPlan,
) -> Result<(RoomPlan, Option<StateMap>), MatrixError> {
    if plan.full {
        return Ok((plan, None));
    }
    let since = state_at(ctx, &plan.room_id, plan.after).await?;
    if was_joined(ctx, &since).await? {
        return Ok((plan, Some(since)));
    }
    Ok((
        RoomPlan {
            after: 0,
            full: true,
            ..plan
        },
        None,
    ))
}

/// One joined room's entry, or `None` for an incremental room with nothing to report.
async fn build_room(
    ctx: &SyncContext<'_>,
    plan: RoomPlan,
    extra: RoomExtra,
) -> Result<Option<Value>, MatrixError> {
    let (plan, since_state) = settle(ctx, plan).await?;
    let up_to = position(ctx.now.rooms);
    let range = StreamRange {
        room_id: &plan.room_id,
        after: plan.after,
        up_to,
    };
    let mut timeline = gather(ctx, &range).await?;
    timeline.limited |= plan.limited;
    let state_rows = state_events(
        ctx,
        &StateRequest {
            room_id: &plan.room_id,
            since_state: since_state.as_ref(),
            timeline: &timeline,
            up_to,
        },
    )
    .await?;
    let state = finish(ctx, render(ctx, &state_rows).await?, |event| {
        ctx.filter.room.state.matches(event)
    });
    let summary = build_summary(
        ctx,
        &SummaryRequest {
            room_id: &plan.room_id,
            after: plan.after,
            up_to,
            fresh: plan.full,
            timeline: &timeline.events,
            state: &state_rows,
        },
    )
    .await?;
    if !plan.full
        && timeline.events.is_empty()
        && state.is_empty()
        && extra.is_empty()
        && summary.is_none()
    {
        return Ok(None);
    }
    let events = finish(ctx, render(ctx, &timeline.events).await?, |_event| true);
    let mut entry = json!({
        "timeline": timeline_json(&timeline, events),
        "state": {"events": state},
        "ephemeral": {"events": extra.ephemeral},
        "account_data": {"events": extra.account_data},
    });
    if let (Some(summary), Some(object)) = (summary, entry.as_object_mut()) {
        drop(object.insert("summary".to_owned(), summary));
    }
    Ok(Some(entry))
}

/// The `rooms.join` section: room ID to joined room.
///
/// # Errors
///
/// [`MatrixError`] `M_UNKNOWN` (500) when the database fails or a stored event
/// cannot be served.
pub async fn build_joined_rooms(ctx: &SyncContext<'_>) -> Result<Map<String, Value>, MatrixError> {
    let joined = matrix_room_state::rooms_for_user(&ctx.state.db, ctx.user_id, "join").await?;
    let candidates: Vec<String> = joined
        .into_iter()
        .filter(|room_id| ctx.filter.room.matches_room(room_id))
        .collect();
    if ctx.since.is_none() || ctx.full_state {
        reset_device(ctx).await?;
    }
    let mut extras = gather_extras(ctx, &candidates).await?;
    let mut rooms = Map::new();
    for plan in plan_rooms(ctx, candidates, &extras).await? {
        let room_id = plan.room_id.clone();
        let extra = extras.take(&room_id);
        if let Some(entry) = build_room(ctx, plan, extra).await? {
            drop(rooms.insert(room_id, entry));
        }
    }
    Ok(rooms)
}
