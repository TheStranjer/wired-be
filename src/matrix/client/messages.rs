//! Client API room history endpoints.
//!
//! Holds `GET /v3/rooms/{roomId}/event/{eventId}`,
//! `GET /v3/rooms/{roomId}/context/{eventId}` and
//! `GET /v1/rooms/{roomId}/timestamp_to_event` (client-server spec, "Getting
//! events for a room"). `/messages` is not served yet.
//!
//! Every event these return passes the room's history visibility for the
//! caller ([`filter_for_user`]). An event that is missing, belongs to another
//! room, was rejected or soft-failed, or is hidden from the caller is the same
//! 404 `M_NOT_FOUND`, so the existence of hidden events is not leaked.
//!
//! `timestamp_to_event` answers with the visible event nearest to `ts` by
//! `origin_server_ts` at or after it (`dir=f`) or at or before it (`dir=b`).
//! Asking remote servers is not done: an event this server does not hold is a
//! 404.

mod context;
mod scan;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::get,
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgConnection;

use self::scan::Walk;
use crate::{
    error::{AppError, AppResult},
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        events::{render::render_events, visibility::filter_for_user},
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_timeline::{Order, Position},
    },
    state::AppState,
};

/// The message of the 404 for an event the caller cannot read.
const EVENT_NOT_FOUND: &str = "Event not found.";
/// The message of the 404 when no visible event is near the timestamp.
const NO_EVENT_FOR_TIMESTAMP: &str = "Unable to find event from the given timestamp";

/// The history area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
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
async fn visible_event(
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
    let mut conn = connection(&state).await?;
    let event = visible_event(&mut conn, caller.user_id.as_str(), &room_id, &event_id)
        .await?
        .ok_or_else(event_not_found)?;
    let rendered = render_events(
        &mut conn,
        Some(caller.device_id.as_str()),
        &[event],
        now_ms(),
    )
    .await?;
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
    let walk = Walk {
        room_id: &room_id,
        order,
        from: start_of(order, ts),
        want: 1,
    };
    let mut conn = connection(&state).await?;
    let found = scan::collect(&mut conn, caller.user_id.as_str(), walk, |_event| true).await?;
    let event = found
        .events
        .first()
        .ok_or_else(|| MatrixError::not_found(NO_EVENT_FOR_TIMESTAMP))?;
    Ok(Json(json!({
        "event_id": event.event_id,
        "origin_server_ts": event.origin_server_ts,
    })))
}
