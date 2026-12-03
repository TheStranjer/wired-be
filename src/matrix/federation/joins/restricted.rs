//! Restricted rooms: whether a join needs an authorising user here, and who that is.
//!
//! A room whose join rule is `restricted` (or `knock_restricted`) lets in a
//! member of one of the rooms its `allow` list names. A server that does not
//! hold the joiner's invite vouches for the join: the template names, as
//! `join_authorised_via_users_server`, a local joined user with the power to
//! invite, and `send_join` later adds this server's signature.
//!
//! Membership of an allowed room counts only while this server is in that
//! room: a copy it kept after leaving may be stale. As in Synapse, another
//! server's user who is not found, while some allowed room is one this server
//! is not in, is answered `M_UNABLE_TO_AUTHORISE_JOIN`, so the joiner tries
//! another server.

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

/// What this server can say of a user's membership of the rooms a join rule allows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Allowed {
    /// The user is joined to one of them.
    Member,
    /// This server is in all of them, and the user is in none.
    NotMember,
    /// The user was not found, but this server is not in all of them.
    Unknown,
}

/// Looks for `user` in the `rooms` this server is in.
async fn allowed_membership(
    state: &AppState,
    rooms: &[&str],
    user: &str,
) -> Result<Allowed, MatrixError> {
    let own = &state.config.matrix.server_name;
    let mut found = Allowed::NotMember;
    for room in rooms {
        let servers = matrix_room_state::joined_servers(&state.db, room).await?;
        if !servers.contains(own) {
            found = Allowed::Unknown;
        } else if matrix_room_state::is_joined(&state.db, room, user).await? {
            return Ok(Allowed::Member);
        }
    }
    Ok(found)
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

/// The joined members who may invite, by user ID.
async fn inviters(state: &AppState, joining: &Joining<'_>) -> Result<Vec<String>, MatrixError> {
    let levels =
        matrix_room_state::current_state_event(&state.db, joining.room_id, POWER_LEVELS, "")
            .await?;
    let content = levels.as_ref().and_then(|event| event.json.get("content"));
    let needed = invite_level(content);
    let infinite = creators(state, joining).await?;
    let members = matrix_room_state::members(&state.db, joining.room_id, "join").await?;
    Ok(members
        .into_iter()
        .map(|member| member.user_id)
        .filter(|user| infinite.contains(user) || level_of(content, user) >= needed)
        .collect())
}

/// Who among `inviters` vouches: the first user of `own`, else nobody here.
fn choose_voucher(inviters: Vec<String>, own: &str) -> Voucher {
    let mut elsewhere: Vec<String> = Vec::new();
    for user in inviters {
        let Some(server) = server_of(&user) else {
            continue;
        };
        if server == own {
            return Voucher::User(user);
        }
        if !elsewhere.iter().any(|known| known == server) {
            elsewhere.push(server.to_owned());
        }
    }
    Voucher::Nobody(elsewhere)
}

/// What a restricted room asks of a join to be allowed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Voucher {
    /// The join needs no authorising user: the room is not restricted or the user is in already.
    NotNeeded,
    /// The join is allowed, vouched for by this local user.
    User(String),
    /// No local user can vouch for the join; the other servers with a member who may invite.
    Nobody(Vec<String>),
}

/// Decides whether the join needs a local authorising user, and who that is.
///
/// A user who is joined or invited already needs none, and neither does a
/// room that is not restricted. Rooms this server is not in count as rooms a
/// local user is not in.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the room is restricted and the user belongs to
/// none of the rooms it allows; 400 `M_UNABLE_TO_AUTHORISE_JOIN` instead for
/// another server's user while this server is not in all of those rooms.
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
    let own = state.config.matrix.server_name.as_str();
    match allowed_membership(state, &rooms, joining.user.as_str()).await? {
        Allowed::Member => Ok(choose_voucher(inviters(state, joining).await?, own)),
        Allowed::Unknown if joining.user.server_name().as_str() != own => Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            "M_UNABLE_TO_AUTHORISE_JOIN",
            "This server cannot check whether you are in the allowed rooms",
        )),
        Allowed::Unknown | Allowed::NotMember => Err(MatrixError::forbidden(
            "You do not belong to any of the required rooms/spaces to join this room",
        )),
    }
}

/// The local user who authorises the join, or `None` when no authorisation is needed.
///
/// None is needed when the user is already joined or invited, or the room is
/// not restricted.
///
/// # Errors
///
/// As [`voucher`]; 400 `M_UNABLE_TO_GRANT_JOIN` when no local user can
/// authorise the join.
pub(super) async fn authorising_user(
    state: &AppState,
    joining: &Joining<'_>,
) -> Result<Option<String>, MatrixError> {
    match voucher(state, joining).await? {
        Voucher::NotNeeded => Ok(None),
        Voucher::User(user) => Ok(Some(user)),
        Voucher::Nobody(_) => Err(MatrixError::new(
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

    /// A local inviter vouches; without one the other inviters' servers are named once each.
    #[test]
    fn a_local_inviter_is_preferred() {
        let users = |names: &[&str]| -> Vec<String> {
            names.iter().map(|name| (*name).to_owned()).collect()
        };
        assert_eq!(
            choose_voucher(users(&["@a:far.test", "@b:own.test"]), "own.test"),
            Voucher::User("@b:own.test".to_owned()),
            "ours, though not first"
        );
        assert_eq!(
            choose_voucher(
                users(&["@a:far.test", "@b:far.test", "@c:other.test"]),
                "own.test"
            ),
            Voucher::Nobody(vec!["far.test".to_owned(), "other.test".to_owned()]),
            "each other server once"
        );
        assert_eq!(
            choose_voucher(Vec::new(), "own.test"),
            Voucher::Nobody(Vec::new()),
            "no inviter at all"
        );
    }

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
