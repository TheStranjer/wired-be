//! The write step of the persist pipeline: one transaction under the room lock.
//!
//! [`write`] stores the event, the state group after it and its
//! `matrix_event_state` row; for an event that moves the room it also updates
//! the forward extremities, recomputes the room's current state and applies
//! the difference to the current-state and membership tables, and it stores the
//! event's push actions. All of it commits together or not at all.
//!
//! State resolution reads through the pool, which cannot see this
//! transaction's uncommitted event. When the event is a state event and the
//! room forks, so that resolution has to look at the event itself, it is first
//! committed as an outlier; the transaction then promotes it in place. A
//! failure in between leaves a harmless outlier that a retry promotes.

use std::collections::BTreeMap;

use ruma::events::StateEventType;
use sqlx::PgConnection;

use super::{Job, redact, relation};
use crate::{
    error::{AppError, AppResult},
    matrix::{
        events::context::state_after,
        push::actions::Evaluation,
        state::{StateMap, diff_maps},
    },
    models::{
        matrix_event::{self, NewMatrixEvent, Promotion},
        matrix_room_state::{self, StateChange},
        matrix_state_group,
    },
};

/// One slot of the current state to change: type, state key, and the event or `None` to empty it.
type SlotChange = (String, String, Option<String>);

/// Takes the room's advisory lock, held until the transaction ends.
///
/// The lock key is a hash of the room ID, so two rooms may share a key, which
/// only makes them wait for each other.
async fn lock_room(conn: &mut PgConnection, room_id: &str) -> AppResult<()> {
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1, 0))")
        .bind(room_id)
        .execute(&mut *conn)
        .await
        .map(drop)?;
    Ok(())
}

/// The row to store for the event, flagged `outlier` or not.
fn new_event<'j>(job: &'j Job<'_>, outlier: bool) -> NewMatrixEvent<'j> {
    NewMatrixEvent {
        event_id: &job.pdu.event_id,
        room_id: &job.pdu.room_id,
        kind: job.fields.kind,
        state_key: job.fields.state_key,
        sender: job.fields.sender,
        origin_server_ts: job.fields.origin_server_ts,
        depth: job.pdu.depth,
        topological_ordering: job.pdu.depth,
        json: job.json,
        outlier,
        rejected_reason: job.rejection(),
        soft_failed: job.soft_failed(),
        prev_events: &job.pdu.prev_events,
        auth_events: &job.pdu.auth_events,
    }
}

/// The room's forward extremities once the event is added: its prevs go, it comes, sorted.
async fn next_extremities(conn: &mut PgConnection, job: &Job<'_>) -> AppResult<Vec<String>> {
    let mut ids = matrix_event::forward_extremities(&mut *conn, &job.pdu.room_id).await?;
    ids.retain(|id| !job.pdu.prev_events.contains(id));
    ids.push(job.pdu.event_id.clone());
    ids.sort();
    ids.dedup();
    Ok(ids)
}

/// Whether the event is the only forward extremity of `extremities`.
fn is_sole(job: &Job<'_>, extremities: &[String]) -> bool {
    matches!(extremities, [only] if *only == job.pdu.event_id)
}

/// Commits the event as an outlier, on its own connection, so resolution can read it.
async fn stage(job: &Job<'_>) -> AppResult<()> {
    let mut conn = job.state.db.acquire().await?;
    matrix_event::insert(&mut conn, &new_event(job, true))
        .await
        .map(drop)
}

/// Stores the event row and returns its stream position.
///
/// `None` when the event is already stored. A stored outlier is promoted
/// instead when the event does not arrive as an outlier itself. It keeps its
/// position, unless the event is backfilled: then it takes a negative one.
async fn store_event(conn: &mut PgConnection, job: &Job<'_>) -> AppResult<Option<i64>> {
    let new = new_event(job, job.opts.outlier);
    let inserted = if job.opts.backfilled {
        matrix_event::insert_backfilled(&mut *conn, &new).await?
    } else {
        matrix_event::insert(&mut *conn, &new).await?
    };
    if let Some(row) = inserted {
        return Ok(Some(row.stream_ordering));
    }
    if job.opts.outlier {
        return Ok(None);
    }
    let promotion = Promotion {
        event_id: &job.pdu.event_id,
        rejected_reason: new.rejected_reason,
        soft_failed: new.soft_failed,
        topological_ordering: new.topological_ordering,
        backfilled: job.opts.backfilled,
    };
    let promoted = matrix_event::promote_outlier(&mut *conn, &promotion).await?;
    Ok(promoted.map(|row| row.stream_ordering))
}

/// Stores the state groups before and after the event and links them to it.
///
/// A rejected event does not change the state, so its state after is its
/// state before. A group that holds the state already is reused, never copied.
/// Returns the state after the event.
async fn store_state(conn: &mut PgConnection, job: &Job<'_>) -> AppResult<StateMap> {
    let room_id = &job.pdu.room_id;
    let before = &job.context.state_before;
    let before_group = if let Some(group) = job.context.state_before_group {
        group
    } else {
        matrix_state_group::store_delta(&mut *conn, room_id, None, before).await?
    };
    let after = if job.rejection().is_some() {
        before.clone()
    } else {
        state_after(
            job.context,
            job.event_id,
            job.fields.kind,
            job.fields.state_key,
        )
    };
    let changes = diff_maps(before, &after);
    let after_group = if changes.is_empty() {
        before_group
    } else {
        matrix_state_group::store_delta(&mut *conn, room_id, Some(before_group), &changes).await?
    };
    matrix_state_group::set_event_state(&mut *conn, &job.pdu.event_id, before_group, after_group)
        .await?;
    Ok(after)
}

/// The room's state when it forks: the resolution of the states after every extremity.
///
/// The event's own state is `after`; the others' come from their state groups.
async fn resolve_extremities(
    conn: &mut PgConnection,
    job: &Job<'_>,
    extremities: &[String],
    after: &StateMap,
) -> AppResult<StateMap> {
    let others: Vec<String> = extremities
        .iter()
        .filter(|id| **id != job.pdu.event_id)
        .cloned()
        .collect();
    let groups = matrix_state_group::groups_after(&mut *conn, &others).await?;
    let mut states = vec![after.clone()];
    for id in &others {
        let group = groups.get(id).ok_or_else(|| {
            AppError::Internal(format!("forward extremity {id} has no stored state"))
        })?;
        states.push(matrix_state_group::full_state(&mut *conn, *group).await?);
    }
    job.matrix
        .resolve_state(&job.state.db, job.version, &job.pdu.room_id, states)
        .await
        .map_err(|source| AppError::Internal(format!("could not resolve the room state: {source}")))
}

/// The slots where `current` differs from the stored current state of the room.
///
/// A slot only the store has is emptied.
fn slot_changes(stored: Vec<(String, String, String)>, current: &StateMap) -> Vec<SlotChange> {
    let stored: BTreeMap<(String, String), String> = stored
        .into_iter()
        .map(|(kind, state_key, event_id)| ((kind, state_key), event_id))
        .collect();
    let mut changes: Vec<SlotChange> = current
        .iter()
        .filter(|((kind, state_key), event_id)| {
            stored
                .get(&(kind.to_string(), state_key.clone()))
                .is_none_or(|stored_id| stored_id != event_id.as_str())
        })
        .map(|((kind, state_key), event_id)| {
            (
                kind.to_string(),
                state_key.clone(),
                Some(event_id.as_str().to_owned()),
            )
        })
        .collect();
    for (kind, state_key) in stored.keys() {
        let key = (StateEventType::from(kind.as_str()), state_key.clone());
        if !current.contains_key(&key) {
            changes.push((kind.clone(), state_key.clone(), None));
        }
    }
    changes
}

/// Makes the stored current state and the memberships match `current`.
async fn apply_current(
    conn: &mut PgConnection,
    room_id: &str,
    current: &StateMap,
) -> AppResult<()> {
    let stored = matrix_room_state::current_state_entries(&mut *conn, room_id).await?;
    let changes = slot_changes(stored, current);
    let deltas: Vec<StateChange<'_>> = changes
        .iter()
        .map(|(kind, state_key, event_id)| StateChange {
            kind,
            state_key,
            event_id: event_id.as_deref(),
        })
        .collect();
    if deltas.is_empty() {
        return Ok(());
    }
    matrix_room_state::apply_current_state_delta(&mut *conn, room_id, &deltas).await
}

/// Moves the room on: the extremities, then the current state they imply.
///
/// With the event as the only extremity the current state is the state after
/// it; otherwise it is the resolution of the states of all extremities.
async fn advance_room(
    conn: &mut PgConnection,
    job: &Job<'_>,
    extremities: &[String],
    after: &StateMap,
) -> AppResult<()> {
    let room_id = &job.pdu.room_id;
    matrix_event::set_forward_extremities(&mut *conn, room_id, extremities).await?;
    let current = if is_sole(job, extremities) {
        after.clone()
    } else {
        resolve_extremities(&mut *conn, job, extremities, after).await?
    };
    apply_current(&mut *conn, room_id, &current).await
}

/// Writes the event and its consequences in one transaction under the room lock.
///
/// `push_actions` are stored with the event, at its position. Returns the
/// event's stream position, or `None` when it is already stored, in which case
/// nothing was written.
pub(super) async fn write(job: &Job<'_>, push_actions: &Evaluation) -> AppResult<Option<i64>> {
    let mut tx = job.state.db.begin().await?;
    lock_room(&mut tx, &job.pdu.room_id).await?;
    let extremities = if job.live() {
        Some(next_extremities(&mut tx, job).await?)
    } else {
        None
    };
    if let Some(ids) = &extremities
        && job.fields.state_key.is_some()
        && !is_sole(job, ids)
    {
        stage(job).await?;
    }
    let Some(stream_ordering) = store_event(&mut tx, job).await? else {
        return Ok(None);
    };
    redact::apply(&mut tx, job).await?;
    if !job.opts.outlier {
        relation::index(&mut tx, job).await?;
        let after = store_state(&mut tx, job).await?;
        if let Some(ids) = &extremities {
            advance_room(&mut tx, job, ids, &after).await?;
        }
    }
    let (event_id, room_id) = (&job.pdu.event_id, &job.pdu.room_id);
    push_actions
        .store(&mut tx, event_id, room_id, stream_ordering)
        .await?;
    tx.commit().await?;
    Ok(Some(stream_ordering))
}
