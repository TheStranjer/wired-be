//! Storing a verified join: the room, its events as outliers, then the join.
//!
//! The room is recorded with its version first, so its events have a room to
//! belong to. The auth chain and the state are persisted as one set, in the
//! order of its events' auth events (see [`auth_order`]), as outliers: a
//! resident server leaves out of the chain what is in the state, so the two
//! only make sense together. An outlier is checked against its own auth
//! events only and moves nothing.
//!
//! A join that failed part-way must not poison the next try. An outlier is
//! stored even when it is rejected, and an event whose auth event was not
//! stored yet is rejected for lack of data, as are the events that depend on
//! it; left alone, the same events would come back from the next `send_join`
//! as known, still rejected. So before persisting, the answer's events that
//! are stored as rejected outliers are forgotten (see
//! [`matrix_event::forget_rejected_outliers`]) and checked afresh, now that
//! the whole answer is stored in auth order. An event that fails for a real
//! reason (a bad power level, a banned sender) fails again, so it stays
//! rejected. If the store fails before the join is persisted, the room's
//! record (and its partial-state flag) is removed when this attempt wrote it,
//! so the room reads as unknown again and a later `POST /join` starts a fresh
//! remote join instead of treating the room as held with no create event.
//!
//! The room's state at the join is the state the server returned, minus
//! events that were rejected. The join is then persisted as an ordinary
//! event with that state as its context, which makes it the room's only
//! forward extremity and its state after the room's current state.
//!
//! A partial join (the members were left out) marks the room
//! `partial_state` right after recording it, with the servers the answer
//! named, so that the join's own fan-out already reaches them. The returned
//! state is known to be incomplete, so the join is authorised against its own
//! `auth_events` instead (as Synapse does); it still takes the returned
//! state as its context.
//!
//! A room a local user is joined to already can be joined again through
//! another server (a second user, while the state is partial or their invite
//! is an outlier). The members a partial answer leaves out are then kept from
//! the current state, and a room whose state is complete stays complete (see
//! [`held_members`]). The join is still authorised against its `auth_events`:
//! the joiner's own membership is not among the members kept.

use std::collections::HashSet;

use ruma::{OwnedEventId, events::StateEventType};
use tracing::{info, warn};

use super::{
    Failure,
    order::auth_order,
    verify::{Accepted, field},
};
use crate::{
    error::{AppError, AppResult},
    matrix::{
        error::MatrixError,
        events::{
            builder::Pdu,
            check::Verdict,
            context::EventContext,
            persist::{
                Dispatch, PersistOptions, PersistOutcome, persist_event, persist_with_context,
                persist_with_partial_state,
            },
        },
        room_version::SupportedRoomVersion,
        state::StateMap,
    },
    models::{
        matrix_event, matrix_invite_room_state, matrix_partial_state,
        matrix_room::{self, NewMatrixRoom},
        matrix_room_state,
    },
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";

/// A database or pipeline failure, as the client is told it.
fn internal(error: AppError) -> Failure {
    MatrixError::from(error).into()
}

/// Records the room with its version, unless it is recorded already.
///
/// Returns whether this call wrote the record.
async fn record_room(state: &AppState, accepted: &Accepted) -> Result<bool, Failure> {
    matrix_room::insert_if_absent(
        &state.db,
        &NewMatrixRoom {
            room_id: &accepted.room_id,
            room_version: accepted.version.as_str(),
            creator: &accepted.creator,
            is_public: false,
        },
    )
    .await
    .map_err(internal)
}

/// Removes the record this attempt wrote of the room, and its partial-state marks.
async fn abandon_room(state: &AppState, room_id: &str) -> AppResult<()> {
    let mut tx = state.db.begin().await?;
    matrix_partial_state::finish(&mut tx, room_id).await?;
    let _removed: bool = matrix_room::delete(&mut *tx, room_id).await?;
    tx.commit().await?;
    Ok(())
}

/// Persists `pdu` as an outlier; `false` when the checks reject it.
///
/// A rejected event is stored all the same, flagged, so that nothing fetches
/// it again; it is just not part of the state.
async fn persist_outlier(
    state: &AppState,
    version: SupportedRoomVersion,
    pdu: &Pdu,
) -> Result<bool, Failure> {
    let options = PersistOptions {
        outlier: true,
        backfilled: false,
        dispatch: Dispatch::Local,
    };
    let outcome = persist_event(state, version, pdu, options)
        .await
        .map_err(internal)?;
    let rejected = matches!(
        &outcome,
        PersistOutcome::Persisted {
            verdict: Verdict::Rejected { .. },
            ..
        }
    );
    if rejected {
        warn!(event_id = %pdu.event_id, room_id = %pdu.room_id, "a state event of the join is rejected");
    }
    Ok(!rejected)
}

/// The room's state as the returned events make it, without those in `rejected`.
///
/// # Errors
///
/// [`Failure::Next`] when two events claim one slot or an ID is not valid.
fn state_map(state: &[Pdu], rejected: &HashSet<String>) -> Result<StateMap, Failure> {
    let mut map = StateMap::new();
    for pdu in state.iter().filter(|pdu| !rejected.contains(&pdu.event_id)) {
        let (Some(kind), Some(state_key)) = (field(pdu, "type"), field(pdu, "state_key")) else {
            continue;
        };
        let event_id = OwnedEventId::try_from(pdu.event_id.as_str())
            .map_err(|error| Failure::Next(format!("invalid event id: {error}")))?;
        let slot = (StateEventType::from(kind), state_key.to_owned());
        if map.insert(slot, event_id).is_some() {
            return Err(Failure::Next(format!(
                "the state has two events for {kind} {state_key}"
            )));
        }
    }
    Ok(map)
}

/// Persists the join with `before` as the state before it.
///
/// A full state also authorises the join. One with the members left out
/// cannot (it lacks, say, the member who authorised a restricted join), so the
/// join is then checked against its own `auth_events`, all of them in the auth
/// chain.
async fn persist_join(
    state: &AppState,
    accepted: &Accepted,
    before: StateMap,
) -> Result<(), Failure> {
    let context = EventContext {
        state_before: before,
        state_before_group: None,
        prev_state_groups: Vec::new(),
    };
    let options = PersistOptions {
        dispatch: Dispatch::Withheld,
        ..PersistOptions::default()
    };
    let (version, join) = (accepted.version, &accepted.join);
    let outcome = if accepted.members_omitted {
        persist_with_partial_state(state, version, join, options, context).await
    } else {
        persist_with_context(state, version, join, options, Some(context)).await
    }
    .map_err(internal)?;
    match outcome {
        PersistOutcome::Persisted {
            verdict: Verdict::Rejected { reason } | Verdict::SoftFailed { reason },
            ..
        } => Err(MatrixError::forbidden(&reason).into()),
        PersistOutcome::Persisted {
            verdict: Verdict::Accepted,
            ..
        }
        | PersistOutcome::AlreadyKnown => Ok(()),
    }
}

/// Persists the answer's events as outliers, each after its own auth events.
///
/// Returns the IDs of those the checks reject. A rejected outlier stored by
/// an earlier attempt is forgotten first, so it is checked afresh.
async fn persist_outliers(
    state: &AppState,
    accepted: &Accepted,
) -> Result<HashSet<String>, Failure> {
    let in_chain: HashSet<&str> = accepted
        .chain
        .iter()
        .map(|pdu| pdu.event_id.as_str())
        .collect();
    let mut events = accepted.chain.clone();
    events.extend(
        accepted
            .state
            .iter()
            .filter(|pdu| !in_chain.contains(pdu.event_id.as_str()))
            .cloned(),
    );
    let ordered = auth_order(events);
    let ids: Vec<String> = ordered.iter().map(|pdu| pdu.event_id.clone()).collect();
    let forgotten = matrix_event::forget_rejected_outliers(&state.db, &accepted.room_id, &ids)
        .await
        .map_err(internal)?;
    if forgotten > 0 {
        info!(room_id = %accepted.room_id, forgotten, "rejected events of an earlier join are checked again");
    }
    let mut rejected = HashSet::new();
    for pdu in &ordered {
        if !persist_outlier(state, accepted.version, pdu).await? {
            let _new: bool = rejected.insert(pdu.event_id.clone());
        }
    }
    Ok(rejected)
}

/// Fits a partial answer to a room a local user is in already; returns the members to keep.
///
/// A partial answer leaves out members this server has, and the state before
/// the join would drop them from the room without these. A room whose state
/// is complete here stays so: `accepted` is no longer partial. Nothing is
/// returned, and nothing changes, for a full answer or a room no local user
/// is joined to.
///
/// # Errors
///
/// [`Failure::Final`] for a database failure or an unreadable current state.
pub(super) async fn held_members(
    state: &AppState,
    accepted: &mut Accepted,
) -> Result<StateMap, Failure> {
    let mut held = StateMap::new();
    if accepted.partial_servers.is_none() {
        return Ok(held);
    }
    let servers = matrix_room_state::joined_servers(&state.db, &accepted.room_id)
        .await
        .map_err(internal)?;
    if !servers.contains(&state.config.matrix.server_name) {
        return Ok(held);
    }
    let entries = matrix_room_state::current_state_entries(&state.db, &accepted.room_id)
        .await
        .map_err(internal)?;
    let joiner = field(&accepted.join, "state_key");
    for (kind, state_key, event_id) in entries {
        if kind != MEMBER || Some(state_key.as_str()) == joiner {
            continue;
        }
        let id = OwnedEventId::try_from(event_id.as_str()).map_err(|error| {
            internal(AppError::Internal(format!(
                "current state holds a bad event id {event_id}: {error}"
            )))
        })?;
        let _old: Option<OwnedEventId> = held.insert((StateEventType::RoomMember, state_key), id);
    }
    if !matrix_partial_state::is_partial(&state.db, &accepted.room_id)
        .await
        .map_err(internal)?
    {
        accepted.partial_servers = None;
    }
    Ok(held)
}

/// Persists the answer's events and the join; nothing is joined if this fails.
async fn persist_answer(
    state: &AppState,
    accepted: &Accepted,
    held: &StateMap,
) -> Result<(), Failure> {
    if let Some(servers) = &accepted.partial_servers {
        matrix_partial_state::mark(&state.db, &accepted.room_id, servers)
            .await
            .map_err(internal)?;
    }
    let rejected = persist_outliers(state, accepted).await?;
    let mut before = state_map(&accepted.state, &rejected)?;
    for (slot, event_id) in held {
        let _kept: &mut OwnedEventId = before
            .entry(slot.clone())
            .or_insert_with(|| event_id.clone());
    }
    persist_join(state, accepted, before).await
}

/// Stores the room, its auth chain and state as outliers, and the join on top.
///
/// `held` are the members to keep, see [`held_members`].
///
/// # Errors
///
/// [`Failure::Final`] for a database failure, or when the room's rules
/// refuse the join; [`Failure::Next`] when the state is not a state.
pub(super) async fn store(
    state: &AppState,
    accepted: &Accepted,
    held: &StateMap,
) -> Result<(), Failure> {
    let recorded = record_room(state, accepted).await?;
    if let Err(failure) = persist_answer(state, accepted, held).await {
        if recorded && let Err(error) = abandon_room(state, &accepted.room_id).await {
            warn!(room_id = %accepted.room_id, %error, "the room's record of the failed join stays");
        }
        return Err(failure);
    }
    forget_invite(state, accepted).await
}

/// Drops the stored invite of the joined user: the join answers it.
async fn forget_invite(state: &AppState, accepted: &Accepted) -> Result<(), Failure> {
    let Some(user_id) = field(&accepted.join, "state_key") else {
        return Ok(());
    };
    matrix_invite_room_state::delete(&state.db, &accepted.room_id, user_id)
        .await
        .map(drop)
        .map_err(internal)
}
