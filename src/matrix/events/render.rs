//! Stored events as the client-server API returns them.
//!
//! [`render_events`] turns rows of `matrix_events` into `ClientEvent` JSON by
//! [`to_client_event`]: it looks up the
//! room version each event's redaction algorithm needs and the redaction event
//! of every redacted event, in two batched reads, so an endpoint returning
//! many events does not query per event.

use std::collections::{BTreeSet, HashMap};

use ruma::CanonicalJsonObject;
use serde_json::Value;
use sqlx::PgConnection;

use super::client_format::{EventRef, SerializeContext, to_client_event};
use crate::{
    error::{AppError, AppResult},
    matrix::{room_version::SupportedRoomVersion, signing},
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_timeline,
    },
};

/// The `ClientEvent` of every event of `events`, in order.
///
/// `device_id` is the requesting device and `now_ms` the current time in
/// milliseconds since the epoch, for `unsigned.age`.
///
/// # Errors
///
/// [`AppError::Internal`] when an event's room has no stored or no supported
/// version, or a stored PDU is not an object; any database failure arrives as
/// [`AppError::Database`].
pub async fn render_events(
    conn: &mut PgConnection,
    device_id: Option<&str>,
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
    events
        .iter()
        .map(|event| render_one(event, &versions, &redactions, device_id, now_ms))
        .collect()
}

/// The PDU stored in `event`.
fn pdu_of(event: &MatrixEvent) -> AppResult<CanonicalJsonObject> {
    signing::to_canonical_object(&event.json)
        .map_err(|err| AppError::Internal(format!("event {} is not a PDU: {err}", event.event_id)))
}

/// The `ClientEvent` of one event, given the batched lookups.
fn render_one(
    event: &MatrixEvent,
    versions: &HashMap<String, String>,
    redactions: &HashMap<String, MatrixEvent>,
    device_id: Option<&str>,
    now_ms: i64,
) -> AppResult<Value> {
    let raw = versions.get(&event.room_id).ok_or_else(|| {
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
        .and_then(|id| redactions.get(id))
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
    let ctx = SerializeContext {
        event_id: &event.event_id,
        room_id: &event.room_id,
        room_version,
        now_ms,
        requesting_device: device_id,
        transaction: None,
        previous_state: None,
        redaction,
    };
    Ok(to_client_event(&pdu, ctx))
}

#[cfg(test)]
mod tests;
