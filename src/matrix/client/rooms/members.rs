//! `GET /v3/rooms/{roomId}/members` and `GET /v3/rooms/{roomId}/joined_members`.
//!
//! `members` lists the room's `m.room.member` events, as of now for a joined
//! caller and as of the caller's leaving for a former member. A sync or
//! `/messages` token in `at` reads the state of the last event at or before
//! that stream position instead, which the caller must be allowed to see. A
//! point before any membership (the start of the room) lists the room's first
//! membership, so the answer is never an empty room.
//! `joined_members` is the cheap form: the joined users with their profile.
//!
//! A caller who is not, and never was, joined gets 403 `M_FORBIDDEN`.
//!
//! In a room whose state is partial (a faster join) both wait for the resync,
//! up to [`MEMBERS_WAIT`], then answer with the members known, with a
//! warning in the log.

use std::collections::{BTreeSet, HashMap};

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    routing::get,
};
use chrono::Utc;
use ruma::{CanonicalJsonObject, events::StateEventType};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;

use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::{
            client_format::{EventRef, SerializeContext, StoredTransaction, to_client_event},
            state_context::StateContext,
            visibility,
        },
        federation::partial_state::{MEMBERS_WAIT, wait_for_resync},
        room_version::SupportedRoomVersion,
        signing,
        sync::token::{StreamToken, TopologicalToken},
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_event_txn, matrix_room_state,
        matrix_state_group::{self, StateAt},
    },
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The message of the 403 for a caller who is not in the room.
const NOT_IN_ROOM_MESSAGE: &str = "You aren't a member of the room";
/// The event type of a membership.
const MEMBER_TYPE: &str = "m.room.member";
/// The message of the 403 for a token the caller may not read the room at.
const NOT_VISIBLE_MESSAGE: &str = "User not allowed to view events in room at token";

/// The members area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/rooms/{room_id}/members", get(members))
        .route("/v3/rooms/{room_id}/joined_members", get(joined_members))
}

/// The query string of `GET /rooms/{roomId}/members`.
#[derive(Debug, Default, Deserialize)]
struct MembersQuery {
    /// A sync or `/messages` token naming the point to read the members at.
    at: Option<String>,
    /// Only the members with this membership.
    membership: Option<String>,
    /// Only the members without this membership.
    not_membership: Option<String>,
}

/// Where the member list is read from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    /// The room's current memberships.
    Current,
    /// The room's state after its last event at or before this stream position.
    At(i64),
}

/// The 403 `M_FORBIDDEN` of a caller who is not in the room.
fn not_in_room() -> MatrixError {
    MatrixError::forbidden(NOT_IN_ROOM_MESSAGE)
}

/// The rooms-stream position `at` names: a sync token or a `/messages` token.
fn parse_at(at: &str) -> Result<i64, MatrixError> {
    let stream = if at.starts_with('t') {
        at.parse::<TopologicalToken>()?.stream
    } else {
        at.parse::<StreamToken>()?.rooms
    };
    Ok(i64::try_from(stream).unwrap_or(i64::MAX))
}

/// Where `caller` may read the member list of `room_id` from, given `at`.
///
/// A joined caller reads now, or at `at`. A former member, one who left or
/// was banned after having joined, reads as of that leave: `at` can only
/// move the position earlier. Anyone else is refused.
async fn read_source(
    state: &AppState,
    caller: &MatrixUser,
    room_id: &str,
    at: Option<&str>,
) -> Result<Source, MatrixError> {
    let at = at.map(parse_at).transpose()?;
    let user_id = caller.user_id.as_str();
    let row = matrix_room_state::membership_of(&state.db, room_id, user_id)
        .await?
        .ok_or_else(not_in_room)?;
    if row.membership == "join" {
        return Ok(at.map_or(Source::Current, Source::At));
    }
    let left = matches!(row.membership.as_str(), "leave" | "ban");
    if left && matrix_room_state::ever_joined(&state.db, room_id, user_id).await? {
        let left_at = row.stream_ordering;
        return Ok(Source::At(at.map_or(left_at, |pos| pos.min(left_at))));
    }
    Err(not_in_room())
}

/// The IDs of the member events of the room's state at stream position `position`.
///
/// The state is that after the room's last event at or before `position`,
/// which `caller` must be allowed to see.
async fn member_ids_at(
    state: &AppState,
    caller: &MatrixUser,
    room_id: &str,
    position: i64,
) -> Result<Vec<String>, MatrixError> {
    let last = matrix_event::last_at_or_before(&state.db, room_id, position)
        .await?
        .ok_or_else(|| MatrixError::not_found("No event in the room at or before that token"))?;
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let visible =
        visibility::filter_for_user(&mut conn, caller.user_id.as_str(), vec![last.clone()]).await?;
    if visible.is_empty() {
        return Err(MatrixError::forbidden(NOT_VISIBLE_MESSAGE));
    }
    let members = member_ids_after(&mut conn, &last.event_id).await?;
    if !members.is_empty() {
        return Ok(members);
    }
    // The point precedes every membership (a token at the start of the room,
    // such as the `prev_batch` of a timeline that begins with the create
    // event): answer with the room's founding membership, not an empty room.
    match matrix_event::first_of_kind(&mut *conn, room_id, MEMBER_TYPE).await? {
        Some(first) => member_ids_after(&mut conn, &first.event_id).await,
        None => Ok(members),
    }
}

/// The IDs of the member events in the room state after the event `event_id`.
async fn member_ids_after(
    conn: &mut PgConnection,
    event_id: &str,
) -> Result<Vec<String>, MatrixError> {
    let room_state = matrix_state_group::state_for_event(conn, event_id, StateAt::After)
        .await?
        .ok_or_else(|| AppError::Internal(format!("event {event_id} has no recorded state")))?;
    Ok(room_state
        .into_iter()
        .filter(|((kind, _), _)| *kind == StateEventType::RoomMember)
        .map(|(_, member_id)| member_id.to_string())
        .collect())
}

/// The IDs of the member events to list from `source`.
async fn member_ids(
    state: &AppState,
    caller: &MatrixUser,
    room_id: &str,
    source: Source,
) -> Result<Vec<String>, MatrixError> {
    match source {
        Source::Current => Ok(matrix_room_state::all_members(&state.db, room_id)
            .await?
            .into_iter()
            .map(|member| member.event_id)
            .collect()),
        Source::At(position) => member_ids_at(state, caller, room_id, position).await,
    }
}

/// Whether the member `event` passes the `membership` and `not_membership` filters.
fn passes_filters(event: &MatrixEvent, query: &MembersQuery) -> bool {
    let membership = event
        .json
        .pointer("/content/membership")
        .and_then(Value::as_str);
    let included = query
        .membership
        .as_deref()
        .is_none_or(|wanted| membership == Some(wanted));
    let excluded = query
        .not_membership
        .as_deref()
        .is_some_and(|unwanted| membership == Some(unwanted));
    included && !excluded
}

/// The PDU of a stored event.
fn pdu_of(event: &MatrixEvent) -> Result<CanonicalJsonObject, AppError> {
    signing::to_canonical_object(&event.json)
        .map_err(|err| AppError::Internal(format!("event {} is not a PDU: {err}", event.event_id)))
}

/// The version of the room `room_id`.
pub(in crate::matrix::client) async fn room_version_of(
    state: &AppState,
    room_id: &str,
) -> Result<SupportedRoomVersion, MatrixError> {
    let raw = matrix_room_state::room_version(&state.db, room_id)
        .await?
        .ok_or_else(|| AppError::Internal(format!("room {room_id} has no stored version")))?;
    let version = SupportedRoomVersion::parse(&raw).map_err(|err| {
        AppError::Internal(format!("room {room_id} has an unusable version: {err}"))
    })?;
    Ok(version)
}

/// What serializing events reads besides the events: the batched lookups.
struct Lookups {
    /// The replaced events and the caller's membership at each event.
    around: StateContext,
    /// The redaction events of the redacted events, by event ID.
    redactions: HashMap<String, MatrixEvent>,
    /// The transaction ids of the events the caller's device sent, by event ID.
    transactions: HashMap<String, String>,
}

/// The client form of the stored member `events`, each with its redaction if it has one.
///
/// Reads the redactions, the replaced member events and the caller's
/// membership at each event in one batch, not per event. No event carries
/// `unsigned.transaction_id`; see [`timeline_events`] for that.
pub(in crate::matrix::client) async fn client_events(
    state: &AppState,
    caller: &MatrixUser,
    events: &[MatrixEvent],
    room_version: SupportedRoomVersion,
    now_ms: i64,
) -> Result<Vec<Value>, MatrixError> {
    let at = (room_version, now_ms);
    serialize(state, caller, events, at, HashMap::new()).await
}

/// [`client_events`] for a timeline: what the caller's device sent has its `transaction_id`.
///
/// The transactions are read in one query for all of `events`.
pub(in crate::matrix::client) async fn timeline_events(
    state: &AppState,
    caller: &MatrixUser,
    events: &[MatrixEvent],
    room_version: SupportedRoomVersion,
    now_ms: i64,
) -> Result<Vec<Value>, MatrixError> {
    let ids: Vec<String> = events.iter().map(|event| event.event_id.clone()).collect();
    let user_id = caller.user_id.as_str();
    let transactions =
        matrix_event_txn::txn_id_for(&state.db, user_id, caller.device_key(), &ids).await?;
    let at = (room_version, now_ms);
    serialize(state, caller, events, at, transactions).await
}

/// The client form of `events` for `caller`, adding the `transactions` given.
async fn serialize(
    state: &AppState,
    caller: &MatrixUser,
    events: &[MatrixEvent],
    at: (SupportedRoomVersion, i64),
    transactions: HashMap<String, String>,
) -> Result<Vec<Value>, MatrixError> {
    let redaction_ids: Vec<String> = events
        .iter()
        .filter_map(|event| event.redacted_by.clone())
        .collect::<BTreeSet<String>>()
        .into_iter()
        .collect();
    let redactions: HashMap<String, MatrixEvent> = if redaction_ids.is_empty() {
        HashMap::new()
    } else {
        matrix_event::get_many(&state.db, &redaction_ids)
            .await?
            .into_iter()
            .map(|stored| (stored.event_id.clone(), stored))
            .collect()
    };
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let around = StateContext::load(&mut conn, Some(caller.user_id.as_str()), events).await?;
    let lookups = Lookups {
        around,
        redactions,
        transactions,
    };
    let mut rendered = Vec::with_capacity(events.len());
    for event in events {
        rendered.push(client_event(&lookups, event, at, caller)?);
    }
    Ok(rendered)
}

/// The client form of the stored `event`, given the batched lookups.
fn client_event(
    lookups: &Lookups,
    event: &MatrixEvent,
    (room_version, now_ms): (SupportedRoomVersion, i64),
    caller: &MatrixUser,
) -> Result<Value, MatrixError> {
    let pdu = pdu_of(event)?;
    let redaction = event
        .redacted_by
        .as_ref()
        .and_then(|id| lookups.redactions.get(id));
    let redaction_pdu = redaction.map(pdu_of).transpose()?;
    let previous = lookups.around.previous(&event.event_id);
    let previous_pdu = previous.map(pdu_of).transpose()?;
    let ctx = SerializeContext {
        event_id: &event.event_id,
        room_id: &event.room_id,
        room_version,
        now_ms,
        requesting_device: Some(caller.device_key()),
        transaction: lookups
            .transactions
            .get(&event.event_id)
            .map(|txn_id| StoredTransaction {
                device_id: caller.device_key(),
                txn_id,
            }),
        previous_state: previous
            .zip(previous_pdu.as_ref())
            .map(|(stored, raw)| EventRef {
                event_id: &stored.event_id,
                pdu: raw,
            }),
        membership: lookups.around.membership(&event.event_id),
        redaction: redaction
            .zip(redaction_pdu.as_ref())
            .map(|(stored, raw)| EventRef {
                event_id: &stored.event_id,
                pdu: raw,
            }),
        bundled_aggregations: None,
    };
    Ok(to_client_event(&pdu, ctx))
}

/// `GET /v3/rooms/{roomId}/members`: the room's member events.
async fn members(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    query: Result<Query<MembersQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let source = read_source(&state, &caller, &room_id, query.at.as_deref()).await?;
    let _complete = wait_for_resync(&state, caller.user_id.as_str(), &room_id, MEMBERS_WAIT).await;
    let ids = member_ids(&state, &caller, &room_id, source).await?;
    let stored = matrix_event::get_many(&state.db, &ids).await?;
    let version = room_version_of(&state, &room_id).await?;
    let now_ms = Utc::now().timestamp_millis();
    let wanted: Vec<MatrixEvent> = stored
        .into_iter()
        .filter(|event| passes_filters(event, &query))
        .collect();
    let chunk = client_events(&state, &caller, &wanted, version, now_ms).await?;
    Ok(Json(json!({ "chunk": chunk })))
}

/// `GET /v3/rooms/{roomId}/joined_members`: the joined users and their profiles.
async fn joined_members(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    if !matrix_room_state::is_joined(&state.db, &room_id, caller.user_id.as_str()).await? {
        return Err(not_in_room());
    }
    let _complete = wait_for_resync(&state, caller.user_id.as_str(), &room_id, MEMBERS_WAIT).await;
    let joined: Map<String, Value> = matrix_room_state::members(&state.db, &room_id, "join")
        .await?
        .into_iter()
        .map(|member| {
            let profile = json!({
                "display_name": member.display_name,
                "avatar_url": member.avatar_url,
            });
            (member.user_id, profile)
        })
        .collect();
    Ok(Json(json!({ "joined": joined })))
}
