//! Client API event relation endpoints.
//!
//! Holds `GET /v1/rooms/{roomId}/relations/{eventId}[/{relType}[/{eventType}]]`
//! (client-server spec, "Forming relationships between events"), and, in the
//! `threads` module, the thread listing `GET /v1/rooms/{roomId}/threads`.
//!
//! The endpoint lists the events that relate to a parent event, from the
//! index the persist pipeline keeps in `matrix_event_relations`. The parent
//! must be one the caller may read; otherwise the answer is 404 `M_NOT_FOUND`,
//! as for `/event`. The children are the visible ones: an event hidden by
//! history visibility is skipped, not counted. They come newest first
//! (`dir=b`, the default) or oldest first (`dir=f`), `limit` at a time
//! (default 5, at most 50). `next_batch`, absent
//! when nothing is left, and `from` (as `prev_batch`) are `/messages`-style
//! tokens; a `/sync` token is read as the position of the last event at or
//! before it. With `recurse=true` the children of children are listed too, up
//! to 3 relations deep. An edit of a redacted parent is never
//! listed, as it would leak the parent's content.

use std::collections::HashSet;

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    routing::get,
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Map, Value};
use sqlx::PgConnection;

use super::messages::visible_event;
use crate::{
    error::{AppError, AppResult},
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::{
            render::{Requester, render_events_for},
            visibility::filter_for_user,
        },
        sync::token::{StreamToken, TopologicalToken},
    },
    models::{
        matrix_event::{self, Direction, MatrixEvent, TimelinePosition},
        matrix_event_relation::{self, ChildrenQuery},
    },
    state::AppState,
};

mod threads;

#[cfg(test)]
mod tests;

/// The page size when the request names none.
const DEFAULT_LIMIT: usize = 5;
/// The most events one page returns.
const MAX_LIMIT: usize = 50;
/// How many relations deep `recurse=true` looks.
const MAX_DEPTH: i32 = 3;
/// How many rows one database read fetches while looking for visible children.
const BATCH: usize = 100;
/// The most database reads one page makes.
const MAX_BATCHES: usize = 5;
/// The message of the 404 for a parent the caller cannot read.
const EVENT_NOT_FOUND: &str = "Event not found.";

/// Before every event: the start of a walk that has nothing behind it.
///
/// It stays clear of the extremes so the query can negate it.
const BEGINNING: TimelinePosition = TimelinePosition {
    topological_ordering: -1,
    stream_ordering: i64::MIN.saturating_add(1),
};

/// The relations area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/rooms/{room_id}/relations/{event_id}", get(by_parent))
        .route(
            "/v1/rooms/{room_id}/relations/{event_id}/{rel_type}",
            get(by_rel_type),
        )
        .route(
            "/v1/rooms/{room_id}/relations/{event_id}/{rel_type}/{event_type}",
            get(by_event_type),
        )
        .route("/v1/rooms/{room_id}/threads", get(threads::list))
}

/// The query string of the relations endpoints.
#[derive(Debug, Default, Deserialize)]
struct RelationsQuery {
    /// The token to start at; the newest (or oldest) child without one.
    from: Option<String>,
    /// The token to stop at.
    to: Option<String>,
    /// The most events to return.
    limit: Option<i64>,
    /// `b` for newest first (the default), `f` for oldest first.
    dir: Option<String>,
    /// Whether to include the relations of relations.
    recurse: Option<bool>,
}

/// What a request names in its path.
struct Target {
    /// The room of the parent.
    room_id: String,
    /// The parent event.
    event_id: String,
    /// Only children related by this type.
    rel_type: Option<String>,
    /// Only children of this event type.
    event_type: Option<String>,
}

/// One page of children, before it is written as JSON.
struct Page {
    /// The children, in the order of the walk.
    events: Vec<MatrixEvent>,
    /// Where the next page starts; `None` when nothing is left.
    next: Option<TimelinePosition>,
}

/// `GET /v1/rooms/{roomId}/relations/{eventId}`: every child of the event.
async fn by_parent(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, event_id)): Path<(String, String)>,
    query: Result<Query<RelationsQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let target = Target {
        room_id,
        event_id,
        rel_type: None,
        event_type: None,
    };
    answer(&state, &caller, &target, query).await
}

/// `GET /v1/rooms/{roomId}/relations/{eventId}/{relType}`: the children of one relation type.
async fn by_rel_type(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, event_id, rel_type)): Path<(String, String, String)>,
    query: Result<Query<RelationsQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let target = Target {
        room_id,
        event_id,
        rel_type: Some(rel_type),
        event_type: None,
    };
    answer(&state, &caller, &target, query).await
}

/// `GET /v1/rooms/{roomId}/relations/{eventId}/{relType}/{eventType}`: the children of one type.
async fn by_event_type(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path((room_id, event_id, rel_type, event_type)): Path<(String, String, String, String)>,
    query: Result<Query<RelationsQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let target = Target {
        room_id,
        event_id,
        rel_type: Some(rel_type),
        event_type: Some(event_type),
    };
    answer(&state, &caller, &target, query).await
}

/// The current time in milliseconds since the epoch.
fn now_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// The direction `dir` names; backwards when absent.
fn parse_direction(dir: Option<&str>) -> Result<Direction, MatrixError> {
    match dir {
        None | Some("b") => Ok(Direction::Backwards),
        Some("f") => Ok(Direction::Forwards),
        Some(other) => Err(MatrixError::invalid_param(&format!(
            "Unknown dir '{other}'; use 'b' or 'f'"
        ))),
    }
}

/// The page size: `limit`, else [`DEFAULT_LIMIT`], at most [`MAX_LIMIT`].
fn page_limit(requested: Option<i64>) -> Result<usize, MatrixError> {
    let Some(wanted) = requested else {
        return Ok(DEFAULT_LIMIT);
    };
    usize::try_from(wanted)
        .map(|count| count.min(MAX_LIMIT))
        .map_err(|_err| MatrixError::invalid_param("limit must not be negative"))
}

/// The position a `/messages` token names.
fn position_of_token(token: TopologicalToken) -> TimelinePosition {
    TimelinePosition {
        topological_ordering: i64::try_from(token.topological).unwrap_or(i64::MAX),
        stream_ordering: i64::try_from(token.stream).unwrap_or(i64::MAX),
    }
}

/// The token for a position.
fn token_of(position: TimelinePosition) -> TopologicalToken {
    TopologicalToken {
        topological: u64::try_from(position.topological_ordering).unwrap_or(0),
        stream: u64::try_from(position.stream_ordering).unwrap_or(0),
    }
}

/// The position of a stored event.
const fn position_of_event(event: &MatrixEvent) -> TimelinePosition {
    TimelinePosition {
        topological_ordering: event.topological_ordering,
        stream_ordering: event.stream_ordering,
    }
}

/// The position `text` names in the room.
///
/// A `/messages` token names its own position. A sync token names the last
/// event at or before its rooms position: with `after_last` the position
/// just after that event, otherwise its own.
async fn resolve(
    conn: &mut PgConnection,
    room_id: &str,
    text: &str,
    after_last: bool,
) -> Result<TimelinePosition, MatrixError> {
    if text.starts_with('t') {
        return Ok(position_of_token(text.parse::<TopologicalToken>()?));
    }
    let stream = text.parse::<StreamToken>()?;
    let at = i64::try_from(stream.rooms).unwrap_or(i64::MAX);
    let last = matrix_event::last_at_or_before(&mut *conn, room_id, at).await?;
    Ok(last.as_ref().map_or(BEGINNING, |event| {
        let position = position_of_event(event);
        if after_last {
            TimelinePosition {
                stream_ordering: position.stream_ordering.saturating_add(1),
                ..position
            }
        } else {
            position
        }
    }))
}

/// The IDs of the events of `rows` that `user_id` may see.
async fn visible_ids(
    conn: &mut PgConnection,
    user_id: &str,
    rows: &[MatrixEvent],
) -> AppResult<HashSet<String>> {
    let visible = filter_for_user(conn, user_id, rows.to_vec()).await?;
    Ok(visible.into_iter().map(|event| event.event_id).collect())
}

/// What [`take`] did with one batch.
struct Taken {
    /// The position of the last row looked at.
    last: Option<TimelinePosition>,
    /// Whether the page is full.
    full: bool,
    /// Whether rows of the batch were left unlooked at.
    rest: bool,
}

/// Moves the rows of one batch that are `allowed` into `kept`, until it holds `limit`.
fn take(
    kept: &mut Vec<MatrixEvent>,
    rows: Vec<MatrixEvent>,
    allowed: &HashSet<String>,
    limit: usize,
) -> Taken {
    let total = rows.len();
    let mut taken = Taken {
        last: None,
        full: false,
        rest: false,
    };
    for (index, row) in rows.into_iter().enumerate() {
        taken.last = Some(position_of_event(&row));
        if allowed.contains(&row.event_id) {
            kept.push(row);
        }
        if kept.len() >= limit {
            taken.full = true;
            taken.rest = index.saturating_add(1) < total;
            break;
        }
    }
    taken
}

/// Walks the children from `base.from` until `limit` visible ones are kept or they run out.
///
/// Hidden children are skipped without counting. After [`MAX_BATCHES`] reads
/// the walk stops where it is, so the page may be short but its `next` is
/// still right.
async fn collect(
    conn: &mut PgConnection,
    user_id: &str,
    base: ChildrenQuery<'_>,
    limit: usize,
) -> AppResult<Page> {
    let mut kept: Vec<MatrixEvent> = Vec::new();
    let mut from = base.from;
    for _ in 0..MAX_BATCHES {
        let query = ChildrenQuery {
            from,
            limit: i64::try_from(BATCH.saturating_add(1)).unwrap_or(i64::MAX),
            ..base
        };
        let mut rows = matrix_event_relation::children(&mut *conn, &query).await?;
        let has_more = rows.len() > BATCH;
        rows.truncate(BATCH);
        let allowed = visible_ids(conn, user_id, &rows).await?;
        let taken = take(&mut kept, rows, &allowed, limit);
        from = taken.last.or(from);
        if taken.full || !has_more {
            let more = has_more || taken.rest;
            return Ok(Page {
                events: kept,
                next: from.filter(|_position| more && taken.full),
            });
        }
    }
    Ok(Page {
        events: kept,
        next: from,
    })
}

/// The JSON body of a page.
fn body_of(
    chunk: Vec<Value>,
    next: Option<TimelinePosition>,
    prev: Option<String>,
    depth: Option<i32>,
) -> Value {
    let mut body = Map::new();
    drop(body.insert("chunk".to_owned(), Value::Array(chunk)));
    if let Some(position) = next {
        let token = token_of(position).to_string();
        drop(body.insert("next_batch".to_owned(), Value::String(token)));
    }
    if let Some(token) = prev {
        drop(body.insert("prev_batch".to_owned(), Value::String(token)));
    }
    if let Some(levels) = depth {
        drop(body.insert("recursion_depth".to_owned(), Value::from(levels)));
    }
    Value::Object(body)
}

/// Answers a request for the children of `target`.
async fn answer(
    state: &AppState,
    caller: &MatrixUser,
    target: &Target,
    query: Result<Query<RelationsQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let direction = parse_direction(query.dir.as_deref())?;
    let limit = page_limit(query.limit)?;
    let user_id = caller.user_id.as_str();
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let parent = visible_event(&mut conn, user_id, &target.room_id, &target.event_id)
        .await?
        .ok_or_else(|| MatrixError::not_found(EVENT_NOT_FOUND))?;
    let from = match query.from.as_deref() {
        Some(text) => {
            let after_last = direction == Direction::Backwards;
            Some(resolve(&mut conn, &target.room_id, text, after_last).await?)
        }
        None => None,
    };
    let to = match query.to.as_deref() {
        Some(text) => Some(resolve(&mut conn, &target.room_id, text, false).await?),
        None => None,
    };
    let max_depth = if query.recurse == Some(true) {
        MAX_DEPTH
    } else {
        1
    };
    let base = ChildrenQuery {
        room_id: &target.room_id,
        parent_id: &target.event_id,
        rel_type: target.rel_type.as_deref(),
        event_type: target.event_type.as_deref(),
        max_depth,
        include_edits: parent.redacted_by.is_none(),
        direction,
        from,
        to,
        limit: 0,
    };
    let page = if limit == 0 {
        Page {
            events: Vec::new(),
            next: None,
        }
    } else {
        collect(&mut conn, user_id, base, limit).await?
    };
    let requester = Requester {
        user_id: caller.user_id.as_str(),
        device_id: caller.device_id.as_str(),
    };
    let chunk = render_events_for(&mut conn, requester, &page.events, now_ms()).await?;
    let depth = query.recurse.map(|_flag| max_depth);
    Ok(Json(body_of(chunk, page.next, query.from, depth)))
}
