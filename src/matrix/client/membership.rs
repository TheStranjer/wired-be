//! Client API room membership endpoints.
//!
//! Holds joining (`POST /v3/rooms/{roomId}/join` and `/v3/join/{roomIdOrAlias}`,
//! see the `join` submodule, which joins rooms on other servers over
//! federation too), `POST /v3/rooms/{roomId}/leave` (see the `leave`
//! submodule, which also rejects invites to rooms this server is not in),
//! `POST /v3/rooms/{roomId}/forget` (400 `M_UNKNOWN` while the caller has not
//! left), `GET /v3/joined_rooms`, and the
//! moderation half: `POST /v3/rooms/{roomId}/invite`, `kick`,
//! `ban` and `unban`, each with a body `{user_id, reason?}` and the answer
//! `{}`.
//!
//! A membership change is an `m.room.member` state event whose state key is
//! the user, built with `build_event` and stored with `persist_event`, so the
//! auth rules (join rules, bans, invites, power levels) decide it; a refusal
//! answers 403 `M_FORBIDDEN` with the rule's reason. Forgetting a room sets
//! `forgotten` on the user's membership row, which hides the room from the
//! user's room lists until a new member event for the user arrives.
//!
//! - `invite` sends `membership: invite`. For a local target the event
//!   content carries the target's `displayname` and `avatar_url`. A target who
//!   is joined already is refused with 403. A target on another server has
//!   to countersign the invite first (see the `remote_invite` submodule):
//!   the event is built, sent to the target's server and stored only in the
//!   countersigned form that comes back.
//! - `kick` sends `membership: leave` for a target who is joined, invited or
//!   knocking; anyone else is not in the room and is refused with 403.
//! - `ban` sends `membership: ban`, for a member or not.
//! - `unban` sends `membership: leave` for a banned target; any other target
//!   is refused with 403.
//!
//! Joins and invites count against the join bucket, [`MATRIX_JOIN`]. A
//! suspended account may leave, forget and list its rooms, and nothing else
//! here: joining, inviting, kicking, banning and unbanning are 403
//! `M_USER_SUSPENDED`.
//!
//! `WiredBE`'s own account blocks (a user blocking the inviter) do not apply
//! to the invite endpoint: a Matrix invite is never dropped because the target
//! blocked the sender in the fediverse-facing part of `WiredBE`.
//!
//! Spec: client-server API, "Joining rooms", "Leaving rooms", "Inviting to a
//! room", "Kicking", "Banning" and "Listing joined rooms".
//!
//! The same changes are reachable as `PUT /v3/rooms/{roomId}/state/m.room.member/{userId}`
//! (see the `state` module), which calls `invite_with`, `ban`, `remove`,
//! `leave_room` and `join_here`.
//!
//! `POST /v3/knock/{roomIdOrAlias}` is in the `knock` submodule; it is rate
//! limited like a join, and a suspended account may not knock.

mod join;
mod knock;
mod leave;
pub(in crate::matrix::client) mod remote_invite;
mod residency;
#[cfg(test)]
mod tests;

pub(in crate::matrix::client) use join::{Destination, JoinBody, destination, join_here};
pub(in crate::matrix::client) use knock::knock_here;
pub(in crate::matrix::client) use leave::leave_room;

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use ruma::OwnedUserId;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use super::profile::local_profile;
use crate::{
    matrix::{
        auth::{MatrixUser, deny_if_suspended},
        error::MatrixError,
        events::{
            builder::{BuildRequest, Pdu, build_event},
            check::Verdict,
            clock::{EventClock, SystemEventClock},
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        json::MatrixJson,
        rate_limit::{MATRIX_JOIN, matrix_rate_limit},
    },
    models::matrix_room_state,
    state::AppState,
};

/// The `m.room.member` event type.
const MEMBER: &str = "m.room.member";
/// The message of the 404 for a room the user has no membership record of.
const NOT_A_KNOWN_ROOM_MESSAGE: &str = "Not a known room";

/// The body of an invite, kick, ban or unban.
#[derive(Debug, Deserialize)]
struct TargetBody {
    /// The user the action is about.
    user_id: String,
    /// Why, shown to the target; optional.
    #[serde(default)]
    reason: Option<String>,
}

/// The membership area's routes.
///
/// `state` is handed to the rate limiter of the join and invite routes.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/v3/rooms/{room_id}/join",
            post(join::join_by_room_id).layer(matrix_rate_limit(state, MATRIX_JOIN)),
        )
        .route(
            "/v3/join/{room_id_or_alias}",
            post(join::join_by_id_or_alias).layer(matrix_rate_limit(state, MATRIX_JOIN)),
        )
        .route(
            "/v3/knock/{room_id_or_alias}",
            post(knock::knock).layer(matrix_rate_limit(state, MATRIX_JOIN)),
        )
        .route(
            "/v3/rooms/{room_id}/invite",
            post(invite_handler).layer(matrix_rate_limit(state, MATRIX_JOIN)),
        )
        .route("/v3/rooms/{room_id}/leave", post(leave::leave))
        .route("/v3/rooms/{room_id}/forget", post(forget))
        .route("/v3/joined_rooms", get(joined_rooms))
        .route("/v3/rooms/{room_id}/kick", post(kick_handler))
        .route("/v3/rooms/{room_id}/ban", post(ban_handler))
        .route("/v3/rooms/{room_id}/unban", post(unban_handler))
}
/// Who does what to whom, and why.
#[derive(Clone, Copy, Debug)]
pub(in crate::matrix::client) struct Change<'a> {
    /// The room.
    pub(in crate::matrix::client) room_id: &'a str,
    /// The user who sends the event.
    pub(in crate::matrix::client) sender: &'a str,
    /// The user the event is about: its `state_key`.
    pub(in crate::matrix::client) target: &'a str,
    /// The reason given, if any.
    pub(in crate::matrix::client) reason: Option<&'a str>,
}

/// What a change does to the target's membership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Action {
    /// Invite the target.
    Invite,
    /// Remove the target from the room.
    Kick,
    /// Ban the target.
    Ban,
    /// Lift the target's ban.
    Unban,
}

impl Action {
    /// The `membership` the event carries.
    const fn membership(self) -> &'static str {
        match self {
            Self::Invite => "invite",
            Self::Kick | Self::Unban => "leave",
            Self::Ban => "ban",
        }
    }

    /// The refusal for a target whose current membership `current` does not suit the action.
    ///
    /// `None` when the action may go ahead.
    fn refusal(self, current: Option<&str>, target: &str) -> Option<String> {
        let in_room = matches!(current, Some("join" | "invite" | "knock"));
        match self {
            Self::Invite => {
                (current == Some("join")).then(|| format!("{target} is already in the room"))
            }
            Self::Kick => (!in_room).then(|| format!("{target} is not in the room")),
            Self::Unban => {
                (current != Some("ban")).then(|| format!("{target} is not banned from the room"))
            }
            Self::Ban => None,
        }
    }
}

/// Turns the pipeline's outcome for a membership event into success or a 403.
///
/// A rejected or soft-failed event is the caller's doing: what was asked for
/// is not allowed. An event stored already needs nothing more.
fn accepted(outcome: &PersistOutcome) -> Result<(), MatrixError> {
    match outcome {
        PersistOutcome::Persisted {
            verdict: Verdict::Rejected { reason } | Verdict::SoftFailed { reason },
            ..
        } => Err(MatrixError::forbidden(reason)),
        PersistOutcome::Persisted {
            verdict: Verdict::Accepted,
            ..
        }
        | PersistOutcome::AlreadyKnown => Ok(()),
    }
}

/// The event content of `action`: the membership, the reason and any `extra` fields.
fn content_of(action: Action, reason: Option<&str>, extra: Map<String, Value>) -> Value {
    let mut content = extra;
    let _membership = content.insert("membership".to_owned(), json!(action.membership()));
    if let Some(text) = reason {
        let _reason = content.insert("reason".to_owned(), json!(text));
    }
    Value::Object(content)
}

/// Refuses `action` when the target's current membership does not suit it.
///
/// Only a caller who is joined learns anything about the target: for anyone
/// else the check is skipped and the auth rules refuse the event.
async fn check_target(
    state: &AppState,
    action: Action,
    change: &Change<'_>,
) -> Result<(), MatrixError> {
    if !matrix_room_state::is_joined(&state.db, change.room_id, change.sender).await? {
        return Ok(());
    }
    let current = matrix_room_state::membership_of(&state.db, change.room_id, change.target)
        .await?
        .map(|row| row.membership);
    action
        .refusal(current.as_deref(), change.target)
        .map_or(Ok(()), |reason| Err(MatrixError::forbidden(&reason)))
}

/// Builds the member event of `action`, which is neither stored nor sent.
async fn prepare(
    state: &AppState,
    clock: &dyn EventClock,
    action: Action,
    change: &Change<'_>,
    extra: Map<String, Value>,
) -> Result<Pdu, MatrixError> {
    check_target(state, action, change).await?;
    let content = content_of(action, change.reason, extra);
    let pdu = build_event(
        state,
        clock,
        &BuildRequest {
            room_id: change.room_id,
            sender: change.sender,
            event_type: MEMBER,
            state_key: Some(change.target),
            content: &content,
            redacts: None,
        },
    )
    .await?;
    Ok(pdu)
}

/// Persists the member event `pdu`, which the auth rules must accept.
async fn store(state: &AppState, pdu: &Pdu) -> Result<(), MatrixError> {
    let outcome = persist_event(state, pdu.version, pdu, PersistOptions::default()).await?;
    accepted(&outcome)
}

/// Builds and persists the member event of `action`, which must be accepted.
///
/// Returns the stored event.
async fn send(
    state: &AppState,
    clock: &dyn EventClock,
    action: Action,
    change: &Change<'_>,
    extra: Map<String, Value>,
) -> Result<Pdu, MatrixError> {
    let pdu = prepare(state, clock, action, change, extra).await?;
    store(state, &pdu).await?;
    Ok(pdu)
}

/// Sends an `m.room.member` event for `user_id`, sent by `user_id`, stamped by `clock`.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` with the reason when the auth rules reject or soft-fail
/// the event; 404 `M_NOT_FOUND` for a room without a create event; 500
/// `M_UNKNOWN` for a server fault.
async fn send_membership(
    state: &AppState,
    clock: &dyn EventClock,
    room_id: &str,
    user_id: &str,
    content: &Value,
) -> Result<(), MatrixError> {
    let pdu = build_event(
        state,
        clock,
        &BuildRequest {
            room_id,
            sender: user_id,
            event_type: MEMBER,
            state_key: Some(user_id),
            content,
            redacts: None,
        },
    )
    .await?;
    let outcome = persist_event(state, pdu.version, &pdu, PersistOptions::default()).await?;
    accepted(&outcome)
}

/// `POST /v3/rooms/{roomId}/forget`: hides a room the caller has left.
///
/// 404 `M_NOT_FOUND` when the caller has no membership record of the room;
/// 400 `M_UNKNOWN` ("User ... is in room ...", as Synapse) when the caller
/// has not left it (joined, invited or knocking).
///
/// The request has no body to read.
async fn forget(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let user_id = caller.user_id.as_str();
    if matrix_room_state::membership_of(&state.db, &room_id, user_id)
        .await?
        .is_none()
    {
        return Err(MatrixError::not_found(NOT_A_KNOWN_ROOM_MESSAGE));
    }
    if !matrix_room_state::forget_room(&state.db, &room_id, user_id).await? {
        return Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            "M_UNKNOWN",
            &format!("User {user_id} is in room {room_id}"),
        ));
    }
    Ok(Json(json!({})))
}

/// `GET /v3/joined_rooms`: the IDs of the rooms the caller is joined to.
async fn joined_rooms(
    State(state): State<AppState>,
    caller: MatrixUser,
) -> Result<Json<Value>, MatrixError> {
    let rooms =
        matrix_room_state::rooms_for_user(&state.db, caller.user_id.as_str(), "join").await?;
    Ok(Json(json!({ "joined_rooms": rooms })))
}
/// The profile fields an invite of the local user `target` carries.
async fn profile_fields(state: &AppState, target: &str) -> Result<Map<String, Value>, MatrixError> {
    let profile = local_profile(state, target).await?;
    let mut fields = Map::new();
    let _name = fields.insert("displayname".to_owned(), json!(profile.displayname));
    if let Some(avatar) = profile.avatar_url {
        let _avatar = fields.insert("avatar_url".to_owned(), json!(avatar));
    }
    Ok(fields)
}

/// Whether `target` lives on this server.
pub(in crate::matrix::client) fn is_local(state: &AppState, target: &OwnedUserId) -> bool {
    target
        .server_name()
        .as_str()
        .eq_ignore_ascii_case(&state.config.matrix.server_name)
}

/// Invites `target`, a user on another server, with `extra` fields in the event content.
///
/// The invite is built, countersigned by the target's server and stored only
/// in the countersigned form, see [`remote_invite::countersign`].
///
/// # Errors
///
/// As [`invite`] for a remote target. Nothing is stored on an error.
pub(in crate::matrix::client) async fn invite_remote(
    state: &AppState,
    clock: &dyn EventClock,
    change: &Change<'_>,
    target: &OwnedUserId,
    extra: Map<String, Value>,
) -> Result<(), MatrixError> {
    let built = prepare(state, clock, Action::Invite, change, extra).await?;
    let signed = remote_invite::countersign(state, &built, target.server_name().as_str()).await?;
    store(state, &signed).await
}

/// Invites `target`.
///
/// A local target's display name and avatar go into the event content. A
/// target on another server gets the invite countersigned by its server
/// first, and only the countersigned event is stored, see
/// [`remote_invite::countersign`].
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the target is joined already, the auth rules
/// refuse the invite or the target's server refuses it; 404 `M_NOT_FOUND`
/// for a local target with no account or an unknown room; 500 `M_UNKNOWN`
/// when the target's server cannot be reached or answers with an event that
/// is not the invite, signed. Nothing is stored on an error.
async fn invite(
    state: &AppState,
    clock: &dyn EventClock,
    change: &Change<'_>,
    target: &OwnedUserId,
) -> Result<(), MatrixError> {
    invite_with(state, clock, change, target, Map::new()).await
}

/// Invites `target` with the `extra` fields in the event content.
///
/// As [`invite`]; for a local target the profile's `displayname` and
/// `avatar_url` fill in only where `extra` sets none.
///
/// # Errors
///
/// As [`invite`].
pub(in crate::matrix::client) async fn invite_with(
    state: &AppState,
    clock: &dyn EventClock,
    change: &Change<'_>,
    target: &OwnedUserId,
    extra: Map<String, Value>,
) -> Result<(), MatrixError> {
    if is_local(state, target) {
        let mut content = extra;
        for (key, value) in profile_fields(state, change.target).await? {
            if !content.contains_key(&key) {
                content.extend([(key, value)]);
            }
        }
        let _event = send(state, clock, Action::Invite, change, content).await?;
    } else {
        invite_remote(state, clock, change, target, extra).await?;
    }
    Ok(())
}

/// Bans `change.target`, with the `extra` fields in the event content.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the auth rules refuse the ban.
pub(in crate::matrix::client) async fn ban(
    state: &AppState,
    clock: &dyn EventClock,
    change: &Change<'_>,
    extra: Map<String, Value>,
) -> Result<(), MatrixError> {
    send(state, clock, Action::Ban, change, extra)
        .await
        .map(drop)
}

/// Removes `change.target` from the room, with the `extra` fields in the event content.
///
/// A banned target is unbanned, anyone else kicked.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the target is not in the room (and not banned) or
/// the auth rules refuse the change.
pub(in crate::matrix::client) async fn remove(
    state: &AppState,
    clock: &dyn EventClock,
    change: &Change<'_>,
    extra: Map<String, Value>,
) -> Result<(), MatrixError> {
    let current =
        matrix_room_state::membership_of(&state.db, change.room_id, change.target).await?;
    let action = if current.is_some_and(|row| row.membership == "ban") {
        Action::Unban
    } else {
        Action::Kick
    };
    send(state, clock, action, change, extra).await.map(drop)
}

/// The optional `reason` of a request body.
///
/// # Errors
///
/// 400 `M_BAD_JSON` when it is not a string.
pub(in crate::matrix::client) fn reason_of(
    body: &Map<String, Value>,
) -> Result<Option<String>, MatrixError> {
    match body.get("reason") {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.clone())),
        Some(_) => Err(MatrixError::bad_json("`reason` must be a string")),
    }
}

/// Invites the local user `target` to `room_id` as `sender`, with the target's profile in the event.
///
/// The server's own invite, for rooms it makes for a user (server notices).
///
/// # Errors
///
/// As [`invite`] for a local target.
pub(in crate::matrix) async fn invite_local(
    state: &AppState,
    room_id: &str,
    sender: &str,
    target: &str,
) -> Result<(), MatrixError> {
    let change = Change {
        room_id,
        sender,
        target,
        reason: None,
    };
    let fields = profile_fields(state, target).await?;
    let _event = send(state, &SystemEventClock, Action::Invite, &change, fields).await?;
    Ok(())
}

/// Parses the target of a request.
fn target_of(body: &TargetBody) -> Result<OwnedUserId, MatrixError> {
    OwnedUserId::try_from(body.user_id.as_str())
        .map_err(|_malformed| MatrixError::invalid_param("The user ID is not a valid Matrix ID"))
}

/// `POST /v3/rooms/{roomId}/invite`: invites a user.
async fn invite_handler(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    MatrixJson(body): MatrixJson<TargetBody>,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    let target = target_of(&body)?;
    let change = Change {
        room_id: &room_id,
        sender: caller.user_id.as_str(),
        target: target.as_str(),
        reason: body.reason.as_deref(),
    };
    invite(&state, &SystemEventClock, &change, &target).await?;
    Ok(Json(json!({})))
}

/// Sends the member event of `action` as the caller and answers `{}`.
async fn act(
    state: &AppState,
    caller: &MatrixUser,
    room_id: &str,
    action: Action,
    body: &TargetBody,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(caller)?;
    let target = target_of(body)?;
    let change = Change {
        room_id,
        sender: caller.user_id.as_str(),
        target: target.as_str(),
        reason: body.reason.as_deref(),
    };
    let _event = send(state, &SystemEventClock, action, &change, Map::new()).await?;
    Ok(Json(json!({})))
}

/// `POST /v3/rooms/{roomId}/kick`: removes a user from the room.
async fn kick_handler(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    MatrixJson(body): MatrixJson<TargetBody>,
) -> Result<Json<Value>, MatrixError> {
    act(&state, &caller, &room_id, Action::Kick, &body).await
}

/// `POST /v3/rooms/{roomId}/ban`: bans a user from the room.
async fn ban_handler(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    MatrixJson(body): MatrixJson<TargetBody>,
) -> Result<Json<Value>, MatrixError> {
    act(&state, &caller, &room_id, Action::Ban, &body).await
}

/// `POST /v3/rooms/{roomId}/unban`: lifts a user's ban.
async fn unban_handler(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    MatrixJson(body): MatrixJson<TargetBody>,
) -> Result<Json<Value>, MatrixError> {
    act(&state, &caller, &room_id, Action::Unban, &body).await
}
