//! `POST /v1/get_missing_events/{roomId}`: the events a server lacks between two points.

use std::collections::HashSet;

use axum::{
    Json,
    extract::{Path, State},
};
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use super::access::require_access;
use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::visibility::filter_for_server,
        federation::{acl, auth::FederationRequest},
    },
    models::matrix_event::{self, MatrixEvent},
    state::AppState,
};

/// The most events one answer holds, whatever the request asks for.
const MAX_LIMIT: usize = 20;

/// The number of events returned when the request names no limit.
const DEFAULT_LIMIT: usize = 10;

/// The prev events of the events in `$1`.
const PREV_IDS_SQL: &str = "SELECT DISTINCT prev_event_id FROM matrix_event_edges
     WHERE event_id = ANY($1::text[])";

/// The body of the request.
#[derive(Debug, Deserialize)]
pub(super) struct MissingRequest {
    /// Events the sender has: the walk does not return them, nor go past them.
    earliest_events: Vec<String>,
    /// Events whose previous events the sender is missing.
    latest_events: Vec<String>,
    /// The most events to return; capped at [`MAX_LIMIT`].
    limit: Option<i64>,
    /// The lowest `depth` an event may have to be returned.
    min_depth: Option<i64>,
}

/// What one walk looks for.
struct Walk<'a> {
    /// The pool to read from.
    db: &'a PgPool,
    /// The room walked; events of other rooms are not followed.
    room_id: &'a str,
    /// The lowest `depth` returned.
    min_depth: i64,
    /// The most events returned.
    limit: usize,
}

/// The events of `ids` that are stored, accepted, in the room and deep enough.
async fn usable(walk: &Walk<'_>, ids: &[String]) -> Result<Vec<MatrixEvent>, MatrixError> {
    let events = matrix_event::get_many(walk.db, ids).await?;
    Ok(events
        .into_iter()
        .filter(|event| {
            event.room_id == walk.room_id
                && event.rejected_reason.is_none()
                && event.depth >= walk.min_depth
        })
        .collect())
}

/// The next layer of the walk: the unseen parents of `front`, nearest first.
///
/// At most `room_left` events are kept. Their IDs join `seen`.
async fn next_layer(
    walk: &Walk<'_>,
    front: &[String],
    seen: &mut HashSet<String>,
    room_left: usize,
) -> Result<Vec<MatrixEvent>, MatrixError> {
    let parents = sqlx::query_scalar::<_, String>(PREV_IDS_SQL)
        .bind(front)
        .fetch_all(walk.db)
        .await
        .map_err(AppError::from)?;
    let fresh: Vec<String> = parents
        .into_iter()
        .filter(|id| seen.insert(id.clone()))
        .collect();
    let mut events = usable(walk, &fresh).await?;
    events.sort_by(|first, second| {
        second
            .depth
            .cmp(&first.depth)
            .then(second.stream_ordering.cmp(&first.stream_ordering))
    });
    events.truncate(room_left);
    Ok(events)
}

/// The events reached by walking `prev_events` back from `latest`, nearest first.
///
/// The walk is breadth-first and stops at `walk.limit` events, at an event
/// of `earliest` (not returned), or below `walk.min_depth`.
async fn walk_back(
    walk: &Walk<'_>,
    earliest: &[String],
    latest: &[String],
) -> Result<Vec<MatrixEvent>, MatrixError> {
    let mut seen: HashSet<String> = earliest.iter().cloned().collect();
    let mut front: Vec<String> = latest
        .iter()
        .filter(|id| !seen.contains(*id))
        .cloned()
        .collect();
    let mut found: Vec<MatrixEvent> = Vec::new();
    while !front.is_empty() && found.len() < walk.limit {
        let room_left = walk.limit.saturating_sub(found.len());
        let layer = next_layer(walk, &front, &mut seen, room_left).await?;
        front = layer.iter().map(|event| event.event_id.clone()).collect();
        found.extend(layer);
    }
    Ok(found)
}

/// `POST /v1/get_missing_events/{roomId}`: up to `limit` events before `latest_events`.
///
/// They are the nearest `limit` ones, answered oldest first and redacted
/// where the server may not see them.
pub(super) async fn get_missing_events(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    request: FederationRequest<MissingRequest>,
) -> Result<Json<Value>, MatrixError> {
    let FederationRequest { origin, body } = request;
    acl::require(&state, &room_id, origin.as_str()).await?;
    require_access(&state.db, origin.as_str(), &room_id).await?;
    let walk = Walk {
        db: &state.db,
        room_id: &room_id,
        min_depth: body.min_depth.unwrap_or(0),
        limit: body
            .limit
            .map_or(DEFAULT_LIMIT, |asked| usize::try_from(asked).unwrap_or(0))
            .min(MAX_LIMIT),
    };
    let mut events = walk_back(&walk, &body.earliest_events, &body.latest_events).await?;
    events.sort_by_key(|event| (event.depth, event.stream_ordering));
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let visible = filter_for_server(&mut conn, origin.as_str(), events).await?;
    let pdus: Vec<Value> = visible.into_iter().map(|event| event.json).collect();
    Ok(Json(json!({ "events": pdus })))
}
