//! One room of the hierarchy: whether the caller may see it, and its summary.
//!
//! A room is shown to a user who is joined or invited, to anyone when its join
//! rule is `public`, `knock` or `knock_restricted` or its history is
//! `world_readable`, and to a member of one of the rooms a `restricted` join
//! rule allows. Membership of an allowed room is read from this server's own
//! copy of it, which may be a room on another server this server is in.
//!
//! The federation endpoint asks the same question for a whole server
//! ([`Requester::Server`]): besides the rooms open to anyone, it sees a room it
//! has a member joined or invited in, and a restricted room when it has a
//! joined member in one of the rooms allowed, by this server's copy of them;
//! the requesting server filters further for its users.
//!
//! Only a space has children: the `m.space.child` events of a room whose
//! `m.room.create` `type` is not `m.space` are ignored, so such a room is shown
//! with an empty `children_state` and the walk does not follow its links.
//!
//! A room this server is not in is asked of the servers its link names, by
//! [`fetch_remote_hierarchy`].

use serde_json::{Map, Value, json};

use super::{
    children::{self, Link},
    token::StackEntry,
};
use crate::{
    error::AppResult, matrix::federation::hierarchy::fetch_remote_hierarchy,
    models::matrix_room_state, state::AppState,
};

/// The type of the event that holds a room's creation content.
const CREATE: &str = "m.room.create";
/// The `type` of a space in the content of its create event.
const SPACE: &str = "m.space";
/// The `history_visibility` value that opens a room to everyone.
const WORLD_READABLE: &str = "world_readable";
/// The `guest_access` value that lets guests join.
const CAN_JOIN: &str = "can_join";
/// The `type` of an `allow` entry that names a room whose members may join.
const ROOM_MEMBERSHIP: &str = "m.room_membership";

/// [`joined_count`]: how many members of the room are joined.
const JOINED_COUNT_SQL: &str =
    "SELECT count(*) FROM matrix_memberships WHERE room_id = $1 AND membership = 'join'";

/// A visible room: its summary entry and the children to visit next.
#[derive(Debug)]
pub struct Summary {
    /// The entry of the response's `rooms` list.
    pub json: Value,
    /// The room's child links, in order.
    pub children: Vec<Link>,
}

/// Who asks for a room: a user of this server, or a whole other server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Requester<'a> {
    /// A user of this server, by user ID.
    User(&'a str),
    /// Another server, by name, asking over federation.
    Server(&'a str),
}

/// What this server knows of a room, for one requester.
#[derive(Debug)]
pub enum Local {
    /// This server has no joined member in the room.
    NotHere,
    /// The room is here but the requester may not see it.
    Hidden,
    /// The room is here and the requester may see this summary.
    Visible(Summary),
}

/// The rules that decide who sees a room.
#[derive(Debug, PartialEq, Eq)]
struct Access {
    /// The `join_rule` of the room, if it has one.
    join_rule: Option<String>,
    /// The rooms whose members may join, for a restricted room.
    allowed_room_ids: Vec<String>,
    /// Whether the history is `world_readable`.
    world_readable: bool,
}

impl Access {
    /// The rules in the content of the room's join rules and history visibility events.
    fn from_content(join_rules: &Value, history: &Value) -> Self {
        let join_rule = text(join_rules, "join_rule");
        let restricted = matches!(
            join_rule.as_deref(),
            Some("restricted" | "knock_restricted")
        );
        let allowed_room_ids = if restricted {
            join_rules
                .get("allow")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|entry| text(entry, "type").as_deref() == Some(ROOM_MEMBERSHIP))
                .filter_map(|entry| text(entry, "room_id"))
                .collect()
        } else {
            Vec::new()
        };
        Self {
            join_rule,
            allowed_room_ids,
            world_readable: text(history, "history_visibility").as_deref() == Some(WORLD_READABLE),
        }
    }

    /// Whether anyone may see the room, whatever their membership.
    fn open_to_all(&self) -> bool {
        self.world_readable
            || matches!(
                self.join_rule.as_deref(),
                Some("public" | "knock" | "knock_restricted")
            )
    }
}

/// The string at `key` of `content`.
fn text(content: &Value, key: &str) -> Option<String> {
    content.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// The content of the room's `kind` state event with the empty key, or `null`.
async fn content_of(state: &AppState, room_id: &str, kind: &str) -> AppResult<Value> {
    let event = matrix_room_state::current_state_event(&state.db, room_id, kind, "").await?;
    Ok(event
        .and_then(|found| found.json.get("content").cloned())
        .unwrap_or(Value::Null))
}

/// Whether this server has a user in the room.
async fn is_local(state: &AppState, room_id: &str) -> AppResult<bool> {
    let servers = matrix_room_state::joined_servers(&state.db, room_id).await?;
    Ok(servers.contains(&state.config.matrix.server_name))
}

/// How many members of the room are joined.
async fn joined_count(state: &AppState, room_id: &str) -> AppResult<i64> {
    let count = sqlx::query_scalar::<_, i64>(JOINED_COUNT_SQL)
        .bind(room_id)
        .fetch_one(&state.db)
        .await?;
    Ok(count)
}

/// Whether `user_id` belongs to any of the rooms `allowed`, by this server's copy of them.
async fn in_allowed_room(state: &AppState, user_id: &str, allowed: &[String]) -> AppResult<bool> {
    for room in allowed {
        if matrix_room_state::is_joined(&state.db, room, user_id).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `server` has a user invited to the room.
async fn is_invited(state: &AppState, server: &str, room_id: &str) -> AppResult<bool> {
    let invited = matrix_room_state::members(&state.db, room_id, "invite").await?;
    Ok(invited.iter().any(|row| {
        row.user_id
            .split_once(':')
            .is_some_and(|(_, of)| of == server)
    }))
}

/// Whether `server` has a joined member in any of `rooms`, by this server's copy of them.
async fn has_member_in(state: &AppState, server: &str, rooms: &[&str]) -> AppResult<bool> {
    for room in rooms {
        let servers = matrix_room_state::joined_servers(&state.db, room).await?;
        if servers.iter().any(|joined| joined == server) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether `requester` may see the room under `access`.
async fn can_see(
    state: &AppState,
    requester: Requester<'_>,
    room_id: &str,
    access: &Access,
) -> AppResult<bool> {
    if access.open_to_all() {
        return Ok(true);
    }
    match requester {
        Requester::User(user_id) => {
            let membership = matrix_room_state::membership_of(&state.db, room_id, user_id).await?;
            if membership.is_some_and(|row| matches!(row.membership.as_str(), "join" | "invite")) {
                return Ok(true);
            }
            in_allowed_room(state, user_id, &access.allowed_room_ids).await
        }
        Requester::Server(server) => {
            // Only a restricted room has allowed rooms.
            let allowed = access.allowed_room_ids.iter().map(String::as_str);
            let rooms: Vec<&str> = std::iter::once(room_id).chain(allowed).collect();
            if has_member_in(state, server, &rooms).await? {
                return Ok(true);
            }
            is_invited(state, server, room_id).await
        }
    }
}

/// Whether the summary of a remote room may be shown to anyone.
fn remote_open_to_all(summary: &Value) -> bool {
    summary.get("world_readable").and_then(Value::as_bool) == Some(true)
        || matches!(
            summary.get("join_rule").and_then(Value::as_str),
            Some("public" | "knock" | "knock_restricted")
        )
}

/// The rooms whose members may join the remote room of `summary`.
fn remote_allowed_rooms(summary: &Value) -> Vec<String> {
    summary
        .get("allowed_room_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|room| room.as_str().map(str::to_owned))
        .collect()
}

/// Whether `requester` may see the room another server described with `summary`.
async fn can_see_remote(
    state: &AppState,
    requester: Requester<'_>,
    summary: &Value,
) -> AppResult<bool> {
    if remote_open_to_all(summary) {
        return Ok(true);
    }
    match requester {
        Requester::User(user_id) => {
            in_allowed_room(state, user_id, &remote_allowed_rooms(summary)).await
        }
        Requester::Server(_) => Ok(false),
    }
}

/// The summary of one room as `user_id` may see it, for the room summary endpoint.
///
/// A room this server is not in is asked of the servers `via` names. Such a
/// room is shown as the walk shows it, and also to a user who holds an invite
/// to it. `None` when the room is not known or the user may not see it.
///
/// # Errors
///
/// Any database failure arrives as an [`AppError`](crate::error::AppError).
pub async fn single_summary(
    state: &AppState,
    user_id: &str,
    room_id: &str,
    via: &[String],
) -> AppResult<Option<Value>> {
    let requester = Requester::User(user_id);
    match local_summary(state, requester, room_id, false).await? {
        Local::Visible(summary) => return Ok(Some(summary.json)),
        Local::Hidden => return Ok(None),
        Local::NotHere => {}
    }
    let Some(json) = fetch_remote_hierarchy(state, room_id, via).await else {
        return Ok(None);
    };
    if can_see_remote(state, requester, &json).await? {
        return Ok(Some(json));
    }
    let membership = matrix_room_state::membership_of(&state.db, room_id, user_id).await?;
    Ok(membership
        .is_some_and(|row| row.membership == "invite")
        .then_some(json))
}

/// The summary of a room this server is not in, if a server gave it and the requester may see it.
///
/// A remote room is shown when it is open to all, or when a user is joined
/// to one of the rooms it allows, by this server's copy of that room.
async fn remote_summary(
    state: &AppState,
    requester: Requester<'_>,
    entry: &StackEntry,
    suggested_only: bool,
) -> AppResult<Option<Summary>> {
    let Some(json) = fetch_remote_hierarchy(state, &entry.room_id, &entry.via).await else {
        return Ok(None);
    };
    if !can_see_remote(state, requester, &json).await? {
        return Ok(None);
    }
    if json.get("room_type").and_then(Value::as_str) != Some(SPACE) {
        return Ok(Some(without_children(json)));
    }
    let stripped = json
        .get("children_state")
        .and_then(Value::as_array)
        .map_or_default(|events| children::from_stripped(events, suggested_only));
    Ok(Some(Summary {
        json,
        children: stripped,
    }))
}

/// The summary of a room that is not a space: `json` with no `children_state` and no links.
fn without_children(mut json: Value) -> Summary {
    if let Some(fields) = json.as_object_mut() {
        fields.extend([("children_state".to_owned(), json!([]))]);
    }
    Summary {
        json,
        children: Vec::new(),
    }
}

/// What this server knows of the room `room_id` for `requester`.
///
/// # Errors
///
/// Any database failure arrives as an [`AppError`](crate::error::AppError).
pub async fn local_summary(
    state: &AppState,
    requester: Requester<'_>,
    room_id: &str,
    suggested_only: bool,
) -> AppResult<Local> {
    if !is_local(state, room_id).await? {
        return Ok(Local::NotHere);
    }
    let join_rules = content_of(state, room_id, "m.room.join_rules").await?;
    let history = content_of(state, room_id, "m.room.history_visibility").await?;
    let access = Access::from_content(&join_rules, &history);
    if !can_see(state, requester, room_id, &access).await? {
        return Ok(Local::Hidden);
    }
    let create = content_of(state, room_id, CREATE).await?;
    let links = if text(&create, "type").as_deref() == Some(SPACE) {
        children::of_room(state, room_id, suggested_only).await?
    } else {
        Vec::new()
    };
    let json = entry_json(state, room_id, &access, (&create, &links)).await?;
    Ok(Local::Visible(Summary {
        json,
        children: links,
    }))
}

/// The summary of the room `entry` names as `user_id` may see it.
///
/// `None` when the room is not known here or the user may not see it.
///
/// # Errors
///
/// Any database failure arrives as an [`AppError`](crate::error::AppError).
pub(super) async fn summarize(
    state: &AppState,
    user_id: &str,
    entry: &StackEntry,
    suggested_only: bool,
) -> AppResult<Option<Summary>> {
    let requester = Requester::User(user_id);
    match local_summary(state, requester, &entry.room_id, suggested_only).await? {
        Local::NotHere => remote_summary(state, requester, entry, suggested_only).await,
        Local::Hidden => Ok(None),
        Local::Visible(summary) => Ok(Some(summary)),
    }
}

/// The `rooms` entry of the room: its summary and the stripped child events.
async fn entry_json(
    state: &AppState,
    room_id: &str,
    access: &Access,
    (create, links): (&Value, &[Link]),
) -> AppResult<Value> {
    let name = content_of(state, room_id, "m.room.name").await?;
    let topic = content_of(state, room_id, "m.room.topic").await?;
    let alias = content_of(state, room_id, "m.room.canonical_alias").await?;
    let avatar = content_of(state, room_id, "m.room.avatar").await?;
    let guests = content_of(state, room_id, "m.room.guest_access").await?;
    let encryption = content_of(state, room_id, "m.room.encryption").await?;
    let version = matrix_room_state::room_version(&state.db, room_id).await?;
    let stripped: Vec<&Value> = links.iter().map(|link| &link.stripped).collect();
    let mut entry = json!({
        "room_id": room_id,
        "room_version": version,
        "name": text(&name, "name"),
        "topic": text(&topic, "topic"),
        "canonical_alias": text(&alias, "alias"),
        "num_joined_members": joined_count(state, room_id).await?,
        "avatar_url": text(&avatar, "url"),
        "join_rule": access.join_rule,
        "world_readable": access.world_readable,
        "guest_can_join": text(&guests, "guest_access").as_deref() == Some(CAN_JOIN),
        "room_type": text(create, "type"),
        "encryption": text(&encryption, "algorithm"),
        "allowed_room_ids": (!access.allowed_room_ids.is_empty()).then_some(&access.allowed_room_ids),
        "children_state": stripped,
    });
    if let Some(fields) = entry.as_object_mut() {
        drop_nulls(fields);
    }
    Ok(entry)
}

/// Removes the fields of `fields` that are `null`, so absent facts are omitted.
fn drop_nulls(fields: &mut Map<String, Value>) {
    fields.retain(|_, value| !value.is_null());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn access_reads_the_join_rules() {
        let open = Access::from_content(&json!({"join_rule": "public"}), &Value::Null);
        assert!(open.open_to_all());
        assert!(
            open.allowed_room_ids.is_empty(),
            "a public room allows none"
        );
        for rule in ["knock", "knock_restricted"] {
            let knockable = Access::from_content(&json!({"join_rule": rule}), &Value::Null);
            assert!(knockable.open_to_all(), "{rule}");
        }
        for rule in ["invite", "private", "restricted"] {
            let closed = Access::from_content(&json!({"join_rule": rule}), &Value::Null);
            assert!(!closed.open_to_all(), "{rule}");
        }
        assert!(!Access::from_content(&Value::Null, &Value::Null).open_to_all());
    }

    #[test]
    fn world_readable_history_opens_the_room() {
        let access = Access::from_content(
            &json!({"join_rule": "invite"}),
            &json!({"history_visibility": "world_readable"}),
        );
        assert!(access.open_to_all());
        let shared = Access::from_content(
            &json!({"join_rule": "invite"}),
            &json!({"history_visibility": "shared"}),
        );
        assert!(!shared.open_to_all());
    }

    #[test]
    fn restricted_rules_name_the_rooms_that_allow_joining() {
        let allow = json!([
            {"type": "m.room_membership", "room_id": "!a:x.test"},
            {"type": "m.other", "room_id": "!b:x.test"},
            {"type": "m.room_membership"},
            "junk",
        ]);
        let restricted = Access::from_content(
            &json!({"join_rule": "restricted", "allow": allow}),
            &Value::Null,
        );
        assert_eq!(restricted.allowed_room_ids, ["!a:x.test"]);
        let public = Access::from_content(
            &json!({"join_rule": "public", "allow": allow}),
            &Value::Null,
        );
        assert!(public.allowed_room_ids.is_empty(), "only restricted rooms");
    }

    #[test]
    fn a_remote_room_names_its_allowed_rooms() {
        let summary = json!({"allowed_room_ids": ["!a:x.test", 5, "!b:x.test"]});
        assert_eq!(remote_allowed_rooms(&summary), ["!a:x.test", "!b:x.test"]);
        assert!(remote_allowed_rooms(&json!({})).is_empty(), "none named");
    }

    #[test]
    fn a_remote_summary_is_shown_only_when_open() {
        assert!(remote_open_to_all(&json!({"join_rule": "public"})));
        assert!(remote_open_to_all(&json!({"join_rule": "knock"})));
        assert!(remote_open_to_all(
            &json!({"join_rule": "invite", "world_readable": true})
        ));
        assert!(!remote_open_to_all(&json!({"join_rule": "invite"})));
        assert!(!remote_open_to_all(&json!({})));
    }

    #[test]
    fn a_room_that_is_not_a_space_has_no_links() {
        let link = json!({"type": "m.space.child", "state_key": "!c:x.test"});
        let plain = without_children(json!({"room_id": "!r:x.test", "children_state": [link]}));
        assert_eq!(plain.json["children_state"], json!([]), "no state");
        assert!(plain.children.is_empty(), "no links");
        assert_eq!(plain.json["room_id"], json!("!r:x.test"), "the rest stays");
    }

    #[test]
    fn null_fields_are_dropped() {
        let mut entry = json!({"a": null, "b": 0, "c": false});
        if let Some(fields) = entry.as_object_mut() {
            drop_nulls(fields);
        }
        assert_eq!(entry, json!({"b": 0, "c": false}));
    }
}
