//! The `room_events` part of the response: results, groups and state.

use std::collections::{BTreeMap, BTreeSet};

use chrono::Utc;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use super::{
    around::{self, Around},
    request::Group,
};
use crate::{
    error::AppResult,
    matrix::{
        auth::MatrixUser,
        events::render::{Requester, render_events_for},
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_event_search::Hit,
        matrix_room_state,
    },
};

/// A result of the search: the hit and, when asked for, the events around it.
#[derive(Clone, Debug)]
pub(super) struct Entry {
    /// The matching event and its rank.
    pub(super) hit: Hit,
    /// The events around it; `None` when no context was asked for.
    pub(super) around: Option<Around>,
}

/// The client events of `events`, in order, rendered for `caller`.
async fn render(
    conn: &mut PgConnection,
    caller: &MatrixUser,
    events: &[MatrixEvent],
) -> AppResult<Vec<Value>> {
    let requester = Requester {
        user_id: caller.user_id.as_str(),
        device_id: caller.device_id.as_str(),
    };
    render_events_for(conn, requester, events, Utc::now().timestamp_millis()).await
}

/// Every event of `entries` that is rendered, in the order [`results`] reads them back.
fn events_of(entries: &[Entry]) -> Vec<MatrixEvent> {
    let mut events = Vec::new();
    for entry in entries {
        events.push(entry.hit.event.clone());
        if let Some(around) = &entry.around {
            events.extend(around.events().cloned());
        }
    }
    events
}

/// The `context` object of the result `event`.
fn context_of(
    event: &MatrixEvent,
    around: &Around,
    views: &mut std::vec::IntoIter<Value>,
) -> Map<String, Value> {
    let before: Vec<Value> = views.by_ref().take(around.before.events.len()).collect();
    let after: Vec<Value> = views.by_ref().take(around.after.events.len()).collect();
    let (start, end) = around::tokens(around, event);
    let mut context = Map::new();
    drop(context.insert("events_before".to_owned(), Value::Array(before)));
    drop(context.insert("events_after".to_owned(), Value::Array(after)));
    drop(context.insert("start".to_owned(), Value::String(start)));
    drop(context.insert("end".to_owned(), Value::String(end)));
    context
}

/// The `results` list: each hit with its rank and, when asked for, its context.
///
/// With `profiles`, a context also carries the `profile_info` of its senders.
///
/// # Errors
///
/// As [`render_events_for`].
pub(super) async fn results(
    conn: &mut PgConnection,
    caller: &MatrixUser,
    entries: &[Entry],
    profiles: bool,
) -> AppResult<Vec<Value>> {
    let mut views = render(conn, caller, &events_of(entries)).await?.into_iter();
    let mut list = Vec::with_capacity(entries.len());
    for entry in entries {
        let mut result = Map::new();
        drop(result.insert("rank".to_owned(), json!(entry.hit.rank)));
        drop(result.insert("result".to_owned(), views.next().unwrap_or(Value::Null)));
        if let Some(around) = &entry.around {
            let mut context = context_of(&entry.hit.event, around, &mut views);
            if profiles {
                let info = around::profiles(conn, &entry.hit.event, around).await?;
                drop(context.insert("profile_info".to_owned(), info));
            }
            drop(result.insert("context".to_owned(), Value::Object(context)));
        }
        list.push(Value::Object(result));
    }
    Ok(list)
}

/// The value of `hit` under the grouping `group`.
const fn group_value(group: Group, hit: &Hit) -> &str {
    match group {
        Group::Room => hit.event.room_id.as_str(),
        Group::Sender => hit.event.sender.as_str(),
    }
}

/// A group being built: the place of its first result, and the IDs of its results.
type Pending<'a> = (usize, Vec<&'a str>);

/// The `groups` object: for each requested grouping, the result IDs by value.
///
/// A group's `order` is the place of its first result in the list, from 1.
pub(super) fn groups(by: &[Group], entries: &[Entry]) -> Value {
    let mut grouped = Map::new();
    for group in by {
        let mut values: BTreeMap<&str, Pending<'_>> = BTreeMap::new();
        for (index, entry) in entries.iter().enumerate() {
            let slot = values
                .entry(group_value(*group, &entry.hit))
                .or_insert_with(|| (index.saturating_add(1), Vec::new()));
            slot.1.push(entry.hit.event.event_id.as_str());
        }
        let by_value: Map<String, Value> = values
            .into_iter()
            .map(|(value, (order, ids))| {
                (value.to_owned(), json!({"order": order, "results": ids}))
            })
            .collect();
        drop(grouped.insert(group.key().to_owned(), Value::Object(by_value)));
    }
    Value::Object(grouped)
}

/// The `state` object: the current state of each room of `entries` the caller is joined to.
///
/// A room the caller has left is left out: its current state is not theirs to read.
///
/// # Errors
///
/// As [`render_events_for`].
pub(super) async fn state(
    conn: &mut PgConnection,
    caller: &MatrixUser,
    entries: &[Entry],
) -> AppResult<Value> {
    let rooms: BTreeSet<&str> = entries
        .iter()
        .map(|entry| entry.hit.event.room_id.as_str())
        .collect();
    let mut by_room = Map::new();
    for room in rooms {
        if !matrix_room_state::is_joined(&mut *conn, room, caller.user_id.as_str()).await? {
            continue;
        }
        let ids: Vec<String> = matrix_room_state::current_state_entries(&mut *conn, room)
            .await?
            .into_iter()
            .map(|(_kind, _state_key, event_id)| event_id)
            .collect();
        let events = matrix_event::get_many(&mut *conn, &ids).await?;
        let views = render(conn, caller, &events).await?;
        drop(by_room.insert(room.to_owned(), Value::Array(views)));
    }
    Ok(Value::Object(by_room))
}
