//! `GET /v1/rooms/{roomId}/hierarchy`: the rooms of a space and its subspaces.
//!
//! The walk is depth-first from the root, as the spec asks. Each visited room
//! that the caller may see (`summary`) goes in `rooms` with its `m.space.child`
//! events as `children_state`, and its children (`children`) go on the stack so
//! that they are visited next, in the spec's order: `order`, then the link's
//! timestamp, then the room ID. A room's whole subtree comes before its next
//! sibling. A room reached twice is visited once, which ends cycles.
//! `suggested_only` drops the links that are not suggested, and `max_depth`
//! stops the walk that many levels below the root.
//!
//! Only a space has children: a room whose create `type` is not `m.space` is
//! listed with an empty `children_state` and its links are not followed.
//!
//! A page holds at most `limit` rooms. When the stack is not empty the answer
//! carries a `next_batch` that resumes the walk (`token`). A root the
//! caller may not see is 403 `M_FORBIDDEN`. A room this server is not in is
//! asked of the servers its parent's link names (`summary`), and the answer
//! is merged into the walk like a local room's; the federation endpoint
//! answers the same walk's single steps for other servers.

pub mod children;
pub mod summary;
#[cfg(test)]
mod tests;
mod token;

use axum::{
    Json, Router,
    extract::{Path, Query, State, rejection::QueryRejection},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use self::token::{Identity, Session, StackEntry};
use crate::{
    matrix::{auth::MatrixUser, error::MatrixError},
    state::AppState,
};

/// The page size when the request names none.
const DEFAULT_LIMIT: usize = 50;
/// The most rooms one page holds.
const MAX_LIMIT: usize = 100;
/// The message of the 403 for a root the caller may not see.
const NOT_VISIBLE_MESSAGE: &str = "You aren't a member of the room, and it can't be previewed";

/// The hierarchy area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v1/rooms/{room_id}/hierarchy", get(hierarchy))
}

/// The query string of `GET /rooms/{roomId}/hierarchy`.
#[derive(Debug, Default, Deserialize)]
struct HierarchyQuery {
    /// Follow only the children marked `suggested`.
    suggested_only: Option<bool>,
    /// How many levels below the root to go.
    max_depth: Option<u32>,
    /// The most rooms to answer with.
    limit: Option<u32>,
    /// The `next_batch` of the previous page.
    from: Option<String>,
}

impl HierarchyQuery {
    /// The page size asked for, within the server's bounds.
    fn page_size(&self) -> Result<usize, MatrixError> {
        match self.limit {
            None => Ok(DEFAULT_LIMIT),
            Some(0) => Err(MatrixError::invalid_param(
                "limit must be greater than zero",
            )),
            Some(limit) => Ok(usize::try_from(limit).unwrap_or(MAX_LIMIT).min(MAX_LIMIT)),
        }
    }
}

/// `GET /v1/rooms/{roomId}/hierarchy`.
async fn hierarchy(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
    query: Result<Query<HierarchyQuery>, QueryRejection>,
) -> Result<Json<Value>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    let limit = query.page_size()?;
    let identity = Identity {
        user_id: caller.user_id.to_string(),
        room_id,
        suggested_only: query.suggested_only.unwrap_or(false),
        max_depth: query.max_depth,
    };
    let mut session = match query.from.as_deref() {
        Some(from) => Session::decode(from, &identity)?,
        None => Session::start(identity),
    };
    let rooms = walk(&state, &mut session, limit).await?;
    if rooms.is_empty() && query.from.is_none() {
        return Err(MatrixError::forbidden(NOT_VISIBLE_MESSAGE));
    }
    let mut answer = Map::from_iter([("rooms".to_owned(), Value::Array(rooms))]);
    if !session.stack.is_empty() {
        answer.extend([("next_batch".to_owned(), Value::String(session.encode()?))]);
    }
    Ok(Json(Value::Object(answer)))
}

/// Visits rooms from the top of the stack until `limit` are shown or none are left.
///
/// Returns the entries of the rooms shown; `session` is left as the next page
/// resumes it, with the visited rooms off the stack.
async fn walk(
    state: &AppState,
    session: &mut Session,
    limit: usize,
) -> Result<Vec<Value>, MatrixError> {
    let identity = session.identity.clone();
    let mut rooms = Vec::new();
    while rooms.len() < limit {
        let Some(entry) = session.stack.pop() else {
            break;
        };
        if !session.processed.insert(entry.room_id.clone()) {
            continue;
        }
        let found =
            summary::summarize(state, &identity.user_id, &entry, identity.suggested_only).await?;
        let Some(found) = found else {
            continue;
        };
        rooms.push(found.json);
        if identity.max_depth.is_none_or(|max| entry.depth < max) {
            let depth = entry.depth.saturating_add(1);
            // Last child first, so that the first one is on top.
            let children = found.children.into_iter().rev();
            session.stack.extend(children.map(|link| StackEntry {
                room_id: link.room_id,
                depth,
                via: link.via,
            }));
        }
    }
    session
        .stack
        .retain(|entry| !session.processed.contains(&entry.room_id));
    Ok(rooms)
}
