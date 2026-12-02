//! Client API profile endpoints: `/v3/profile/{userId}` and its fields.
//!
//! A local user's Matrix profile comes from the `WiredBE` account: the display
//! name is `users.name` (the localpart when that is empty) and the avatar is
//! the `mxc://` URI in `matrix_profiles`. Reads need no authentication.
//! Writes are for the caller's own profile only: a display name goes through
//! [`update_display_name`], the model function behind
//! `PATCH /api/v1/accounts/update_credentials`, with its length rules and its
//! profile-change event; an avatar is any string of at most 1000 characters
//! (empty clears it), and a well-formed `mxc://<server>/<id>` of this server's
//! own files also becomes the `WiredBE` avatar ([`avatar_sync`]).
//!
//! Users of other servers are asked over federation (see the private `remote` module): their
//! profile is fetched from `/v1/query/profile`, cached for ten minutes, and
//! read from the latest member event held for them when their server cannot
//! be reached. Any profile field other than `displayname` and `avatar_url`
//! answers 404; writing such a field is 403 `M_FORBIDDEN`.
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
    matrix::{
        appservice::query,
        auth::{MatrixUser, deny_if_suspended},
        avatar_sync,
        error::MatrixError,
        json::MatrixJson,
    },
    models::{
        matrix_profile,
        user::{self, User, update_display_name},
    },
    protocols::events::{AccountEvent, dispatch},
    state::AppState,
};

mod remote;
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
/// The most characters an `avatar_url` may have (Synapse's `MAX_AVATAR_URL_LEN`).
const MAX_AVATAR_URL_CHARS: usize = 1000;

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
    /// The new avatar, normally an `mxc://<server>/<id>` URI; empty clears it.
    avatar_url: String,
}

/// A local user's profile as Matrix serves it.
#[derive(Debug)]
pub struct LocalProfile {
    /// The display name: the account's own, else its Matrix localpart.
    pub displayname: String,
    /// The `mxc://` avatar, when one was set.
    pub avatar_url: Option<String>,
}

/// A user's profile, wherever the user lives; a field is `None` when unset.
#[derive(Debug)]
struct Profile {
    /// The display name, if the user has one.
    displayname: Option<String>,
    /// The `mxc://` avatar, if the user has one.
    avatar_url: Option<String>,
}

/// Where a well-formed user ID lives.
enum Home<'a> {
    /// This server.
    Local,
    /// Another server, by name.
    Remote(&'a str),
}

/// Whether `server` has a well-formed optional port: nothing, or `:` and 1 to 5 digits.
fn port_is_valid(server: &str) -> bool {
    let after_host = server.strip_prefix('[').map_or_else(
        || {
            Some(
                server
                    .find(':')
                    .map_or("", |at| server.get(at..).unwrap_or_default()),
            )
        },
        |rest| rest.split_once(']').map(|(_literal, tail)| tail),
    );
    after_host.is_some_and(|tail| {
        tail.is_empty()
            || tail.strip_prefix(':').is_some_and(|port| {
                (1..=5).contains(&port.len()) && port.bytes().all(|byte| byte.is_ascii_digit())
            })
    })
}

/// Where `user_id` lives.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` when `user_id` is not `@localpart:server_name`, or
/// its server name has a port that is not a number.
fn home_of<'a>(state: &AppState, user_id: &'a str) -> Result<Home<'a>, MatrixError> {
    let (_, server) = user_id
        .strip_prefix('@')
        .and_then(|rest| rest.split_once(':'))
        .filter(|(localpart, server)| {
            !localpart.is_empty() && !server.is_empty() && port_is_valid(server)
        })
        .ok_or_else(|| MatrixError::invalid_param("Invalid user ID"))?;
    if server.eq_ignore_ascii_case(&state.config.matrix.server_name) {
        Ok(Home::Local)
    } else {
        Ok(Home::Remote(server))
    }
}

/// Refuses a `user_id` that is invalid or not on this server.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a malformed ID or one of another server.
pub fn require_local_user_id(state: &AppState, user_id: &str) -> Result<(), MatrixError> {
    match home_of(state, user_id)? {
        Home::Local => Ok(()),
        Home::Remote(_) => Err(MatrixError::invalid_param("User is not on this server")),
    }
}

/// The account behind `user_id`, a local and live Matrix user.
///
/// A missing user of an application service's namespace is asked of the
/// service first ([`query::account`]), for profile lookups and invites alike.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a malformed ID; 404 `M_NOT_FOUND` for a user of
/// another server, an unknown localpart, or a deactivated or erased account.
async fn find_local_user(state: &AppState, user_id: &str) -> Result<User, MatrixError> {
    let not_found = || MatrixError::not_found(NO_PROFILE_MESSAGE);
    let Home::Local = home_of(state, user_id)? else {
        return Err(not_found());
    };
    let account = query::account(state, user_id)
        .await?
        .filter(|account| account.deactivated_at.is_none() && !account.erased)
        .ok_or_else(not_found)?;
    user::get_by_id(&state.db, account.user_id)
        .await?
        .ok_or_else(not_found)
}

/// The profile of `user_id`, local or remote.
///
/// # Errors
///
/// As [`local_profile`] for a local user, as [`remote::profile`] for a remote one.
async fn profile_of(state: &AppState, user_id: &str) -> Result<Profile, MatrixError> {
    match home_of(state, user_id)? {
        Home::Local => {
            let local = local_profile(state, user_id).await?;
            Ok(Profile {
                displayname: Some(local.displayname),
                avatar_url: local.avatar_url,
            })
        }
        Home::Remote(server) => {
            let remote = remote::profile(state, user_id, server).await?;
            Ok(Profile {
                displayname: remote.displayname,
                avatar_url: remote.avatar_url,
            })
        }
    }
}

/// The profile of the local user `user_id`.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a malformed ID; 404 `M_NOT_FOUND` for a user of
/// another server, an unknown localpart, or a deactivated or erased account.
pub async fn local_profile(state: &AppState, user_id: &str) -> Result<LocalProfile, MatrixError> {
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
    let profile = profile_of(&state, &user_id).await?;
    let mut body = Map::new();
    if let Some(name) = profile.displayname {
        body.extend([("displayname".to_owned(), Value::from(name))]);
    }
    if let Some(avatar) = profile.avatar_url {
        body.extend([("avatar_url".to_owned(), Value::from(avatar))]);
    }
    Ok(Json(Value::Object(body)))
}

/// `GET /v3/profile/{userId}/displayname`: `{}` for a remote user without one.
async fn get_displayname(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let profile = profile_of(&state, &user_id).await?;
    Ok(profile.displayname.map_or_else(
        || object([]),
        |name| object([("displayname", Value::from(name))]),
    ))
}

/// `GET /v3/profile/{userId}/avatar_url`: `{}` for a user without an avatar.
async fn get_avatar_url(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let profile = profile_of(&state, &user_id).await?;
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
    deny_if_suspended(&caller)?;
    require_self(&caller, &user_id)?;
    let name = sanitized_name(&body.displayname, state.config.max_display_name_chars)?;
    let updated = update_display_name(&state.db, &caller.user, &name)
        .await?
        .ok_or_else(|| AppError::Internal("profile update matched no row".to_owned()))?;
    dispatch(&state, &updated, AccountEvent::ProfileChanged).await;
    Ok(object([]))
}

/// `PUT /v3/profile/{userId}/avatar_url`: stores the caller's avatar.
///
/// Any string of at most 1000 characters is kept, as Synapse does; the empty
/// string clears the avatar. A well-formed `mxc://` file of this server also
/// becomes their `WiredBE` avatar; see [`avatar_sync::adopt_avatar`].
async fn put_avatar_url(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(user_id): Path<String>,
    MatrixJson(body): MatrixJson<AvatarBody>,
) -> Result<Json<Value>, MatrixError> {
    deny_if_suspended(&caller)?;
    require_self(&caller, &user_id)?;
    if body.avatar_url.chars().count() > MAX_AVATAR_URL_CHARS {
        return Err(MatrixError::invalid_param(&format!(
            "Avatar URL is too long (max {MAX_AVATAR_URL_CHARS})"
        )));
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
