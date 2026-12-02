//! Client API directory endpoints: room aliases and the public room directory.
//!
//! `PUT`, `GET` and `DELETE` of `/directory/room/{roomAlias}` and
//! `GET /rooms/{roomId}/aliases`; `GET` and `PUT` of
//! `/directory/list/room/{roomId}` (`listing`) and `GET` and `POST` of
//! `/publicRooms` (`public_rooms`). The user directory search is in
//! [`user_directory`](super::user_directory).
//!
//! An alias is `#localpart:server_name` and only this server's own names are
//! stored (in `matrix_room_aliases`). A room's published aliases are its
//! `m.room.canonical_alias` event; deleting an alias that event names sends
//! an updated event without it.
//!
//! - `PUT` makes an alias for a room the caller is joined to: 400
//!   `M_INVALID_PARAM` for another server's name or a localpart with a colon
//!   or NUL (any other codepoint is fine, up to 255 bytes in all), 403 `M_FORBIDDEN` for a caller who is not joined, 409
//!   `M_UNKNOWN` for a taken alias.
//! - `GET` needs no token and answers the room and the servers in it, this
//!   one first, or 404 `M_NOT_FOUND`. An alias on another server is asked of
//!   that server (`GET /v1/query/directory`, answers remembered for 5
//!   minutes); an unreachable server or an unknown alias is 404 as well.
//!   The same lookup, for this server's aliases, answers the federation
//!   query (`federation::queries`).
//! - `DELETE` is for the alias's creator, a `WiredBE` admin, and a joined user
//!   with the power to send `m.room.canonical_alias`; others get 403.
//!
//! The room directory lists the rooms published in `matrix_rooms.is_public`.
//! An application service also publishes rooms under its networks with
//! `PUT /directory/list/appservice/{networkId}/{roomId}`.
//!
//! - `GET /directory/list/room/{roomId}` needs no token; `PUT` is for a
//!   joined user with the power to send `m.room.canonical_alias`, or a
//!   `WiredBE` admin.
//! - `GET /publicRooms` needs no token and `POST` needs one; the `POST` body
//!   may carry `filter.generic_search_term` and `filter.room_types`. A
//!   `server` naming another server lists that server's directory (`remote`):
//!   its answer is passed on as it came and kept for 60 seconds, and a server
//!   that cannot be reached is 502 `M_UNKNOWN`. This server's own name stays
//!   a local listing.

pub(in crate::matrix::client) mod alias;
mod listing;
pub mod public_rooms;
mod remote;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_public;
#[cfg(test)]
mod tests_remote;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, put},
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    matrix::{
        appservice::query,
        auth::{MatrixUser, deny_if_suspended},
        error::MatrixError,
        events::clock::SystemEventClock,
        federation::remote_join,
        json::MatrixJson,
    },
    models::{matrix_room_alias, matrix_room_state, user::admin::Role},
    state::AppState,
};

/// The message of the 403 for a caller who is not in the room.
const NOT_IN_ROOM_MESSAGE: &str = "You aren't a member of the room";

/// The directory area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route(
            "/v3/directory/room/{room_alias}",
            put(create_alias).get(resolve_alias).delete(delete_alias),
        )
        .route("/v3/rooms/{room_id}/aliases", get(room_aliases))
        .route(
            "/v3/directory/list/room/{room_id}",
            get(listing::get_visibility).put(listing::set_visibility),
        )
        .route(
            "/v3/directory/list/appservice/{network_id}/{room_id}",
            put(listing::set_appservice_visibility),
        )
        .route(
            "/v3/publicRooms",
            get(public_rooms::get_public_rooms).post(public_rooms::post_public_rooms),
        )
}

/// The body of `PUT /directory/room/{roomAlias}`.
#[derive(Debug, Deserialize)]
struct AliasBody {
    /// The room the alias should name.
    room_id: String,
}

/// What an alias names: a room and the servers to join it through.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AliasTarget {
    /// The room ID.
    pub room_id: String,
    /// Servers in the room, the first the best one to try.
    pub servers: Vec<String>,
}

impl AliasTarget {
    /// The JSON answer of both the client and the federation directory queries.
    #[must_use]
    pub fn into_json(self) -> Value {
        json!({ "room_id": self.room_id, "servers": self.servers })
    }
}

/// Looks `alias`, whose server is `server`, up on that server.
///
/// The answer of `GET /v1/query/directory` is remembered for 5 minutes. An
/// unreachable server, an unknown alias and federation being off are all 404
/// `M_NOT_FOUND`.
async fn resolve_remote_alias(
    state: &AppState,
    alias: &str,
    server: &str,
) -> Result<AliasTarget, MatrixError> {
    let matrix = state
        .matrix
        .as_deref()
        .filter(|_| state.config.matrix.federation.get())
        .ok_or_else(|| unknown_alias(alias))?;
    let found = remote_join::resolve_alias(matrix, alias, server).await?;
    Ok(AliasTarget {
        room_id: found.room_id,
        servers: found.servers,
    })
}

/// The room an alias of this server names, and the servers in it, ours first.
///
/// An application service is first asked to create a missing alias of its
/// namespace ([`query::alias`]).
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a string that is not an alias; 404
/// `M_NOT_FOUND` for an alias of another server, one nobody holds, or one
/// whose room has no joined server.
pub async fn local_target(state: &AppState, raw: &str) -> Result<AliasTarget, MatrixError> {
    let parsed = alias::parse(raw)?;
    if !is_ours(state, parsed.server) {
        return Err(unknown_alias(raw));
    }
    let row = query::alias(state, raw)
        .await?
        .ok_or_else(|| unknown_alias(raw))?;
    let joined = matrix_room_state::joined_servers(&state.db, &row.room_id).await?;
    if joined.is_empty() {
        return Err(unknown_alias(raw));
    }
    Ok(AliasTarget {
        room_id: row.room_id,
        servers: ours_first(joined, parsed.server),
    })
}

/// The 404 for an alias nobody holds.
fn unknown_alias(alias: &str) -> MatrixError {
    MatrixError::not_found(&format!("Room alias {alias} not found"))
}

/// Whether `server` is this server's name.
fn is_ours(state: &AppState, server: &str) -> bool {
    server == state.config.matrix.server_name
}

/// `servers` with this server's name moved to the front.
fn ours_first(mut servers: Vec<String>, ours: &str) -> Vec<String> {
    servers.sort_by_key(|server| server != ours);
    servers
}

/// `PUT /v3/directory/room/{roomAlias}`: makes an alias for a room.
async fn create_alias(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(raw): Path<String>,
    MatrixJson(body): MatrixJson<AliasBody>,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    let parsed = alias::parse(&raw)?;
    if !is_ours(&state, parsed.server) {
        return Err(MatrixError::invalid_param(
            "Can only create aliases for local names",
        ));
    }
    alias::check_exclusive(&state, &raw, caller.app_service.as_deref())?;
    let user_id = caller.user_id.as_str();
    if !matrix_room_state::is_joined(&state.db, &body.room_id, user_id).await? {
        return Err(MatrixError::forbidden(
            "You must be in the room to create an alias for it",
        ));
    }
    alias::claim(&state, &raw, &body.room_id, user_id).await?;
    Ok(Json(json!({})))
}

/// `GET /v3/directory/room/{roomAlias}`: the room an alias names.
async fn resolve_alias(
    State(state): State<AppState>,
    Path(raw): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let parsed = alias::parse(&raw)?;
    let target = if is_ours(&state, parsed.server) {
        local_target(&state, &raw).await?
    } else {
        resolve_remote_alias(&state, &raw, parsed.server).await?
    };
    Ok(Json(target.into_json()))
}

/// `DELETE /v3/directory/room/{roomAlias}`: removes an alias.
async fn delete_alias(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(raw): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    let parsed = alias::parse(&raw)?;
    if !is_ours(&state, parsed.server) {
        return Err(MatrixError::invalid_param(
            "Can only delete aliases of local names",
        ));
    }
    let row = matrix_room_alias::get(&state.db, &raw)
        .await?
        .ok_or_else(|| unknown_alias(&raw))?;
    let user_id = caller.user_id.as_str();
    let allowed = row.creator == user_id
        || Role::Admin.holds(&caller.user)
        || alias::can_send_state(&state, &row.room_id, user_id, alias::CANONICAL_ALIAS).await?;
    if !allowed {
        return Err(MatrixError::forbidden(
            "You don't have permission to delete this alias",
        ));
    }
    alias::remove_from_canonical(&state, &SystemEventClock, &row.room_id, &raw, user_id).await?;
    let _removed = matrix_room_alias::delete(&state.db, &raw).await?;
    Ok(Json(json!({})))
}

/// `GET /v3/rooms/{roomId}/aliases`: the room's aliases on this server.
async fn room_aliases(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(room_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    if !matrix_room_state::is_joined(&state.db, &room_id, caller.user_id.as_str()).await? {
        return Err(MatrixError::forbidden(NOT_IN_ROOM_MESSAGE));
    }
    let aliases = matrix_room_alias::for_room(&state.db, &room_id).await?;
    Ok(Json(json!({ "aliases": aliases })))
}
