//! The room state before a new event: step 1 of the persist pipeline.
//!
//! To authorise and store an event the server needs the state *before* it,
//! which follows from the states after its `prev_events`: one prev gives that
//! event's state after, several prevs with different states give the
//! resolution of those states. [`compute_context`] does that from the stored
//! `matrix_event_state` rows and never touches the network; a prev whose state
//! is not stored is reported as [`ContextError::MissingPrevState`] and the
//! caller decides whether to fetch it. Shape follows Synapse's
//! `compute_event_context` in `synapse/state/__init__.py`.

use std::{collections::BTreeSet, error::Error, fmt};

use ruma::{EventId, OwnedEventId, events::StateEventType};
use sqlx::PgPool;
use tokio::sync::Semaphore;

use crate::{
    error::AppError,
    matrix::{
        room_version::SupportedRoomVersion,
        state::{
            StateMap,
            resolve::{ResolveError, resolve_state},
        },
    },
    models::{matrix_event, matrix_state_group},
};

/// What the pipeline knows about an event's place in the room.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EventContext {
    /// The room state just before the event.
    pub state_before: StateMap,
    /// The stored state group holding exactly `state_before`, when there is one.
    ///
    /// `None` for the create event (empty state) and for a resolved state: the
    /// write step stores the latter as a new group.
    pub state_before_group: Option<i64>,
    /// The distinct state groups of the `prev_events`, in ascending order.
    pub prev_state_groups: Vec<i64>,
}

/// Why the state before an event could not be computed.
#[derive(Debug)]
pub enum ContextError {
    /// Some `prev_events` are unknown, outliers, or have no stored state.
    MissingPrevState {
        /// The `prev_events` without usable state, in ascending order.
        event_ids: Vec<String>,
    },
    /// The forked states could not be resolved.
    Resolve(ResolveError),
    /// The database failed or held bad data.
    Store(AppError),
}

impl fmt::Display for ContextError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingPrevState { event_ids } => {
                write!(
                    f,
                    "no state stored for prev events {}",
                    event_ids.join(", ")
                )
            }
            Self::Resolve(source) => write!(f, "{source}"),
            Self::Store(source) => write!(f, "cannot compute the event context: {source}"),
        }
    }
}

impl Error for ContextError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::MissingPrevState { .. } | Self::Store(_) => None,
            Self::Resolve(source) => Some(source),
        }
    }
}

impl From<AppError> for ContextError {
    fn from(source: AppError) -> Self {
        Self::Store(source)
    }
}

impl From<ResolveError> for ContextError {
    fn from(source: ResolveError) -> Self {
        Self::Resolve(source)
    }
}

/// The state groups after `prevs`, or the prevs that have none.
///
/// A prev has none when it is unknown, an outlier, or has no stored state
/// (which covers a rejected event whose state was never recorded).
async fn prev_groups(db: &PgPool, prevs: &[String]) -> Result<Vec<i64>, ContextError> {
    let stored = matrix_event::get_many(db, prevs).await?;
    let groups = matrix_state_group::groups_after(db, prevs).await?;
    let mut missing = Vec::new();
    let mut found = BTreeSet::new();
    for prev in prevs {
        let usable = stored
            .iter()
            .any(|event| event.event_id == *prev && !event.outlier);
        match groups.get(prev) {
            Some(group) if usable => {
                let _new: bool = found.insert(*group);
            }
            Some(_) | None => missing.push(prev.clone()),
        }
    }
    if missing.is_empty() {
        Ok(found.into_iter().collect())
    } else {
        Err(ContextError::MissingPrevState { event_ids: missing })
    }
}

/// Computes the room state before an event whose `prev_events` are `prev_event_ids`.
///
/// No prevs (the create event) give the empty state. One prev, or several
/// that share a state group, reuse that group: `state_before_group` names it
/// and no new group is needed. Otherwise the groups' states are resolved
/// (under a permit of `permits`) and returned with `state_before_group` of
/// `None`, for the write step to store.
///
/// # Errors
///
/// [`ContextError::MissingPrevState`] when a prev is unknown, an outlier or
/// has no stored state; [`ContextError::Resolve`] when resolution fails;
/// [`ContextError::Store`] on database failure.
pub async fn compute_context(
    db: &PgPool,
    permits: &Semaphore,
    version: SupportedRoomVersion,
    room_id: &str,
    prev_event_ids: &[String],
) -> Result<EventContext, ContextError> {
    let prevs: Vec<String> = prev_event_ids
        .iter()
        .cloned()
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    if prevs.is_empty() {
        return Ok(EventContext {
            state_before: StateMap::new(),
            state_before_group: None,
            prev_state_groups: Vec::new(),
        });
    }
    let groups = prev_groups(db, &prevs).await?;
    let mut states = Vec::with_capacity(groups.len());
    for group in &groups {
        states.push(matrix_state_group::full_state(db, *group).await?);
    }
    let sole_group = match groups.as_slice() {
        [only] => Some(*only),
        _ => None,
    };
    let state_before = if sole_group.is_some() {
        states.pop().unwrap_or_default()
    } else {
        resolve_state(db, permits, version, room_id, states).await?
    };
    Ok(EventContext {
        state_before,
        state_before_group: sole_group,
        prev_state_groups: groups,
    })
}

/// The room state just after an event.
///
/// That is `context`'s state before, plus the event if it is a state event. A
/// state event replaces the entry at its `(type, state_key)`; any other
/// event leaves the state as it was.
#[must_use]
pub fn state_after(
    context: &EventContext,
    event_id: &EventId,
    kind: &str,
    state_key: Option<&str>,
) -> StateMap {
    let mut state = context.state_before.clone();
    if let Some(key) = state_key {
        let _old: Option<OwnedEventId> = state.insert(
            (StateEventType::from(kind), key.to_owned()),
            event_id.to_owned(),
        );
    }
    state
}

#[cfg(test)]
mod tests;
