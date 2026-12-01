//! Fetching events and room state from other servers, verified before use.
//!
//! When an event refers to `prev_events` or `auth_events` we do not have, or
//! we need the state at an event, a server in the room is asked. A
//! [`Fetcher`] has one method per endpoint of the Server-Server API
//! (`/event`, `/state_ids`, `/state`, `/get_missing_events`, `/event_auth`,
//! `/backfill` and `/timestamp_to_event`). Each takes the candidate destinations and tries them in
//! order: a destination that is backing off
//! ([`FederationClient::is_backing_off`]) is skipped, and the first one that
//! answers with usable data wins. [`FetchError::Exhausted`] says why each
//! candidate gave nothing.
//!
//! Nothing a server sends is trusted. Every PDU gets its event ID computed
//! from its reference hash and its signatures checked with keys from the
//! [`KeyRing`]: a bad signature or a wrong event ID refuses
//! it, and a wrong content hash keeps it in its redacted form. Events of
//! `/event`, `/state` and `/get_missing_events` that fail the checks refuse
//! the whole answer, so the next destination is tried (but a `/get_missing_events`
//! event that is only malformed for the room version is dropped and counted);
//! unverifiable events of
//! a `/backfill` answer or of an auth chain are dropped, because the servers that signed old ones may be
//! gone.
//!
//! Nothing is written to the database here; callers decide how to persist.
//! (The client's destination health and the key cache are written to by the
//! pieces this uses.)
//!
//! Spec: Server-Server API, "Retrieving events" and "Validating hashes and
//! signatures on received events". Reference: Synapse
//! `synapse/federation/federation_client.py`.

mod error;
mod timestamp;
mod verify;

#[cfg(test)]
mod tests;

use std::future::Future;

use serde_json::{Value, json};
use tracing::warn;
use url::form_urlencoded;

use self::verify::Verifier;
use super::{
    client::{CallOptions, FederationClient},
    keyring::KeyRing,
};
use crate::matrix::{events::builder::Pdu, room_version::SupportedRoomVersion};

pub use self::{
    error::{Attempt, AttemptError, FetchError, PduError},
    timestamp::{TimestampHit, TimestampRequest},
};

/// The path of the federation API's `v1` endpoints.
const V1: &str = "/_matrix/federation/v1";

/// The answer of `/state_ids`: the IDs of a room's state and its auth chain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StateIds {
    /// The IDs of the state events.
    pub pdu_ids: Vec<String>,
    /// The IDs of the events in the auth chain of the state.
    pub auth_chain_ids: Vec<String>,
}

/// The answer of `/state`: a room's state and its auth chain, verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomState {
    /// The state events.
    pub pdus: Vec<Pdu>,
    /// The auth chain of the state, without the events that could not be verified.
    pub auth_chain: Vec<Pdu>,
}

/// What `/get_missing_events` is asked for.
#[derive(Clone, Copy, Debug)]
pub struct MissingEvents<'a> {
    /// The room.
    pub room_id: &'a str,
    /// Events we have: the answer stops at them.
    pub earliest_events: &'a [String],
    /// Events whose ancestors we want.
    pub latest_events: &'a [String],
    /// The most events to return.
    pub limit: u32,
    /// The shallowest `depth` to return.
    pub min_depth: i64,
}

/// The answer of `/get_missing_events`: the events that verified, and how many were dropped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MissingFound {
    /// The events that verified, in the order the server sent them.
    pub events: Vec<Pdu>,
    /// How many events of the answer were malformed for the room version and left out.
    pub dropped: usize,
}

/// What `/backfill` is asked for.
#[derive(Clone, Copy, Debug)]
pub struct BackfillRequest<'a> {
    /// The room.
    pub room_id: &'a str,
    /// The events to walk back from; they come back too.
    pub from_events: &'a [String],
    /// The most events to return.
    pub limit: u32,
}

/// The answer of `/backfill`: who gave it, and the events that verified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Backfilled {
    /// The destination that answered.
    pub server: String,
    /// The events that verified, in the order the server sent them (newest first).
    pub pdus: Vec<Pdu>,
}

/// Fetches events and state from other servers, and verifies them.
#[derive(Clone, Copy, Debug)]
pub struct Fetcher<'a> {
    /// Sends the requests and knows which destinations are backing off.
    client: &'a FederationClient,
    /// Gives the keys the signatures are checked with.
    key_ring: &'a KeyRing,
}

impl<'a> Fetcher<'a> {
    /// A fetcher sending through `client` and verifying with keys from `key_ring`.
    #[must_use]
    pub const fn new(client: &'a FederationClient, key_ring: &'a KeyRing) -> Self {
        Self { client, key_ring }
    }

    /// The event `event_id` of a room of `version`, from the first of `destinations` that has it.
    ///
    /// Its computed ID must be `event_id` and its signatures must verify; an
    /// event whose content hash is wrong comes back redacted.
    ///
    /// # Errors
    ///
    /// [`FetchError`] when no destination gave a verified event.
    pub async fn fetch_event(
        &self,
        destinations: &[String],
        event_id: &str,
        version: SupportedRoomVersion,
    ) -> Result<Pdu, FetchError> {
        let verifier = self.verifier(version)?;
        let verifier = &verifier;
        let path = format!("{V1}/event/{}", encode(event_id));
        let path = path.as_str();
        self.first_success(destinations, move |destination| async move {
            let body = self.client.get_json(&destination, path).await?;
            let raw = body
                .get("pdus")
                .and_then(Value::as_array)
                .and_then(|pdus| pdus.first())
                .ok_or_else(|| AttemptError::Response("the answer has no pdus".to_owned()))?;
            Ok::<_, AttemptError>(verifier.verify_one(raw, event_id).await?)
        })
        .await
    }

    /// The PDU in `raw`, a room event another server pushed to us, verified.
    ///
    /// The event ID is computed from the PDU, as nothing names it. Its
    /// signatures must verify; one whose content hash is wrong comes back
    /// redacted.
    ///
    /// # Errors
    ///
    /// [`PduError`] when the event is malformed or its signatures do not verify.
    pub async fn verify_pdu(
        &self,
        raw: &Value,
        version: SupportedRoomVersion,
    ) -> Result<Pdu, PduError> {
        let verifier = Verifier::new(self.key_ring, version)?;
        let mut results = verifier.verify_all(std::slice::from_ref(raw)).await;
        results
            .pop()
            .unwrap_or_else(|| Err(PduError::Malformed("no event to verify".to_owned())))
    }

    /// Every PDU of `raws`, in order, each verified or refused on its own.
    ///
    /// The keys of the whole batch are fetched together, once per origin
    /// server. For the events of a `send_join` answer.
    ///
    /// # Errors
    ///
    /// [`PduError::Malformed`] when `version` has no rules to verify with.
    pub async fn verify_pdus(
        &self,
        raws: &[Value],
        version: SupportedRoomVersion,
    ) -> Result<Vec<Result<Pdu, PduError>>, PduError> {
        let verifier = Verifier::new(self.key_ring, version)?;
        Ok(verifier.verify_all(raws).await)
    }

    /// The IDs of the state of `room_id` at `event_id`, and of its auth chain.
    ///
    /// The IDs are not checked: they only say what to fetch.
    ///
    /// # Errors
    ///
    /// [`FetchError`] when no destination answered.
    pub async fn fetch_state_ids(
        &self,
        destinations: &[String],
        room_id: &str,
        event_id: &str,
    ) -> Result<StateIds, FetchError> {
        let path = format!(
            "{V1}/state_ids/{}?event_id={}",
            encode(room_id),
            encode(event_id)
        );
        let path = path.as_str();
        self.first_success(destinations, move |destination| async move {
            let body = self
                .client
                .get_json_with(&destination, path, &CallOptions::large())
                .await?;
            Ok::<_, AttemptError>(StateIds {
                pdu_ids: string_ids(&body, "pdu_ids")?,
                auth_chain_ids: string_ids(&body, "auth_chain_ids")?,
            })
        })
        .await
    }

    /// The state of `room_id` at `event_id` and its auth chain, verified.
    ///
    /// Every state event must verify, or the answer is refused; auth chain
    /// events that do not are left out.
    ///
    /// # Errors
    ///
    /// [`FetchError`] when no destination gave a verified state.
    pub async fn fetch_state(
        &self,
        destinations: &[String],
        room_id: &str,
        event_id: &str,
        version: SupportedRoomVersion,
    ) -> Result<RoomState, FetchError> {
        let verifier = self.verifier(version)?;
        let verifier = &verifier;
        let path = format!(
            "{V1}/state/{}?event_id={}",
            encode(room_id),
            encode(event_id)
        );
        let path = path.as_str();
        self.first_success(destinations, move |destination| async move {
            let body = self
                .client
                .get_json_with(&destination, path, &CallOptions::large())
                .await?;
            let pdus = verifier.verify_all(array(&body, "pdus")?).await;
            let chain = verifier.verify_all(array(&body, "auth_chain")?).await;
            Ok::<_, AttemptError>(RoomState {
                pdus: accept_all(pdus, room_id)?,
                auth_chain: accept_valid(chain, room_id),
            })
        })
        .await
    }

    /// The events between `request.earliest_events` and `request.latest_events`, verified.
    ///
    /// At most `request.limit` come back. An event that is malformed for the
    /// room version (not canonical JSON, say) is logged and left out, and
    /// counted in [`MissingFound::dropped`]; an answer without an `events`
    /// list is an empty one. An event that fails its signatures, or is of
    /// another room, refuses the whole answer.
    ///
    /// # Errors
    ///
    /// [`FetchError`] when no destination gave verified events.
    pub async fn get_missing_events(
        &self,
        destinations: &[String],
        request: &MissingEvents<'_>,
        version: SupportedRoomVersion,
    ) -> Result<MissingFound, FetchError> {
        let verifier = self.verifier(version)?;
        let verifier = &verifier;
        let path = format!("{V1}/get_missing_events/{}", encode(request.room_id));
        let path = path.as_str();
        let body = json!({
            "earliest_events": request.earliest_events,
            "latest_events": request.latest_events,
            "limit": request.limit,
            "min_depth": request.min_depth,
        });
        let body = &body;
        let limit = usize::try_from(request.limit).unwrap_or(usize::MAX);
        self.first_success(destinations, move |destination| async move {
            let answer = self.client.post_json(&destination, path, body).await?;
            let raws = if answer.get("events").is_some() {
                array(&answer, "events")?
            } else {
                &[]
            };
            let events = verifier.verify_all(raws).await;
            let mut found = accept_well_formed(events, request.room_id)?;
            found.events.truncate(limit);
            Ok::<_, AttemptError>(found)
        })
        .await
    }

    /// The auth chain of `event_id` in `room_id`, verified.
    ///
    /// Events of the chain that do not verify are left out.
    ///
    /// # Errors
    ///
    /// [`FetchError`] when no destination answered.
    pub async fn fetch_event_auth(
        &self,
        destinations: &[String],
        room_id: &str,
        event_id: &str,
        version: SupportedRoomVersion,
    ) -> Result<Vec<Pdu>, FetchError> {
        let verifier = self.verifier(version)?;
        let verifier = &verifier;
        let path = format!("{V1}/event_auth/{}/{}", encode(room_id), encode(event_id));
        let path = path.as_str();
        self.first_success(destinations, move |destination| async move {
            let body = self.client.get_json(&destination, path).await?;
            let chain = verifier.verify_all(array(&body, "auth_chain")?).await;
            Ok::<_, AttemptError>(accept_valid(chain, room_id))
        })
        .await
    }

    /// The events before `request.from_events` in a room of `version`, verified.
    ///
    /// Events that do not verify, or are of another room, are logged and
    /// dropped: the answer is the rest. A destination that gives an answer,
    /// even an empty one, ends the search.
    ///
    /// # Errors
    ///
    /// [`FetchError`] when no destination answered.
    pub async fn backfill(
        &self,
        destinations: &[String],
        request: &BackfillRequest<'_>,
        version: SupportedRoomVersion,
    ) -> Result<Backfilled, FetchError> {
        let verifier = self.verifier(version)?;
        let verifier = &verifier;
        let mut params: Vec<String> = request
            .from_events
            .iter()
            .map(|id| format!("v={}", encode(id)))
            .collect();
        params.push(format!("limit={}", request.limit));
        let path = format!(
            "{V1}/backfill/{}?{}",
            encode(request.room_id),
            params.join("&")
        );
        let path = path.as_str();
        let limit = usize::try_from(request.limit).unwrap_or(usize::MAX);
        self.first_success(destinations, move |destination| async move {
            let body = self.client.get_json(&destination, path).await?;
            let events = verifier.verify_all(array(&body, "pdus")?).await;
            let mut pdus = accept_valid(events, request.room_id);
            pdus.truncate(limit);
            Ok::<_, AttemptError>(Backfilled {
                server: destination,
                pdus,
            })
        })
        .await
    }

    /// A verifier for events of `version`.
    fn verifier(&self, version: SupportedRoomVersion) -> Result<Verifier<'a>, FetchError> {
        Verifier::new(self.key_ring, version)
            .map_err(|err| FetchError::UnsupportedVersion(err.to_string()))
    }

    /// The first success of `ask` over `destinations`, in order, skipping those backing off.
    async fn first_success<T, F, Fut>(
        &self,
        destinations: &[String],
        mut ask: F,
    ) -> Result<T, FetchError>
    where
        T: Send,
        F: FnMut(String) -> Fut + Send,
        Fut: Future<Output = Result<T, AttemptError>> + Send,
    {
        if destinations.is_empty() {
            return Err(FetchError::NoDestinations);
        }
        let mut attempts = Vec::new();
        for destination in destinations {
            let outcome = if self.client.is_backing_off(destination).await {
                Err(AttemptError::BackingOff)
            } else {
                ask(destination.clone()).await
            };
            match outcome {
                Ok(found) => return Ok(found),
                Err(error) => {
                    warn!(destination, error = %error, "fetching from a destination failed");
                    attempts.push(Attempt {
                        destination: destination.clone(),
                        error,
                    });
                }
            }
        }
        Err(FetchError::Exhausted(attempts))
    }
}

/// The PDU in `raw`, which must be the event `expected`, verified like a fetched one.
///
/// Its event ID is computed from its reference hash and compared, and its
/// signatures are checked with keys from `key_ring`; an event whose content
/// hash is wrong comes back redacted. For the events other servers send us,
/// such as the leave of `send_leave`.
///
/// # Errors
///
/// [`PduError`] when the event is malformed, is another event or fails its
/// signatures.
pub async fn verify_pdu(
    key_ring: &KeyRing,
    version: SupportedRoomVersion,
    raw: &Value,
    expected: &str,
) -> Result<Pdu, PduError> {
    Verifier::new(key_ring, version)?
        .verify_one(raw, expected)
        .await
}

/// Every PDU of `raws`, each verified or refused on its own, with keys from `key_ring`.
///
/// The answers are in the order of `raws`. For the events other servers send
/// us in a list, such as the `invite_room_state` of an invite.
///
/// # Errors
///
/// [`PduError::Malformed`] when `version` has no rules to verify with.
pub async fn verify_pdu_batch(
    key_ring: &KeyRing,
    version: SupportedRoomVersion,
    raws: &[Value],
) -> Result<Vec<Result<Pdu, PduError>>, PduError> {
    Ok(Verifier::new(key_ring, version)?.verify_all(raws).await)
}

/// `segment` percent-encoded for use in a URL path or query value.
#[must_use]
pub fn encode(segment: &str) -> String {
    form_urlencoded::byte_serialize(segment.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

/// The list `field` of `body`.
fn array<'v>(body: &'v Value, field: &str) -> Result<&'v [Value], AttemptError> {
    body.get(field)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| AttemptError::Response(format!("the answer has no `{field}` list")))
}

/// The strings of the list `field` of `body`.
fn string_ids(body: &Value, field: &str) -> Result<Vec<String>, AttemptError> {
    array(body, field)?
        .iter()
        .map(|item| {
            item.as_str().map(str::to_owned).ok_or_else(|| {
                AttemptError::Response(format!("`{field}` holds something that is not a string"))
            })
        })
        .collect()
}

/// Every PDU of `results`, or the first refusal; each must belong to `room_id`.
fn accept_all(
    results: Vec<Result<Pdu, PduError>>,
    room_id: &str,
) -> Result<Vec<Pdu>, AttemptError> {
    results
        .into_iter()
        .map(|result| {
            let pdu = result?;
            if pdu.room_id == room_id {
                Ok(pdu)
            } else {
                Err(AttemptError::Pdu(PduError::Malformed(format!(
                    "{} is not in room {room_id}",
                    pdu.event_id
                ))))
            }
        })
        .collect()
}

/// The PDUs of `results` that verified, with the malformed ones dropped and counted.
///
/// A PDU that fails its signatures or is of a room other than `room_id` refuses the answer.
fn accept_well_formed(
    results: Vec<Result<Pdu, PduError>>,
    room_id: &str,
) -> Result<MissingFound, AttemptError> {
    let mut found = MissingFound {
        events: Vec::new(),
        dropped: 0,
    };
    for result in results {
        match result {
            Ok(pdu) if pdu.room_id == room_id => found.events.push(pdu),
            Ok(pdu) => {
                return Err(AttemptError::Pdu(PduError::Malformed(format!(
                    "{} is not in room {room_id}",
                    pdu.event_id
                ))));
            }
            Err(PduError::Malformed(detail)) => {
                warn!(room_id, %detail, "dropping a malformed event");
                found.dropped = found.dropped.saturating_add(1);
            }
            Err(error) => return Err(AttemptError::Pdu(error)),
        }
    }
    Ok(found)
}

/// The PDUs of `results` that verified and belong to `room_id`; the rest are logged and dropped.
fn accept_valid(results: Vec<Result<Pdu, PduError>>, room_id: &str) -> Vec<Pdu> {
    results
        .into_iter()
        .filter_map(|result| match result {
            Ok(pdu) if pdu.room_id == room_id => Some(pdu),
            Ok(pdu) => {
                warn!(event_id = %pdu.event_id, room_id, "dropping an event of another room");
                None
            }
            Err(error) => {
                warn!(room_id, error = %error, "dropping an event that does not verify");
                None
            }
        })
        .collect()
}
