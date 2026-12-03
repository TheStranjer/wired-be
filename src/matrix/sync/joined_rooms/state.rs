//! The `state` of one joined room: what the client needs besides the timeline.
//!
//! It is computed as Synapse's `_calculate_state` does, on event IDs:
//!
//! `(end ∪ start) − previous − timeline`
//!
//! - `end` is the room's state at the end of the range,
//! - `start` the state before the timeline's first event (`end` when the
//!   timeline is empty),
//! - `previous` the state at the client's position, empty for a first sight of
//!   the room (initial sync, a room just joined, `full_state`),
//! - `timeline` the events the timeline carries.
//!
//! `end` brings the changes the timeline does not carry, such as those of
//! events the filter skipped or of another fork of the DAG; `start` brings the
//! values the timeline goes on to replace. When both hold a different event for
//! one state key and the client lacks both, that of `end` is sent.
//!
//! With lazy loading of members, the `m.room.member` events are those of the
//! timeline's senders and of the requesting user. A sender's member event is
//! sent even if the client's position has it, less the ones the device already
//! has.

use std::collections::HashSet;

use ruma::OwnedEventId;

use super::{
    lazy::{self, LazyRequest},
    timeline::Timeline,
};
use crate::{
    error::AppError,
    matrix::{error::MatrixError, state::StateMap, sync::context::SyncContext},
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

/// The entries of `start` and `end` whose events are in neither `previous` nor `in_timeline`.
///
/// Events are compared by ID. A key left with an event from each of `start` and
/// `end` takes that of `end`.
fn unsent(
    previous: Option<&StateMap>,
    start: &StateMap,
    end: &StateMap,
    in_timeline: &HashSet<&str>,
) -> StateMap {
    let known: HashSet<&OwnedEventId> = previous.into_iter().flat_map(StateMap::values).collect();
    start
        .iter()
        .chain(end)
        .filter(|(_, id)| !known.contains(id) && !in_timeline.contains(id.as_str()))
        .map(|(slot, id)| (slot.clone(), id.clone()))
        .collect()
}

/// The state events to send with the room's timeline, oldest first.
pub(in crate::matrix::sync) async fn state_events(
    ctx: &SyncContext<'_>,
    request: &StateRequest<'_>,
) -> Result<Vec<MatrixEvent>, MatrixError> {
    let end = state_at(ctx, request.room_id, request.up_to).await?;
    let start = match request.timeline.events.first() {
        Some(first) => state_around(ctx, &first.event_id, StateAt::Before).await?,
        None => end.clone(),
    };
    let in_timeline: HashSet<&str> = request
        .timeline
        .events
        .iter()
        .map(|event| event.event_id.as_str())
        .collect();
    let mut entries = unsent(request.since_state, &start, &end, &in_timeline);
    if lazy::loads_members(ctx) {
        // A sender's member event comes from the start of the timeline, or
        // from the end of the range when the sender had none at the start.
        let mut members = end;
        members.extend(start);
        let lazy_request = LazyRequest {
            room_id: request.room_id,
            members: &members,
            timeline: request.timeline,
            fresh: request.since_state.is_none(),
        };
        entries = lazy::narrow(ctx, entries, &lazy_request).await?;
    }
    let ids: Vec<String> = entries
        .values()
        .map(ToString::to_string)
        .filter(|id| !in_timeline.contains(id.as_str()))
        .collect();
    Ok(matrix_event::get_many(&ctx.state.db, &ids).await?)
}

#[cfg(test)]
mod tests {
    use ruma::{EventId, events::StateEventType};

    use super::*;

    /// A state map from `(type, event ID)` pairs, all with the empty state key.
    fn map(entries: &[(&str, &str)]) -> StateMap {
        entries
            .iter()
            .map(|(kind, id)| {
                (
                    (StateEventType::from(*kind), String::new()),
                    EventId::parse(*id).expect("a valid event id"),
                )
            })
            .collect()
    }

    #[test]
    fn a_first_sight_gets_both_states_less_the_timeline() {
        let start = map(&[("m.room.create", "$create"), ("m.room.topic", "$old")]);
        let end = map(&[("m.room.create", "$create"), ("m.room.topic", "$new")]);

        let sent = unsent(None, &start, &end, &HashSet::from(["$new"]));

        assert_eq!(
            sent,
            map(&[("m.room.create", "$create"), ("m.room.topic", "$old")]),
            "the value the timeline replaces, not the one it carries"
        );
    }

    #[test]
    fn the_end_of_the_range_wins_a_key_both_states_have() {
        let start = map(&[("m.room.name", "$start")]);
        let end = map(&[("m.room.name", "$end")]);

        let sent = unsent(None, &start, &end, &HashSet::new());

        assert_eq!(sent, end, "one event per key");
    }

    #[test]
    fn what_the_client_has_is_left_out() {
        let previous = map(&[("m.room.name", "$had")]);
        let start = map(&[("m.room.name", "$between")]);

        let reverted = unsent(Some(&previous), &start, &previous, &HashSet::new());
        let unchanged = unsent(Some(&previous), &previous, &previous, &HashSet::new());

        assert_eq!(reverted, start, "only the event the client lacks");
        assert!(unchanged.is_empty(), "no change, nothing to send");
    }
}
