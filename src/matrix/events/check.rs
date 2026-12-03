//! The three authorisation checks of the persist pipeline, step 2.
//!
//! Every event passes three checks before it is stored, per the federation
//! spec's "Checks performed on receipt of a PDU" (shape follows Synapse's
//! `_check_event_auth` and `_check_for_soft_fail`):
//!
//! 1. against the events its own `auth_events` name; failing means rejected;
//! 2. against the state before it ([`EventContext::state_before`]); failing
//!    means rejected;
//! 3. against the room's current state; failing means soft-failed: the event
//!    is stored but neither shown to clients nor used as a forward extremity.
//!    An outlier skips this check, since its place in the graph is unknown, and
//!    so does an event in a room whose current state has no create event (none
//!    at all, or only an invite or knock stub): this server has no state to be
//!    stale against.
//!
//! Our own join of a room whose state is partial passes check 1 only
//! ([`check_against_auth_events`]): the state it would be checked against
//! lacks members the rules read.
//!
//! [`check_event`] never fetches from federation: an auth event that is not
//! stored is a rejection. It does not log: the persist step logs every
//! verdict once, as an `event_persisted` line (see [`crate::matrix::telemetry`]).

use std::collections::HashMap;

use ruma::{OwnedEventId, OwnedRoomId, events::StateEventType, state_res::Event as _};
use serde_json::Value;
use sqlx::PgPool;

use super::context::EventContext;
use crate::{
    error::{AppError, AppResult},
    matrix::{
        room_version::SupportedRoomVersion,
        state::{
            StateMap,
            authorize::{AuthEvent, AuthFailure, EventLoader as _, check_auth, check_auth_with},
        },
    },
    models::matrix_room_state,
};

/// What the three checks decided about an event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The event passed every check.
    Accepted,
    /// The event failed check 1 or 2; it is stored with the reason.
    Rejected {
        /// Why the event is rejected.
        reason: String,
    },
    /// The event failed check 3 only; it is stored but hidden.
    SoftFailed {
        /// Why the event is soft-failed.
        reason: String,
    },
}

impl Verdict {
    /// The outcome as logged: `accepted`, `rejected` or `soft_failed`.
    #[must_use]
    pub const fn outcome(&self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::Rejected { .. } => "rejected",
            Self::SoftFailed { .. } => "soft_failed",
        }
    }

    /// The reason of a non-accepted verdict.
    #[must_use]
    pub const fn reason(&self) -> Option<&str> {
        match self {
            Self::Accepted => None,
            Self::Rejected { reason } | Self::SoftFailed { reason } => Some(reason.as_str()),
        }
    }
}

/// An event to check: its ID, its PDU and whether it is an outlier.
#[derive(Clone, Copy, Debug)]
pub struct IncomingPdu<'a> {
    /// The event ID.
    pub event_id: &'a str,
    /// The whole PDU.
    pub json: &'a Value,
    /// Whether the event's place in the graph is unknown; it skips check 3.
    pub outlier: bool,
}

/// The reason of `failure`, or an error when the check could not run.
///
/// An internal failure is not the event's fault, so it must not become a verdict.
fn blame(failure: &AuthFailure) -> AppResult<String> {
    if failure.is_internal() {
        Err(AppError::Internal(format!(
            "matrix event check could not run: {failure}"
        )))
    } else {
        Ok(failure.reason().to_owned())
    }
}

/// The ID of the create event the room ID of a v12 event implies.
///
/// `None` before v12, for the create event itself and for an unreadable room.
pub(super) fn implied_create(
    version: SupportedRoomVersion,
    pdu: &IncomingPdu<'_>,
) -> Option<OwnedEventId> {
    if !version.creates_room_id_from_hash() {
        return None;
    }
    let room = pdu.json.get("room_id")?.as_str()?;
    let room_id = OwnedRoomId::try_from(room).ok()?;
    OwnedEventId::try_from(format!("${}", room_id.strip_sigil()).as_str()).ok()
}

/// The room the PDU is in: its `room_id`, or for a v12 create event the room its ID names.
fn room_of(pdu: &IncomingPdu<'_>) -> String {
    pdu.json.get("room_id").and_then(Value::as_str).map_or_else(
        || format!("!{}", pdu.event_id.trim_start_matches('$')),
        str::to_owned,
    )
}

/// Check 1: the event against the events its own `auth_events` name.
///
/// `Some(reason)` when it fails. Reads exactly those events (plus the v12
/// implied create event) from the store and never fetches.
async fn check_own_auth_events(
    db: &PgPool,
    version: SupportedRoomVersion,
    pdu: &IncomingPdu<'_>,
    event: &AuthEvent,
) -> AppResult<Option<String>> {
    let implied = implied_create(version, pdu);
    let mut wanted: Vec<OwnedEventId> = event.auth_event_ids().to_vec();
    if let Some(create) = &implied
        && !wanted.contains(create)
    {
        wanted.push(create.clone());
    }
    let (events, state) = load_auth_events(db, &wanted).await?;
    if let Some(missing) = wanted.iter().find(|id| !events.contains_key(*id)) {
        return Ok(Some(format!("missing auth event {missing}")));
    }
    match check_auth_with(version, event, &state, &events) {
        Ok(()) => Ok(None),
        Err(failure) => blame(&failure).map(Some),
    }
}

/// The stored events among `wanted`, by ID, and the state they fill.
async fn load_auth_events(
    db: &PgPool,
    wanted: &[OwnedEventId],
) -> AppResult<(HashMap<OwnedEventId, AuthEvent>, StateMap)> {
    let stored = db.load(wanted).await?;
    let mut events = HashMap::with_capacity(stored.len());
    let mut state = StateMap::new();
    for row in &stored {
        let parsed = AuthEvent::from_stored(row).map_err(|failure| {
            AppError::Internal(format!(
                "stored event {} unreadable: {failure}",
                row.event_id
            ))
        })?;
        if let Some(key) = &row.state_key {
            let _old: Option<OwnedEventId> = state.insert(
                (StateEventType::from(row.kind.as_str()), key.clone()),
                parsed.event_id().clone(),
            );
        }
        let _old: Option<AuthEvent> = events.insert(parsed.event_id().clone(), parsed);
    }
    Ok((events, state))
}

/// The room's current state as a [`StateMap`].
async fn current_state(db: &PgPool, room_id: &str) -> AppResult<StateMap> {
    let mut state = StateMap::new();
    for (kind, state_key, event_id) in matrix_room_state::current_state_entries(db, room_id).await?
    {
        let id = OwnedEventId::try_from(event_id.as_str()).map_err(|source| {
            AppError::Internal(format!(
                "current state holds a bad event id {event_id}: {source}"
            ))
        })?;
        let _old: Option<OwnedEventId> =
            state.insert((StateEventType::from(kind.as_str()), state_key), id);
    }
    Ok(state)
}

/// Reads `pdu` and runs check 1: the parsed event, or the verdict that rejects it.
async fn first_check(
    db: &PgPool,
    version: SupportedRoomVersion,
    pdu: &IncomingPdu<'_>,
) -> AppResult<Result<AuthEvent, Verdict>> {
    let event = match AuthEvent::from_pdu(pdu.event_id, pdu.json, false) {
        Ok(event) => event,
        Err(failure) => {
            return Ok(Err(Verdict::Rejected {
                reason: blame(&failure)?,
            }));
        }
    };
    let failed = check_own_auth_events(db, version, pdu, &event).await?;
    Ok(failed.map_or(Ok(event), |reason| Err(Verdict::Rejected { reason })))
}

/// Decides on `pdu` by check 1 alone: against the events its own `auth_events` name.
///
/// For an event whose room state is known to be incomplete (our own join of a
/// partial-state room): checks 2 and 3 would refuse it for want of state.
///
/// # Errors
///
/// As [`check_event`].
pub async fn check_against_auth_events(
    db: &PgPool,
    version: SupportedRoomVersion,
    pdu: &IncomingPdu<'_>,
) -> AppResult<Verdict> {
    let checked = first_check(db, version, pdu).await?;
    Ok(checked.err().unwrap_or(Verdict::Accepted))
}

/// Runs the checks in order and returns the verdict, without logging it.
async fn decide(
    db: &PgPool,
    version: SupportedRoomVersion,
    pdu: &IncomingPdu<'_>,
    context: &EventContext,
) -> AppResult<Verdict> {
    let event = match first_check(db, version, pdu).await? {
        Ok(event) => event,
        Err(rejected) => return Ok(rejected),
    };
    if let Err(failure) = check_auth(version, &event, &context.state_before, db).await {
        return Ok(Verdict::Rejected {
            reason: blame(&failure)?,
        });
    }
    if pdu.outlier {
        return Ok(Verdict::Accepted);
    }
    let current = current_state(db, &room_of(pdu)).await?;
    if !current.contains_key(&(StateEventType::RoomCreate, String::new())) {
        // A room this server has no state for yet: the join that brings the
        // state in (see `federation::remote_join`) or its create event. An
        // invite or knock stub (the invitee's membership row alone) is "no
        // state yet" too. There is nothing newer to be stale against.
        return Ok(Verdict::Accepted);
    }
    match check_auth(version, &event, &current, db).await {
        Ok(()) => Ok(Verdict::Accepted),
        Err(failure) => Ok(Verdict::SoftFailed {
            reason: blame(&failure)?,
        }),
    }
}

/// Decides whether `pdu` is accepted, rejected or soft-failed.
///
/// Check 1 reads exactly the events named in `auth_events`; one that is not
/// stored is a rejection (`missing auth event $id`), and the ruma
/// state-independent rules reject duplicates and any beyond the selection
/// algorithm. Check 2 uses `context.state_before`. Check 3 uses the room's
/// current state and is skipped for an outlier. Nothing is fetched.
///
/// # Errors
///
/// An internal error when the database fails or a stored event is unreadable;
/// the event must then be neither rejected nor soft-failed.
pub async fn check_event(
    db: &PgPool,
    version: SupportedRoomVersion,
    pdu: &IncomingPdu<'_>,
    context: &EventContext,
) -> AppResult<Verdict> {
    decide(db, version, pdu, context).await
}

#[cfg(test)]
mod tests;
