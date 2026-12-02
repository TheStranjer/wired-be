//! Stored events as the client-server API returns them.
//!
//! [`render_events`] turns rows of `matrix_events` into `ClientEvent` JSON by
//! [`to_client_event`]: it looks up the
//! room version each event's redaction algorithm needs and the redaction event
//! of every redacted event, in two batched reads, so an endpoint returning
//! many events does not query per event. It also bundles the aggregations of
//! the events ([`bundled_for`]), once for the whole batch. The state events'
//! replaced events and the viewer's membership at each event come from the
//! state groups ([`StateContext`]), also in a batch.

use std::collections::{BTreeSet, HashMap};

use ruma::CanonicalJsonObject;
use serde_json::Value;
use sqlx::PgConnection;

use super::{
    aggregations::{Viewer, bundled_for},
    client_format::{EventRef, SerializeContext, StoredTransaction, to_client_event},
    state_context::StateContext,
};
use crate::{
    error::{AppError, AppResult},
    matrix::{room_version::SupportedRoomVersion, signing},
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_event_txn, matrix_timeline,
    },
};

/// The `ClientEvent` of every event of `events`, in order.
///
/// `viewer` is the requesting user and device and `now_ms` the current time in
/// milliseconds since the epoch, for `unsigned.age`. Each event carries its
/// bundled aggregations in `unsigned["m.relations"]`.
///
/// # Errors
///
/// [`AppError::Internal`] when an event's room has no stored or no supported
/// version, or a stored PDU is not an object; any database failure arrives as
/// [`AppError::Database`].
pub async fn render_events(
    conn: &mut PgConnection,
    viewer: Viewer<'_>,
    events: &[MatrixEvent],
    now_ms: i64,
) -> AppResult<Vec<Value>> {
    let extras = Extras {
        transactions: HashMap::new(),
        bundles: bundles_of(conn, viewer, events, now_ms).await?,
    };
    render_with(conn, viewer, &extras, events, now_ms).await
}

/// The device and user whose own events carry their `unsigned.transaction_id`.
#[derive(Clone, Copy, Debug)]
pub struct Requester<'a> {
    /// The full Matrix user ID of the requester.
    pub user_id: &'a str,
    /// The requesting device.
    pub device_id: &'a str,
}

/// [`render_events`] for a requester: the events the device sent carry their `transaction_id`.
///
/// # Errors
///
/// As [`render_events`].
pub async fn render_events_for(
    conn: &mut PgConnection,
    requester: Requester<'_>,
    events: &[MatrixEvent],
    now_ms: i64,
) -> AppResult<Vec<Value>> {
    let ids: Vec<String> = events.iter().map(|event| event.event_id.clone()).collect();
    let transactions =
        matrix_event_txn::txn_id_for(&mut *conn, requester.user_id, requester.device_id, &ids)
            .await?;
    let viewer = Viewer {
        user_id: requester.user_id,
        device_id: Some(requester.device_id),
    };
    let extras = Extras {
        transactions,
        bundles: bundles_of(conn, viewer, events, now_ms).await?,
    };
    render_with(conn, viewer, &extras, events, now_ms).await
}

/// What rendering adds to events beyond their stored form.
#[derive(Default)]
pub(super) struct Extras {
    /// The transaction ids of the events the requesting device sent, by event ID.
    pub(super) transactions: HashMap<String, String>,
    /// The `m.relations` object of the events that have one, by event ID.
    pub(super) bundles: HashMap<String, Value>,
}

/// The bundled aggregations of the events of `events` that are not redacted.
async fn bundles_of(
    conn: &mut PgConnection,
    viewer: Viewer<'_>,
    events: &[MatrixEvent],
    now_ms: i64,
) -> AppResult<HashMap<String, Value>> {
    let ids: Vec<String> = events
        .iter()
        .filter(|event| event.redacted_by.is_none())
        .map(|event| event.event_id.clone())
        .collect();
    bundled_for(conn, viewer, &ids, now_ms).await
}

/// The `ClientEvent` of every event of `events` as nobody in particular sees it.
///
/// For a push to an application service: no `unsigned.membership`,
/// `transaction_id` or bundled aggregations.
///
/// # Errors
///
/// As [`render_events`].
pub async fn render_unviewed(
    conn: &mut PgConnection,
    events: &[MatrixEvent],
    now_ms: i64,
) -> AppResult<Vec<Value>> {
    assemble(conn, None, &Extras::default(), events, now_ms).await
}

/// The `ClientEvent` of every event of `events`, given what to add to them.
///
/// # Errors
///
/// As [`render_events`].
pub(super) async fn render_with(
    conn: &mut PgConnection,
    viewer: Viewer<'_>,
    extras: &Extras,
    events: &[MatrixEvent],
    now_ms: i64,
) -> AppResult<Vec<Value>> {
    assemble(conn, Some(viewer), extras, events, now_ms).await
}

/// Reads what the events need in batches and serializes them, for `viewer` if there is one.
async fn assemble(
    conn: &mut PgConnection,
    viewer: Option<Viewer<'_>>,
    extras: &Extras,
    events: &[MatrixEvent],
    now_ms: i64,
) -> AppResult<Vec<Value>> {
    let rooms: Vec<String> = events
        .iter()
        .map(|event| event.room_id.clone())
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let versions = matrix_timeline::room_versions(&mut *conn, &rooms).await?;
    let redaction_ids: Vec<String> = events
        .iter()
        .filter_map(|event| event.redacted_by.clone())
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let redactions: HashMap<String, MatrixEvent> = if redaction_ids.is_empty() {
        HashMap::new()
    } else {
        matrix_event::get_many(&mut *conn, &redaction_ids)
            .await?
            .into_iter()
            .map(|event| (event.event_id.clone(), event))
            .collect()
    };
    let user_id = viewer.map(|viewer| viewer.user_id);
    let state = StateContext::load(&mut *conn, user_id, events).await?;
    let lookups = Lookups {
        versions: &versions,
        redactions: &redactions,
        state: &state,
        extras,
    };
    let device_id = viewer.and_then(|viewer| viewer.device_id);
    events
        .iter()
        .map(|event| render_one(event, &lookups, device_id, now_ms))
        .collect()
}

/// What rendering reads besides the event: the batched lookups.
struct Lookups<'a> {
    /// Each room's version, by room ID.
    versions: &'a HashMap<String, String>,
    /// The redaction events of the redacted events, by event ID.
    redactions: &'a HashMap<String, MatrixEvent>,
    /// The replaced events and memberships of the events.
    state: &'a StateContext,
    /// The transaction ids and bundles to add.
    extras: &'a Extras,
}

/// The PDU stored in `event`.
fn pdu_of(event: &MatrixEvent) -> AppResult<CanonicalJsonObject> {
    signing::to_canonical_object(&event.json)
        .map_err(|err| AppError::Internal(format!("event {} is not a PDU: {err}", event.event_id)))
}

/// The `ClientEvent` of one event, given the batched lookups.
fn render_one(
    event: &MatrixEvent,
    lookups: &Lookups<'_>,
    device_id: Option<&str>,
    now_ms: i64,
) -> AppResult<Value> {
    let raw = lookups.versions.get(&event.room_id).ok_or_else(|| {
        AppError::Internal(format!("room {} has no stored version", event.room_id))
    })?;
    let room_version = SupportedRoomVersion::parse(raw).map_err(|err| {
        AppError::Internal(format!(
            "room {} has an unusable version: {err}",
            event.room_id
        ))
    })?;
    let pdu = pdu_of(event)?;
    let redaction_pdu = event
        .redacted_by
        .as_ref()
        .and_then(|id| lookups.redactions.get(id))
        .map(pdu_of)
        .transpose()?;
    let redaction = event
        .redacted_by
        .as_deref()
        .zip(redaction_pdu.as_ref())
        .map(|(id, stored)| EventRef {
            event_id: id,
            pdu: stored,
        });
    let previous_pdu = lookups
        .state
        .previous(&event.event_id)
        .map(|previous| pdu_of(previous).map(|bytes| (previous.event_id.as_str(), bytes)))
        .transpose()?;
    let ctx = SerializeContext {
        event_id: &event.event_id,
        room_id: &event.room_id,
        room_version,
        now_ms,
        requesting_device: device_id,
        transaction: device_id
            .zip(lookups.extras.transactions.get(&event.event_id))
            .map(|(device, txn_id)| StoredTransaction {
                device_id: device,
                txn_id,
            }),
        previous_state: previous_pdu.as_ref().map(|(prev_id, prev_pdu)| EventRef {
            event_id: prev_id,
            pdu: prev_pdu,
        }),
        membership: lookups.state.membership(&event.event_id),
        redaction,
        bundled_aggregations: lookups.extras.bundles.get(&event.event_id),
    };
    Ok(to_client_event(&pdu, ctx))
}

#[cfg(test)]
mod tests;
