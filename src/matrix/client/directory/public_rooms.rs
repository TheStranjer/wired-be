//! The public room list: `GET` and `POST /publicRooms`.
//!
//! Lists the rooms published in the directory, most joined members first
//! (see [`matrix_public_room`]). `limit` defaults to 20 and is capped at 100.
//! The page tokens `next_batch` and `prev_batch` are opaque: they encode the
//! offset of the page's first room. `server` naming another server goes to
//! the `query_remote_public_rooms` hook, which refuses for now.

use axum::{
    Json,
    extract::{Query, State, rejection::QueryRejection},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};

use super::is_ours;
use crate::{
    matrix::{
        auth::{MatrixUser, MaybeMatrixUser},
        error::MatrixError,
        json::MatrixJson,
    },
    models::matrix_public_room::{self, PublicRoom, Search},
    state::AppState,
};

/// The number of rooms when the request names no `limit`.
const DEFAULT_LIMIT: u64 = 20;
/// The most rooms one page holds, whatever `limit` asks for.
const MAX_LIMIT: u64 = 100;
/// What starts the text a page token encodes, followed by the offset.
const TOKEN_PREFIX: char = 'o';

/// The query string of both routes.
#[derive(Debug, Default, Deserialize)]
pub(super) struct ListQuery {
    /// The server whose directory is wanted; this one when absent.
    server: Option<String>,
    /// The most rooms to return.
    limit: Option<u64>,
    /// The token of the page to start at.
    since: Option<String>,
}

/// The `filter` of `POST /publicRooms`.
#[derive(Debug, Default, Deserialize)]
struct Filter {
    /// Text to look for in the name, topic or canonical alias.
    generic_search_term: Option<String>,
    /// The room types wanted; `null` stands for a room with no type.
    room_types: Option<Vec<Option<String>>>,
}

/// The body of `POST /publicRooms`.
#[derive(Debug, Default, Deserialize)]
pub(super) struct ListBody {
    /// Which rooms to list.
    #[serde(default)]
    filter: Filter,
    /// The most rooms to return.
    limit: Option<u64>,
    /// The token of the page to start at.
    since: Option<String>,
}

/// A read of the directory, whichever route it came by.
#[derive(Debug, Default)]
struct Request {
    /// The server whose directory is wanted.
    server: Option<String>,
    /// What to look for.
    filter: Filter,
    /// The most rooms to return.
    limit: Option<u64>,
    /// The token of the page to start at.
    since: Option<String>,
}

/// One page of the directory, as the routes answer it.
#[derive(Debug, Serialize)]
pub(super) struct Answer {
    /// The rooms of the page.
    chunk: Vec<PublicRoom>,
    /// How many rooms match in all.
    total_room_count_estimate: i64,
    /// The token of the next page, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    next_batch: Option<String>,
    /// The token of the previous page, when there is one.
    #[serde(skip_serializing_if = "Option::is_none")]
    prev_batch: Option<String>,
}

/// Lists the public rooms of `server`, which is not this server.
///
/// Federation lookups are not wired in yet, so every other server is refused.
fn query_remote_public_rooms(server: &str) -> Result<Answer, MatrixError> {
    Err(MatrixError::invalid_param(&format!(
        "Cannot list the public rooms of {server}: remote directory queries are not supported yet"
    )))
}

/// The token of the page that starts at `offset`.
fn token_for(offset: u64) -> String {
    URL_SAFE_NO_PAD.encode(format!("{TOKEN_PREFIX}{offset}"))
}

/// The offset a page token stands for.
fn offset_of(token: &str) -> Result<u64, MatrixError> {
    URL_SAFE_NO_PAD
        .decode(token)
        .ok()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| text.strip_prefix(TOKEN_PREFIX)?.parse().ok())
        .ok_or_else(|| MatrixError::invalid_param("Invalid pagination token"))
}

/// Reads the directory for `request`.
async fn list(state: &AppState, request: &Request) -> Result<Json<Answer>, MatrixError> {
    if let Some(server) = request
        .server
        .as_deref()
        .filter(|name| !is_ours(state, name))
    {
        return query_remote_public_rooms(server).map(Json);
    }
    let limit = request.limit.unwrap_or(DEFAULT_LIMIT).clamp(1, MAX_LIMIT);
    let offset = request
        .since
        .as_deref()
        .map(offset_of)
        .transpose()?
        .unwrap_or(0);
    let page = matrix_public_room::list(
        &state.db,
        &Search {
            term: request.filter.generic_search_term.as_deref(),
            room_types: request.filter.room_types.as_deref(),
            limit: i64::try_from(limit).unwrap_or(i64::MAX),
            offset: i64::try_from(offset).unwrap_or(i64::MAX),
        },
    )
    .await?;
    let shown = u64::try_from(page.rooms.len()).unwrap_or(u64::MAX);
    let end = offset.saturating_add(shown);
    let more = i64::try_from(end).is_ok_and(|bound| bound < page.total);
    Ok(Json(Answer {
        chunk: page.rooms,
        total_room_count_estimate: page.total,
        next_batch: more.then(|| token_for(end)),
        prev_batch: (offset > 0).then(|| token_for(offset.saturating_sub(limit))),
    }))
}

/// The query string of a request, or the 400 for a bad one.
fn query_of(query: Result<Query<ListQuery>, QueryRejection>) -> Result<ListQuery, MatrixError> {
    query
        .map(|Query(found)| found)
        .map_err(|err| MatrixError::invalid_param(&err.body_text()))
}

/// `GET /v3/publicRooms`: the directory, for anyone.
pub(super) async fn get_public_rooms(
    State(state): State<AppState>,
    MaybeMatrixUser(_): MaybeMatrixUser,
    query: Result<Query<ListQuery>, QueryRejection>,
) -> Result<Json<Answer>, MatrixError> {
    let query = query_of(query)?;
    list(
        &state,
        &Request {
            server: query.server,
            limit: query.limit,
            since: query.since,
            ..Request::default()
        },
    )
    .await
}

/// `POST /v3/publicRooms`: the directory, filtered, for a signed-in user.
pub(super) async fn post_public_rooms(
    State(state): State<AppState>,
    _caller: MatrixUser,
    query: Result<Query<ListQuery>, QueryRejection>,
    MatrixJson(body): MatrixJson<ListBody>,
) -> Result<Json<Answer>, MatrixError> {
    let query = query_of(query)?;
    list(
        &state,
        &Request {
            server: query.server,
            filter: body.filter,
            limit: body.limit,
            since: body.since,
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_round_trips_its_offset() {
        for offset in [0, 1, 20, 12_345] {
            assert_eq!(offset_of(&token_for(offset)).expect("decodes"), offset);
        }
    }

    #[test]
    fn a_junk_token_is_refused() {
        let negative = URL_SAFE_NO_PAD.encode("o-1");
        for token in ["", "!!!", "bm90IGFuIG9mZnNldA", negative.as_str()] {
            let err = offset_of(token).expect_err("refused");
            assert_eq!(err.errcode(), "M_INVALID_PARAM", "{token:?}");
        }
    }

    #[test]
    fn another_server_is_refused_with_a_400() {
        let err = query_remote_public_rooms("far.test").expect_err("refused");
        assert_eq!(err.errcode(), "M_INVALID_PARAM", "the code");
    }
}
