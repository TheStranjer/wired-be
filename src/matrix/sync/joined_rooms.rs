//! The `rooms.join` section of a sync response: the rooms the user is in.
//!
//! [`build_joined_rooms`] gives each joined room its `timeline`, its `state`
//! and its `ephemeral` and `account_data` (typing, receipts, tags
//! and read markers), as Synapse's `_generate_room_entry` does:
//!
//! - An initial sync, a room the user joined since `since` and `full_state`
//!   send the room whole: the newest events up to the filter's `limit` as the
//!   timeline (`limited` when there are older ones, with a `prev_batch` to
//!   page back from) and the room's state at the start of the timeline and at
//!   the end of the range, less the events of the timeline. A room joined since
//!   `since` is also `limited` when the user may see an earlier event the
//!   timeline leaves out, whatever the timeline filter dropped, since the
//!   client has none of its history.
//! - A room seen afresh (an initial sync, a room joined since `since`, or one
//!   sent anew below) has its timeline in topological order, as Synapse's
//!   `_load_filtered_recents`: the newest events by depth among those persisted
//!   up to `now.rooms`, so an event of another fork that arrived late sits at
//!   its depth rather than at the end. Its `prev_batch` is the topological
//!   token just before the first event. Every other timeline, `full_state`
//!   with `since` included, is in stream order with a stream-token
//!   `prev_batch` (see the `timeline` submodule).
//! - An incremental sync sends the rooms that gained events in
//!   `(since.rooms, now.rooms]`: those events as the timeline, and that state
//!   less also the state at `since` (see the `state` submodule). A room whose
//!   timeline, state delta, ephemeral events and account data are all empty is
//!   left out.
//! - When one of those events follows a gap (a prev event this server does
//!   not have, see [`last_gap`]), the timeline
//!   starts at the newest such event, is `limited`, and its `prev_batch`
//!   leads to the history before the gap; the state delta covers the gap, as
//!   in Synapse's `get_timeline_gaps`. Events from before the gap are not sent
//!   in the timeline.
//! - Events of ignored users are left out of timelines (state events stay).
//!   When the ignore list changed since `since`, every joined room is sent
//!   afresh as a `limited` timeline with its state, so events of users who
//!   were un-ignored appear and the client re-reads what it has.
//! - A room whose partial state was completed in `(since.rooms, now.rooms]`
//!   is sent the same way, as if newly joined: the members the resync added
//!   are older than the client's position, so no delta would carry them
//!   (Synapse's `un_partial_stated_room_stream`).
//!
//! Each room also carries a `summary` (member counts and heroes) when it is
//! sent whole or its memberships or name changed. A device that loads
//! members lazily is not sent a member it already has again, and gets the
//! member events of the summary's heroes in the `state` (see the `lazy`
//! submodule). The `state` also holds the changes of events the timeline
//! filter skipped or of another fork of the DAG, which the timeline does not
//! carry.
//!
//! Events carry `unsigned.transaction_id` when the requesting device sent
//! them.
//!
//! Each room also carries its `unread_notifications` (see the `counts`
//! submodule), and `unread_thread_notifications` when the filter asks. An
//! incremental sync sends a room whose user's own read receipt moved since
//! `since`, even with no new events, so the counts it lowered reach the client.
//!
//! An event is positioned by its `stream_ordering`; the per-room
//! persist lock does not order rooms against each other, so an event that
//! commits after a later position was handed out and read can be missed.

mod counts;
mod extras;
mod lazy;
pub(super) mod state;
mod summary;
pub(super) mod timeline;

use std::collections::BTreeSet;

use ruma::events::StateEventType;
use serde_json::{Map, Value, json};

use self::{
    counts::{RoomCounts, room_counts},
    extras::{Extras, RoomExtra, gather_extras},
    lazy::{HeroRequest, hero_members, reset_device},
    state::{StateRequest, state_at, state_events},
    summary::{SummaryRequest, build as build_summary},
    timeline::{Order, Timeline, gather, left_out},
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
        matrix_event_stream::{StreamRange, last_gap, rooms_with_events},
        matrix_partial_state::completed_between,
        matrix_receipt::rooms_read_between,
        matrix_room_state,
    },
};

/// How much of a joined room is sent.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scope {
    /// Only what changed since the client's position.
    Changes,
    /// The whole room, with its full state, whatever the client has.
    Whole,
    /// The whole room, its timeline reported `limited` whatever its length.
    ///
    /// Used when the ignore list changed or the room's partial state was
    /// completed: the room is a fresh view of itself.
    Fresh,
}

impl Scope {
    /// Whether the whole room is sent, with its full state.
    const fn is_whole(self) -> bool {
        !matches!(self, Self::Changes)
    }

    /// Whether the timeline is reported `limited` whatever its length.
    const fn forces_limited(self) -> bool {
        matches!(self, Self::Fresh)
    }
}

/// How one joined room is sent.
#[derive(Clone, Debug, PartialEq, Eq)]
struct RoomPlan {
    /// The room.
    room_id: String,
    /// The stream position the room's events start after.
    after: i64,
    /// How much of the room is sent.
    scope: Scope,
    /// Whether the user's own read receipt in the room moved since the client's position.
    read_moved: bool,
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
                scope: Scope::Whole,
                read_moved: false,
            })
            .collect());
    };
    let refresh = ctx.ignore_list_changed;
    let scope = if refresh {
        Scope::Fresh
    } else if ctx.full_state {
        Scope::Whole
    } else {
        Scope::Changes
    };
    let after = position(since.rooms);
    let up_to = position(ctx.now.rooms);
    let changed: BTreeSet<String> = rooms_with_events(&ctx.state.db, &candidates, after, up_to)
        .await?
        .into_iter()
        .collect();
    let completed: BTreeSet<String> = completed_between(&ctx.state.db, &candidates, after, up_to)
        .await?
        .into_iter()
        .collect();
    let receipts = (position(since.receipts), position(ctx.now.receipts));
    let read: BTreeSet<String> =
        rooms_read_between(&ctx.state.db, ctx.user_id, &candidates, receipts)
            .await?
            .into_iter()
            .collect();
    Ok(candidates
        .into_iter()
        .filter(|room_id| {
            ctx.full_state
                || refresh
                || changed.contains(room_id)
                || completed.contains(room_id)
                || read.contains(room_id)
                || extras.has(room_id)
        })
        .map(|room_id| {
            let anew = refresh || completed.contains(&room_id);
            RoomPlan {
                after: if anew { 0 } else { after },
                scope: if anew { Scope::Fresh } else { scope },
                read_moved: read.contains(&room_id),
                room_id,
            }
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
///
/// Its `prev_batch` is the position just before the first event: for a
/// stream-ordered timeline the stream token
/// ([`StreamToken::prev_batch`](super::token::StreamToken::prev_batch)), for a
/// topological one the topological token
/// ([`TopologicalToken::before`](super::token::TopologicalToken::before)), as
/// Synapse's pagination of each ends on.
pub(super) fn timeline_json(
    ctx: &SyncContext<'_>,
    timeline: &Timeline,
    events: Vec<Value>,
) -> Value {
    let mut object = Map::new();
    drop(object.insert("events".to_owned(), Value::Array(events)));
    drop(object.insert("limited".to_owned(), json!(timeline.limited)));
    if let Some(first) = timeline.events.first() {
        let prev_batch = match timeline.order {
            Order::Stream => {
                let next_batch = ctx.since.map_or(ctx.now, |since| since.max(ctx.now));
                next_batch.prev_batch(first)
            }
            Order::Topological => TopologicalToken::before(first).to_string(),
        };
        drop(object.insert("prev_batch".to_owned(), json!(prev_batch)));
    }
    Value::Object(object)
}

/// The plan for the room, sent whole when the user was not in it at `since`.
async fn settle(
    ctx: &SyncContext<'_>,
    plan: RoomPlan,
) -> Result<(RoomPlan, Option<StateMap>), MatrixError> {
    if plan.scope.is_whole() {
        return Ok((plan, None));
    }
    let since = state_at(ctx, &plan.room_id, plan.after).await?;
    if was_joined(ctx, &since).await? {
        return Ok((plan, Some(since)));
    }
    Ok((
        RoomPlan {
            after: 0,
            scope: Scope::Whole,
            ..plan
        },
        None,
    ))
}

/// The user IDs in the `m.heroes` of a room's `summary`, if it has any.
fn heroes_of(summary: Option<&Value>) -> Vec<String> {
    summary
        .and_then(|summary| summary.get("m.heroes"))
        .and_then(Value::as_array)
        .map_or_else(Vec::new, |names| {
            names
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
}

/// The room's `state` events in the sync form and its `summary`, if it has one.
///
/// With lazy loading, the heroes of the summary have their member events in the state.
async fn state_section(
    ctx: &SyncContext<'_>,
    plan: &RoomPlan,
    since_state: Option<&StateMap>,
    timeline: &Timeline,
) -> Result<(Vec<Value>, Option<Value>), MatrixError> {
    let up_to = position(ctx.now.rooms);
    let mut state_rows = state_events(
        ctx,
        &StateRequest {
            room_id: &plan.room_id,
            since_state,
            timeline,
            up_to,
        },
    )
    .await?;
    let summary = build_summary(
        ctx,
        &SummaryRequest {
            room_id: &plan.room_id,
            after: plan.after,
            up_to,
            fresh: plan.scope.is_whole(),
            timeline: &timeline.events,
            state: &state_rows,
        },
    )
    .await?;
    let heroes = hero_members(
        ctx,
        &HeroRequest {
            room_id: &plan.room_id,
            heroes: &heroes_of(summary.as_ref()),
            timeline: &timeline.events,
            state: &state_rows,
        },
    )
    .await?;
    state_rows.extend(heroes);
    let state = finish(ctx, render(ctx, &state_rows).await?, |event| {
        ctx.filter.room.state.matches(event)
    });
    Ok((state, summary))
}

/// One joined room's entry, or `None` for an incremental room with nothing to report.
async fn build_room(
    ctx: &SyncContext<'_>,
    plan: RoomPlan,
    extra: RoomExtra,
    counts: &RoomCounts,
) -> Result<Option<Value>, MatrixError> {
    let was_incremental = !plan.scope.is_whole();
    let (plan, since_state) = settle(ctx, plan).await?;
    let newly_joined = was_incremental && plan.scope.is_whole();
    let up_to = position(ctx.now.rooms);
    let mut range = StreamRange {
        room_id: &plan.room_id,
        after: plan.after,
        up_to,
    };
    let gap = match plan.scope {
        Scope::Changes => last_gap(&ctx.state.db, &range).await?,
        Scope::Whole | Scope::Fresh => None,
    };
    if let Some(at) = gap {
        // The timeline starts at the event after the gap; the state delta
        // (from the client's position to the timeline's start) covers the gap.
        range.after = at.saturating_sub(1).max(range.after);
    }
    // A room seen afresh is a historical section of the room, in topological
    // order; what changed since the client's position is in stream order.
    let afresh = ctx.since.is_none() || newly_joined || plan.scope.forces_limited();
    let order = if afresh {
        Order::Topological
    } else {
        Order::Stream
    };
    let mut timeline = gather(ctx, &range, order).await?;
    timeline.limited |= plan.scope.forces_limited() || gap.is_some();
    if newly_joined && !timeline.limited {
        timeline.limited = left_out(ctx, &range, &timeline).await?;
    }
    let (state, summary) = state_section(ctx, &plan, since_state.as_ref(), &timeline).await?;
    let nothing_new =
        timeline.events.is_empty() && state.is_empty() && extra.is_empty() && summary.is_none();
    if !plan.scope.is_whole() && !plan.read_moved && nothing_new {
        return Ok(None);
    }
    let events = finish(ctx, render(ctx, &timeline.events).await?, |_event| true);
    let mut entry =
        counts.entry_fields(ctx.filter.room.timeline.unread_thread_notifications.is_on());
    for (key, section) in [
        ("timeline", timeline_json(ctx, &timeline, events)),
        ("state", json!({"events": state})),
        ("ephemeral", json!({"events": extra.ephemeral})),
        ("account_data", json!({"events": extra.account_data})),
    ] {
        drop(entry.insert(key.to_owned(), section));
    }
    if let Some(summary) = summary {
        drop(entry.insert("summary".to_owned(), summary));
    }
    Ok(Some(Value::Object(entry)))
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
    let plans = plan_rooms(ctx, candidates, &extras).await?;
    let room_ids: Vec<String> = plans.iter().map(|plan| plan.room_id.clone()).collect();
    let mut counts = room_counts(ctx, &room_ids).await?;
    let mut rooms = Map::new();
    for plan in plans {
        let room_id = plan.room_id.clone();
        let extra = extras.take(&room_id);
        let unread = counts.remove(&room_id).unwrap_or_default();
        if let Some(entry) = build_room(ctx, plan, extra, &unread).await? {
            drop(rooms.insert(room_id, entry));
        }
    }
    Ok(rooms)
}
