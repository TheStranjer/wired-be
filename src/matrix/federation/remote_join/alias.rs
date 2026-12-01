//! Looking a room alias up on the server it belongs to.
//!
//! `GET /v1/query/directory?room_alias=...` answers the room the alias names
//! and some servers in it. A join by alias needs the room ID before it can
//! `make_join`, and the servers are further candidates for the join.

use serde_json::Value;
use tracing::warn;

use crate::matrix::{error::MatrixError, federation::fetch::encode, state_handle::MatrixState};

/// The path of the directory query.
const DIRECTORY_PATH: &str = "/_matrix/federation/v1/query/directory";

/// What an alias names.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResolvedAlias {
    /// The room ID.
    pub room_id: String,
    /// Servers in the room, as the alias's server lists them.
    pub servers: Vec<String>,
}

/// The 404 for an alias nobody on `server` holds, or that `server` cannot be asked about.
fn unknown(alias: &str) -> MatrixError {
    MatrixError::not_found(&format!("Room alias {alias} not found"))
}

/// The room `alias` names according to `server`, which hosts the alias.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` when the server cannot be reached, does not know the
/// alias or answers with something that is not a room.
pub async fn resolve_alias(
    matrix: &MatrixState,
    alias: &str,
    server: &str,
) -> Result<ResolvedAlias, MatrixError> {
    let path = format!("{DIRECTORY_PATH}?room_alias={}", encode(alias));
    let answer = matrix
        .federation
        .get_json(server, &path)
        .await
        .map_err(|error| {
            warn!(alias, server, error = %error, "the alias could not be looked up");
            unknown(alias)
        })?;
    let room_id = answer
        .get("room_id")
        .and_then(Value::as_str)
        .filter(|id| id.starts_with('!'))
        .ok_or_else(|| unknown(alias))?;
    let servers = answer
        .get("servers")
        .and_then(Value::as_array)
        .map_or_default(|names| {
            names
                .iter()
                .filter_map(|name| name.as_str().map(str::to_owned))
                .collect()
        });
    Ok(ResolvedAlias {
        room_id: room_id.to_owned(),
        servers,
    })
}
