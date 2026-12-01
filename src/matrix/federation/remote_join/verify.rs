//! Checking what a `send_join` answer holds before anything is stored.
//!
//! The answer is not trusted. A state with more joined members than the cap
//! is refused first, from the raw JSON. Every event of the state and the
//! auth chain is then verified (hashes, signatures, event IDs; the keys of
//! each batch are fetched together); an event that fails is dropped. The
//! create event must survive, since nothing in the room is valid without it.

use std::collections::HashSet;

use ruma::CanonicalJsonValue;
use serde_json::Value;
use tracing::warn;

use super::{Failure, RemoteJoin, attempt::Made, too_large};
use crate::matrix::{
    events::builder::Pdu,
    federation::fetch::Fetcher,
    room_version::{SupportedRoomVersion, event_id_for},
    signing::to_canonical_object,
    state_handle::MatrixState,
};

/// The `m.room.create` event type.
const CREATE: &str = "m.room.create";
/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The room version a create event without one names.
const DEFAULT_VERSION: &str = "1";

/// A join answer that passed every check, ready to store.
#[derive(Debug)]
pub(super) struct Accepted {
    /// The room's version.
    pub(super) version: SupportedRoomVersion,
    /// The room.
    pub(super) room_id: String,
    /// The sender of the create event.
    pub(super) creator: String,
    /// The verified events of the room's state, each with a state key.
    pub(super) state: Vec<Pdu>,
    /// The verified events of the auth chain.
    pub(super) chain: Vec<Pdu>,
    /// The user's join, as the room has it.
    pub(super) join: Pdu,
}

/// The text field `name` of `pdu`.
pub(super) fn field<'p>(pdu: &'p Pdu, name: &str) -> Option<&'p str> {
    match pdu.json.get(name) {
        Some(CanonicalJsonValue::String(text)) => Some(text.as_str()),
        _ => None,
    }
}

/// The list `name` of `answer`.
fn list<'a>(answer: &'a Value, name: &str) -> Result<&'a [Value], Failure> {
    answer
        .get(name)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| Failure::Next(format!("the answer has no `{name}` list")))
}

/// How many events of the raw `state` are joined members.
fn joined_members(state: &[Value]) -> usize {
    state
        .iter()
        .filter(|event| {
            event.get("type").and_then(Value::as_str) == Some(MEMBER)
                && event.pointer("/content/membership").and_then(Value::as_str) == Some("join")
        })
        .count()
}

/// The events of `raws` that verify and belong to `room_id`; the rest are logged and dropped.
async fn verified(
    fetcher: &Fetcher<'_>,
    raws: &[Value],
    version: SupportedRoomVersion,
    room_id: &str,
) -> Result<Vec<Pdu>, Failure> {
    let results = fetcher
        .verify_pdus(raws, version)
        .await
        .map_err(|error| Failure::Next(error.to_string()))?;
    let mut seen = HashSet::new();
    let mut kept = Vec::new();
    for result in results {
        match result {
            Ok(pdu) if pdu.room_id == room_id && seen.insert(pdu.event_id.clone()) => {
                kept.push(pdu);
            }
            Ok(pdu) => {
                warn!(event_id = %pdu.event_id, room_id, "dropping an event of another room or a repeat");
            }
            Err(error) => {
                warn!(room_id, error = %error, "dropping an event that does not verify");
            }
        }
    }
    Ok(kept)
}

/// The sender of the create event in `state`, which must be there and of `version`.
fn creator_of(state: &[Pdu], version: SupportedRoomVersion) -> Result<String, Failure> {
    let create = state
        .iter()
        .find(|pdu| field(pdu, "type") == Some(CREATE) && field(pdu, "state_key") == Some(""))
        .ok_or_else(|| Failure::Next("the state has no verified create event".to_owned()))?;
    let declared = match create.json.get("content") {
        Some(CanonicalJsonValue::Object(content)) => match content.get("room_version") {
            Some(CanonicalJsonValue::String(name)) => name.as_str(),
            _ => DEFAULT_VERSION,
        },
        _ => DEFAULT_VERSION,
    };
    if declared != version.as_str() {
        return Err(Failure::Next(format!(
            "the create event is of room version {declared}, not {}",
            version.as_str()
        )));
    }
    field(create, "sender")
        .map(str::to_owned)
        .ok_or_else(|| Failure::Next("the create event has no sender".to_owned()))
}

/// The user's join as the room has it.
///
/// A resident server may send it back in `event`, with its own signature on
/// it for a restricted room. It must be our join: the same event ID.
fn join_event(made: &Made, answer: &Value) -> Result<Pdu, Failure> {
    let Some(raw) = answer.get("event") else {
        return Ok(made.event.clone());
    };
    let object = to_canonical_object(raw).map_err(|error| Failure::Next(error.to_string()))?;
    let event_id =
        event_id_for(&object, made.version).map_err(|error| Failure::Next(error.to_string()))?;
    if event_id != made.event.event_id {
        return Err(Failure::Next(
            "the event in the answer is not our join".to_owned(),
        ));
    }
    Ok(Pdu {
        json: object,
        ..made.event.clone()
    })
}

/// Checks the answer to `made`'s `send_join` and keeps what verifies.
///
/// `cap` is the most joined members the room may have.
///
/// # Errors
///
/// [`Failure::Final`] (403 `room too large to join`) when the state has more
/// than `cap` joined members; [`Failure::Next`] when the answer is malformed,
/// the create event does not verify or the join is not ours.
pub(super) async fn open(
    matrix: &MatrixState,
    join: &RemoteJoin,
    cap: usize,
    made: &Made,
    answer: &Value,
) -> Result<Accepted, Failure> {
    let raw_state = list(answer, "state")?;
    let raw_chain = list(answer, "auth_chain")?;
    if joined_members(raw_state) > cap {
        return Err(too_large());
    }
    let fetcher = matrix.fetcher();
    let mut state = verified(&fetcher, raw_state, made.version, &join.room_id).await?;
    state.retain(|pdu| field(pdu, "state_key").is_some());
    let chain = verified(&fetcher, raw_chain, made.version, &join.room_id).await?;
    let creator = creator_of(&state, made.version)?;
    Ok(Accepted {
        version: made.version,
        room_id: join.room_id.clone(),
        creator,
        state,
        chain,
        join: join_event(made, answer)?,
    })
}
