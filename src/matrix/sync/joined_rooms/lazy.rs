//! Lazy loading of members: which `m.room.member` events a room's `state` carries.
//!
//! With `lazy_load_members` in the filter, the state holds the member events
//! of the timeline's senders and of the requesting user, not every member's.
//! Unless the filter sets `include_redundant_members`, a member the device
//! was already sent is not sent again: `matrix_lazy_members_sent` remembers
//! what each device has, and an initial or `full_state` sync (or a room sent
//! whole) forgets it, as the client starts over then. A member whose event
//! changed is in the state delta and is sent whatever the record says.
//!
//! The members the room's `summary` names as heroes are sent too, by
//! [`hero_members`], so a client can name a room that has no name.

use std::collections::{BTreeSet, HashSet};

use ruma::events::StateEventType;

use super::timeline::Timeline;
use crate::{
    matrix::{error::MatrixError, state::StateMap, sync::context::SyncContext},
    models::{
        matrix_event::MatrixEvent,
        matrix_lazy_members_sent::{self, SentKey},
        matrix_room_state::current_state_event,
    },
};

/// What [`hero_members`] needs to know about the room.
#[derive(Clone, Copy, Debug)]
pub(super) struct HeroRequest<'a> {
    /// The room.
    pub(super) room_id: &'a str,
    /// The user IDs of the summary's heroes.
    pub(super) heroes: &'a [String],
    /// The room's timeline in this response.
    pub(super) timeline: &'a [MatrixEvent],
    /// The room's state events in this response so far.
    pub(super) state: &'a [MatrixEvent],
}

/// What [`narrow`] needs to know about the room.
#[derive(Clone, Copy, Debug)]
pub(super) struct LazyRequest<'a> {
    /// The room.
    pub(super) room_id: &'a str,
    /// The state a sender's member event is taken from: that at the start of the
    /// timeline, filled in from the end of the range.
    pub(super) members: &'a StateMap,
    /// The room's timeline in this response.
    pub(super) timeline: &'a Timeline,
    /// Whether the room is sent whole: the client has nothing of it.
    pub(super) fresh: bool,
}

/// Whether member events are sent only for the timeline's senders.
pub(super) const fn loads_members(ctx: &SyncContext<'_>) -> bool {
    ctx.filter.room.state.lazy_load_members || ctx.filter.room.timeline.lazy_load_members
}

/// Whether members the device already has are sent again.
const fn sends_redundant(ctx: &SyncContext<'_>) -> bool {
    ctx.filter.room.state.include_redundant_members
        || ctx.filter.room.timeline.include_redundant_members
}

/// Whether `kind` is the type of member events.
fn is_member(kind: &StateEventType) -> bool {
    *kind == StateEventType::RoomMember
}

/// Forgets every member the requesting device was sent, for an initial or `full_state` sync.
pub(super) async fn reset_device(ctx: &SyncContext<'_>) -> Result<(), MatrixError> {
    let _removed =
        matrix_lazy_members_sent::clear_device(&ctx.state.db, ctx.user_id, ctx.device_id).await?;
    Ok(())
}

/// The senders of the timeline's events.
fn senders_of(timeline: &Timeline) -> BTreeSet<&str> {
    timeline
        .events
        .iter()
        .map(|event| event.sender.as_str())
        .collect()
}

/// `entries` without the member events of anyone but `senders` and the user.
fn wanted(ctx: &SyncContext<'_>, entries: StateMap, senders: &BTreeSet<&str>) -> StateMap {
    entries
        .into_iter()
        .filter(|((kind, state_key), _)| {
            !is_member(kind)
                || state_key.as_str() == ctx.user_id
                || senders.contains(state_key.as_str())
        })
        .collect()
}

/// The members of `senders` in the request's member state that `kept` lacks.
fn from_start(request: &LazyRequest<'_>, senders: &BTreeSet<&str>, kept: &StateMap) -> StateMap {
    request
        .members
        .iter()
        .filter(|((kind, state_key), _)| is_member(kind) && senders.contains(state_key.as_str()))
        .filter(|(slot, _)| !kept.contains_key(*slot))
        .map(|(slot, event_id)| (slot.clone(), event_id.clone()))
        .collect()
}

/// `members` without the ones the device was already sent.
async fn unseen(
    ctx: &SyncContext<'_>,
    key: &SentKey<'_>,
    mut members: StateMap,
) -> Result<StateMap, MatrixError> {
    if members.is_empty() {
        return Ok(members);
    }
    let asked: Vec<String> = members
        .keys()
        .map(|(_, state_key)| state_key.clone())
        .collect();
    let known = matrix_lazy_members_sent::sent_among(&ctx.state.db, key, &asked).await?;
    members.retain(|(_, state_key), _| !known.contains(state_key));
    Ok(members)
}

/// Records that the device is sent the member events of `state`.
async fn record_sent(
    ctx: &SyncContext<'_>,
    key: &SentKey<'_>,
    state: &StateMap,
) -> Result<(), MatrixError> {
    let sent: Vec<String> = state
        .keys()
        .filter(|(kind, _)| is_member(kind))
        .map(|(_, state_key)| state_key.clone())
        .collect();
    if !sent.is_empty() {
        matrix_lazy_members_sent::record(&ctx.state.db, key, &sent).await?;
    }
    Ok(())
}

/// The current member events of the heroes that the response does not carry yet.
///
/// With lazy loading the client has no member list to name an unnamed room
/// from, so the heroes' member events join the state, as Synapse does. A hero
/// whose event is in the timeline or the state already is skipped, and so is
/// one the device was sent before, unless the filter sets
/// `include_redundant_members`. The heroes returned are recorded as sent.
pub(super) async fn hero_members(
    ctx: &SyncContext<'_>,
    request: &HeroRequest<'_>,
) -> Result<Vec<MatrixEvent>, MatrixError> {
    if !loads_members(ctx) || request.heroes.is_empty() {
        return Ok(Vec::new());
    }
    let carried: HashSet<&str> = request
        .timeline
        .iter()
        .chain(request.state)
        .map(|event| event.event_id.as_str())
        .collect();
    let mut members = Vec::new();
    for hero in request.heroes {
        let current =
            current_state_event(&ctx.state.db, request.room_id, "m.room.member", hero).await?;
        members.extend(current.filter(|event| !carried.contains(event.event_id.as_str())));
    }
    if sends_redundant(ctx) {
        return Ok(members);
    }
    let key = SentKey {
        user: ctx.user_id,
        device: ctx.device_id,
        room: request.room_id,
    };
    let asked: Vec<String> = members
        .iter()
        .filter_map(|event| event.state_key.clone())
        .collect();
    let known = matrix_lazy_members_sent::sent_among(&ctx.state.db, &key, &asked).await?;
    members.retain(|event| {
        event
            .state_key
            .as_ref()
            .is_some_and(|state_key| !known.contains(state_key))
    });
    let sent: Vec<String> = members
        .iter()
        .filter_map(|event| event.state_key.clone())
        .collect();
    if !sent.is_empty() {
        matrix_lazy_members_sent::record(&ctx.state.db, &key, &sent).await?;
    }
    Ok(members)
}

/// `entries` cut down to the member events the client needs, and recorded as sent.
///
/// The member events of `entries` (the state delta, or the whole state) are
/// kept for the timeline's senders and the user. The senders' members that
/// the delta lacks come from the start state, unless the device has them.
pub(super) async fn narrow(
    ctx: &SyncContext<'_>,
    entries: StateMap,
    request: &LazyRequest<'_>,
) -> Result<StateMap, MatrixError> {
    if sends_redundant(ctx) {
        let senders = senders_of(request.timeline);
        let mut kept = wanted(ctx, entries, &senders);
        kept.extend(from_start(request, &senders, &kept));
        return Ok(kept);
    }
    let key = SentKey {
        user: ctx.user_id,
        device: ctx.device_id,
        room: request.room_id,
    };
    if request.fresh {
        let _removed = matrix_lazy_members_sent::clear_room(&ctx.state.db, &key).await?;
    }
    let senders = senders_of(request.timeline);
    let mut kept = wanted(ctx, entries, &senders);
    let extras = from_start(request, &senders, &kept);
    let extras = if request.fresh {
        extras
    } else {
        unseen(ctx, &key, extras).await?
    };
    kept.extend(extras);
    record_sent(ctx, &key, &kept).await?;
    Ok(kept)
}
