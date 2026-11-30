//! `GET /v1/backfill/{roomId}`: older events of a room, for a server in it.
//!
//! The walk starts at the events named by `v` and follows `prev_events`
//! backwards, collecting at most `limit` events (never more than
//! [`MAX_LIMIT`]), the given ones included. They are answered newest first,
//! each passed through [`filter_for_server`], so what the asking server may not
//! see arrives redacted. Only a server with a joined member in the room may ask.

use std::{cmp::Ordering, collections::HashSet};

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use chrono::Utc;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    error::AppError,
    matrix::{
        error::MatrixError,
        events::visibility::filter_for_server,
        federation::{acl, auth::FederationOrigin},
    },
    models::{
        matrix_event::{self, MatrixEvent},
        matrix_room_state,
    },
    state::AppState,
};

/// The most events one answer holds, whatever the request asks for.
const MAX_LIMIT: usize = 100;

/// The `key=value` pairs of a query string, in order, so `v` may repeat.
type QueryPairs = Vec<(String, String)>;

/// The message of the 403 answered to a server with no member in the room.
const FORBIDDEN_MESSAGE: &str = "The requesting server is not in the room";

/// The prev events of the events in `$1`.
const PREV_IDS_SQL: &str = "SELECT DISTINCT prev_event_id FROM matrix_event_edges
     WHERE event_id = ANY($1::text[])";

/// What the query string asks for.
#[derive(Debug, Eq, PartialEq)]
struct Params {
    /// The events to walk back from.
    from: Vec<String>,
    /// The most events to return, at most [`MAX_LIMIT`].
    limit: usize,
}

impl Params {
    /// The parameters in `pairs`: every `v`, and the `limit`.
    fn parse(pairs: &[(String, String)]) -> Result<Self, MatrixError> {
        let from: Vec<String> = pairs
            .iter()
            .filter(|pair| pair.0 == "v")
            .map(|pair| pair.1.clone())
            .collect();
        if from.is_empty() {
            return Err(MatrixError::missing_param("Missing the v query parameter"));
        }
        let raw = pairs
            .iter()
            .find(|pair| pair.0 == "limit")
            .map(|pair| pair.1.as_str())
            .ok_or_else(|| MatrixError::missing_param("Missing the limit query parameter"))?;
        let limit = raw.parse::<usize>().map_err(|_err| {
            MatrixError::invalid_param("The limit must be a non-negative integer")
        })?;
        Ok(Self {
            from,
            limit: limit.min(MAX_LIMIT),
        })
    }
}

/// Lets `origin` through when it has a joined member in the room.
async fn require_member(db: &PgPool, origin: &str, room_id: &str) -> Result<(), MatrixError> {
    let servers = matrix_room_state::joined_servers(db, room_id).await?;
    if servers.iter().any(|server| server == origin) {
        Ok(())
    } else {
        Err(MatrixError::forbidden(FORBIDDEN_MESSAGE))
    }
}

/// The events of `ids` that are stored in the room and not rejected.
async fn usable(
    db: &PgPool,
    room_id: &str,
    ids: &[String],
) -> Result<Vec<MatrixEvent>, MatrixError> {
    let events = matrix_event::get_many(db, ids).await?;
    Ok(events
        .into_iter()
        .filter(|event| event.room_id == room_id && event.rejected_reason.is_none())
        .collect())
}

/// The prev events of the events `ids`.
async fn parents_of(db: &PgPool, ids: &[String]) -> Result<Vec<String>, MatrixError> {
    let parents = sqlx::query_scalar::<_, String>(PREV_IDS_SQL)
        .bind(ids)
        .fetch_all(db)
        .await
        .map_err(AppError::from)?;
    Ok(parents)
}

/// Orders deeper events first, and the later stored of two equally deep ones.
fn newest_first(first: &MatrixEvent, second: &MatrixEvent) -> Ordering {
    second
        .depth
        .cmp(&first.depth)
        .then(second.stream_ordering.cmp(&first.stream_ordering))
}

/// The events reached by walking `prev_events` back from `starts`, newest first.
///
/// The walk goes one layer of parents at a time and stops once `limit`
/// events are held. An event this server does not hold ends its branch.
async fn walk(
    db: &PgPool,
    room_id: &str,
    starts: &[String],
    limit: usize,
) -> Result<Vec<MatrixEvent>, MatrixError> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut front: Vec<String> = Vec::new();
    for id in starts {
        if seen.insert(id.clone()) {
            front.push(id.clone());
        }
    }
    let mut found: Vec<MatrixEvent> = Vec::new();
    while !front.is_empty() && found.len() < limit {
        let mut layer = usable(db, room_id, &front).await?;
        layer.sort_by(newest_first);
        layer.truncate(limit.saturating_sub(found.len()));
        let ids: Vec<String> = layer.iter().map(|event| event.event_id.clone()).collect();
        front = parents_of(db, &ids)
            .await?
            .into_iter()
            .filter(|id| seen.insert(id.clone()))
            .collect();
        found.extend(layer);
    }
    found.sort_by(newest_first);
    Ok(found)
}

/// `GET /v1/backfill/{roomId}?v=<event_id>&limit=`: up to `limit` events before the given ones.
pub(super) async fn backfill(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    query: Result<Query<QueryPairs>, QueryRejection>,
    FederationOrigin(origin): FederationOrigin,
) -> Result<Json<Value>, MatrixError> {
    acl::require(&state, &room_id, origin.as_str()).await?;
    require_member(&state.db, origin.as_str(), &room_id).await?;
    let Query(pairs) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let params = Params::parse(&pairs)?;
    let events = walk(&state.db, &room_id, &params.from, params.limit).await?;
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let visible = filter_for_server(&mut conn, origin.as_str(), events).await?;
    let pdus: Vec<Value> = visible.into_iter().map(|event| event.json).collect();
    Ok(Json(json!({
        "origin": state.config.matrix.server_name,
        "origin_server_ts": Utc::now().timestamp_millis(),
        "pdus": pdus,
    })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The pairs of a query string.
    fn pairs(items: &[(&str, &str)]) -> Vec<(String, String)> {
        items
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    /// Every `v` is kept, in order, and the limit is read.
    #[test]
    fn every_v_is_kept() {
        let parsed = Params::parse(&pairs(&[("v", "$a"), ("limit", "7"), ("v", "$b")]))
            .expect("the query is valid");
        assert_eq!(
            parsed,
            Params {
                from: vec!["$a".to_owned(), "$b".to_owned()],
                limit: 7,
            },
            "both events and the limit"
        );
    }

    /// The limit is capped at the most an answer holds.
    #[test]
    fn the_limit_is_capped() {
        let parsed =
            Params::parse(&pairs(&[("v", "$a"), ("limit", "5000")])).expect("a valid query");
        assert_eq!(parsed.limit, MAX_LIMIT, "capped");
    }

    /// A missing `v`, a missing limit and a bad limit are each refused.
    #[test]
    fn bad_queries_are_refused() {
        for (query, errcode) in [
            (pairs(&[("limit", "5")]), "M_MISSING_PARAM"),
            (pairs(&[("v", "$a")]), "M_MISSING_PARAM"),
            (pairs(&[("v", "$a"), ("limit", "many")]), "M_INVALID_PARAM"),
            (pairs(&[("v", "$a"), ("limit", "-1")]), "M_INVALID_PARAM"),
        ] {
            let refused = Params::parse(&query).expect_err("the query is refused");
            assert_eq!(
                refused.errcode(),
                errcode,
                "the refusal of {query:?} has the right code"
            );
        }
    }
}
