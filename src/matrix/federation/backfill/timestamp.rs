//! `GET /v1/timestamp_to_event/{roomId}`: the event nearest a timestamp, for a server that may read the room.
//!
//! The room's timeline is walked from `ts` in the direction of `dir` (`f` to
//! newer events, `b` to older ones) by `origin_server_ts`, and the first event
//! the asking server may see, by history visibility, is named. An event the
//! server would only get redacted is skipped. The event itself is not sent;
//! the server fetches it with `/event`.

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    error::AppResult,
    matrix::{
        error::MatrixError,
        events::visibility::server_visible_ids,
        federation::{acl, auth::FederationOrigin, events::access::require_access},
        timestamp_query::{Lookup, RawQuery},
    },
    models::{
        matrix_event::MatrixEvent,
        matrix_timeline::{self, Order},
    },
    state::AppState,
};

/// How many events one read of the timeline fetches.
const BATCH: i64 = 100;

/// [`BATCH`] as a length, to tell a short, last page from a full one.
const BATCH_LEN: usize = 100;

/// The most events a lookup looks at before it gives up.
const SCAN_CAP: usize = 10_000;

/// The message of the 404 when no event the server may see is near the timestamp.
const NO_EVENT: &str = "Unable to find event from the given timestamp";

/// The event of `room_id` nearest `lookup` that `origin` may see intact.
async fn nearest_for_server(
    db: &PgPool,
    room_id: &str,
    origin: &str,
    lookup: Lookup,
) -> AppResult<Option<MatrixEvent>> {
    let order = Order::by_timestamp(lookup.direction);
    let mut cursor = order.start_at(lookup.ts);
    let mut looked_at = 0_usize;
    let mut conn = db.acquire().await?;
    while looked_at < SCAN_CAP {
        let page = matrix_timeline::page(&mut *conn, room_id, order, cursor, BATCH).await?;
        let seen = server_visible_ids(&mut conn, origin, &page).await?;
        let last_page = page.len() < BATCH_LEN;
        looked_at = looked_at.saturating_add(page.len());
        if let Some(last) = page.last() {
            cursor = order.position_of(last);
        }
        if let Some(found) = page
            .into_iter()
            .find(|event| seen.contains(&event.event_id))
        {
            return Ok(Some(found));
        }
        if last_page {
            break;
        }
    }
    Ok(None)
}

/// `GET /v1/timestamp_to_event/{roomId}?ts=&dir=`: the ID and timestamp of the nearest event.
pub(super) async fn timestamp_to_event(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    query: Result<Query<RawQuery>, QueryRejection>,
    FederationOrigin(origin): FederationOrigin,
) -> Result<Json<Value>, MatrixError> {
    acl::require(&state, &room_id, origin.as_str()).await?;
    require_access(&state.db, origin.as_str(), &room_id).await?;
    let Query(raw) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let lookup = raw.parse()?;
    let event = nearest_for_server(&state.db, &room_id, origin.as_str(), lookup)
        .await?
        .ok_or_else(|| MatrixError::not_found(NO_EVENT))?;
    Ok(Json(json!({
        "event_id": event.event_id,
        "origin_server_ts": event.origin_server_ts,
    })))
}
