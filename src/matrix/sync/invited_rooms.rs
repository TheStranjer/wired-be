//! The `rooms.invite` section of a sync response: the rooms the user is invited to.
//!
//! A room is listed when the user's membership is `invite` and the invite
//! event was persisted after the client's position (every invite on an initial
//! sync). Its `invite_state.events` are the stripped state the invitee needs to
//! show the invite:
//!
//! - for a room this server holds, the create, join rules, name, avatar,
//!   canonical alias, encryption and topic events of the state at the invite,
//!   then the invite's own `m.room.member` event;
//! - for an invite to a room on another server, the `invite_room_state` the
//!   inviting server sent (kept in `matrix_invite_room_state`), plus the invite
//!   event unless that state already holds it.
//!
//! Invites from ignored users are left out. An invite that is accepted moves
//! to `rooms.join` and one that is rejected to `rooms.leave`, since the
//! membership is no longer `invite`.

use std::collections::HashMap;

use ruma::events::StateEventType;
use serde_json::{Map, Value, json};

use super::{context::SyncContext, joined_rooms::position};
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError, events::client_format::to_stripped_state,
        ignored_users::sender_ignored, signing,
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_invite_room_state::{self, RemoteInvite},
        matrix_membership_sync::{MembershipRange, changed_in_range},
        matrix_room_state::MatrixMembership,
        matrix_state_group::{self, StateAt},
    },
};

/// The types of the room-wide state events an invite shows, in the order they are sent.
const STRIPPED_TYPES: [StateEventType; 7] = [
    StateEventType::RoomCreate,
    StateEventType::RoomJoinRules,
    StateEventType::RoomName,
    StateEventType::RoomAvatar,
    StateEventType::RoomCanonicalAlias,
    StateEventType::RoomEncryption,
    StateEventType::RoomTopic,
];

/// The stripped form (`type`, `state_key`, `sender`, `content`) of a stored event.
fn stripped(event: &MatrixEvent) -> Result<Value, MatrixError> {
    let pdu = signing::to_canonical_object(&event.json).map_err(|err| {
        AppError::Internal(format!("event {} is not a PDU: {err}", event.event_id))
    })?;
    Ok(to_stripped_state(&pdu))
}

/// The stripped state of a room this server holds, as of the invite event `invite_id`.
pub(super) async fn local_state(
    ctx: &SyncContext<'_>,
    invite_id: &str,
) -> Result<Vec<Value>, MatrixError> {
    let mut conn = ctx.state.db.acquire().await.map_err(AppError::from)?;
    let state = matrix_state_group::state_for_event(&mut conn, invite_id, StateAt::After)
        .await?
        .unwrap_or_default();
    let ids: Vec<String> = STRIPPED_TYPES
        .into_iter()
        .filter_map(|kind| state.get(&(kind, String::new())))
        .map(ToString::to_string)
        .collect();
    let stored: HashMap<String, MatrixEvent> = matrix_event::get_many(&mut *conn, &ids)
        .await?
        .into_iter()
        .map(|event| (event.event_id.clone(), event))
        .collect();
    ids.iter()
        .filter_map(|id| stored.get(id))
        .map(stripped)
        .collect()
}

/// The stripped state an inviting server sent with `invite`.
fn remote_state(invite: &RemoteInvite) -> Vec<Value> {
    stripped_list(&invite.invite_room_state)
}

/// The events of a stored list of stripped state events; empty when it is not a list.
pub(super) fn stripped_list(list: &Value) -> Vec<Value> {
    list.as_array().cloned().unwrap_or_default()
}

/// The stripped member event of `row`: the stored event, else one made from the row.
pub(super) async fn invite_event(
    ctx: &SyncContext<'_>,
    row: &MatrixMembership,
) -> Result<Value, MatrixError> {
    if let Some(event) = matrix_event::get(&ctx.state.db, &row.event_id).await? {
        return stripped(&event);
    }
    let mut content = Map::new();
    drop(content.insert("membership".to_owned(), json!(row.membership)));
    for (key, value) in [
        ("displayname", &row.display_name),
        ("avatar_url", &row.avatar_url),
    ] {
        if let Some(text) = value {
            drop(content.insert(key.to_owned(), json!(text)));
        }
    }
    Ok(json!({
        "type": "m.room.member",
        "state_key": row.user_id,
        "sender": row.sender,
        "content": content,
    }))
}

/// Whether `events` already hold the member event of `user_id`.
pub(super) fn has_member_event(events: &[Value], user_id: &str) -> bool {
    events.iter().any(|event| {
        event.get("type").and_then(Value::as_str) == Some("m.room.member")
            && event.get("state_key").and_then(Value::as_str) == Some(user_id)
    })
}

/// The `invite_state` of one invite.
async fn invite_entry(ctx: &SyncContext<'_>, row: &MatrixMembership) -> Result<Value, MatrixError> {
    let remote = matrix_invite_room_state::get(&ctx.state.db, &row.room_id, ctx.user_id).await?;
    let mut events = match &remote {
        Some(invite) => remote_state(invite),
        None => local_state(ctx, &row.event_id).await?,
    };
    if !has_member_event(&events, ctx.user_id) {
        events.push(invite_event(ctx, row).await?);
    }
    Ok(json!({"invite_state": {"events": events}}))
}

/// The `rooms.invite` section: room ID to invite.
///
/// # Errors
///
/// [`MatrixError`] `M_UNKNOWN` (500) when the database fails or a stored event
/// cannot be served.
pub async fn build_invited_rooms(ctx: &SyncContext<'_>) -> Result<Map<String, Value>, MatrixError> {
    let range = MembershipRange {
        user_id: ctx.user_id,
        memberships: &["invite"],
        after: ctx.since.map_or(0, |since| position(since.rooms)),
        up_to: position(ctx.now.rooms),
        include_forgotten: false,
    };
    let mut rooms = Map::new();
    for row in changed_in_range(&ctx.state.db, &range).await? {
        let hidden = !ctx.filter.room.matches_room(&row.room_id)
            || sender_ignored(ctx.ignored, ctx.user_id, &row.sender);
        if hidden {
            continue;
        }
        let entry = invite_entry(ctx, &row).await?;
        drop(rooms.insert(row.room_id, entry));
    }
    Ok(rooms)
}
