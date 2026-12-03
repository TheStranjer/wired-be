//! Completing a partial room's state from the events fetched for it.
//!
//! The fetched events are persisted as outliers, each after its own auth
//! events. The state at the join is then read from the stored events (without
//! the rejected ones). What the stored state groups lack of it is added in one
//! transaction under the room's persist lock: to the group before the join,
//! which every later chain of deltas starts from, to the snapshot groups later
//! events have, and to the room's current state and membership rows. A slot
//! that an event after the join set is never overwritten.

use std::collections::{BTreeSet, HashSet};

use ruma::{OwnedEventId, events::StateEventType};
use sqlx::PgConnection;
use tracing::warn;

use super::{Room, announce, fetch};
use crate::{
    error::{AppError, AppResult},
    matrix::{
        events::{
            builder::Pdu,
            check::Verdict,
            persist::{Dispatch, PersistOptions, PersistOutcome, persist_event},
        },
        federation::{fetch::StateIds, remote_join::order::auth_order},
        state::StateMap,
    },
    models::{
        matrix_event, matrix_partial_state,
        matrix_room_state::{self, StateChange},
        matrix_state_group,
    },
};

/// Fetches, stores and completes the state of the room at its join; returns how many events were fetched.
///
/// # Errors
///
/// [`AppError::Internal`] when no server gave the state, an event of it could
/// not be fetched, or the join has no recorded state; any database failure
/// arrives as [`AppError::Database`].
pub(super) async fn complete(room: &Room<'_>, join_event_id: &str) -> AppResult<usize> {
    let ids = room
        .matrix
        .fetcher()
        .fetch_state_ids(&room.servers, room.id, join_event_id)
        .await
        .map_err(|error| {
            AppError::Internal(format!(
                "no server gave the state at {join_event_id}: {error}"
            ))
        })?;
    let fetch::Fetched { pdus, failed_state } = fetch::missing(room, &ids).await?;
    let count = pdus.len();
    persist_outliers(room, pdus).await?;
    fetch::ensure_complete(&failed_state)?;
    let full = state_at_join(room, &ids).await?;
    apply(room, join_event_id, &full).await?;
    announce(room).await;
    Ok(count)
}

/// Persists `pdus` as outliers, each after the auth events of it that are in the set.
///
/// An event the rules reject is stored all the same, flagged; it is left out
/// of the state later.
async fn persist_outliers(room: &Room<'_>, pdus: Vec<Pdu>) -> AppResult<()> {
    let options = PersistOptions {
        outlier: true,
        backfilled: false,
        dispatch: Dispatch::Local,
    };
    for pdu in auth_order(pdus) {
        let outcome = persist_event(room.state, room.version, &pdu, options).await?;
        if matches!(
            outcome,
            PersistOutcome::Persisted {
                verdict: Verdict::Rejected { .. },
                ..
            }
        ) {
            warn!(room_id = room.id, event_id = %pdu.event_id, "an event of the room's state is rejected");
        }
    }
    Ok(())
}

/// The room's state at the join, as the stored events make it.
///
/// # Errors
///
/// [`AppError::Internal`] when an event of the state is not stored, or two
/// of them claim one slot.
async fn state_at_join(room: &Room<'_>, ids: &StateIds) -> AppResult<StateMap> {
    let wanted: BTreeSet<String> = ids.pdu_ids.iter().cloned().collect();
    let all: Vec<String> = wanted.iter().cloned().collect();
    let rows = matrix_event::get_many(&room.state.db, &all).await?;
    if rows.len() < wanted.len() {
        return Err(AppError::Internal(format!(
            "{} of the {} state events are not stored",
            wanted.len().saturating_sub(rows.len()),
            wanted.len()
        )));
    }
    let mut state = StateMap::new();
    for row in rows.into_iter().filter(|row| row.rejected_reason.is_none()) {
        let Some(state_key) = row.state_key else {
            continue;
        };
        let event_id = OwnedEventId::try_from(row.event_id.as_str()).map_err(|error| {
            AppError::Internal(format!(
                "stored event id {} is invalid: {error}",
                row.event_id
            ))
        })?;
        let slot = (StateEventType::from(row.kind.as_str()), state_key.clone());
        if state.insert(slot, event_id).is_some() {
            return Err(AppError::Internal(format!(
                "the state at the join has two events for {} {state_key}",
                row.kind
            )));
        }
    }
    Ok(state)
}

/// The entries of `full` the stored state `known` has no slot for.
fn missing_slots(full: &StateMap, known: &StateMap) -> StateMap {
    full.iter()
        .filter(|(slot, _)| !known.contains_key(*slot))
        .map(|(slot, event_id)| (slot.clone(), event_id.clone()))
        .collect()
}

/// Puts the slots of `missing` the room's current state lacks into it, with their memberships.
async fn add_to_current(
    conn: &mut PgConnection,
    room_id: &str,
    missing: &StateMap,
) -> AppResult<()> {
    let held: HashSet<(String, String)> =
        matrix_room_state::current_state_entries(&mut *conn, room_id)
            .await?
            .into_iter()
            .map(|(kind, state_key, _event_id)| (kind, state_key))
            .collect();
    let additions: Vec<(String, &str, &str)> = missing
        .iter()
        .map(|((kind, state_key), event_id)| {
            (kind.to_string(), state_key.as_str(), event_id.as_str())
        })
        .filter(|(kind, state_key, _)| !held.contains(&(kind.clone(), (*state_key).to_owned())))
        .collect();
    let changes: Vec<StateChange<'_>> = additions
        .iter()
        .map(|(kind, state_key, event_id)| StateChange {
            kind: kind.as_str(),
            state_key,
            event_id: Some(*event_id),
        })
        .collect();
    matrix_room_state::apply_current_state_delta(conn, room_id, &changes).await
}

/// Adds what the room lacks of `full` to its state groups and current state, and ends the partial state.
async fn apply(room: &Room<'_>, join_event_id: &str, full: &StateMap) -> AppResult<()> {
    let mut tx = room.state.db.begin().await?;
    matrix_partial_state::lock_room(&mut tx, room.id).await?;
    let groups = matrix_partial_state::join_groups(&mut *tx, join_event_id)
        .await?
        .ok_or_else(|| {
            AppError::Internal(format!("the join {join_event_id} has no recorded state"))
        })?;
    let known = matrix_state_group::full_state(&mut *tx, groups.1).await?;
    let missing = missing_slots(full, &known);
    matrix_partial_state::complete_groups(&mut tx, room.id, groups, &missing).await?;
    add_to_current(&mut tx, room.id, &missing).await?;
    matrix_partial_state::finish(&mut tx, room.id).await?;
    // Last, so that little can pass the position before the commit.
    matrix_partial_state::record_completion(&mut *tx, room.id).await?;
    tx.commit().await?;
    Ok(())
}
