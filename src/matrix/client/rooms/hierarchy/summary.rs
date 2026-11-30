//! One room of the hierarchy: whether the caller may see it, and its summary.
//!
//! A room is shown to a user who is joined or invited, to anyone when its join
//! rule is `public`, `knock` or `knock_restricted` or its history is
//! `world_readable`, and to a member of one of the rooms a `restricted` join
//! rule allows. A room this server is not in is left to
//! [`fetch_remote_hierarchy`].

use serde_json::{Map, Value, json};

use super::{
    children::{self, Link},
    token::QueueEntry,
};
use crate::{error::AppResult, models::matrix_room_state, state::AppState};

/// The type of the event that holds a room's creation content.
const CREATE: &str = "m.room.create";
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
pub(super) struct Summary {
    /// The entry of the response's `rooms` list.
    pub(super) json: Value,
    /// The room's child links, in order.
    pub(super) children: Vec<Link>,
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

/// Whether `user_id` may see the room under `access`.
async fn can_see(
    state: &AppState,
    user_id: &str,
    room_id: &str,
    access: &Access,
) -> AppResult<bool> {
    if access.open_to_all() {
        return Ok(true);
    }
    let membership = matrix_room_state::membership_of(&state.db, room_id, user_id).await?;
    if membership.is_some_and(|row| matches!(row.membership.as_str(), "join" | "invite")) {
        return Ok(true);
    }
    for allowed in &access.allowed_room_ids {
        if matrix_room_state::is_joined(&state.db, allowed, user_id).await? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The summary of a room this server is not in, from the servers `via` names.
///
/// Fetching over federation is not built yet, so this knows no remote room
/// and the walk skips every room this server is not in.
const fn fetch_remote_hierarchy(_room_id: &str, _via: &[String]) -> Option<Value> {
    None
}

/// Whether the summary of a remote room may be shown to anyone.
fn remote_open_to_all(summary: &Value) -> bool {
    summary.get("world_readable").and_then(Value::as_bool) == Some(true)
        || matches!(
            summary.get("join_rule").and_then(Value::as_str),
            Some("public" | "knock" | "knock_restricted")
        )
}

/// The summary of a room this server is not in, if it is known and open to all.
fn remote_summary(entry: &QueueEntry) -> Option<Summary> {
    fetch_remote_hierarchy(&entry.room_id, &entry.via)
        .filter(remote_open_to_all)
        .map(|json| Summary {
            json,
            children: Vec::new(),
        })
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
    entry: &QueueEntry,
    suggested_only: bool,
) -> AppResult<Option<Summary>> {
    let room_id = entry.room_id.as_str();
    if !is_local(state, room_id).await? {
        return Ok(remote_summary(entry));
    }
    let join_rules = content_of(state, room_id, "m.room.join_rules").await?;
    let history = content_of(state, room_id, "m.room.history_visibility").await?;
    let access = Access::from_content(&join_rules, &history);
    if !can_see(state, user_id, room_id, &access).await? {
        return Ok(None);
    }
    let links = children::of_room(state, room_id, suggested_only).await?;
    let json = entry_json(state, room_id, &access, &links).await?;
    Ok(Some(Summary {
        json,
        children: links,
    }))
}

/// The `rooms` entry of the room: its summary and the stripped child events.
async fn entry_json(
    state: &AppState,
    room_id: &str,
    access: &Access,
    links: &[Link],
) -> AppResult<Value> {
    let create = content_of(state, room_id, CREATE).await?;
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
        "room_type": text(&create, "type"),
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
    fn a_remote_room_is_unknown_for_now() {
        assert!(fetch_remote_hierarchy("!r:remote.test", &["remote.test".to_owned()]).is_none());
        let entry = QueueEntry {
            room_id: "!r:remote.test".to_owned(),
            depth: 1,
            via: vec!["remote.test".to_owned()],
        };
        assert!(remote_summary(&entry).is_none());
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
    fn null_fields_are_dropped() {
        let mut entry = json!({"a": null, "b": 0, "c": false});
        if let Some(fields) = entry.as_object_mut() {
            drop_nulls(fields);
        }
        assert_eq!(entry, json!({"b": 0, "c": false}));
    }
}
