//! The `state` of one joined room: what the client needs besides the timeline.
//!
//! It is the room's state as of the end of the range minus the events the
//! timeline carries: the whole state for a first sight of the room (initial
//! sync, a room just joined, `full_state`), else only what changed since the
//! client's position. The state at the start of the timeline is the base, and
//! the changes made by events the timeline filter skipped (or that the user
//! may not see) after it are added to it, so no state change goes unreported.
//! With lazy loading of members, the `m.room.member`
//! events are those of the timeline's senders and of the requesting user,
//! less the ones the device already has.

use std::collections::HashSet;

use super::{
    lazy::{self, LazyRequest},
    timeline::Timeline,
};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        state::{StateMap, diff_maps},
        sync::context::SyncContext,
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_state_group::{self, StateAt},
    },
};

/// What [`state_events`] needs to know about the room.
#[derive(Clone, Copy, Debug)]
pub(in crate::matrix::sync) struct StateRequest<'a> {
    /// The room.
    pub(in crate::matrix::sync) room_id: &'a str,
    /// The room's state at the client's position; `None` to send the whole state.
    pub(in crate::matrix::sync) since_state: Option<&'a StateMap>,
    /// The room's timeline in this response.
    pub(in crate::matrix::sync) timeline: &'a Timeline,
    /// The last stream position of the response.
    pub(in crate::matrix::sync) up_to: i64,
}

/// The room state before or after the event `event_id`; empty when none is recorded.
pub(in crate::matrix::sync) async fn state_around(
    ctx: &SyncContext<'_>,
    event_id: &str,
    at: StateAt,
) -> Result<StateMap, MatrixError> {
    let mut conn = ctx.state.db.acquire().await.map_err(AppError::from)?;
    let found = matrix_state_group::state_for_event(&mut conn, event_id, at).await?;
    Ok(found.unwrap_or_default())
}

/// The state of `room_id` as of the stream position `position`.
pub(in crate::matrix::sync) async fn state_at(
    ctx: &SyncContext<'_>,
    room_id: &str,
    position: i64,
) -> Result<StateMap, MatrixError> {
    let last = matrix_event::last_at_or_before(&ctx.state.db, room_id, position).await?;
    match last {
        Some(event) => state_around(ctx, &event.event_id, StateAt::After).await,
        None => Ok(StateMap::new()),
    }
}

/// The state at the start of the timeline: before its first event, or at the end of the range.
async fn start_state(
    ctx: &SyncContext<'_>,
    request: &StateRequest<'_>,
) -> Result<StateMap, MatrixError> {
    match request.timeline.events.first() {
        Some(first) => state_around(ctx, &first.event_id, StateAt::Before).await,
        None => state_at(ctx, request.room_id, request.up_to).await,
    }
}

/// The state at the start of the timeline, with the changes up to the end of the range.
///
/// Events the timeline leaves out (filtered by type or sender, hidden by
/// history visibility, or on another fork of the DAG) can change state after
/// the timeline's first event; their changes are in the state at the end of
/// the range, which overrides the start state.
async fn target_state(
    ctx: &SyncContext<'_>,
    request: &StateRequest<'_>,
    start: &StateMap,
) -> Result<StateMap, MatrixError> {
    let mut target = start.clone();
    if !request.timeline.events.is_empty() {
        target.extend(state_at(ctx, request.room_id, request.up_to).await?);
    }
    Ok(target)
}

/// The state events to send with the room's timeline, oldest first.
pub(in crate::matrix::sync) async fn state_events(
    ctx: &SyncContext<'_>,
    request: &StateRequest<'_>,
) -> Result<Vec<MatrixEvent>, MatrixError> {
    let start = start_state(ctx, request).await?;
    let target = target_state(ctx, request, &start).await?;
    let mut entries = request
        .since_state
        .map_or_else(|| target.clone(), |since| diff_maps(since, &target));
    if lazy::loads_members(ctx) {
        let lazy_request = LazyRequest {
            room_id: request.room_id,
            start: &target,
            timeline: request.timeline,
            fresh: request.since_state.is_none(),
        };
        entries = lazy::narrow(ctx, entries, &lazy_request).await?;
    }
    let in_timeline: HashSet<&str> = request
        .timeline
        .events
        .iter()
        .map(|event| event.event_id.as_str())
        .collect();
    let ids: Vec<String> = entries
        .values()
        .map(ToString::to_string)
        .filter(|id| !in_timeline.contains(id.as_str()))
        .collect();
    Ok(matrix_event::get_many(&ctx.state.db, &ids).await?)
}
