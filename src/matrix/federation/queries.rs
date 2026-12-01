//! Federation query endpoints.
//!
//! Holds `GET /v1/query/profile`, the display name and avatar of a local user,
//! and `GET /v1/query/directory`, the room one of this server's aliases names.
//! The other user queries (`/v1/user/devices/{userId}`, `/v1/user/keys/query`
//! and `/v1/user/keys/claim`) are in their own areas.
//!
//! Spec: server-server API, "Querying for information".

use axum::{
    Json, Router,
    extract::{Query, State, rejection::QueryRejection},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use super::auth::FederationOrigin;
use crate::{
    matrix::{
        client::{
            directory::local_target,
            profile::{local_profile, require_local_user_id},
        },
        error::MatrixError,
    },
    state::AppState,
};

/// The profile field naming a user.
const DISPLAYNAME: &str = "displayname";
/// The profile field holding a user's avatar.
const AVATAR_URL: &str = "avatar_url";

/// The queries area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/query/profile", get(query_profile))
        .route("/v1/query/directory", get(query_directory))
}

/// The query string of `GET /v1/query/directory`.
#[derive(Debug, Deserialize)]
struct DirectoryQuery {
    /// The alias to resolve; must be one of ours.
    room_alias: String,
}

/// `GET /v1/query/directory`: the room an alias of this server names.
///
/// Answers `{room_id, servers}`, the servers being those with a joined
/// member, ours first. An alias of another server, or one nobody holds, is
/// 404 `M_NOT_FOUND`; a string that is not an alias is 400 `M_INVALID_PARAM`.
async fn query_directory(
    State(state): State<AppState>,
    query: Result<Query<DirectoryQuery>, QueryRejection>,
    _origin: FederationOrigin,
) -> Result<Json<Value>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::missing_param(&err.body_text()))?;
    let target = local_target(&state, &query.room_alias).await?;
    Ok(Json(target.into_json()))
}

/// The query string of `GET /v1/query/profile`.
#[derive(Debug, Deserialize)]
struct ProfileQuery {
    /// The user to describe; must be one of ours.
    user_id: String,
    /// The one field wanted, when the caller wants only one.
    field: Option<String>,
}

/// `GET /v1/query/profile`: the profile of a local user, or one field of it.
///
/// A user ID that is invalid or of another server is 400 `M_INVALID_PARAM`; an
/// unknown, deactivated or erased local user is 404 `M_NOT_FOUND`. A field this server does not keep gives `{}`; a user
/// without an avatar has no `avatar_url` in the answer.
async fn query_profile(
    State(state): State<AppState>,
    query: Result<Query<ProfileQuery>, QueryRejection>,
    _origin: FederationOrigin,
) -> Result<Json<Value>, MatrixError> {
    let Query(query) = query.map_err(|err| MatrixError::missing_param(&err.body_text()))?;
    require_local_user_id(&state, &query.user_id)?;
    let profile = local_profile(&state, &query.user_id).await?;
    let mut fields = Map::new();
    fields.extend([(DISPLAYNAME.to_owned(), Value::from(profile.displayname))]);
    if let Some(avatar) = profile.avatar_url {
        fields.extend([(AVATAR_URL.to_owned(), Value::from(avatar))]);
    }
    if let Some(wanted) = query.field {
        fields.retain(|name, _value| *name == wanted);
    }
    Ok(Json(Value::Object(fields)))
}

#[cfg(test)]
mod tests;
