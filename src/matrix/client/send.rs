//! `PUT /v3/rooms/{roomId}/send/{eventType}/{txnId}`: send a room event.
//!
//! The client picks a transaction ID per send. A retry with the same ID from
//! the same device (the same user and device) answers with the event ID of the
//! first send and sends nothing, so a lost answer never double-posts. The
//! requests of one transaction run one at a time, across processes: the handler
//! locks the transaction and looks it up; otherwise it builds the event, checks
//! its size, records the transaction and persists the event (see `idempotent`).
//! [`txn_id_for`] is the reverse lookup: the event renderer calls it so the
//! sending device sees `unsigned.transaction_id` when it reads the event back,
//! from the first `/sync` that shows it.
//!
//! Refused:
//! - any send by a suspended account (403 `M_USER_SUSPENDED`; it may still
//!   redact its own events);
//! - `m.room.create` and `m.room.member` (400 `M_INVALID_PARAM`; their auth
//!   rules need a `state_key`, so they belong on the state endpoint), and
//!   `m.room.redaction` (it has its own endpoint);
//! - content with an integer outside ±(2^53 − 1), or a float (400
//!   `M_BAD_JSON`, see `content`);
//! - an event whose whole PDU, signatures included, is over
//!   [`MAX_PDU_BYTES`] (413 `M_TOO_LARGE`);
//! - an event the room's auth rules reject (403 `M_FORBIDDEN` with the
//!   reason). No transaction stays recorded, so a retry is judged again.
//!
//! An application service may set an event's `origin_server_ts` with `?ts=`
//! (see `request_clock`); the event still goes at the tip of the room.
//!
//! Any other type is accepted, including one usually set as state such as
//! `m.room.join_rules`: the event has no `state_key`, so it leaves the room's
//! state alone (as Synapse).
//!
//! `m.room.encrypted` is an ordinary message type with opaque content. Sends
//! count against the message bucket, [`MATRIX_MESSAGE`]. A job on
//! `matrix_background` ([`sweep_job`]) forgets transactions after a day.
//!
//! `PUT /v3/rooms/{roomId}/redact/{eventId}/{txnId}` lives in the `redact`
//! submodule and shares the transaction table.

mod expiry;
mod idempotent;
mod redact;
#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    extract::{Path, RawQuery, State},
    routing::put,
};
use serde_json::{Value, json};
use url::form_urlencoded;

pub use self::expiry::{KIND_SWEEP, handle_sweep, sweep, sweep_job};
use self::idempotent::persist_recorded;
pub use crate::models::matrix_event_txn::txn_id_for;
use crate::{
    error::AppError,
    matrix::{
        auth::{MatrixUser, deny_if_suspended},
        client::content::check_numbers,
        error::MatrixError,
        events::{
            builder::{BuildRequest, Pdu, build_event},
            check::Verdict,
            clock::{EventClock, RequestClock},
            persist::PersistOutcome,
        },
        json::MatrixJson,
        rate_limit::{MATRIX_MESSAGE, matrix_rate_limit},
    },
    models::matrix_event_txn::{self, TxnKey, send_scope},
    state::AppState,
};

/// The largest event the server sends: the canonical JSON of the whole PDU, in bytes.
pub const MAX_PDU_BYTES: usize = 65_536;

/// How close to [`MAX_PDU_BYTES`] a content may be for a build failure to count as "too large".
///
/// Signing refuses an event that is too large to hash, before the whole PDU's
/// size can be read; the fields around the content are well under this.
const NEAR_LIMIT_MARGIN: usize = 8_192;

/// The event types whose auth rules need a `state_key`: only the state endpoint sets them.
const STATE_KEY_TYPES: &[&str] = &["m.room.create", "m.room.member"];

/// The send area's routes.
///
/// `state` is handed to the rate limiter.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/v3/rooms/{room_id}/send/{event_type}/{txn_id}",
            put(send_event).layer(matrix_rate_limit(state, MATRIX_MESSAGE)),
        )
        .merge(redact::router(state))
}

/// Refuses an event type that does not belong on this endpoint.
fn check_type(event_type: &str) -> Result<(), MatrixError> {
    if STATE_KEY_TYPES.contains(&event_type) {
        return Err(MatrixError::invalid_param(&format!(
            "{event_type} is a state event type: set it with the state endpoint"
        )));
    }
    if event_type == "m.room.redaction" {
        return Err(MatrixError::invalid_param(
            "Redactions are sent with PUT /rooms/{roomId}/redact/{eventId}/{txnId}",
        ));
    }
    Ok(())
}

/// The largest `ts`: the largest integer canonical JSON holds.
const MAX_TIMESTAMP_MS: i64 = (1 << 53) - 1;

/// The clock that stamps the events of a request with the query `query`.
///
/// An application service may set `origin_server_ts` with `?ts=<ms>`; for
/// anyone else `ts` is ignored. The state endpoint uses this too.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a service's `ts` that is not a timestamp.
pub(super) fn request_clock(
    caller: &MatrixUser,
    query: Option<&str>,
) -> Result<RequestClock, MatrixError> {
    if caller.app_service.is_none() {
        return Ok(RequestClock::default());
    }
    form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .find(|(name, _)| name == "ts")
        .map(|(_, value)| {
            value
                .parse::<i64>()
                .ok()
                .filter(|ts| (0..=MAX_TIMESTAMP_MS).contains(ts))
                .ok_or_else(|| MatrixError::invalid_param("`ts` must be a time in milliseconds"))
        })
        .transpose()
        .map(RequestClock)
}

/// The 413 for an event of `size` bytes.
fn too_large(size: usize) -> MatrixError {
    MatrixError::too_large(&format!(
        "Event is too large: {size} bytes, the limit is {MAX_PDU_BYTES}"
    ))
}

/// Refuses an event whose whole PDU is over [`MAX_PDU_BYTES`].
fn check_size(pdu: &Pdu) -> Result<(), MatrixError> {
    let size = serde_json::to_vec(&pdu.json)
        .map_err(|source| MatrixError::unknown(&format!("The event is not JSON: {source}")))?
        .len();
    if size > MAX_PDU_BYTES {
        return Err(too_large(size));
    }
    Ok(())
}

/// Builds the event `request` describes and checks its size.
///
/// An event over [`MAX_PDU_BYTES`] is 413 `M_TOO_LARGE`. The state endpoint
/// builds its events through this too.
pub(super) async fn build_checked(
    state: &AppState,
    clock: &dyn EventClock,
    request: &BuildRequest<'_>,
) -> Result<Pdu, MatrixError> {
    let content_size = serde_json::to_vec(request.content)
        .map_err(|source| MatrixError::unknown(&format!("The content is not JSON: {source}")))?
        .len();
    if content_size > MAX_PDU_BYTES {
        return Err(too_large(content_size));
    }
    let pdu = match build_event(state, clock, request).await {
        Ok(built) => built,
        Err(AppError::Internal(_)) if content_size + NEAR_LIMIT_MARGIN > MAX_PDU_BYTES => {
            return Err(too_large(content_size));
        }
        Err(other) => return Err(other.into()),
    };
    check_size(&pdu)?;
    Ok(pdu)
}

/// The event ID of a send's outcome, or why the event was not sent.
fn accepted_id(outcome: PersistOutcome) -> Result<String, MatrixError> {
    match outcome {
        PersistOutcome::Persisted {
            event_id,
            verdict: Verdict::Accepted,
            ..
        } => Ok(event_id),
        PersistOutcome::Persisted {
            verdict: Verdict::Rejected { reason },
            ..
        } => Err(MatrixError::forbidden(&reason)),
        PersistOutcome::Persisted {
            verdict: Verdict::SoftFailed { reason },
            ..
        } => Err(MatrixError::forbidden(&format!(
            "The event was soft-failed: {reason}"
        ))),
        PersistOutcome::AlreadyKnown => Err(MatrixError::unknown("The event was stored already")),
    }
}

/// Builds and persists the event `request` describes; returns its event ID.
///
/// The room's auth rules decide: a rejected or soft-failed event is the
/// sender's doing and answers 403. With a `txn`, which the caller has locked,
/// the transaction is recorded as [`persist_recorded`] does.
pub(in crate::matrix) async fn build_and_persist(
    state: &AppState,
    clock: &dyn EventClock,
    request: &BuildRequest<'_>,
    txn: Option<&TxnKey<'_>>,
) -> Result<String, MatrixError> {
    let pdu = build_checked(state, clock, request).await?;
    persist_recorded(state, txn, &pdu, accepted_id).await
}

/// `PUT /v3/rooms/{roomId}/send/{eventType}/{txnId}`: the new event's ID.
async fn send_event(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, event_type, txn_id)): Path<(String, String, String)>,
    RawQuery(query): RawQuery,
    MatrixJson(content): MatrixJson<Value>,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    let user_id = caller.user_id.as_str();
    let device_id = caller.device_key();
    let scope = send_scope(&room_id, &event_type);
    let key = TxnKey {
        user_id,
        device_id,
        scope: &scope,
        txn_id: &txn_id,
    };
    // Held until the request ends: a retry waits here and then finds the event.
    let _lock = matrix_event_txn::lock_txn(&state.matrix_txn_locks, &key).await?;
    if let Some(event_id) = matrix_event_txn::find_sent(&state.db, &key).await? {
        return Ok(Json(json!({ "event_id": event_id })));
    }
    check_type(&event_type)?;
    if !content.is_object() {
        return Err(MatrixError::bad_json(
            "The event content must be a JSON object",
        ));
    }
    check_numbers(&content)?;
    let event_id = build_and_persist(
        &state,
        &request_clock(&caller, query.as_deref())?,
        &BuildRequest {
            room_id: &room_id,
            sender: user_id,
            event_type: &event_type,
            state_key: None,
            content: &content,
            redacts: None,
        },
        Some(&key),
    )
    .await?;
    Ok(Json(json!({ "event_id": event_id })))
}
