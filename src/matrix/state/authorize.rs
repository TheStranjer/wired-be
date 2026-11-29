//! Event authorisation: "is this event allowed, given this state?".
//!
//! A thin layer over `ruma::state_res`'s authorisation rules of the room's
//! version. [`check_auth`] loads the events the rules read from `matrix_events`
//! in one batch and runs both rule sets: the state-independent ones (the shape
//! of the event's own `auth_events`) and the state-dependent ones (power
//! levels, membership, join rules) against a [`StateMap`]. [`auth_events_for`]
//! is the selection algorithm that picks the `auth_events` of an event to be
//! built. A failure is an [`AuthFailure`] whose reason is what a later stage
//! stores as the event's `rejected_reason`.

use std::{
    collections::{BTreeSet, HashMap},
    error::Error,
    fmt,
    hash::BuildHasher,
};

use ruma::{
    MilliSecondsSinceUnixEpoch, OwnedEventId, OwnedRoomId, OwnedUserId, RoomId, UserId,
    events::{StateEventType, TimelineEventType},
    room_version_rules::AuthorizationRules,
    state_res::{
        Event, auth_types_for_event, check_state_dependent_auth_rules,
        check_state_independent_auth_rules,
    },
};
use serde::Deserialize;
use serde_json::{
    Value,
    value::{RawValue, to_raw_value},
};
use sqlx::PgPool;

use super::StateMap;
use crate::{
    error::AppResult,
    matrix::room_version::SupportedRoomVersion,
    models::matrix_event::{self, MatrixEvent},
};

/// Why an event failed authorisation, or could not be checked.
///
/// The reason is human-readable and is what gets stored as `rejected_reason`.
/// An [internal](Self::is_internal) failure is not the event's fault (the
/// database failed, a stored event is unreadable): the event must not be
/// rejected for it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuthFailure {
    /// What went wrong.
    reason: String,
    /// Whether the check could not run, as opposed to the event failing it.
    internal: bool,
}

impl AuthFailure {
    /// The event breaks an authorisation rule.
    #[must_use]
    pub const fn rejected(reason: String) -> Self {
        Self {
            reason,
            internal: false,
        }
    }

    /// The check could not run to a verdict.
    #[must_use]
    pub const fn internal(reason: String) -> Self {
        Self {
            reason,
            internal: true,
        }
    }

    /// The human-readable reason.
    #[must_use]
    pub fn reason(&self) -> &str {
        &self.reason
    }

    /// Whether the check could not run, so the event should not be rejected.
    #[must_use]
    pub const fn is_internal(&self) -> bool {
        self.internal
    }
}

impl fmt::Display for AuthFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl Error for AuthFailure {}

/// The fields of a PDU that its authorisation reads.
#[derive(Deserialize)]
struct RawPdu {
    /// The room; absent in a v12 `m.room.create` event.
    room_id: Option<OwnedRoomId>,
    /// The sending user.
    sender: OwnedUserId,
    /// The sending server's timestamp.
    origin_server_ts: MilliSecondsSinceUnixEpoch,
    /// The event type.
    #[serde(rename = "type")]
    kind: TimelineEventType,
    /// The state key of a state event.
    state_key: Option<String>,
    /// The event content.
    content: Value,
    /// The graph parents.
    #[serde(default)]
    prev_events: Vec<OwnedEventId>,
    /// The events that authorise this one.
    #[serde(default)]
    auth_events: Vec<OwnedEventId>,
    /// The event a redaction targets.
    redacts: Option<OwnedEventId>,
}

/// An event in the form ruma's authorisation rules read.
#[derive(Clone, Debug)]
pub struct AuthEvent {
    /// The event ID.
    event_id: OwnedEventId,
    /// The room, `None` for a v12 create event.
    room_id: Option<OwnedRoomId>,
    /// The sending user.
    sender: OwnedUserId,
    /// The sending server's timestamp.
    origin_server_ts: MilliSecondsSinceUnixEpoch,
    /// The event type.
    kind: TimelineEventType,
    /// The event content.
    content: Box<RawValue>,
    /// The state key of a state event.
    state_key: Option<String>,
    /// The graph parents.
    prev_events: Vec<OwnedEventId>,
    /// The events that authorise this one.
    auth_events: Vec<OwnedEventId>,
    /// The event a redaction targets.
    redacts: Option<OwnedEventId>,
    /// Whether the event failed authorisation when it was stored.
    rejected: bool,
}

impl AuthEvent {
    /// Reads the PDU `pdu` with the ID `event_id`.
    ///
    /// `rejected` is whether the event is already stored as rejected.
    ///
    /// # Errors
    ///
    /// A rejection when the ID or the PDU is malformed.
    pub fn from_pdu(event_id: &str, pdu: &Value, rejected: bool) -> Result<Self, AuthFailure> {
        let event_id = OwnedEventId::try_from(event_id).map_err(|source| {
            AuthFailure::rejected(format!("bad event id {event_id}: {source}"))
        })?;
        let raw: RawPdu = serde_json::from_value(pdu.clone())
            .map_err(|source| AuthFailure::rejected(format!("malformed event: {source}")))?;
        let content = to_raw_value(&raw.content)
            .map_err(|source| AuthFailure::rejected(format!("malformed content: {source}")))?;
        Ok(Self {
            event_id,
            room_id: raw.room_id,
            sender: raw.sender,
            origin_server_ts: raw.origin_server_ts,
            kind: raw.kind,
            content,
            state_key: raw.state_key,
            prev_events: raw.prev_events,
            auth_events: raw.auth_events,
            redacts: raw.redacts,
            rejected,
        })
    }

    /// Reads a stored event; it counts as rejected when it has a `rejected_reason`.
    ///
    /// # Errors
    ///
    /// A rejection when the stored PDU is malformed.
    pub fn from_stored(stored: &MatrixEvent) -> Result<Self, AuthFailure> {
        Self::from_pdu(
            &stored.event_id,
            &stored.json,
            stored.rejected_reason.is_some(),
        )
    }

    /// The IDs the event names as its `auth_events`.
    #[must_use]
    pub fn auth_event_ids(&self) -> &[OwnedEventId] {
        &self.auth_events
    }
}

impl Event for AuthEvent {
    type Id = OwnedEventId;

    fn event_id(&self) -> &Self::Id {
        &self.event_id
    }

    fn room_id(&self) -> Option<&RoomId> {
        self.room_id.as_deref()
    }

    fn sender(&self) -> &UserId {
        &self.sender
    }

    fn origin_server_ts(&self) -> MilliSecondsSinceUnixEpoch {
        self.origin_server_ts
    }

    fn event_type(&self) -> &TimelineEventType {
        &self.kind
    }

    fn content(&self) -> &RawValue {
        &self.content
    }

    fn state_key(&self) -> Option<&str> {
        self.state_key.as_deref()
    }

    fn prev_events(&self) -> Box<dyn DoubleEndedIterator<Item = &Self::Id> + '_> {
        Box::new(self.prev_events.iter())
    }

    fn auth_events(&self) -> Box<dyn DoubleEndedIterator<Item = &Self::Id> + '_> {
        Box::new(self.auth_events.iter())
    }

    fn redacts(&self) -> Option<&Self::Id> {
        self.redacts.as_ref()
    }

    fn rejected(&self) -> bool {
        self.rejected
    }
}

/// A batch loader of stored events, what [`check_auth`] reads the state through.
pub trait EventLoader {
    /// The stored events among `ids`; an ID that is not stored is skipped.
    ///
    /// # Errors
    ///
    /// Any failure of the underlying store.
    fn load(
        &self,
        ids: &[OwnedEventId],
    ) -> impl Future<Output = AppResult<Vec<MatrixEvent>>> + Send;
}

impl EventLoader for PgPool {
    async fn load(&self, ids: &[OwnedEventId]) -> AppResult<Vec<MatrixEvent>> {
        let raw: Vec<String> = ids.iter().map(|id| id.as_str().to_owned()).collect();
        matrix_event::get_many(self, &raw).await
    }
}

/// The parts of a would-be event that decide which auth events it needs.
#[derive(Clone, Copy, Debug)]
pub struct AuthTarget<'a> {
    /// The event type.
    pub event_type: &'a str,
    /// The sending user.
    pub sender: &'a UserId,
    /// The state key; `None` for a non-state event.
    pub state_key: Option<&'a str>,
    /// The event content.
    pub content: &'a Value,
}

/// The authorisation rules of `version`.
fn rules_of(version: SupportedRoomVersion) -> Result<AuthorizationRules, AuthFailure> {
    version
        .rules()
        .map(|rules| rules.authorization)
        .map_err(|unsupported| AuthFailure::internal(format!("no auth rules: {unsupported}")))
}

/// A key of a [`StateMap`]: an event type and a state key.
type StateKey = (StateEventType, String);

/// The state keys the rules read to authorise an event.
fn auth_keys(
    rules: &AuthorizationRules,
    kind: &TimelineEventType,
    sender: &UserId,
    state_key: Option<&str>,
    content: &RawValue,
) -> Result<Vec<StateKey>, AuthFailure> {
    auth_types_for_event(kind, sender, state_key, content, rules)
        .map_err(|source| AuthFailure::rejected(format!("cannot select auth events: {source}")))
}

/// The IDs `keys` name in `state`, sorted, without repeats.
fn ids_in_state(keys: Vec<StateKey>, state: &StateMap) -> BTreeSet<OwnedEventId> {
    keys.into_iter()
        .filter_map(|key| state.get(&key).cloned())
        .collect()
}

/// The `auth_events` of an event about to be built in a room at `state`.
///
/// Ruma's selection: the create event (before v12), the power levels, the
/// sender's membership and, for a membership event, the target's membership,
/// the join rules, and the third-party invite (or the authorising user of a
/// restricted join). Types absent from `state` are skipped. The result is
/// sorted and without repeats.
///
/// # Errors
///
/// A rejection when the content cannot be read for the selection, or an
/// internal failure when the version has no rules.
pub fn auth_events_for(
    version: SupportedRoomVersion,
    target: &AuthTarget<'_>,
    state: &StateMap,
) -> Result<Vec<OwnedEventId>, AuthFailure> {
    let rules = rules_of(version)?;
    let content = to_raw_value(target.content)
        .map_err(|source| AuthFailure::rejected(format!("malformed content: {source}")))?;
    let kind = TimelineEventType::from(target.event_type);
    let keys = auth_keys(&rules, &kind, target.sender, target.state_key, &content)?;
    Ok(ids_in_state(keys, state).into_iter().collect())
}

/// Checks `event` against `state`, with every event it reads already in `events`.
///
/// Runs the state-independent rules over the event's own `auth_events`, then
/// the state-dependent rules over `state`; an event of `state` that is missing
/// from `events` is as good as absent from the room.
///
/// # Errors
///
/// A rejection with ruma's reason when a rule fails, or an internal failure
/// when the version has no rules.
pub fn check_auth_with<S: BuildHasher>(
    version: SupportedRoomVersion,
    event: &AuthEvent,
    state: &StateMap,
    events: &HashMap<OwnedEventId, AuthEvent, S>,
) -> Result<(), AuthFailure> {
    let rules = rules_of(version)?;
    check_state_independent_auth_rules(&rules, event, |id| events.get(id).cloned())
        .map_err(AuthFailure::rejected)?;
    check_state_dependent_auth_rules(&rules, event, |kind, key| {
        state
            .get(&(kind.clone(), key.to_owned()))
            .and_then(|id| events.get(id))
            .cloned()
    })
    .map_err(AuthFailure::rejected)
}

/// The IDs `event` needs loaded to be checked against `state`.
///
/// Its own `auth_events`, the state entries its auth types name, and the
/// create event, which the rules always consult.
fn needed_ids(
    rules: &AuthorizationRules,
    event: &AuthEvent,
    state: &StateMap,
) -> Result<BTreeSet<OwnedEventId>, AuthFailure> {
    let keys = auth_keys(
        rules,
        &event.kind,
        &event.sender,
        event.state_key.as_deref(),
        &event.content,
    )?;
    let mut ids = ids_in_state(keys, state);
    ids.extend(event.auth_events.iter().cloned());
    if let Some(create) = state.get(&(StateEventType::RoomCreate, String::new())) {
        let _new: bool = ids.insert(create.clone());
    }
    Ok(ids)
}

/// Whether `event` is allowed in a room at `state`.
///
/// Loads what the rules read through `loader` in one batch, then runs
/// [`check_auth_with`].
///
/// # Errors
///
/// A rejection when a rule fails; an internal failure when the loader fails or
/// a stored event is unreadable, which must not reject the event.
pub async fn check_auth<L: EventLoader + Sync>(
    version: SupportedRoomVersion,
    event: &AuthEvent,
    state: &StateMap,
    loader: &L,
) -> Result<(), AuthFailure> {
    let rules = rules_of(version)?;
    let ids: Vec<OwnedEventId> = needed_ids(&rules, event, state)?.into_iter().collect();
    let stored = loader
        .load(&ids)
        .await
        .map_err(|source| AuthFailure::internal(format!("cannot load auth events: {source}")))?;
    let mut events = HashMap::with_capacity(stored.len());
    for row in &stored {
        let parsed = AuthEvent::from_stored(row).map_err(|source| {
            AuthFailure::internal(format!(
                "stored event {} unreadable: {source}",
                row.event_id
            ))
        })?;
        let _old: Option<AuthEvent> = events.insert(parsed.event_id.clone(), parsed);
    }
    check_auth_with(version, event, state, &events)
}

#[cfg(test)]
mod tests;
