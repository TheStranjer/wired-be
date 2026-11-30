//! The read endpoints of the state area, and who may use them.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use chrono::Utc;
use ruma::events::StateEventType;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{NOT_IN_ROOM_MESSAGE, Slot};
use crate::{
    error::{AppError, AppResult},
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::render::{Requester, render_events_for},
        state::StateMap,
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_room_state,
        matrix_state_group::{self, StateAt},
    },
    state::AppState,
};

/// The type of the event that holds the room's history visibility.
const HISTORY_VISIBILITY: &str = "m.room.history_visibility";
/// The `history_visibility` value that opens a room to everyone.
const WORLD_READABLE: &str = "world_readable";
/// The message of the 404 for a slot with no event.
const STATE_NOT_FOUND: &str = "Event not found.";

/// The query string of `GET /rooms/{roomId}/state/{eventType}/{stateKey}`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct SlotQuery {
    /// `content` (the default) for the content only, `event` for the whole event.
    format: Option<String>,
}

/// What a single-slot read answers with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    /// The event's content.
    Content,
    /// The whole client event.
    Event,
}

impl SlotQuery {
    /// The format asked for.
    fn format(&self) -> Result<Format, MatrixError> {
        match self.format.as_deref() {
            None | Some("content") => Ok(Format::Content),
            Some("event") => Ok(Format::Event),
            Some(other) => Err(MatrixError::invalid_param(&format!(
                "Unknown format '{other}': expected 'content' or 'event'"
            ))),
        }
    }
}

/// The room state a caller reads.
#[derive(Clone, Debug, PartialEq, Eq)]
enum View {
    /// The room's current state.
    Current,
    /// The room's state after this event: the caller's leave.
    After(String),
}

/// The 403 `M_FORBIDDEN` of a caller who may not read the room's state.
fn not_in_room() -> MatrixError {
    MatrixError::forbidden(NOT_IN_ROOM_MESSAGE)
}

/// Whether the room's current history visibility is `world_readable`.
async fn is_world_readable(state: &AppState, room_id: &str) -> AppResult<bool> {
    let event =
        matrix_room_state::current_state_event(&state.db, room_id, HISTORY_VISIBILITY, "").await?;
    Ok(event.is_some_and(|stored| {
        stored
            .json
            .pointer("/content/history_visibility")
            .and_then(Value::as_str)
            == Some(WORLD_READABLE)
    }))
}

/// The state `user_id` may read of `room_id`.
///
/// A joined user reads the current state. A user who left or was banned after
/// having joined reads the state after their leave event. Anyone else reads
/// the current state of a `world_readable` room and is refused elsewhere.
async fn view_for(state: &AppState, user_id: &str, room_id: &str) -> Result<View, MatrixError> {
    if let Some(row) = matrix_room_state::membership_of(&state.db, room_id, user_id).await? {
        if row.membership == "join" {
            return Ok(View::Current);
        }
        let left = matches!(row.membership.as_str(), "leave" | "ban");
        if left && matrix_room_state::ever_joined(&state.db, room_id, user_id).await? {
            return Ok(View::After(row.event_id));
        }
    }
    if is_world_readable(state, room_id).await? {
        Ok(View::Current)
    } else {
        Err(not_in_room())
    }
}

/// The state recorded after `event_id`.
async fn state_after(state: &AppState, event_id: &str) -> AppResult<StateMap> {
    let mut conn = state.db.acquire().await?;
    matrix_state_group::state_for_event(&mut conn, event_id, StateAt::After)
        .await?
        .ok_or_else(|| AppError::Internal(format!("event {event_id} has no recorded state")))
}

/// The event in `slot` as of `view`, if there is one.
async fn slot_event(
    state: &AppState,
    slot: &Slot<'_>,
    view: &View,
) -> AppResult<Option<MatrixEvent>> {
    match view {
        View::Current => {
            matrix_room_state::current_state_event(
                &state.db,
                slot.room_id,
                slot.kind,
                slot.state_key,
            )
            .await
        }
        View::After(event_id) => {
            let at_leave = state_after(state, event_id).await?;
            let key = (
                StateEventType::from(slot.kind.to_owned()),
                slot.state_key.to_owned(),
            );
            let Some(found) = at_leave.get(&key) else {
                return Ok(None);
            };
            matrix_event::get(&state.db, found.as_str()).await
        }
    }
}

/// Every event of the room's state as of `view`.
async fn all_events(state: &AppState, room_id: &str, view: &View) -> AppResult<Vec<MatrixEvent>> {
    let ids: Vec<String> = match view {
        View::Current => matrix_room_state::current_state_entries(&state.db, room_id)
            .await?
            .into_iter()
            .map(|(_, _, event_id)| event_id)
            .collect(),
        View::After(event_id) => state_after(state, event_id)
            .await?
            .into_values()
            .map(|found| found.to_string())
            .collect(),
    };
    matrix_event::get_many(&state.db, &ids).await
}

/// The client events of `events`, for the caller's device.
async fn render(
    state: &AppState,
    caller: &MatrixUser,
    events: &[MatrixEvent],
) -> Result<Vec<Value>, MatrixError> {
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let requester = Requester {
        user_id: caller.user_id.as_str(),
        device_id: caller.device_id.as_str(),
    };
    let rendered =
        render_events_for(&mut conn, requester, events, Utc::now().timestamp_millis()).await?;
    Ok(rendered)
}

/// `GET /v3/rooms/{roomId}/state`: the room's whole state as client events.
pub(super) async fn get_all(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let view = view_for(&state, caller.user_id.as_str(), &room_id).await?;
    let events = all_events(&state, &room_id, &view).await?;
    Ok(Json(Value::Array(render(&state, &caller, &events).await?)))
}

/// The answer to the read of `slot`.
async fn read_slot(
    state: &AppState,
    caller: &MatrixUser,
    slot: &Slot<'_>,
    query: Result<Query<SlotQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let format = query.format()?;
    let view = view_for(state, caller.user_id.as_str(), slot.room_id).await?;
    let event = slot_event(state, slot, &view)
        .await?
        .ok_or_else(|| MatrixError::not_found(STATE_NOT_FOUND))?;
    let rendered = render(state, caller, &[event])
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| MatrixError::not_found(STATE_NOT_FOUND))?;
    match format {
        Format::Event => Ok(Json(rendered)),
        Format::Content => Ok(Json(
            rendered
                .get("content")
                .cloned()
                .unwrap_or_else(|| json!({})),
        )),
    }
}

/// `GET /v3/rooms/{roomId}/state/{eventType}/{stateKey}`: one state event.
pub(super) async fn get_keyed(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, kind, state_key)): Path<(String, String, String)>,
    query: Result<Query<SlotQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let slot = Slot {
        room_id: &room_id,
        kind: &kind,
        state_key: &state_key,
    };
    read_slot(&state, &caller, &slot, query).await
}

/// `GET /v3/rooms/{roomId}/state/{eventType}`: the state event with the empty key.
pub(super) async fn get_empty_key(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, kind)): Path<(String, String)>,
    query: Result<Query<SlotQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let slot = Slot {
        room_id: &room_id,
        kind: &kind,
        state_key: "",
    };
    read_slot(&state, &caller, &slot, query).await
}
