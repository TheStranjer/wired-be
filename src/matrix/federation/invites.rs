//! Federation invite endpoints.
//!
//! `PUT /v2/invite/{roomId}/{eventId}`: a remote server invites one of our
//! users to a room. The body carries the invite event, the room version and
//! the stripped state of the room (`invite_room_state`). This server:
//!
//! 1. refuses a server the room's ACL denies with
//!    [`acl::require`];
//! 2. refuses a room version it does not run (400 `M_INCOMPATIBLE_ROOM_VERSION`);
//! 3. checks that the event is an `m.room.member` invite of a local user sent
//!    by a user of the calling server, whose ID, hash and signature are right
//!    (400 `M_INVALID_PARAM` otherwise);
//! 4. refuses an invitee that has no account (403 `M_FORBIDDEN`) or a
//!    deactivated one (403 `M_USER_DEACTIVATED`), a user already in the room
//!    or banned from it, and an inviter the invitee ignores (403 `M_FORBIDDEN`);
//! 5. adds its own signature, stores the invite as an outlier with the
//!    stripped state, makes it the invitee's membership and wakes their
//!    `/sync`, then answers `{"event": ...}` with the countersigned event.
//!
//! An invite that is sent again changes nothing and is answered the same.
//!
//! Spec: Server-Server API, "Inviting to a room"; `invites-v2.yaml`.
//! Reference: Synapse `on_invite_request`.

mod check;
mod record;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::put,
};
use ruma::RoomId;
use serde_json::{Map, Value, json};

use self::{
    check::{Expected, check_invite, countersign},
    record::{Invite, is_known, record},
};
use super::{acl, auth::FederationRequest};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        ignored_users::{ignored_users, sender_ignored},
        room_version::SupportedRoomVersion,
    },
    models::{matrix_account, matrix_room_state},
    state::AppState,
};

/// The memberships that keep a user from being invited again.
const BLOCKING: [&str; 2] = ["join", "ban"];

/// The fields of a stripped state event that are kept.
const STRIPPED_FIELDS: [&str; 4] = ["type", "state_key", "sender", "content"];

/// The invites area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v2/invite/{room_id}/{event_id}", put(put_invite))
}

/// The server part of a user ID: what follows its first `:`.
fn server_of(user_id: &str) -> Option<&str> {
    user_id.split_once(':').map(|(_, server)| server)
}

/// The room version the body declares.
///
/// # Errors
///
/// 400 `M_BAD_JSON` when the body names none; 400
/// `M_INCOMPATIBLE_ROOM_VERSION` when this server does not run it.
fn declared_version(body: &Value) -> Result<SupportedRoomVersion, MatrixError> {
    let name = body
        .get("room_version")
        .and_then(Value::as_str)
        .ok_or_else(|| MatrixError::bad_json("The request has no room_version"))?;
    SupportedRoomVersion::parse(name).map_err(|_unsupported| {
        MatrixError::incompatible_room_version(
            &format!("This server does not support room version {name}"),
            name,
        )
    })
}

/// `event` reduced to the fields a client shows, or `None` when it is not a state event.
fn strip(event: &Value) -> Option<Value> {
    let object = event.as_object()?;
    let has_text = |field: &str| object.get(field).is_some_and(Value::is_string);
    if !(has_text("type") && has_text("state_key")) {
        return None;
    }
    let mut kept = Map::new();
    for field in STRIPPED_FIELDS {
        if let Some(value) = object.get(field) {
            kept.extend([(field.to_owned(), value.clone())]);
        }
    }
    Some(Value::Object(kept))
}

/// The stripped state events of the body's `invite_room_state`.
///
/// # Errors
///
/// 400 `M_BAD_JSON` when the field is present and is not a list.
fn stripped_state(body: &Value) -> Result<Vec<Value>, MatrixError> {
    let Some(list) = body.get("invite_room_state") else {
        return Ok(Vec::new());
    };
    let events = list
        .as_array()
        .ok_or_else(|| MatrixError::bad_json("invite_room_state is not a list"))?;
    Ok(events.iter().filter_map(strip).collect())
}

/// Checks `room_id` is shaped like a room ID.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when it is not.
fn check_room_id(room_id: &str) -> Result<(), MatrixError> {
    RoomId::parse(room_id)
        .map(drop)
        .map_err(|_invalid| MatrixError::invalid_param("The room ID is not valid"))
}

/// Refuses an invitee who has no live account here.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` for an unknown user; 403 `M_USER_DEACTIVATED` for a
/// deactivated or erased one.
async fn require_live_account(state: &AppState, invitee: &str) -> Result<(), MatrixError> {
    let localpart = invitee
        .strip_prefix('@')
        .and_then(|rest| rest.split_once(':'))
        .map(|(localpart, _server)| localpart)
        .ok_or_else(|| MatrixError::invalid_param("The invited user is not a user ID"))?;
    let account = matrix_account::get_by_localpart(&state.db, localpart)
        .await?
        .ok_or_else(|| MatrixError::forbidden("The invited user does not exist"))?;
    if account.deactivated_at.is_some() || account.erased {
        return Err(MatrixError::user_deactivated(
            "The invited user is deactivated",
        ));
    }
    Ok(())
}

/// Refuses an invite the invitee's own state rules out.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the invitee ignores the sender, is already in the
/// room or is banned from it.
async fn require_welcome(
    state: &AppState,
    room_id: &str,
    invitee: &str,
    sender: &str,
) -> Result<(), MatrixError> {
    let ignored = ignored_users(&state.db, invitee).await?;
    if sender_ignored(&ignored, invitee, sender) {
        return Err(MatrixError::forbidden(
            "The invited user ignores the sender",
        ));
    }
    let membership = matrix_room_state::membership_of(&state.db, room_id, invitee).await?;
    if membership.is_some_and(|row| BLOCKING.contains(&row.membership.as_str())) {
        return Err(MatrixError::forbidden(
            "The invited user is already in the room or banned from it",
        ));
    }
    Ok(())
}

/// `PUT /v2/invite/{roomId}/{eventId}`: countersigns and stores an invite of a local user.
///
/// See the [module docs](self) for the checks. The answer is `{"event": ...}`
/// with the invite carrying this server's signature next to the sender's.
async fn put_invite(
    State(state): State<AppState>,
    Path((room_id, event_id)): Path<(String, String)>,
    request: FederationRequest<Value>,
) -> Result<Json<Value>, MatrixError> {
    check_room_id(&room_id)?;
    acl::require(&state, &room_id, request.origin.as_str()).await?;
    let matrix = state
        .matrix
        .as_deref()
        .ok_or_else(|| MatrixError::unknown("Matrix federation is not running"))?;
    let version = declared_version(&request.body)?;
    let raw = request
        .body
        .get("event")
        .filter(|event| event.is_object())
        .ok_or_else(|| MatrixError::bad_json("The request has no event"))?;
    let room_state = stripped_state(&request.body)?;
    let expected = Expected {
        room_id: &room_id,
        event_id: &event_id,
        origin: request.origin.as_str(),
        own: &matrix.signing_key.server_name,
        version,
    };
    let pdu = check_invite(matrix, raw, &expected).await?;
    let text = |field: &str| raw.get(field).and_then(Value::as_str).unwrap_or_default();
    let (invitee, sender) = (text("state_key"), text("sender"));
    let known = is_known(&state, &pdu.event_id).await?;
    if !known {
        require_live_account(&state, invitee).await?;
        require_welcome(&state, &room_id, invitee, sender).await?;
    }
    let signed = countersign(matrix, pdu)?;
    if !known {
        let invite = Invite {
            pdu: &signed,
            invitee,
            sender,
            room_state: &room_state,
        };
        record(&state, matrix, &invite).await?;
    }
    let event = serde_json::to_value(&signed.json)
        .map_err(|err| AppError::Internal(format!("the invite is not JSON: {err}")))?;
    Ok(Json(json!({"event": event})))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The router builds with its route.
    #[test]
    fn the_router_builds() {
        let _router: Router<AppState> = router();
    }

    /// The server part is what follows the first colon.
    #[test]
    fn the_server_of_a_user_follows_the_first_colon() {
        assert_eq!(server_of("@a:b.test:8448"), Some("b.test:8448"), "a port");
        assert_eq!(server_of("nonsense"), None, "no colon, no server");
    }

    /// A supported version is parsed; anything else is an incompatible version naming it.
    #[test]
    fn the_declared_version_must_be_supported() {
        let ok = declared_version(&json!({"room_version": "11"})).expect("supported");
        assert_eq!(ok, SupportedRoomVersion::V11, "version 11");
        let refused = declared_version(&json!({"room_version": "3"})).expect_err("unsupported");
        assert_eq!(refused.errcode, "M_INCOMPATIBLE_ROOM_VERSION", "the code");
        let missing = declared_version(&json!({})).expect_err("missing");
        assert_eq!(missing.errcode, "M_BAD_JSON", "no version");
    }

    /// Stripped state keeps four fields of state events and drops anything else.
    #[test]
    fn stripped_state_is_reduced() {
        let body = json!({"invite_room_state": [
            {"type": "m.room.name", "state_key": "", "sender": "@a:b.test",
             "content": {"name": "x"}, "event_id": "$e", "signatures": {}},
            {"type": "m.room.message", "content": {}},
            "junk",
        ]});
        let events = stripped_state(&body).expect("a list");
        assert_eq!(
            events,
            vec![
                json!({"type": "m.room.name", "state_key": "", "sender": "@a:b.test",
                        "content": {"name": "x"}})
            ],
            "one event, reduced"
        );
        let absent = stripped_state(&json!({})).expect("absent");
        assert!(absent.is_empty(), "no state sent, none kept");
        let bad = stripped_state(&json!({"invite_room_state": 1})).expect_err("not a list");
        assert_eq!(bad.errcode, "M_BAD_JSON", "a number is refused");
    }

    /// A room ID with and without a server part is accepted; text without a sigil is not.
    #[test]
    fn room_ids_are_checked() {
        assert!(check_room_id("!abc:example.test").is_ok(), "v10 shape");
        assert!(check_room_id("abc").is_err(), "no sigil");
    }
}
