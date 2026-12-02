//! Server notices: messages from the operators to a local user, in a room of the user's own.
//!
//! A notice comes from the server-notices account (see [`account`]). Each user
//! has one private notices room, made on the first notice, recorded in
//! `matrix_server_notice_rooms` and reused for every later one. The user is
//! invited to it, and its `m.server_notice` tag is set for the user when the
//! room is made. A user who left it is invited again; one who is joined or
//! still invited just gets the event. The room's power levels give the user
//! `users_default` -10, so only the server writes there, and the leave
//! endpoint refuses to let a user reject the invite (403
//! `M_CANNOT_LEAVE_SERVER_NOTICE_ROOM`).
//!
//! [`send_notice`] is what `/_synapse/admin/v1/send_server_notice` calls. With
//! a [`NoticeTxn`] it is idempotent: a repeated transaction answers with the
//! first send's event ID and sends nothing, the transaction recorded in
//! `matrix_event_txns` under the notices account.
//!
//! Reference: Synapse's `ServerNoticesManager`
//! (`synapse/server_notices/server_notices_manager.py`).

pub mod account;

use axum::http::StatusCode;
use chrono::Utc;
use serde_json::{Value, json};

pub use self::account::ensure_server_notices_account;
use crate::{
    error::AppError,
    matrix::{
        client::{
            membership::invite_local, rooms::create::create_room_as, send::build_and_persist,
        },
        error::MatrixError,
        events::{builder::BuildRequest, clock::SystemEventClock},
        sync::account_data::update_tags,
    },
    models::{
        matrix_account,
        matrix_event_txn::{self, NewTxn},
        matrix_room_state, matrix_server_notice_room,
        user::{self, User},
    },
    protocols::matrix::matrix_user_id,
    state::AppState,
};

/// The tag the notices room carries in the user's room account data.
pub const SERVER_NOTICE_TAG: &str = "m.server_notice";
/// The `m.room.power_levels` default level of the notices room's users: below `events_default`.
const USERS_DEFAULT_LEVEL: i64 = -10;
/// The `errcode` of a refused leave of a notices room.
pub const CANNOT_LEAVE_ERRCODE: &str = "M_CANNOT_LEAVE_SERVER_NOTICE_ROOM";
/// What a caller is told when server notices are off.
const NOT_ENABLED: &str = "Server notices are not enabled";

/// One notice to send.
#[derive(Clone, Copy, Debug)]
pub struct Notice<'a> {
    /// The Matrix user ID of the local user the notice is for.
    pub user_id: &'a str,
    /// The event type, `m.room.message` unless the admin chose another.
    pub event_type: &'a str,
    /// The state key, which makes the event a state event.
    pub state_key: Option<&'a str>,
    /// The event content, a JSON object.
    pub content: &'a Value,
}

/// The `matrix_event_txns` scope of notice transactions: the admin endpoint's path.
const NOTICE_SCOPE: &str = "send_server_notice";

/// The transaction a notice is sent in.
#[derive(Clone, Copy, Debug)]
pub struct NoticeTxn<'a> {
    /// Who sends: the admin's own key, so two admins' transaction IDs never meet.
    pub sender: &'a str,
    /// The transaction ID the admin chose.
    pub id: &'a str,
}

/// The local user a notice is for.
struct Target {
    /// The user's account.
    user: User,
    /// Their Matrix user ID.
    user_id: String,
}

/// The 400 `M_UNKNOWN` of a refused notice.
fn refusal(message: &str) -> MatrixError {
    MatrixError::new(StatusCode::BAD_REQUEST, "M_UNKNOWN", message)
}

/// The 403 for leaving a notices room while invited to it.
#[must_use]
pub fn cannot_leave() -> MatrixError {
    MatrixError::new(
        StatusCode::FORBIDDEN,
        CANNOT_LEAVE_ERRCODE,
        "You cannot reject this invite",
    )
}

/// The Matrix user ID of the notices account, which is created on first use.
///
/// # Errors
///
/// 400 `M_UNKNOWN` when server notices are off.
async fn system_user_id(state: &AppState) -> Result<String, MatrixError> {
    let user = ensure_server_notices_account(&state.db, &state.config)
        .await?
        .ok_or_else(|| refusal(NOT_ENABLED))?;
    let identity = matrix_account::get(&state.db, user.id)
        .await?
        .ok_or_else(|| MatrixError::unknown("The server-notices account has no Matrix identity"))?;
    let user_id = matrix_user_id(&state.config.matrix, &identity.localpart)
        .ok_or_else(|| MatrixError::unknown("The server-notices localpart is not a user ID"))?;
    Ok(user_id.to_string())
}

/// The local, live user `user_id` names.
///
/// # Errors
///
/// 400 `M_UNKNOWN` for a user on another server, 400 `M_INVALID_PARAM` for
/// an ID that is none, 404 `M_NOT_FOUND` for a user this server does not have.
async fn target_of(state: &AppState, user_id: &str) -> Result<Target, MatrixError> {
    let parsed = ruma::OwnedUserId::try_from(user_id)
        .map_err(|_malformed| MatrixError::invalid_param("Invalid user id"))?;
    if !parsed
        .server_name()
        .as_str()
        .eq_ignore_ascii_case(&state.config.matrix.server_name)
    {
        return Err(refusal("Server notices can only be sent to local users"));
    }
    let not_found = || MatrixError::not_found("User not found");
    let account = matrix_account::get_by_localpart(&state.db, parsed.localpart())
        .await?
        .filter(|row| row.deactivated_at.is_none() && !row.erased)
        .ok_or_else(not_found)?;
    let user = user::get_by_id(&state.db, account.user_id)
        .await?
        .ok_or_else(not_found)?;
    Ok(Target {
        user,
        user_id: parsed.to_string(),
    })
}

/// Makes the user's notices room, invites them to it and tags it for them.
///
/// Two first notices at once each make a room; the second to record its
/// room finds the first's and uses that, leaving its own empty.
async fn create_room(
    state: &AppState,
    origin: &str,
    target: &Target,
) -> Result<String, MatrixError> {
    let Some(notices) = state.config.matrix.server_notices.as_ref() else {
        return Err(refusal(NOT_ENABLED));
    };
    let room_id = create_room_as(
        state,
        origin,
        json!({
            "preset": "private_chat",
            "name": notices.room_name,
            "power_level_content_override": {"users_default": USERS_DEFAULT_LEVEL},
        }),
    )
    .await?;
    if !matrix_server_notice_room::insert(&state.db, target.user.id, &room_id).await? {
        let winner = matrix_server_notice_room::get(&state.db, target.user.id)
            .await?
            .ok_or_else(|| MatrixError::unknown("The notices room vanished"))?;
        return Ok(winner);
    }
    invite_local(state, &room_id, origin, &target.user_id).await?;
    update_tags(state, &target.user_id, &room_id, |tags| {
        let _previous = tags.insert(SERVER_NOTICE_TAG.to_owned(), json!({}));
    })
    .await
    .map_err(AppError::from)?;
    Ok(room_id)
}

/// The user's notices room, with the user joined or invited to it.
async fn room_for(state: &AppState, origin: &str, target: &Target) -> Result<String, MatrixError> {
    let Some(room_id) = matrix_server_notice_room::get(&state.db, target.user.id).await? else {
        return create_room(state, origin, target).await;
    };
    let membership = matrix_room_state::membership_of(&state.db, &room_id, &target.user_id)
        .await?
        .map(|row| row.membership);
    if !matches!(membership.as_deref(), Some("join" | "invite")) {
        invite_local(state, &room_id, origin, &target.user_id).await?;
    }
    Ok(room_id)
}

/// Sends `notice` to its user and returns the event ID.
///
/// With `txn` a repeat of the same transaction sends nothing and answers
/// with the first event's ID.
///
/// # Errors
///
/// 400 `M_UNKNOWN` when server notices are off or the user is not local, 404
/// `M_NOT_FOUND` for an unknown user, 403 `M_FORBIDDEN` when the room refuses
/// the event or the invite.
pub async fn send_notice(
    state: &AppState,
    notice: &Notice<'_>,
    txn: Option<&NoticeTxn<'_>>,
) -> Result<String, MatrixError> {
    let system = system_user_id(state).await?;
    let target = target_of(state, notice.user_id).await?;
    if let Some(recorded) = txn {
        let seen = matrix_event_txn::get(
            &state.db,
            &system,
            recorded.sender,
            NOTICE_SCOPE,
            recorded.id,
        )
        .await?;
        if let Some(event_id) = seen {
            return Ok(event_id);
        }
    }
    let room_id = room_for(state, &system, &target).await?;
    let sent = build_and_persist(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id: &room_id,
            sender: &system,
            event_type: notice.event_type,
            state_key: notice.state_key,
            content: notice.content,
            redacts: None,
        },
    )
    .await?;
    let Some(recorded) = txn else {
        return Ok(sent);
    };
    let written = matrix_event_txn::insert(
        &state.db,
        &NewTxn {
            user_id: &system,
            device_id: recorded.sender,
            txn_id: recorded.id,
            event_id: &sent,
            inserted_at: Utc::now(),
            scope: NOTICE_SCOPE,
        },
    )
    .await?;
    if written {
        return Ok(sent);
    }
    matrix_event_txn::get(
        &state.db,
        &system,
        recorded.sender,
        NOTICE_SCOPE,
        recorded.id,
    )
    .await?
    .ok_or_else(|| AppError::Internal("a recorded transaction vanished".to_owned()).into())
}
