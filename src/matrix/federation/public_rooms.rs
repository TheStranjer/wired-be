//! Federation public room directory endpoints.
//!
//! `GET` and `POST /_matrix/federation/v1/publicRooms` list the rooms this
//! server publishes, for other servers' users to browse. Both answer a
//! verified `X-Matrix` request ([`FederationOrigin`], [`FederationRequest`])
//! with the listing the client endpoint gives, through the same code
//! ([`list_local`]): rooms most joined members first, `limit` defaulting to 20
//! and capped at 100, and opaque page tokens.
//!
//! - `GET` takes `limit` and `since` in the query; `include_all_networks` and
//!   `third_party_instance_id` are ignored.
//! - `POST` takes `filter` (`generic_search_term`, `room_types`), `limit`,
//!   `since`, `include_all_networks` and `third_party_instance_id` in the body.
//!
//! The client side is `query_remote_public_rooms` in
//! [`crate::matrix::client::directory`].
//!
//! Spec: server-server API, "Public Room Directory".

use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    routing::get,
};
use serde::Deserialize;

use super::auth::{FederationOrigin, FederationRequest};
use crate::{
    matrix::{
        client::directory::public_rooms::{Answer, Params, list_local},
        error::MatrixError,
    },
    state::AppState,
};

/// The public-rooms area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route(
        "/v1/publicRooms",
        get(get_public_rooms).post(post_public_rooms),
    )
}

/// The query string of `GET /v1/publicRooms`.
#[derive(Debug, Deserialize)]
struct ListQuery {
    /// The most rooms to return.
    limit: Option<u64>,
    /// The token of the page to start at.
    since: Option<String>,
}

/// `GET /v1/publicRooms`: this server's directory.
///
/// A bad `limit` is 400 `M_INVALID_PARAM`, as is a `since` this server did not issue.
async fn get_public_rooms(
    State(state): State<AppState>,
    query: Result<Query<ListQuery>, QueryRejection>,
    _origin: FederationOrigin,
) -> Result<Json<Answer>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::invalid_param(&err.body_text()))?;
    list_local(
        &state,
        &Params {
            limit: query.limit,
            since: query.since,
            ..Params::default()
        },
    )
    .await
    .map(Json)
}

/// `POST /v1/publicRooms`: this server's directory, filtered.
///
/// A body that is not a JSON object is 400 `M_NOT_JSON` or `M_BAD_JSON`.
async fn post_public_rooms(
    State(state): State<AppState>,
    request: FederationRequest<Params>,
) -> Result<Json<Answer>, MatrixError> {
    list_local(&state, &request.body).await.map(Json)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The router builds with its route.
    #[test]
    fn the_router_builds() {
        let _router: Router<AppState> = router();
    }
}
