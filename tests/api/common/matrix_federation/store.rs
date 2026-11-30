//! Writing a [`FakeRoom`] into the app's database, the way the persist pipeline will.

use ruma::{OwnedEventId, events::StateEventType};
use serde_json::Value;
use sqlx::PgPool;
use wired_be::{
    matrix::state::StateMap,
    models::{
        matrix_event::{self, NewMatrixEvent},
        matrix_room_state::{StateChange, apply_current_state_delta},
        matrix_state_group,
    },
};

use super::FakeRoom;

/// The string field `name` of a PDU, if it has one.
fn text<'a>(pdu: &'a Value, name: &str) -> Option<&'a str> {
    pdu.get(name).and_then(Value::as_str)
}

/// Stores every event of `room`, its edges, its state groups and its current state.
///
/// Each event links to the state group before and after it, and the current
/// state and memberships follow the state events, so `joined_servers` and the
/// visibility filter see the room as the fake grew it.
///
/// # Panics
///
/// If a write fails.
pub async fn store_room(pool: &PgPool, room: &FakeRoom) {
    let creator = room
        .pdus()
        .first()
        .and_then(|create| text(create, "sender").map(str::to_owned))
        .expect("a room starts with its create event");
    sqlx::query("INSERT INTO matrix_rooms (room_id, room_version, creator) VALUES ($1, $2, $3)")
        .bind(&room.room_id)
        .bind(room.version.as_str())
        .bind(&creator)
        .execute(pool)
        .await
        .map(drop)
        .expect("the room inserts");
    let mut conn = pool.acquire().await.expect("a connection");
    let mut group =
        matrix_state_group::store_delta(&mut conn, &room.room_id, None, &StateMap::new())
            .await
            .expect("the empty group stores");
    for (pdu, json) in room.events.iter().zip(room.pdus()) {
        let kind = text(&json, "type").expect("a type");
        let state_key = text(&json, "state_key");
        let new = NewMatrixEvent {
            event_id: &pdu.event_id,
            room_id: &room.room_id,
            kind,
            state_key,
            sender: text(&json, "sender").expect("a sender"),
            origin_server_ts: json
                .get("origin_server_ts")
                .and_then(Value::as_i64)
                .expect("a timestamp"),
            depth: pdu.depth,
            topological_ordering: pdu.depth,
            json: &json,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &pdu.prev_events,
            auth_events: &pdu.auth_events,
        };
        let _stored = matrix_event::insert(&mut conn, &new)
            .await
            .expect("the event inserts");
        let before = group;
        if let Some(key) = state_key {
            let id = OwnedEventId::try_from(pdu.event_id.as_str()).expect("an event id");
            let changes = StateMap::from([((StateEventType::from(kind), key.to_owned()), id)]);
            group =
                matrix_state_group::store_delta(&mut conn, &room.room_id, Some(group), &changes)
                    .await
                    .expect("the group stores");
            let slot = StateChange {
                kind,
                state_key: key,
                event_id: Some(&pdu.event_id),
            };
            apply_current_state_delta(&mut conn, &room.room_id, &[slot])
                .await
                .expect("the current state follows");
        }
        matrix_state_group::set_event_state(&mut *conn, &pdu.event_id, before, group)
            .await
            .expect("the state links");
    }
}
