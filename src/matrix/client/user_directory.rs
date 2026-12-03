//! Client API user directory: `POST /v3/user_directory/search`.
//!
//! Finds people to invite or message (client-server spec, "User directory").
//! The searchable users are those who share a joined room with the searcher
//! or are in a public or world-readable room;
//! `MATRIX_USER_DIRECTORY_SEARCH_ALL_USERS` adds every other live local
//! account. See [`matrix_user_directory`] for how a term matches and how
//! results are ordered. The body is `search_term` and an optional `limit` (default 10, at
//! most 50); the answer is `{"limited": bool, "results": [...]}` where
//! `limited` says more users matched than were returned.
//!
//! Searches are counted per user in [`USER_DIRECTORY_BUCKET`], the bucket the
//! Mastodon-side searches share.

use axum::{Json, Router, extract::State, routing::post};
use serde::{Deserialize, Serialize};

use crate::{
    matrix::{
        auth::MatrixUser, error::MatrixError, json::MatrixJson, rate_limit::matrix_rate_limit,
    },
    models::matrix_user_directory::{self, DirectoryUser, Search},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The rate-limit bucket of directory searches, counted per user.
pub const USER_DIRECTORY_BUCKET: &str = "search";
/// The number of results when the request names no `limit`.
const DEFAULT_LIMIT: u64 = 10;
/// The most results one search returns, whatever `limit` asks for.
const MAX_LIMIT: u64 = 50;

/// The body of `POST /v3/user_directory/search`.
#[derive(Debug, Deserialize)]
struct SearchBody {
    /// The words to look for.
    search_term: String,
    /// The most results to return.
    #[serde(default)]
    limit: Option<u64>,
}

/// The answer of `POST /v3/user_directory/search`.
#[derive(Debug, Serialize)]
struct SearchAnswer {
    /// Whether more users matched than `results` holds.
    limited: bool,
    /// The users found.
    results: Vec<DirectoryUser>,
}

/// The user directory's routes.
///
/// `state` is handed to the rate limiter of the search route.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new().route(
        "/v3/user_directory/search",
        post(search).layer(matrix_rate_limit(state, USER_DIRECTORY_BUCKET)),
    )
}

/// `POST /v3/user_directory/search`: the users matching the search term.
async fn search(
    State(state): State<AppState>,
    caller: MatrixUser,
    MatrixJson(body): MatrixJson<SearchBody>,
) -> Result<Json<SearchAnswer>, MatrixError> {
    let limit = body.limit.unwrap_or(DEFAULT_LIMIT).min(MAX_LIMIT);
    let wanted = usize::try_from(limit).unwrap_or(usize::MAX);
    // One row more than asked for tells whether the list was cut short.
    let fetch = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
    let mut results = matrix_user_directory::search(
        &state.db,
        &Search {
            server_name: &state.config.matrix.server_name,
            searcher: caller.user_id.as_str(),
            term: &body.search_term,
            limit: fetch,
            all_local_users: state.config.matrix.user_directory_search_all_users.get(),
        },
    )
    .await?;
    let limited = results.len() > wanted;
    results.truncate(wanted);
    Ok(Json(SearchAnswer { limited, results }))
}
