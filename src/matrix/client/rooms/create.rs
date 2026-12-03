//! `POST /v3/createRoom`: make a room and send its first events.
//!
//! The handler asks the plan module for the events the request implies, then sends
//! them in the spec's order: the `m.room.create` event, the creator's join,
//! the power levels, the preset's rules, the `initial_state`, the name and
//! topic, and last the invites. Each is built, with the previous one as its
//! prev event, and persisted (so authorised) before the next is built, as
//! Synapse's `_send_events_for_new_room` does. A `visibility` of `public`
//! marks the room public in `matrix_rooms`. The creator's join and each invite
//! carry the member's `displayname` and `avatar_url` (see the `profiles`
//! submodule); a remote invitee's come from the profile cache, never a fetch.
//! The `public_chat` preset sends no `m.room.guest_access` event, as Synapse.
//!
//! A `predecessor` in `creation_content` makes the room a manual upgrade: the
//! creator, if they were joined to that room, gets their push rules and tags
//! of it for the new room (see
//! [`upgrade_state`](crate::matrix::client::upgrade_state)).
//!
//! The room's row in `matrix_rooms` is written before its first event, and
//! the events are not one transaction: a request that fails half way leaves
//! the room as far as it got. `invite_3pid` is not supported yet, and refused
//! with 400 `M_UNKNOWN` before anything is written. An invitee on another
//! server is invited the way `POST /rooms/{roomId}/invite` does it: the
//! invite is sent to their server to be countersigned, with `is_direct` in
//! its content, and only the countersigned event is stored. A remote invite
//! that fails (the server is down or refuses) never fails the request, as in
//! Synapse: the room is still created, the other invites go on, and the
//! failure is logged. Rooms count against the join bucket, [`MATRIX_JOIN`].
//!
//! The request is checked before anything is written (see `content`): a number
//! canonical JSON cannot hold in `creation_content`, `initial_state` or
//! `power_level_content_override`, and power levels that are malformed, are
//! 400 `M_BAD_JSON`; a v12 creator in the override's `users` is 400
//! `M_INVALID_PARAM`. A 403 is left for an event the auth rules refuse.
//!
//! A `room_alias_name` is checked before anything is written: 400
//! `M_INVALID_PARAM` when it is empty, holds a colon or NUL, or makes an
//! alias over 255 bytes, 409 `M_UNKNOWN` when the alias exists. The alias is made once the creator has
//! joined and the power levels are set, and the `m.room.canonical_alias`
//! event that names it follows.

#[cfg(test)]
mod content_tests;
mod plan;
#[cfg(test)]
pub(super) mod profile_tests;
pub(super) mod profiles;
#[cfg(test)]
mod remote_invites;
#[cfg(test)]
pub(super) mod tests;

use axum::{Json, Router, extract::State, routing::post};
use ruma::OwnedUserId;
use serde_json::{Value, json};
use tracing::warn;

use self::plan::{CreateRoomBody, Plan, Step};
use crate::{
    matrix::{
        auth::{MatrixUser, deny_if_suspended},
        client::{
            content::check_object_numbers,
            directory::alias,
            membership::{self, Change, invite_remote},
            upgrade_state::copy_after_join,
        },
        error::MatrixError,
        events::{
            builder::{BuildRequest, Pdu, build_create_event, build_event},
            check::Verdict,
            clock::{EventClock, SystemEventClock},
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        json::MatrixJson,
        rate_limit::{MATRIX_JOIN, matrix_rate_limit},
        room_version::SupportedRoomVersion,
    },
    models::{
        matrix_room::{self, NewMatrixRoom},
        matrix_room_alias,
    },
    state::AppState,
};

/// The creation endpoint's routes.
///
/// `state` is handed to the rate limiter.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new().route(
        "/v3/createRoom",
        post(create_room).layer(matrix_rate_limit(state, MATRIX_JOIN)),
    )
}

/// Refuses a body whose event content holds a number canonical JSON cannot.
fn check_body_numbers(body: &CreateRoomBody) -> Result<(), MatrixError> {
    body.creation_content
        .iter()
        .chain(&body.power_level_content_override)
        .chain(body.initial_state.iter().map(|entry| &entry.content))
        .try_for_each(check_object_numbers)
}

/// `POST /v3/createRoom`: the new room's ID.
async fn create_room(
    State(state): State<AppState>,
    caller: MatrixUser,
    MatrixJson(body): MatrixJson<CreateRoomBody>,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    check_body_numbers(&body)?;
    let wanted = requested_alias(&state, &body, caller.app_service.as_deref()).await?;
    let layout = plan::plan(&body, caller.user_id.as_str(), wanted.as_deref())?;
    let room_id = make_room(&state, &SystemEventClock, caller.user_id.as_str(), &layout).await?;
    Ok(Json(json!({ "room_id": room_id })))
}

/// Creates the room `body` describes, a `POST /createRoom` body, with `creator` as its creator.
///
/// The caller is the server itself (server notices), so no request is
/// checked and no rate limit counted. Returns the new room's ID.
///
/// # Errors
///
/// 400 `M_BAD_JSON` for a body that is no `createRoom` body, otherwise as
/// `POST /createRoom`.
pub(in crate::matrix) async fn create_room_as(
    state: &AppState,
    creator: &str,
    body: Value,
) -> Result<String, MatrixError> {
    let parsed = serde_json::from_value::<CreateRoomBody>(body)
        .map_err(|err| MatrixError::bad_json(&format!("Invalid createRoom body: {err}")))?;
    let layout = plan::plan(&parsed, creator, None)?;
    make_room(state, &SystemEventClock, creator, &layout).await
}

/// The full alias the request's `room_alias_name` asks for, once it is valid and free.
///
/// `app_service` is the ID of the application service asking, if one is.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for an empty name, one with a colon or NUL, or one
/// over the byte limit, 400 `M_EXCLUSIVE` for one an application service
/// claims, 409 `M_UNKNOWN` for an alias that exists.
async fn requested_alias(
    state: &AppState,
    body: &CreateRoomBody,
    app_service: Option<&str>,
) -> Result<Option<String>, MatrixError> {
    let Some(name) = body.room_alias_name.as_deref() else {
        return Ok(None);
    };
    alias::check_localpart(name, &state.config.matrix.server_name)?;
    let full = alias::full(name, &state.config.matrix.server_name);
    alias::check_exclusive(state, &full, app_service)?;
    if matrix_room_alias::get(&state.db, &full).await?.is_some() {
        return Err(alias::already_exists());
    }
    Ok(Some(full))
}

/// Persists `pdu`, which must be accepted.
///
/// A rejected event is the client's doing (what it asked for is not allowed)
/// and answers 403; anything else not accepted is a server fault.
pub(in crate::matrix::client) async fn persist_accepted(
    state: &AppState,
    version: SupportedRoomVersion,
    pdu: &Pdu,
) -> Result<(), MatrixError> {
    let outcome = persist_event(state, version, pdu, PersistOptions::default()).await?;
    match outcome {
        PersistOutcome::Persisted {
            verdict: Verdict::Accepted,
            ..
        } => Ok(()),
        PersistOutcome::Persisted {
            verdict: Verdict::Rejected { reason },
            ..
        } => Err(MatrixError::forbidden(&format!(
            "The room could not be set up: {reason}"
        ))),
        PersistOutcome::Persisted {
            verdict: Verdict::SoftFailed { reason },
            ..
        } => Err(MatrixError::unknown(&format!(
            "A new room's event was soft-failed: {reason}"
        ))),
        PersistOutcome::AlreadyKnown => Err(MatrixError::unknown(
            "A new room's event was stored already",
        )),
    }
}

/// The user `step` invites, when that user is on another server.
fn remote_invitee(state: &AppState, step: &Step) -> Option<OwnedUserId> {
    if !step.is_invite {
        return None;
    }
    OwnedUserId::try_from(step.state_key.as_str())
        .ok()
        .filter(|invitee| !membership::is_local(state, invitee))
}

/// Sends the invite `step` to `target`, a user on another server, through their server.
///
/// The invitee's server countersigns the event, as for `POST /invite`, and
/// the room's stripped state goes with it. A failure never fails the
/// request: the room exists, the other invites go on, and the failure is
/// logged and the invite is not stored, as Synapse does.
async fn invite_remote_user(
    state: &AppState,
    clock: &dyn EventClock,
    change: &Change<'_>,
    target: &OwnedUserId,
    content: &Value,
) {
    let mut extra = content.as_object().cloned().unwrap_or_default();
    let _membership = extra.remove("membership");
    if let Err(error) = invite_remote(state, clock, change, target, extra).await {
        warn!(
            room_id = change.room_id,
            invitee = change.target,
            error = %error,
            "a remote invite of the new room failed; the room is kept"
        );
    }
}

/// Creates the room `layout` describes for `creator` and returns its ID.
async fn make_room(
    state: &AppState,
    clock: &dyn EventClock,
    creator: &str,
    layout: &Plan,
) -> Result<String, MatrixError> {
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Matrix is not enabled"))?;
    let create = build_create_event(
        &matrix.signing_key,
        clock,
        layout.version,
        creator,
        &layout.create_content,
    )?;
    matrix_room::insert(
        &state.db,
        &NewMatrixRoom {
            room_id: &create.room_id,
            room_version: layout.version.as_str(),
            creator,
            is_public: layout.is_public,
        },
    )
    .await?;
    persist_accepted(state, layout.version, &create).await?;
    for step in &layout.steps {
        if let Some(name) = layout.alias.as_deref().filter(|_| step.claims_alias) {
            alias::claim(state, name, &create.room_id, creator).await?;
        }
        let content = profiles::content_with_profile(state, step).await?;
        if let Some(target) = remote_invitee(state, step) {
            let change = Change {
                room_id: &create.room_id,
                sender: creator,
                target: target.as_str(),
                reason: None,
            };
            invite_remote_user(state, clock, &change, &target, &content).await;
            continue;
        }
        let pdu = build_event(
            state,
            clock,
            &BuildRequest {
                room_id: &create.room_id,
                sender: creator,
                event_type: &step.kind,
                state_key: Some(&step.state_key),
                content: &content,
                redacts: None,
            },
        )
        .await?;
        persist_accepted(state, layout.version, &pdu).await?;
    }
    copy_after_join(state, creator, &create.room_id).await;
    Ok(create.room_id)
}
