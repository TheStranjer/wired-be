//! Client API profile endpoints: `/v3/profile/{userId}` and its fields.
//!
//! A local user's Matrix profile comes from the `WiredBE` account: the display
//! name is `users.name` (the localpart when that is empty) and the avatar is
//! the `mxc://` URI in `matrix_profiles`. Reads need no authentication.
//! Writes are for the caller's own profile only: a display name goes through
//! [`update_display_name`], the model function behind
//! `PATCH /api/v1/accounts/update_credentials`, with its length rules and its
//! profile-change event; an avatar is stored once it is a well-formed
//! `mxc://<server>/<id>`, and one of this server's own files also becomes the
//! `WiredBE` avatar ([`avatar_sync`]).
//!
//! Users of other servers answer 404 for now (federated profile queries are
//! not served), and so does any profile field other than `displayname` and
//! `avatar_url`; writing such a field is 403 `M_FORBIDDEN`.
//!
//! Spec: client-server API, "Profiles".

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::get,
};
use serde::Deserialize;
use serde_json::{Map, Value};

use crate::{
    api::accounts::profile_text::sanitized_name,
    error::AppError,
    matrix::{auth::MatrixUser, avatar_sync, error::MatrixError, json::MatrixJson},
    models::{
        matrix_account, matrix_profile,
        user::{self, User, update_display_name},
    },
    protocols::events::{AccountEvent, dispatch},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The message of the 404 for a user this server has no profile for.
const NO_PROFILE_MESSAGE: &str = "Profile not found";
/// The message of the 404 for a profile field this server does not keep.
const NO_FIELD_MESSAGE: &str = "Profile field not found";
/// The message of the 403 for writing someone else's profile.
const OTHER_USER_MESSAGE: &str = "Cannot set another user's profile";
/// The message of the 403 for writing a profile field this server does not keep.
const FIELD_READ_ONLY_MESSAGE: &str = "This profile field cannot be set";
/// The most bytes the server name of an `mxc://` URI may take.
const MXC_SERVER_MAX_BYTES: usize = 255;

/// The profile area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/profile/{userId}", get(get_profile))
        .route(
            "/v3/profile/{userId}/displayname",
            get(get_displayname).put(put_displayname),
        )
        .route(
            "/v3/profile/{userId}/avatar_url",
            get(get_avatar_url).put(put_avatar_url),
        )
        .route(
            "/v3/profile/{userId}/{field}",
            get(get_unknown_field).put(put_unknown_field),
        )
}

/// The body of `PUT /v3/profile/{userId}/displayname`.
#[derive(Debug, Deserialize)]
struct DisplaynameBody {
    /// The new display name.
    displayname: String,
}

/// The body of `PUT /v3/profile/{userId}/avatar_url`.
#[derive(Debug, Deserialize)]
struct AvatarBody {
    /// The new avatar, an `mxc://<server>/<id>` URI.
    avatar_url: String,
}

/// A local user's profile as Matrix serves it.
#[derive(Debug)]
struct LocalProfile {
    /// The display name: the account's own, else its Matrix localpart.
    displayname: String,
    /// The `mxc://` avatar, when one was set.
    avatar_url: Option<String>,
}

/// The localpart of `user_id` when it names a user of this server.
///
/// `None` for a well-formed ID of another server.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when `user_id` is not `@localpart:server_name`.
fn local_localpart<'a>(state: &AppState, user_id: &'a str) -> Result<Option<&'a str>, MatrixError> {
    let (localpart, server) = user_id
        .strip_prefix('@')
        .and_then(|rest| rest.split_once(':'))
        .filter(|(localpart, server)| !localpart.is_empty() && !server.is_empty())
        .ok_or_else(|| MatrixError::invalid_param("Invalid user ID"))?;
    let local = server.eq_ignore_ascii_case(&state.config.matrix.server_name);
    Ok(local.then_some(localpart))
}

/// The account behind `user_id`, a local and live Matrix user.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a malformed ID; 404 `M_NOT_FOUND` for a user of
/// another server, an unknown localpart or a deactivated account.
async fn find_local_user(state: &AppState, user_id: &str) -> Result<User, MatrixError> {
    let not_found = || MatrixError::not_found(NO_PROFILE_MESSAGE);
    let localpart = local_localpart(state, user_id)?.ok_or_else(not_found)?;
    let account = matrix_account::get_by_localpart(&state.db, localpart)
        .await?
        .filter(|account| account.deactivated_at.is_none())
        .ok_or_else(not_found)?;
    user::get_by_id(&state.db, account.user_id)
        .await?
        .ok_or_else(not_found)
}

/// The profile of the local user `user_id`.
async fn local_profile(state: &AppState, user_id: &str) -> Result<LocalProfile, MatrixError> {
    let account = find_local_user(state, user_id).await?;
    let avatar_url = matrix_profile::avatar_mxc(&state.db, account.id).await?;
    let displayname = if account.name.is_empty() {
        account.nickname
    } else {
        account.name
    };
    Ok(LocalProfile {
        displayname,
        avatar_url,
    })
}

/// A JSON object of the given `(key, value)` pairs.
fn object<const N: usize>(pairs: [(&str, Value); N]) -> Json<Value> {
    let mut body = Map::new();
    body.extend(pairs.map(|(key, value)| (key.to_owned(), value)));
    Json(Value::Object(body))
}

/// `GET /v3/profile/{userId}`: the whole profile.
async fn get_profile(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let profile = local_profile(&state, &user_id).await?;
    let mut body = Map::new();
    body.extend([("displayname".to_owned(), Value::from(profile.displayname))]);
    if let Some(avatar) = profile.avatar_url {
        body.extend([("avatar_url".to_owned(), Value::from(avatar))]);
    }
    Ok(Json(Value::Object(body)))
}

/// `GET /v3/profile/{userId}/displayname`.
async fn get_displayname(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let profile = local_profile(&state, &user_id).await?;
    Ok(object([("displayname", Value::from(profile.displayname))]))
}

/// `GET /v3/profile/{userId}/avatar_url`: `{}` for a user without an avatar.
async fn get_avatar_url(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let profile = local_profile(&state, &user_id).await?;
    Ok(profile.avatar_url.map_or_else(
        || object([]),
        |avatar| object([("avatar_url", Value::from(avatar))]),
    ))
}

/// `GET /v3/profile/{userId}/{field}` for a field this server does not keep: always 404.
async fn get_unknown_field(
    State(state): State<AppState>,
    Path((user_id, _field)): Path<(String, String)>,
) -> Result<Json<Value>, MatrixError> {
    drop(local_profile(&state, &user_id).await?);
    Err(MatrixError::not_found(NO_FIELD_MESSAGE))
}

/// Refuses a write to a profile that is not the caller's own.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when `user_id` is not the caller's Matrix user ID.
fn require_self(caller: &MatrixUser, user_id: &str) -> Result<(), MatrixError> {
    if caller.user_id.as_str() == user_id {
        Ok(())
    } else {
        Err(MatrixError::forbidden(OTHER_USER_MESSAGE))
    }
}

/// `PUT /v3/profile/{userId}/displayname`: renames the caller's `WiredBE` account.
async fn put_displayname(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(user_id): Path<String>,
    MatrixJson(body): MatrixJson<DisplaynameBody>,
) -> Result<Json<Value>, MatrixError> {
    require_self(&caller, &user_id)?;
    let name = sanitized_name(&body.displayname, state.config.max_display_name_chars)?;
    let updated = update_display_name(&state.db, &caller.user, &name)
        .await?
        .ok_or_else(|| AppError::Internal("profile update matched no row".to_owned()))?;
    dispatch(&state, &updated, AccountEvent::ProfileChanged).await;
    Ok(object([]))
}

/// Whether `uri` is `mxc://<server>/<id>`.
///
/// The server name is non-empty, at most 255 bytes, and made of letters,
/// digits and `. - : [ ]`; the media ID is non-empty and made of letters,
/// digits, `_` and `-`.
fn is_mxc_uri(uri: &str) -> bool {
    let Some((server, media_id)) = uri
        .strip_prefix("mxc://")
        .and_then(|rest| rest.split_once('/'))
    else {
        return false;
    };
    let server_ok = !server.is_empty()
        && server.len() <= MXC_SERVER_MAX_BYTES
        && server
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c));
    let id_ok = !media_id.is_empty()
        && media_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    server_ok && id_ok
}

/// `PUT /v3/profile/{userId}/avatar_url`: stores the caller's `mxc://` avatar.
///
/// A file of this server also becomes their `WiredBE` avatar; see [`avatar_sync::adopt_avatar`].
async fn put_avatar_url(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(user_id): Path<String>,
    MatrixJson(body): MatrixJson<AvatarBody>,
) -> Result<Json<Value>, MatrixError> {
    require_self(&caller, &user_id)?;
    if !is_mxc_uri(&body.avatar_url) {
        return Err(MatrixError::invalid_param(
            "avatar_url must be an mxc://<server>/<id> URI",
        ));
    }
    avatar_sync::adopt_avatar(&state, &caller.user, &body.avatar_url).await?;
    Ok(object([]))
}

/// `PUT /v3/profile/{userId}/{field}` for a field this server does not keep: always 403.
async fn put_unknown_field(
    _caller: MatrixUser,
    Path((_user_id, _field)): Path<(String, String)>,
) -> Result<Json<Value>, MatrixError> {
    Err(MatrixError::forbidden(FIELD_READ_ONLY_MESSAGE))
}
