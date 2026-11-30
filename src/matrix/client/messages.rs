//! Client API room history endpoints.
//!
//! Holds `GET /v3/rooms/{roomId}/messages`,
//! `GET /v3/rooms/{roomId}/event/{eventId}`,
//! `GET /v3/rooms/{roomId}/context/{eventId}` and
//! `GET /v1/rooms/{roomId}/timestamp_to_event` (client-server spec, "Getting
//! events for a room").
//!
//! `/messages` pages through a room's history in the order of `dir`, from the
//! `from` token (a sync token or an earlier `end`; the end or start of the
//! room without one). The event filter and the room's history visibility
//! decide which events are returned; see the `page` module for the walk. The
//! answer is the `chunk`, the `start` and `end` tokens (no `end` once history
//! runs out in that direction) and, when the filter loads members lazily, the
//! member events of the chunk's senders as `state`. A caller who is not, and
//! never was, joined gets 403 `M_FORBIDDEN`. A backwards page that runs out of
//! local history asks the room's other servers for older events
//! ([`maybe_backfill`]), waiting at most 10 seconds, and goes on with what
//! arrived.
//!
//! Every event the other endpoints return passes the room's history
//! visibility for the caller ([`filter_for_user`]). An event that is missing,
//! belongs to another room, was rejected or soft-failed, or is hidden from the
//! caller is the same 404 `M_NOT_FOUND`, so the existence of hidden events is
//! not leaked.
//!
//! `timestamp_to_event` answers with the visible event nearest to `ts` by
//! `origin_server_ts` at or after it (`dir=f`) or at or before it (`dir=b`).
//! Asking remote servers is not done: an event this server does not hold is a
//! 404.

mod context;
mod lazy;
mod page;
mod scan;
#[cfg(test)]
pub(in crate::matrix::client) mod tests;

use std::{collections::BTreeMap, time::Duration};

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    routing::get,
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::PgConnection;
use tokio::time::timeout;
use tracing::{debug, warn};

use self::{
    page::{Page, Request},
    scan::Walk,
};
use crate::{
    error::{AppError, AppResult},
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::{
            render::{Requester, render_events_for},
            visibility::filter_for_user,
        },
        federation::backfill::backfill_room,
        filter::{EventFilter, Filter, MAX_LIMIT, RoomFilter},
        ignored_users::{hides_event, ignored_users},
        sync::token::TopologicalToken,
    },
    models::{
        matrix_event::{self, Direction, MatrixEvent},
        matrix_room_state,
        matrix_timeline::{Order, Position},
    },
    state::AppState,
};

/// The message of the 404 for an event the caller cannot read.
const EVENT_NOT_FOUND: &str = "Event not found.";
/// The message of the 404 when no visible event is near the timestamp.
const NO_EVENT_FOR_TIMESTAMP: &str = "Unable to find event from the given timestamp";
/// The message of the 403 for a caller who is not in the room.
const NOT_IN_ROOM_MESSAGE: &str = "You aren't a member of the room";
/// The first character of an inline filter, which tells it apart from an id.
const INLINE_START: char = '{';
/// How long `/messages` waits for a backfill before it answers with what it has.
const BACKFILL_WAIT: Duration = Duration::from_secs(10);

/// The history area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/rooms/{room_id}/messages", get(messages))
        .route("/v3/rooms/{room_id}/event/{event_id}", get(get_event))
        .route(
            "/v3/rooms/{room_id}/context/{event_id}",
            get(context::context),
        )
        .route(
            "/v1/rooms/{room_id}/timestamp_to_event",
            get(timestamp_to_event),
        )
}

/// The current time in milliseconds since the epoch.
fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// The 404 for an event the caller cannot read, whatever the reason.
fn event_not_found() -> MatrixError {
    MatrixError::not_found(EVENT_NOT_FOUND)
}

/// A pooled connection, its failure as an [`AppError`].
async fn connection(state: &AppState) -> AppResult<sqlx::pool::PoolConnection<sqlx::Postgres>> {
    state.db.acquire().await.map_err(AppError::from)
}

/// The event `event_id` of `room_id` if it is stored there and `user_id` may see it.
///
/// An outlier, a rejected event and a soft-failed one are not shown to clients.
///
/// # Errors
///
/// [`AppError::Internal`] when a stored state references an invalid event ID;
/// any database failure arrives as [`AppError::Database`].
pub async fn visible_event(
    conn: &mut PgConnection,
    user_id: &str,
    room_id: &str,
    event_id: &str,
) -> AppResult<Option<MatrixEvent>> {
    let stored = matrix_event::get(&mut *conn, event_id)
        .await?
        .filter(|event| {
            event.room_id == room_id
                && !event.outlier
                && !event.soft_failed
                && event.rejected_reason.is_none()
        });
    let Some(event) = stored else {
        return Ok(None);
    };
    let seen = filter_for_user(conn, user_id, vec![event]).await?;
    Ok(seen.into_iter().next())
}

/// `GET /v3/rooms/{roomId}/event/{eventId}`: one event the caller may see.
async fn get_event(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, event_id)): Path<(String, String)>,
) -> Result<Json<Value>, MatrixError> {
    let user_id = caller.user_id.as_str();
    let mut conn = connection(&state).await?;
    let ignored = ignored_users(&mut *conn, user_id).await?;
    let event = visible_event(&mut conn, user_id, &room_id, &event_id)
        .await?
        .filter(|event| !hides_event(&ignored, user_id, event))
        .ok_or_else(event_not_found)?;
    let requester = Requester {
        user_id: caller.user_id.as_str(),
        device_id: caller.device_id.as_str(),
    };
    let rendered = render_events_for(&mut conn, requester, &[event], now_ms()).await?;
    rendered
        .into_iter()
        .next()
        .map(Json)
        .ok_or_else(event_not_found)
}

/// The value of the query parameter `key`, or `M_MISSING_PARAM`.
fn required<'a>(params: &'a BTreeMap<String, String>, key: &str) -> Result<&'a str, MatrixError> {
    params
        .get(key)
        .map(String::as_str)
        .ok_or_else(|| MatrixError::missing_param(&format!("Missing required parameter {key}")))
}

/// The order `dir` names: `f` is towards newer events, `b` towards older ones.
fn order_of(dir: &str) -> Result<Order, MatrixError> {
    match dir {
        "f" => Ok(Order::TimestampAfter),
        "b" => Ok(Order::TimestampBefore),
        other => Err(MatrixError::invalid_param(&format!(
            "Unknown direction '{other}': expected 'f' or 'b'"
        ))),
    }
}

/// The position just before (`f`) or after (`b`) every event stamped `ts`.
///
/// Reads are strictly beyond a position, so a forward read from here starts
/// with the events stamped `ts`, and a backward read ends with them.
const fn start_of(order: Order, ts: i64) -> Position {
    match order {
        Order::TimestampAfter | Order::TopologicalAfter => Position {
            key: ts.saturating_sub(1),
            stream: i64::MAX,
        },
        Order::TimestampBefore | Order::TopologicalBefore => Position {
            key: ts.saturating_add(1),
            stream: i64::MIN,
        },
    }
}

/// `GET /v1/rooms/{roomId}/timestamp_to_event`: the visible event nearest to `ts`.
async fn timestamp_to_event(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    Query(params): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let raw_ts = required(&params, "ts")?;
    let ts = raw_ts
        .parse::<i64>()
        .map_err(|_err| MatrixError::invalid_param(&format!("ts '{raw_ts}' is not an integer")))?;
    let order = order_of(required(&params, "dir")?)?;
    let mut conn = connection(&state).await?;
    let user_id = caller.user_id.as_str();
    let ignored = ignored_users(&mut *conn, user_id).await?;
    let walk = Walk {
        room_id: &room_id,
        order,
        from: start_of(order, ts),
        want: 1,
        ignored: &ignored,
    };
    let found = scan::collect(&mut conn, user_id, walk, |_event| true).await?;
    let event = found
        .events
        .first()
        .ok_or_else(|| MatrixError::not_found(NO_EVENT_FOR_TIMESTAMP))?;
    Ok(Json(json!({
        "event_id": event.event_id,
        "origin_server_ts": event.origin_server_ts,
    })))
}

/// The query string of `GET /rooms/{roomId}/messages`.
#[derive(Debug, Default, Deserialize)]
struct MessagesQuery {
    /// The token to start at; the room's end or start when absent.
    from: Option<String>,
    /// The token to stop at.
    to: Option<String>,
    /// `b` for newer to older events, `f` for older to newer.
    dir: Option<String>,
    /// The most events to return.
    limit: Option<i64>,
    /// The ID of an uploaded filter, or an inline filter as JSON.
    filter: Option<String>,
}

/// Fetches older events of `room_id` from other servers; true when the room's history may have grown.
///
/// Called when a backwards page has gone through all the room history this
/// server holds, with the token of the oldest position reached. The backfill
/// runs as its own task, so it goes on if the wait runs out: the request waits
/// at most 10 seconds for it and then answers with what it has. A
/// failed backfill is logged and counts as no news.
pub async fn maybe_backfill(
    state: &AppState,
    room_id: &str,
    from_token: &TopologicalToken,
) -> bool {
    if state.matrix.is_none() || !state.config.matrix.federation.get() {
        return false;
    }
    debug!(room_id, %from_token, "local history ended; trying to backfill");
    let task_state = state.clone();
    let task_room = room_id.to_owned();
    let task = tokio::spawn(async move { backfill_room(&task_state, &task_room).await });
    match timeout(BACKFILL_WAIT, task).await {
        Ok(Ok(Ok(outcome))) => outcome.persisted > 0 || outcome.waited,
        Ok(Ok(Err(error))) => {
            warn!(room_id, %error, "backfilling for /messages failed");
            false
        }
        Ok(Err(error)) => {
            warn!(room_id, %error, "the backfill task did not finish");
            false
        }
        Err(_elapsed) => {
            debug!(
                room_id,
                "the backfill is still running; answering without it"
            );
            false
        }
    }
}

/// The direction `dir` names; `M_MISSING_PARAM` when absent and `M_INVALID_PARAM` when unknown.
fn parse_direction(dir: Option<&str>) -> Result<Direction, MatrixError> {
    match dir {
        Some("b") => Ok(Direction::Backwards),
        Some("f") => Ok(Direction::Forwards),
        Some(other) => Err(MatrixError::invalid_param(&format!(
            "Unknown dir '{other}'; use 'b' or 'f'"
        ))),
        None => Err(MatrixError::missing_param("Missing parameter: dir")),
    }
}

/// The page size: the `limit` parameter, else the filter's, at most [`MAX_LIMIT`].
fn page_limit(requested: Option<i64>, filter: &EventFilter) -> Result<usize, MatrixError> {
    let Some(wanted) = requested else {
        return Ok(filter.limit());
    };
    usize::try_from(wanted)
        .map(|count| count.min(MAX_LIMIT))
        .map_err(|_err| MatrixError::invalid_param("limit must not be negative"))
}

/// The filter a request asks for; the default filter when it names none.
///
/// The spec's `filter` of `/messages` is a room event filter, so an inline
/// object is read as one unless it has a `room` key, which makes it a whole
/// filter. An ID names a whole uploaded filter, whose room timeline filter is
/// the one that applies.
async fn resolve_filter(
    state: &AppState,
    caller: &MatrixUser,
    param: Option<&str>,
) -> Result<Filter, MatrixError> {
    let Some(text) = param.filter(|text| !text.is_empty()) else {
        return Ok(Filter::default());
    };
    if !text.starts_with(INLINE_START) {
        return Filter::parse(&state.db, caller.user.id, text).await;
    }
    let value = serde_json::from_str::<Value>(text)
        .map_err(|_err| MatrixError::not_json("Invalid filter JSON"))?;
    if value.get("room").is_some() {
        return Filter::from_value(&value);
    }
    if !value.is_object() {
        return Err(MatrixError::bad_json("A filter must be a JSON object"));
    }
    let timeline = EventFilter::deserialize(&value)
        .map_err(|err| MatrixError::bad_json(&format!("Invalid filter: {err}")))?;
    Ok(Filter {
        room: RoomFilter {
            timeline,
            ..RoomFilter::default()
        },
        ..Filter::default()
    })
}

/// The 403 `M_FORBIDDEN` of a caller who is not in the room.
fn not_in_room() -> MatrixError {
    MatrixError::forbidden(NOT_IN_ROOM_MESSAGE)
}

/// Refuses a caller who is not joined to the room and never was.
///
/// A joined caller may page, and so may one who left or was banned after
/// joining: history visibility then cuts the history at the leave.
pub(in crate::matrix::client) async fn check_access(
    state: &AppState,
    caller: &MatrixUser,
    room_id: &str,
) -> Result<(), MatrixError> {
    let user_id = caller.user_id.as_str();
    let row = matrix_room_state::membership_of(&state.db, room_id, user_id)
        .await?
        .ok_or_else(not_in_room)?;
    let left = matches!(row.membership.as_str(), "leave" | "ban");
    if row.membership == "join"
        || (left && matrix_room_state::ever_joined(&state.db, room_id, user_id).await?)
    {
        return Ok(());
    }
    Err(not_in_room())
}

/// Sets `key` of `map` to `value`.
fn put(map: &mut Map<String, Value>, key: &str, value: Value) {
    drop(map.insert(key.to_owned(), value));
}

/// The JSON body of `page`, with the filter's `event_fields` applied to its events.
fn body_of(page: Page, filter: &Filter) -> Value {
    let project = |events: Vec<Value>| -> Value {
        events
            .into_iter()
            .map(|event| filter.project_event(event))
            .collect()
    };
    let mut body = Map::new();
    put(&mut body, "chunk", project(page.chunk));
    put(&mut body, "start", Value::String(page.start));
    if let Some(end) = page.end {
        put(&mut body, "end", Value::String(end));
    }
    if let Some(members) = page.state {
        put(&mut body, "state", project(members));
    }
    Value::Object(body)
}

/// `GET /v3/rooms/{roomId}/messages`: a page of the room's history.
async fn messages(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    query: Result<Query<MessagesQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let direction = parse_direction(query.dir.as_deref())?;
    check_access(&state, &caller, &room_id).await?;
    let filter = resolve_filter(&state, &caller, query.filter.as_deref()).await?;
    let request = Request {
        room_id: &room_id,
        direction,
        from: query.from.as_deref(),
        to: query.to.as_deref(),
        limit: page_limit(query.limit, &filter.room.timeline)?,
        filter: &filter,
    };
    let page = page::run(&state, &caller, &request).await?;
    Ok(Json(body_of(page, &filter)))
}
