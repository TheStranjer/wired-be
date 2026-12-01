//! Storing a verified join: the room, its events as outliers, then the join.
//!
//! The room is recorded with its version first, so its events have a room to
//! belong to. The auth chain and the state are persisted as one set, in the
//! order of its events' auth events (see [`auth_order`]), as outliers: a
//! resident server leaves out of the chain what is in the state, so the two
//! only make sense together. An outlier is checked against its own auth
//! events only and moves nothing.
//! The room's state at the join is the state the server returned, minus
//! events that were rejected. The join is then persisted as an ordinary
//! event with that state as its context, which makes it the room's only
//! forward extremity and its state after the room's current state.
//!
//! A partial join (the members were left out) marks the room
//! `partial_state` right after recording it, with the servers the answer
//! named, so that the join's own fan-out already reaches them.

use std::collections::HashSet;

use ruma::{OwnedEventId, events::StateEventType};
use tracing::warn;

use super::{
    Failure,
    order::auth_order,
    verify::{Accepted, field},
};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::{
            builder::Pdu,
            check::Verdict,
            context::EventContext,
            persist::{PersistOptions, PersistOutcome, persist_event, persist_with_context},
        },
        room_version::SupportedRoomVersion,
        state::StateMap,
    },
    models::{
        matrix_invite_room_state, matrix_partial_state,
        matrix_room::{self, NewMatrixRoom},
    },
    state::AppState,
};

/// A database or pipeline failure, as the client is told it.
fn internal(error: AppError) -> Failure {
    MatrixError::from(error).into()
}

/// Records the room with its version, unless it is recorded already.
async fn record_room(state: &AppState, accepted: &Accepted) -> Result<(), Failure> {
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
    .map(drop)
    .map_err(internal)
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
    let outcome = persist_with_context(
        state,
        accepted.version,
        &accepted.join,
        PersistOptions::default(),
        Some(context),
    )
    .await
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

/// Stores the room, its auth chain and state as outliers, and the join on top.
///
/// # Errors
///
/// [`Failure::Final`] for a database failure, or when the room's rules
/// refuse the join; [`Failure::Next`] when the state is not a state.
pub(super) async fn store(state: &AppState, accepted: &Accepted) -> Result<(), Failure> {
    record_room(state, accepted).await?;
    if let Some(servers) = &accepted.partial_servers {
        matrix_partial_state::mark(&state.db, &accepted.room_id, servers)
            .await
            .map_err(internal)?;
    }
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
    let mut rejected = HashSet::new();
    for pdu in &auth_order(events) {
        if !persist_outlier(state, accepted.version, pdu).await? {
            let _new: bool = rejected.insert(pdu.event_id.clone());
        }
    }
    let before = state_map(&accepted.state, &rejected)?;
    persist_join(state, accepted, before).await?;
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
