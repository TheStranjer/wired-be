//! `GET /v1/rooms/{roomId}/threads`: the thread roots of a room.
//!
//! Lists the events that have `m.thread` replies, ordered by their newest
//! reply, newest first, from the index in `matrix_event_relations`. One query
//! groups the replies by root; the roots the caller may not read are skipped
//! without counting, as in the relations endpoint. `include=participated`
//! keeps the threads the caller started or replied to. `next_batch` is an
//! opaque token holding the newest-reply stream ordering and the root ID of
//! the last thread listed; it is absent when nothing is left. As for
//! `/messages`, a caller who is not, and never was, joined gets 403
//! `M_FORBIDDEN`.

use std::collections::HashSet;

use axum::{
    Json,
    extract::{Path, Query, State, rejection::QueryRejection},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::{Map, Value};
use sqlx::PgConnection;

use super::{BATCH, MAX_BATCHES, now_ms, visible_ids};
use crate::{
    error::{AppError, AppResult},
    matrix::{
        auth::MatrixUser,
        client::messages::check_access,
        error::MatrixError,
        events::render::{Requester, render_events_for},
    },
    models::{
        matrix_event::MatrixEvent,
        matrix_event_relation::{self, ThreadCursor, ThreadRoot, ThreadsQuery},
    },
    state::AppState,
};

/// The page size when the request names none.
const DEFAULT_LIMIT: usize = 10;
/// The most threads one page returns.
const MAX_LIMIT: usize = 50;
/// The `include` value for every thread of the room.
const INCLUDE_ALL: &str = "all";
/// The `include` value for the threads the caller took part in.
const INCLUDE_PARTICIPATED: &str = "participated";

/// The query string of the endpoint.
#[derive(Debug, Default, Deserialize)]
pub(super) struct ThreadsParams {
    /// `all` (the default) or `participated`.
    include: Option<String>,
    /// The most threads to return.
    limit: Option<i64>,
    /// The `next_batch` of an earlier answer.
    from: Option<String>,
}

/// One page of thread roots, before it is written as JSON.
struct Page {
    /// The roots, newest reply first.
    roots: Vec<ThreadRoot>,
    /// Where the next page continues; `None` when nothing is left.
    next: Option<ThreadCursor>,
}

/// Whether the request wants only the threads the caller took part in.
fn participated_only(include: Option<&str>) -> Result<bool, MatrixError> {
    match include {
        None | Some(INCLUDE_ALL) => Ok(false),
        Some(INCLUDE_PARTICIPATED) => Ok(true),
        Some(other) => Err(MatrixError::invalid_param(&format!(
            "Unknown include '{other}'; use '{INCLUDE_ALL}' or '{INCLUDE_PARTICIPATED}'"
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

/// The `next_batch` token for `cursor`.
fn encode_cursor(cursor: &ThreadCursor) -> String {
    URL_SAFE_NO_PAD.encode(format!("{}:{}", cursor.latest, cursor.root_id))
}

/// The cursor a `next_batch` token holds.
fn decode_cursor(token: &str) -> Result<ThreadCursor, MatrixError> {
    let invalid = || MatrixError::invalid_param(&format!("Invalid from token '{token}'"));
    let bytes = URL_SAFE_NO_PAD.decode(token).map_err(|_err| invalid())?;
    let text = String::from_utf8(bytes).map_err(|_err| invalid())?;
    let (latest, root_id) = text.split_once(':').ok_or_else(invalid)?;
    Ok(ThreadCursor {
        latest: latest.parse().map_err(|_err| invalid())?,
        root_id: root_id.to_owned(),
    })
}

/// What [`take`] did with one batch.
struct Taken {
    /// The position of the last row looked at.
    last: Option<ThreadCursor>,
    /// Whether the page is full.
    full: bool,
    /// Whether rows of the batch were left unlooked at.
    rest: bool,
}

/// Moves the rows of one batch that are `allowed` into `kept`, until it holds `limit`.
fn take(
    kept: &mut Vec<ThreadRoot>,
    rows: Vec<ThreadRoot>,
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
        taken.last = Some(ThreadCursor {
            latest: row.latest,
            root_id: row.root.event_id.clone(),
        });
        if allowed.contains(&row.root.event_id) {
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

/// Walks the threads from `base.after` until `limit` visible roots are kept or they run out.
///
/// Hidden roots are skipped without counting. After [`MAX_BATCHES`] reads the
/// walk stops where it is, so the page may be short but its `next` is still
/// right.
async fn collect(
    conn: &mut PgConnection,
    user_id: &str,
    base: ThreadsQuery<'_>,
    limit: usize,
) -> AppResult<Page> {
    let mut kept: Vec<ThreadRoot> = Vec::new();
    let mut cursor: Option<ThreadCursor> = base.after.cloned();
    let batch_size = i64::try_from(BATCH.saturating_add(1)).unwrap_or(i64::MAX);
    for _ in 0..MAX_BATCHES {
        let query = ThreadsQuery {
            after: cursor.as_ref(),
            limit: batch_size,
            ..base
        };
        let mut rows = matrix_event_relation::thread_roots(&mut *conn, &query).await?;
        let has_more = rows.len() > BATCH;
        rows.truncate(BATCH);
        let events: Vec<MatrixEvent> = rows.iter().map(|row| row.root.clone()).collect();
        let allowed = visible_ids(conn, user_id, &events).await?;
        let taken = take(&mut kept, rows, &allowed, limit);
        cursor = taken.last.or(cursor);
        if taken.full || !has_more {
            let more = taken.full && (has_more || taken.rest);
            return Ok(Page {
                roots: kept,
                next: cursor.filter(|_position| more),
            });
        }
    }
    Ok(Page {
        roots: kept,
        next: cursor,
    })
}

/// The JSON body of a page.
fn body_of(chunk: Vec<Value>, next: Option<&ThreadCursor>) -> Value {
    let mut body = Map::new();
    drop(body.insert("chunk".to_owned(), Value::Array(chunk)));
    if let Some(cursor) = next {
        drop(body.insert(
            "next_batch".to_owned(),
            Value::String(encode_cursor(cursor)),
        ));
    }
    Value::Object(body)
}

/// `GET /v1/rooms/{roomId}/threads`: the thread roots the caller may see.
pub(super) async fn list(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    query: Result<Query<ThreadsParams>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let Query(params) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let only_mine = participated_only(params.include.as_deref())?;
    let limit = page_limit(params.limit)?;
    let after = params.from.as_deref().map(decode_cursor).transpose()?;
    check_access(&state, &caller, &room_id).await?;
    let user_id = caller.user_id.as_str();
    let base = ThreadsQuery {
        room_id: &room_id,
        participant: only_mine.then_some(user_id),
        after: after.as_ref(),
        limit: 0,
    };
    let mut conn = state.db.acquire().await.map_err(AppError::from)?;
    let page = if limit == 0 {
        Page {
            roots: Vec::new(),
            next: None,
        }
    } else {
        collect(&mut conn, user_id, base, limit).await?
    };
    let events: Vec<MatrixEvent> = page.roots.into_iter().map(|row| row.root).collect();
    let requester = Requester {
        user_id,
        device_id: caller.device_id.as_str(),
    };
    let chunk = render_events_for(&mut conn, requester, &events, now_ms()).await?;
    Ok(Json(body_of(chunk, page.next.as_ref())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cursor_survives_the_round_trip() {
        let cursor = ThreadCursor {
            latest: 42,
            root_id: "$root:with:colons".to_owned(),
        };

        assert_eq!(decode_cursor(&encode_cursor(&cursor)).ok(), Some(cursor));
    }

    #[test]
    fn garbage_is_not_a_cursor() {
        for token in ["", "!!!", "bm90LWEtY3Vyc29y", "YWJjOiRyb290"] {
            assert!(decode_cursor(token).is_err(), "{token:?} is refused");
        }
    }

    #[test]
    fn include_names_two_modes() {
        assert_eq!(participated_only(None).ok(), Some(false));
        assert_eq!(participated_only(Some("all")).ok(), Some(false));
        assert_eq!(participated_only(Some("participated")).ok(), Some(true));
        assert!(
            participated_only(Some("mine")).is_err(),
            "an unknown include is refused"
        );
    }

    #[test]
    fn the_limit_defaults_to_ten_and_caps_at_fifty() {
        assert_eq!(page_limit(None).ok(), Some(10));
        assert_eq!(page_limit(Some(3)).ok(), Some(3));
        assert_eq!(page_limit(Some(5000)).ok(), Some(50));
        assert_eq!(page_limit(Some(0)).ok(), Some(0));
        assert!(page_limit(Some(-1)).is_err(), "a negative limit is refused");
    }
}
