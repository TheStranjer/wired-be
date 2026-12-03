//! Asking other servers for the rooms of a space tree this server is not in.
//!
//! [`fetch_remote_hierarchy`] is what the client hierarchy walk calls for a
//! child it does not know. It asks the servers the parent's link names (then
//! the server of the room ID) for `GET /v1/hierarchy/{roomId}` until one
//! answers. The `room` it gets is the room's summary; each of its `children`
//! that the room's `children_state` names, with its own `children_state`, is
//! kept too, so the walk's next step needs no new request. A room named in
//! `inaccessible_children` is kept as not available. Answers are cached for
//! five minutes (module `cache`), and so is a failure to get any answer. A
//! refusal (a 4xx) is not: the server may allow the room as soon as it learns
//! of a membership, and the next walk must see that.
//!
//! What a server sends is trusted for nothing but those fields: the summary
//! handed to clients holds only the fields of the spec, each of the type it
//! has, and a room ID that is the one asked for.

use std::time::Duration;

use serde_json::{Map, Value};
use tracing::debug;

use super::cache::Known;
use crate::{
    matrix::federation::{
        client::{CallOptions, FederationClient},
        fetch::encode,
    },
    state::AppState,
};

/// The path of the federation API's `v1` endpoints.
const V1: &str = "/_matrix/federation/v1";
/// How long one server may take: a client request waits behind it.
const ASK_TIMEOUT: Duration = Duration::from_secs(10);
/// The most children of one room that are read from an answer.
const MAX_CHILDREN: usize = 1000;
/// The text fields of a room summary.
const TEXT_FIELDS: [&str; 8] = [
    "name",
    "topic",
    "canonical_alias",
    "avatar_url",
    "join_rule",
    "room_type",
    "encryption",
    "room_version",
];
/// The flag fields of a room summary.
const FLAG_FIELDS: [&str; 2] = ["world_readable", "guest_can_join"];

/// The summary of a room from the servers `via` names, or `None` when none gave it.
///
/// `None` as well when federation is off. The summary is the room's entry of
/// the client hierarchy: its fields and its `children_state`. The server of
/// the room ID is tried after `via`.
pub async fn fetch_remote_hierarchy(
    state: &AppState,
    room_id: &str,
    via: &[String],
) -> Option<Value> {
    let matrix = state
        .matrix
        .as_deref()
        .filter(|_| state.config.matrix.federation.get())?;
    let client = &matrix.federation;
    let cache = client.hierarchy_cache();
    if let Some(known) = cache.get(room_id, client.now_ms()) {
        return match known {
            Known::Room(room) => Some(room),
            Known::Nothing => None,
        };
    }
    let mut refused = false;
    for server in candidates(room_id, via, client.server_name()) {
        let room = match ask(client, &server, room_id).await {
            Asked::Answered(answer) => keep(client, room_id, &answer),
            Asked::Refused => {
                refused = true;
                None
            }
            Asked::Failed => None,
        };
        if room.is_some() {
            return room;
        }
    }
    if !refused {
        cache.put(room_id, client.now_ms(), Known::Nothing);
    }
    None
}

/// The servers to ask: `via`, then the room ID's server, without ourselves or repeats.
fn candidates(room_id: &str, via: &[String], own: &str) -> Vec<String> {
    let from_room = room_id.split_once(':').map(|(_, server)| server.to_owned());
    let mut servers: Vec<String> = Vec::new();
    for server in via.iter().cloned().chain(from_room) {
        if !server.is_empty() && server != own && !servers.contains(&server) {
            servers.push(server);
        }
    }
    servers
}

/// What came of asking one server for a room.
enum Asked {
    /// It answered with an object.
    Answered(Value),
    /// It is up and said no (a 4xx).
    Refused,
    /// It gave no usable answer.
    Failed,
}

/// `GET`s the hierarchy of `room_id` from `server`.
async fn ask(client: &FederationClient, server: &str, room_id: &str) -> Asked {
    let path = format!("{V1}/hierarchy/{}", encode(room_id));
    let options = CallOptions::default().with_timeout(ASK_TIMEOUT);
    match client.get_json_with(server, &path, &options).await {
        Ok(answer) if answer.is_object() => Asked::Answered(answer),
        Ok(_) => {
            debug!(server, room_id, "a hierarchy answer was not an object");
            Asked::Failed
        }
        Err(error) => {
            debug!(server, room_id, error = %error, "a server did not give a hierarchy");
            if error.is_live_answer() {
                Asked::Refused
            } else {
                Asked::Failed
            }
        }
    }
}

/// Cleans and caches the rooms of `answer`, and returns the summary of `room_id`.
fn keep(client: &FederationClient, room_id: &str, answer: &Value) -> Option<Value> {
    let room = clean(answer.get("room")?, room_id)?;
    let named = child_ids(&room);
    let now = client.now_ms();
    let cache = client.hierarchy_cache();
    for (id, summary) in children_of(answer, &named) {
        cache.put(&id, now, Known::Room(summary));
    }
    for id in inaccessible_of(answer, &named) {
        cache.put(&id, now, Known::Nothing);
    }
    cache.put(room_id, now, Known::Room(room.clone()));
    Some(room)
}

/// The cleaned summaries of the `children` of `answer` that `named` links to, by room ID.
///
/// A child without a `children_state` of its own is left out: it tells a
/// walk nothing of what lies below it, so the walk asks for it itself.
fn children_of(answer: &Value, named: &[String]) -> Vec<(String, Value)> {
    answer
        .get("children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(MAX_CHILDREN)
        .filter(|child| child.get("children_state").is_some_and(Value::is_array))
        .filter_map(|child| {
            let id = child.get("room_id").and_then(Value::as_str)?;
            let summary = clean(child, id).filter(|_| named.iter().any(|name| name == id))?;
            Some((id.to_owned(), summary))
        })
        .collect()
}

/// The `inaccessible_children` of `answer` that `named` links to.
fn inaccessible_of(answer: &Value, named: &[String]) -> Vec<String> {
    answer
        .get("inaccessible_children")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(MAX_CHILDREN)
        .filter_map(Value::as_str)
        .filter(|id| named.iter().any(|name| name == id))
        .map(str::to_owned)
        .collect()
}

/// The room IDs the `children_state` of a cleaned summary links to.
fn child_ids(room: &Value) -> Vec<String> {
    room.get("children_state")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|event| event.get("state_key").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

/// Copies the field `name` of `from` into `to` when `fits` its value.
fn copy_if(
    from: &Map<String, Value>,
    to: &mut Map<String, Value>,
    name: &str,
    fits: fn(&Value) -> bool,
) {
    if let Some(value) = from.get(name).filter(|value| fits(value)) {
        to.extend([(name.to_owned(), value.clone())]);
    }
}

/// Whether `value` is a list of strings.
fn is_text_list(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

/// Whether `event` is a stripped `m.space.child` event with the fields we read.
fn is_child_event(event: &Value) -> bool {
    event.get("type").and_then(Value::as_str) == Some("m.space.child")
        && event.get("state_key").is_some_and(Value::is_string)
        && event.get("sender").is_some_and(Value::is_string)
        && event.get("content").is_some_and(Value::is_object)
        && event.get("origin_server_ts").is_some_and(Value::is_i64)
}

/// The summary a server gave, cut down to the fields of the spec, or `None` when it is not `room_id`'s.
///
/// A room without a valid `children_state` gets an empty one.
fn clean(room: &Value, room_id: &str) -> Option<Value> {
    let from = room.as_object()?;
    if from.get("room_id").and_then(Value::as_str) != Some(room_id) {
        return None;
    }
    let mut to = Map::new();
    to.extend([("room_id".to_owned(), Value::from(room_id))]);
    for name in TEXT_FIELDS {
        copy_if(from, &mut to, name, Value::is_string);
    }
    for name in FLAG_FIELDS {
        copy_if(from, &mut to, name, Value::is_boolean);
    }
    copy_if(from, &mut to, "num_joined_members", Value::is_u64);
    copy_if(from, &mut to, "allowed_room_ids", is_text_list);
    let children: Vec<Value> = from
        .get("children_state")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|event| is_child_event(event))
        .take(MAX_CHILDREN)
        .cloned()
        .collect();
    to.extend([("children_state".to_owned(), Value::Array(children))]);
    Some(Value::Object(to))
}

#[cfg(test)]
mod tests;
