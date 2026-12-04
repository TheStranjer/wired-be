//! `GET /v3/rooms/{roomId}/context/{eventId}`: an event and the ones around it.
//!
//! The event itself is returned whenever the caller may see it, whatever the
//! filter says. `events_before` (nearest first) and `events_after` (oldest
//! first) are the events around it that the caller may see and the filter
//! keeps; the `limit` is split between them, the smaller half going before.
//! `start` and `end` are [`TopologicalToken`]s at the far end of each side,
//! as Synapse makes them: positions between events, `start` just below the
//! last event looked at before the event (or, with none, `(depth - 1,
//! stream)` of the event) and `end` at the last event looked at after it (or
//! the event itself). `/messages` going backwards from `start` or forwards
//! from `end` continues where this left off; backwards from `end` or forwards
//! from `start` it includes the event.
//!
//! `state` is the room's state after the last event returned. It is the state
//! the caller needs to display those events, so it is not cut down by history
//! visibility; with `lazy_load_members` it holds the members who sent a
//! returned event and no others.
//!
//! The `filter` parameter is a `RoomEventFilter` as inline JSON, or the id of
//! an uploaded filter, of which the timeline filter and the state filter's
//! lazy loading apply.

use std::collections::{BTreeMap, HashSet};

use axum::{
    Json,
    extract::{Path, Query, State},
};
use ruma::events::StateEventType;
use serde_json::{Value, json};
use sqlx::PgConnection;

use super::{
    connection, event_not_found, now_ms, scan,
    scan::{Found, Walk},
    visible_event,
};
use crate::{
    error::AppResult,
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::render::{Requester, render_events_for},
        filter::{DEFAULT_LIMIT, EventFilter, Filter, MAX_LIMIT},
        ignored_users::{hides_event, ignored_users},
        sync::token::TopologicalToken,
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_state_group::{self, StateAt},
        matrix_timeline::{Order, Position},
    },
    state::AppState,
};

/// The first character of an inline filter.
const INLINE_START: char = '{';

/// The events around the one asked for.
#[derive(Debug)]
struct Surroundings {
    /// The event asked for.
    main: MatrixEvent,
    /// The events before it, nearest first.
    before: Found,
    /// The events after it, oldest first.
    after: Found,
}

/// The `limit` parameter: [`DEFAULT_LIMIT`] when absent, at most [`MAX_LIMIT`].
fn limit_of(params: &BTreeMap<String, String>) -> Result<usize, MatrixError> {
    let Some(raw) = params.get("limit") else {
        return Ok(DEFAULT_LIMIT);
    };
    let invalid = || MatrixError::invalid_param(&format!("limit '{raw}' is not a count"));
    let count = raw.parse::<usize>().map_err(|_err| invalid())?;
    Ok(count.min(MAX_LIMIT))
}

/// The event filter and the whole filter the `filter` parameter names.
///
/// The whole filter only carries `event_fields`; for inline JSON it is empty.
async fn filters_of(
    state: &AppState,
    caller: &MatrixUser,
    param: Option<&str>,
) -> Result<(EventFilter, Filter), MatrixError> {
    let Some(text) = param else {
        return Ok((EventFilter::default(), Filter::default()));
    };
    if text.starts_with(INLINE_START) {
        let value = serde_json::from_str::<Value>(text)
            .map_err(|_err| MatrixError::not_json("Invalid filter JSON"))?;
        let events = serde_json::from_value::<EventFilter>(value)
            .map_err(|err| MatrixError::bad_json(&format!("Invalid filter: {err}")))?;
        return Ok((events, Filter::default()));
    }
    let whole = Filter::parse(&state.db, caller.user.id, text).await?;
    let mut events = whole.room.timeline.clone();
    events.lazy_load_members |= whole.room.state.lazy_load_members;
    Ok((events, whole))
}

/// `event` as the client-format JSON an [`EventFilter`] reads.
pub(in crate::matrix::client) fn filter_view(event: &MatrixEvent) -> Value {
    json!({
        "type": event.kind,
        "sender": event.sender,
        "room_id": event.room_id,
        "content": event.json.get("content").cloned().unwrap_or(Value::Null),
    })
}

/// `position` in the topological order, as a `/messages` token.
fn token_at(position: Position) -> String {
    TopologicalToken {
        topological: u64::try_from(position.key).unwrap_or_default(),
        stream: u64::from_ne_bytes(position.stream.to_ne_bytes()),
    }
    .to_string()
}

/// The token for the far end of one side, as Synapse's `_get_events_around_txn` builds it.
///
/// The side before the event starts from `(depth - 1, stream)` of the event
/// and ends just below the last event it looked at, `(depth, stream - 1)`;
/// the side after starts from the event's own position and ends at the last
/// event it looked at. A side that looked at nothing gives its start.
pub(in crate::matrix::client) fn side_token(
    side: &Found,
    order: Order,
    main: &MatrixEvent,
) -> String {
    let at = order.position_of(main);
    let backwards = matches!(order, Order::TopologicalBefore | Order::TimestampBefore);
    let position = match (side.edge, backwards) {
        (Some(edge), true) => Position {
            stream: edge.stream.saturating_sub(1),
            ..edge
        },
        (None, true) => Position {
            key: at.key.saturating_sub(1),
            ..at
        },
        (Some(edge), false) => edge,
        (None, false) => at,
    };
    token_at(position)
}

/// What a context request asks for.
#[derive(Clone, Copy, Debug)]
struct Request<'a> {
    /// The room of the event.
    room_id: &'a str,
    /// The event to centre on.
    event_id: &'a str,
    /// The filter of the events around it.
    filter: &'a EventFilter,
    /// The most events to return around it, both sides together.
    limit: usize,
}

/// The event asked for and the visible, filtered events on either side of it.
async fn surroundings(
    conn: &mut PgConnection,
    caller: &MatrixUser,
    request: Request<'_>,
) -> Result<Surroundings, MatrixError> {
    let Request {
        room_id,
        event_id,
        filter,
        limit,
    } = request;
    let user_id = caller.user_id.as_str();
    let ignored = ignored_users(&mut *conn, user_id).await?;
    let main = visible_event(conn, user_id, room_id, event_id)
        .await?
        .filter(|event| !hides_event(&ignored, user_id, event))
        .ok_or_else(event_not_found)?;
    let accept = |event: &MatrixEvent| filter.matches(&filter_view(event));
    let before_count = limit.div_euclid(2);
    let after_count = limit.saturating_sub(before_count);
    let side = |order: Order, want: usize| Walk {
        room_id,
        order,
        from: order.position_of(&main),
        want,
        ignored: &ignored,
    };
    let before = scan::collect(
        conn,
        user_id,
        side(Order::TopologicalBefore, before_count),
        &accept,
    )
    .await?;
    let after = scan::collect(
        conn,
        user_id,
        side(Order::TopologicalAfter, after_count),
        &accept,
    )
    .await?;
    Ok(Surroundings {
        main,
        before,
        after,
    })
}

/// The state events after the last event returned.
///
/// With `lazy`, a member event is kept only for a user who sent one of the
/// returned events.
async fn state_of(
    conn: &mut PgConnection,
    around: &Surroundings,
    lazy: bool,
) -> AppResult<Vec<MatrixEvent>> {
    let last = around.after.events.last().unwrap_or(&around.main);
    let Some(state) =
        matrix_state_group::state_for_event(&mut *conn, &last.event_id, StateAt::After).await?
    else {
        return Ok(Vec::new());
    };
    let senders: HashSet<&str> = std::iter::once(&around.main)
        .chain(&around.before.events)
        .chain(&around.after.events)
        .map(|event| event.sender.as_str())
        .collect();
    let ids: Vec<String> = state
        .iter()
        .filter(|((kind, state_key), _)| {
            !lazy || *kind != StateEventType::RoomMember || senders.contains(state_key.as_str())
        })
        .map(|(_, event_id)| event_id.to_string())
        .collect();
    matrix_event::get_many(conn, &ids).await
}

/// `events` as client events, trimmed to the filter's `event_fields`.
async fn rendered(
    conn: &mut PgConnection,
    caller: &MatrixUser,
    projection: &Filter,
    events: &[MatrixEvent],
) -> AppResult<Vec<Value>> {
    let requester = Requester {
        user_id: caller.user_id.as_str(),
        device_id: caller.device_key(),
    };
    let views = render_events_for(conn, requester, events, now_ms()).await?;
    Ok(views
        .into_iter()
        .map(|view| projection.project_event(view))
        .collect())
}

/// `GET /v3/rooms/{roomId}/context/{eventId}`.
pub(super) async fn context(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, event_id)): Path<(String, String)>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let limit = limit_of(&params)?;
    let (filter, projection) =
        filters_of(&state, &caller, params.get("filter").map(String::as_str)).await?;
    let mut conn = connection(&state).await?;
    let request = Request {
        room_id: &room_id,
        event_id: &event_id,
        filter: &filter,
        limit,
    };
    let around = surroundings(&mut conn, &caller, request).await?;
    let state_events = state_of(&mut conn, &around, filter.lazy_load_members).await?;
    let everything: Vec<MatrixEvent> = std::iter::once(&around.main)
        .chain(&around.before.events)
        .chain(&around.after.events)
        .chain(&state_events)
        .cloned()
        .collect();
    let mut views = rendered(&mut conn, &caller, &projection, &everything)
        .await?
        .into_iter();
    let main = views.next().unwrap_or(Value::Null);
    let before: Vec<Value> = views.by_ref().take(around.before.events.len()).collect();
    let after: Vec<Value> = views.by_ref().take(around.after.events.len()).collect();
    let state_view: Vec<Value> = views.collect();
    Ok(Json(json!({
        "start": side_token(&around.before, Order::TopologicalBefore, &around.main),
        "end": side_token(&around.after, Order::TopologicalAfter, &around.main),
        "event": main,
        "events_before": before,
        "events_after": after,
        "state": state_view,
    })))
}
