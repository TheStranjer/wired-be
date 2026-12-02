//! Client API reporting endpoints.
//!
//! Holds `POST /v3/rooms/{roomId}/report/{eventId}`,
//! `POST /v3/rooms/{roomId}/report` and `POST /v3/users/{userId}/report`
//! (client-server spec, "Reporting content"). A report lands in
//! `matrix_reports`, the sibling of the fedi `reports` for targets that are a
//! Matrix event, room or user and may have no `users` row; the admin report
//! listing shows them with a "Matrix" label.
//!
//! Every report is counted in the per-user [`MATRIX_REPORT`] bucket before
//! anything else is looked at, and answers `{}` once stored.
//!
//! - An event report needs an event the reporter could see: an event that is
//!   unknown, in another room, rejected, redacted or hidden from the reporter
//!   by the room's history visibility is the same 404 `M_NOT_FOUND`, so the
//!   existence of hidden events is not leaked. The stored PDU is snapshotted
//!   into the report.
//! - A room report needs a room the reporter has been joined to or that is
//!   public; any other room is a 404.
//! - A user report names a Matrix user ID; a local ID with no Matrix account
//!   is a 404, a remote ID is taken on trust.

mod access;
#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::post,
};
use ruma::OwnedUserId;
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::debug;

use crate::{
    matrix::{auth::MatrixUser, error::MatrixError, json::MatrixJson, rate_limit::MATRIX_REPORT},
    models::{
        matrix_account,
        matrix_event::{self, MatrixEvent},
        matrix_report::{self, MatrixReportKind, NewMatrixReport},
    },
    state::AppState,
};

/// The message of the 404 for an event the reporter cannot report.
const EVENT_NOT_FOUND: &str = "The event was not found or you are not joined to the room.";
/// The message of the 404 for a room the reporter cannot report.
const ROOM_NOT_FOUND: &str = "The room was not found.";
/// The message of the 404 for a local user with no Matrix account.
const USER_NOT_FOUND: &str = "The user was not found.";
/// The message of the 429 answer, Synapse's wording.
const LIMIT_MESSAGE: &str = "Too Many Requests";

/// The body of an event report; both fields are optional.
#[derive(Debug, Deserialize)]
struct EventReport {
    /// Why the event is reported.
    #[serde(default)]
    reason: Option<String>,
    /// The legacy score, -100 (offensive) to 0 (inoffensive).
    #[serde(default)]
    score: Option<i64>,
}

/// The body of a room or user report.
#[derive(Debug, Deserialize)]
struct ReasonReport {
    /// Why it is reported; may be blank.
    reason: String,
}

/// The reports area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/rooms/{roomId}/report/{eventId}", post(report_event))
        .route("/v3/rooms/{roomId}/report", post(report_room))
        .route("/v3/users/{userId}/report", post(report_user))
}

/// Whether the caller is an application service that is not rate limited.
fn is_unlimited_service(state: &AppState, caller: &MatrixUser) -> bool {
    state
        .matrix
        .as_deref()
        .zip(caller.app_service.as_deref())
        .and_then(|(matrix, id)| matrix.app_services.by_id(id))
        .is_some_and(|service| !service.rate_limited.get())
}

/// Counts one report against the caller's [`MATRIX_REPORT`] window.
///
/// An application service registered `rate_limited: false` is not counted.
fn throttle(state: &AppState, caller: &MatrixUser) -> Result<(), MatrixError> {
    if !state.config.rate_limit.enabled.get()
        || !state.rate_limiter.limited(MATRIX_REPORT)
        || is_unlimited_service(state, caller)
    {
        return Ok(());
    }
    let identity = format!("user:{}", caller.user.id);
    let Some(decision) = state.rate_limiter.check(MATRIX_REPORT, &identity) else {
        return Ok(());
    };
    if decision.allowed {
        return Ok(());
    }
    Err(MatrixError::limit_exceeded(
        LIMIT_MESSAGE,
        decision.reset_secs.saturating_mul(1000),
    ))
}

/// The reason, refused as `M_INVALID_PARAM` when it exceeds the report comment limit.
fn checked_reason<'a>(state: &AppState, reason: &'a str) -> Result<&'a str, MatrixError> {
    if reason.chars().count() > state.config.max_report_comment {
        return Err(MatrixError::invalid_param(&format!(
            "The reason may be at most {} characters",
            state.config.max_report_comment
        )));
    }
    Ok(reason)
}

/// The stored event `event_id` of `room_id`, provided the caller may report it.
///
/// Every refusal is the one 404, whatever the cause.
async fn reportable_event(
    state: &AppState,
    caller: &MatrixUser,
    room_id: &str,
    event_id: &str,
) -> Result<MatrixEvent, MatrixError> {
    let not_found = || MatrixError::not_found(EVENT_NOT_FOUND);
    let event = matrix_event::get(&state.db, event_id)
        .await?
        .filter(|found| {
            found.room_id == room_id
                && found.rejected_reason.is_none()
                && found.redacted_by.is_none()
        })
        .ok_or_else(not_found)?;
    if !access::can_see_event(state, caller.user_id.as_str(), &event).await? {
        return Err(not_found());
    }
    Ok(event)
}

/// The stored PDU of `event`, with its `event_id` and `room_id` spelled out.
fn snapshot_of(event: &MatrixEvent) -> Value {
    let mut pdu = event.json.clone();
    if let Some(fields) = pdu.as_object_mut() {
        let _id: Option<Value> = fields.insert("event_id".to_owned(), json!(event.event_id));
        let _room: Option<Value> = fields.insert("room_id".to_owned(), json!(event.room_id));
    }
    pdu
}

/// Stores `new` and answers `{}`.
async fn file(state: &AppState, new: &NewMatrixReport<'_>) -> Result<Json<Value>, MatrixError> {
    let stored = matrix_report::insert(&state.db, new).await?;
    debug!(report = %stored.id, kind = stored.kind.as_str(), "matrix report filed");
    Ok(Json(json!({})))
}

/// `POST /v3/rooms/{roomId}/report/{eventId}`: reports an event the caller can see.
async fn report_event(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, event_id)): Path<(String, String)>,
    MatrixJson(body): MatrixJson<EventReport>,
) -> Result<Json<Value>, MatrixError> {
    throttle(&state, &caller)?;
    let reason = checked_reason(&state, body.reason.as_deref().unwrap_or_default())?;
    let event = reportable_event(&state, &caller, &room_id, &event_id).await?;
    let snapshot = snapshot_of(&event);
    let new = NewMatrixReport {
        reporter_id: caller.user.id,
        kind: MatrixReportKind::Event,
        matrix_room_id: Some(&room_id),
        matrix_event_id: Some(&event_id),
        matrix_user_id: None,
        reason,
        score: body.score,
        event_snapshot: Some(&snapshot),
    };
    file(&state, &new).await
}

/// `POST /v3/rooms/{roomId}/report`: reports a room the caller was in or that is public.
async fn report_room(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    MatrixJson(body): MatrixJson<ReasonReport>,
) -> Result<Json<Value>, MatrixError> {
    throttle(&state, &caller)?;
    let reason = checked_reason(&state, &body.reason)?;
    if !access::can_report_room(&state, &room_id, caller.user_id.as_str()).await? {
        return Err(MatrixError::not_found(ROOM_NOT_FOUND));
    }
    let new = NewMatrixReport {
        reporter_id: caller.user.id,
        kind: MatrixReportKind::Room,
        matrix_room_id: Some(&room_id),
        matrix_event_id: None,
        matrix_user_id: None,
        reason,
        score: None,
        event_snapshot: None,
    };
    file(&state, &new).await
}

/// `POST /v3/users/{userId}/report`: reports a user, local or remote.
async fn report_user(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(raw_user_id): Path<String>,
    MatrixJson(body): MatrixJson<ReasonReport>,
) -> Result<Json<Value>, MatrixError> {
    throttle(&state, &caller)?;
    let reason = checked_reason(&state, &body.reason)?;
    let user_id = OwnedUserId::try_from(raw_user_id.as_str())
        .map_err(|_malformed| MatrixError::invalid_param("The user ID is not a valid Matrix ID"))?;
    let local = user_id.server_name().as_str() == state.config.matrix.server_name;
    if local
        && matrix_account::get_by_localpart(&state.db, user_id.localpart())
            .await?
            .is_none()
    {
        return Err(MatrixError::not_found(USER_NOT_FOUND));
    }
    let new = NewMatrixReport {
        reporter_id: caller.user.id,
        kind: MatrixReportKind::User,
        matrix_room_id: None,
        matrix_event_id: None,
        matrix_user_id: Some(user_id.as_str()),
        reason,
        score: None,
        event_snapshot: None,
    };
    file(&state, &new).await
}
