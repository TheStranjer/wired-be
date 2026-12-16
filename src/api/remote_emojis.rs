//! `GET /api/v1/wired/remote_emojis`: the remote custom emoji this server knows.
//!
//! A Wired extension (`docs/ARCHITECTURE.md` decision 17) behind the
//! `wired:remote_emojis` flag, for reaction pickers: each listed emoji can be
//! reacted with as `shortcode@domain` (see [`crate::api::emoji_reactions`]).
//! `GET /api/v1/custom_emojis` lists only the local ones.
//!
//! A user token with the `read` scope is required. `domain` filters by exact
//! origin host, `q` by shortcode substring (both case-insensitive), and the
//! list is keyset-paginated newest first (default 80, at most 200).

use axum::{
    Json, Router,
    extract::{OriginalUri, Query, State},
    http::HeaderMap,
    routing::get,
};
use serde::Deserialize;

use crate::{
    auth::AuthUser,
    entities::custom_emoji::RemoteEmoji,
    error::AppResult,
    models::custom_emoji::{self, RemoteFilter},
    oauth::scopes::READ,
    pagination::{PageParams, REMOTE_EMOJI_MAX_LIMIT, keyset_link, set_link_header},
    state::AppState,
};

/// Page size when `limit` is absent or unusable.
const DEFAULT_LIMIT: i64 = 80;

/// The filters of `GET /api/v1/wired/remote_emojis`.
#[derive(Debug, Deserialize)]
struct RemoteEmojiQuery {
    /// Origin host to list the emoji of.
    domain: Option<String>,
    /// Text the shortcode must contain.
    q: Option<String>,
}

/// The `/api/v1/wired/remote_emojis` router, merged into [`crate::api::v1`].
pub fn router() -> Router<AppState> {
    Router::new().route("/wired/remote_emojis", get(list_remote_emojis))
}

/// `GET /api/v1/wired/remote_emojis` — one page of remote emoji, newest first.
///
/// The `Link` header's `next` and `prev` repeat `domain` and `q`.
///
/// # Errors
///
/// [`AppError::Unauthorized`](crate::error::AppError) from [`AuthUser`]
/// without a valid user token; [`AppError::Forbidden`](crate::error::AppError)
/// when the token does not grant `read`. Any database failure arrives through
/// `?` as [`AppError::Database`](crate::error::AppError), and
/// [`set_link_header`] reports a `Link` value that is not header-safe as
/// [`AppError::Internal`](crate::error::AppError).
async fn list_remote_emojis(
    State(state): State<AppState>,
    auth: AuthUser,
    OriginalUri(uri): OriginalUri,
    Query(params): Query<RemoteEmojiQuery>,
) -> AppResult<(HeaderMap, Json<Vec<RemoteEmoji>>)> {
    auth.require(READ)?;
    let page =
        PageParams::from_query_with_default(uri.query(), DEFAULT_LIMIT, REMOTE_EMOJI_MAX_LIMIT);
    let domain = non_blank(params.domain);
    let query = non_blank(params.q);
    let filter = RemoteFilter {
        domain: domain.as_deref(),
        query: query.as_deref(),
    };
    let rows = custom_emoji::list_remote(&state.db, &filter, &page).await?;
    let extra_query: Vec<(String, String)> = [("domain", filter.domain), ("q", filter.query)]
        .into_iter()
        .filter_map(|(key, value)| value.map(|text| (key.to_owned(), text.to_owned())))
        .collect();
    let link = keyset_link(
        &state.config.base_url,
        uri.path(),
        &extra_query,
        &rows,
        |row| row.id,
    );
    let mut headers = HeaderMap::new();
    set_link_header(&mut headers, link.as_deref())?;
    let emojis = rows
        .iter()
        .map(|row| RemoteEmoji::from_model(row, &state.config))
        .collect();
    Ok((headers, Json(emojis)))
}

/// `value`, with a blank string read as absent.
fn non_blank(value: Option<String>) -> Option<String> {
    value.filter(|text| !text.trim().is_empty())
}
