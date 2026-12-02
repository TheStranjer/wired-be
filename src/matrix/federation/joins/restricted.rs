//! Restricted rooms: whether a join needs an authorising user here, and who that is.
//!
//! A room whose join rule is `restricted` (or `knock_restricted`) lets in a
//! member of one of the rooms its `allow` list names. A server that does not
//! hold the joiner's invite vouches for the join: the template names, as
//! `join_authorised_via_users_server`, a local joined user with the power to
//! invite, and `send_join` later adds this server's signature.

use axum::http::StatusCode;
use ruma::UserId;
use serde_json::Value;

use super::server_of;
use crate::{
    matrix::{
        error::MatrixError, push::evaluate::power, room_version::SupportedRoomVersion,
        signing::to_canonical_object,
    },
    models::matrix_room_state,
    state::AppState,
};

/// The `m.room.join_rules` event type.
const JOIN_RULES: &str = "m.room.join_rules";
/// The `m.room.power_levels` event type.
const POWER_LEVELS: &str = "m.room.power_levels";
/// The `m.room.create` event type.
const CREATE: &str = "m.room.create";
/// The `allow` condition naming a room whose members may join.
const ROOM_MEMBERSHIP: &str = "m.room_membership";

/// The room being joined, and who joins it.
#[derive(Clone, Copy, Debug)]
pub struct Joining<'a> {
    /// The room.
    pub room_id: &'a str,
    /// The user who wants in.
    pub user: &'a UserId,
    /// The room's version.
    pub version: SupportedRoomVersion,
    /// The user's membership of the room now, if they have one.
    pub membership: Option<&'a str>,
}

/// The power level at `path` below `value`, if every step exists.
///
/// Numeric strings count: rooms of version 9 and below may hold them.
fn int_at(value: Option<&Value>, path: &[&str]) -> Option<i64> {
    path.iter()
        .try_fold(value?, |current, key| current.get(*key))
        .and_then(power::level_of)
}

/// The power level `user` has under the power levels `content`, which may be absent.
fn level_of(content: Option<&Value>, user: &str) -> i64 {
    int_at(content, &["users", user])
        .or_else(|| int_at(content, &["users_default"]))
        .unwrap_or(0)
}

/// The power level needed to invite under the power levels `content`, which may be absent.
fn invite_level(content: Option<&Value>) -> i64 {
    int_at(content, &["invite"]).unwrap_or(0)
}

/// The room IDs the `allow` list of the join rules `content` names.
fn allowed_rooms(content: &Value) -> Vec<&str> {
    content
        .get("allow")
        .and_then(Value::as_array)
        .map_or_default(|conditions| {
            conditions
                .iter()
                .filter(|condition| {
                    condition.get("type").and_then(Value::as_str) == Some(ROOM_MEMBERSHIP)
                })
                .filter_map(|condition| condition.get("room_id").and_then(Value::as_str))
                .collect()
        })
}

/// Whether the join rule of `content` is one of the restricted ones.
fn is_restricted(content: &Value) -> bool {
    matches!(
        content.get("join_rule").and_then(Value::as_str),
        Some("restricted" | "knock_restricted")
    )
}

/// Whether the user belongs to any of `rooms`, as far as this server knows.
async fn in_any_room(state: &AppState, rooms: &[&str], user: &str) -> Result<bool, MatrixError> {
    for room in rooms {
        if matrix_room_state::is_joined(&state.db, room, user).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The users that have infinite power in the room: its creators, from version 12 on.
async fn creators(state: &AppState, joining: &Joining<'_>) -> Result<Vec<String>, MatrixError> {
    if !joining.version.creates_room_id_from_hash() {
        return Ok(Vec::new());
    }
    let create =
        matrix_room_state::current_state_event(&state.db, joining.room_id, CREATE, "").await?;
    Ok(create
        .and_then(|event| to_canonical_object(&event.json).ok())
        .map_or_default(|object| joining.version.creators(&object)))
}

/// The first local joined user, by user ID, who may invite.
async fn local_inviter(
    state: &AppState,
    joining: &Joining<'_>,
) -> Result<Option<String>, MatrixError> {
    let levels =
        matrix_room_state::current_state_event(&state.db, joining.room_id, POWER_LEVELS, "")
            .await?;
    let content = levels.as_ref().and_then(|event| event.json.get("content"));
    let needed = invite_level(content);
    let infinite = creators(state, joining).await?;
    let members = matrix_room_state::members(&state.db, joining.room_id, "join").await?;
    let server = state.config.matrix.server_name.as_str();
    Ok(members
        .into_iter()
        .map(|member| member.user_id)
        .filter(|user| server_of(user) == Some(server))
        .find(|user| infinite.contains(user) || level_of(content, user) >= needed))
}

/// Whether the room's current join rule is `restricted` or `knock_restricted`.
///
/// # Errors
///
/// Any database failure arrives as a 500.
pub async fn room_is_restricted(state: &AppState, room_id: &str) -> Result<bool, MatrixError> {
    let rules = matrix_room_state::current_state_event(&state.db, room_id, JOIN_RULES, "").await?;
    Ok(rules
        .as_ref()
        .and_then(|event| event.json.get("content"))
        .is_some_and(is_restricted))
}

/// What a restricted room asks of a join to be allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Voucher {
    /// The join needs no authorising user: the room is not restricted or the user is in already.
    NotNeeded,
    /// The join is allowed, vouched for by this local user.
    User(String),
    /// The join is allowed, but no local user can vouch for it.
    Nobody,
}

/// Decides whether the join needs a local authorising user, and who that is.
///
/// A user who is joined or invited already needs none, and neither does a
/// room that is not restricted. Rooms this server holds no membership of
/// count as rooms the user is not in.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the room is restricted and the user belongs to
/// none of the rooms it allows.
pub async fn voucher(state: &AppState, joining: &Joining<'_>) -> Result<Voucher, MatrixError> {
    if matches!(joining.membership, Some("join" | "invite")) {
        return Ok(Voucher::NotNeeded);
    }
    let rules =
        matrix_room_state::current_state_event(&state.db, joining.room_id, JOIN_RULES, "").await?;
    let Some(content) = rules.as_ref().and_then(|event| event.json.get("content")) else {
        return Ok(Voucher::NotNeeded);
    };
    if !is_restricted(content) {
        return Ok(Voucher::NotNeeded);
    }
    let rooms = allowed_rooms(content);
    if !in_any_room(state, &rooms, joining.user.as_str()).await? {
        return Err(MatrixError::forbidden(
            "You do not belong to any of the required rooms/spaces to join this room",
        ));
    }
    Ok(local_inviter(state, joining)
        .await?
        .map_or(Voucher::Nobody, Voucher::User))
}

/// The local user who authorises the join, or `None` when no authorisation is needed.
///
/// None is needed when the user is already joined or invited, or the room is
/// not restricted.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the room is restricted and the user belongs to
/// none of the rooms it allows; 400 `M_UNABLE_TO_GRANT_JOIN` when no local
/// user can authorise the join.
pub(super) async fn authorising_user(
    state: &AppState,
    joining: &Joining<'_>,
) -> Result<Option<String>, MatrixError> {
    match voucher(state, joining).await? {
        Voucher::NotNeeded => Ok(None),
        Voucher::User(user) => Ok(Some(user)),
        Voucher::Nobody => Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            "M_UNABLE_TO_GRANT_JOIN",
            "No user on this server can authorise the join",
        )),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// A user's own level beats the default, which beats zero.
    #[test]
    fn levels_come_from_the_user_then_the_default() {
        let content = json!({"users": {"@a:x.test": 100}, "users_default": 10});
        assert_eq!(level_of(Some(&content), "@a:x.test"), 100, "listed");
        assert_eq!(level_of(Some(&content), "@b:x.test"), 10, "the default");
        assert_eq!(level_of(Some(&json!({})), "@b:x.test"), 0, "nothing says");
        assert_eq!(level_of(None, "@b:x.test"), 0, "no power levels event");
    }

    /// Rooms of version 9 and below may write levels as numeric strings.
    #[test]
    fn string_levels_are_read() {
        let content = json!({
            "users": {"@a:x.test": "100"},
            "users_default": "10",
            "invite": "50",
        });
        assert_eq!(level_of(Some(&content), "@a:x.test"), 100, "listed");
        assert_eq!(level_of(Some(&content), "@b:x.test"), 10, "the default");
        assert_eq!(invite_level(Some(&content)), 50, "the invite level");
    }

    /// The invite level is the content's, else zero.
    #[test]
    fn the_invite_level_defaults_to_zero() {
        assert_eq!(invite_level(Some(&json!({"invite": 50}))), 50, "set");
        assert_eq!(invite_level(Some(&json!({}))), 0, "unset");
        assert_eq!(invite_level(None), 0, "no event");
    }

    /// Only room-membership conditions with a room ID count.
    #[test]
    fn the_allow_list_yields_membership_rooms() {
        let content = json!({
            "join_rule": "restricted",
            "allow": [
                {"type": "m.room_membership", "room_id": "!space:x.test"},
                {"type": "m.other", "room_id": "!no:x.test"},
                {"type": "m.room_membership"},
            ],
        });
        assert_eq!(allowed_rooms(&content), ["!space:x.test"], "one room");
        assert!(is_restricted(&content), "restricted");
        assert!(allowed_rooms(&json!({})).is_empty(), "no list");
    }

    /// Public and invite-only rooms are not restricted; `knock_restricted` is.
    #[test]
    fn only_restricted_rules_are_restricted() {
        assert!(!is_restricted(&json!({"join_rule": "public"})), "public");
        assert!(!is_restricted(&json!({"join_rule": "invite"})), "invite");
        assert!(
            is_restricted(&json!({"join_rule": "knock_restricted"})),
            "knock_restricted"
        );
    }
}
