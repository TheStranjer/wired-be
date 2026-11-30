//! Profiles of users of other servers.
//!
//! [`profile`] answers a client's lookup of a remote user. A profile fetched
//! in the last ten minutes comes from `matrix_remote_profiles`; otherwise the
//! user's server is asked (`GET /_matrix/federation/v1/query/profile`) and its
//! answer is cached. The answers of the server that matter:
//!
//! - 403 (it limits lookups to users sharing a room, say) is passed on as 403
//!   `M_FORBIDDEN`, with its message;
//! - 404 means the user is unknown there: 404 `M_NOT_FOUND`;
//! - anything else (unreachable, timing out, an error, federation off) falls
//!   back to the profile in the latest member event held for the user, and
//!   404 when there is none.
//!
//! Spec: server-server API, "Querying for information" (`/query/profile`).

use chrono::{DateTime, Duration, Utc};
use serde_json::Value;
use url::form_urlencoded;

use crate::{
    matrix::{error::MatrixError, federation::client::FederationError},
    models::matrix_remote_profile::{self, RemoteProfile},
    state::AppState,
};

#[cfg(test)]
mod tests;

/// How long a fetched profile is served without asking again: ten minutes.
const CACHE_TTL_SECS: i64 = 600;
/// The path of the profile query on the remote server.
const QUERY_PATH: &str = "/_matrix/federation/v1/query/profile";
/// The message of the 404 for a user nobody has a profile of.
const NO_PROFILE_MESSAGE: &str = "Profile not found";
/// The message of the 403 when the remote server gives none.
const REFUSED_MESSAGE: &str = "The user's server refused the profile lookup";

/// The profile of `user_id`, a user of `server`.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when `server` refuses the lookup; 404 `M_NOT_FOUND` when
/// `server` does not know the user, or cannot be asked and no member event
/// of the user is held.
pub(super) async fn profile(
    state: &AppState,
    user_id: &str,
    server: &str,
) -> Result<RemoteProfile, MatrixError> {
    let now = Utc::now();
    let cached = matrix_remote_profile::get(&state.db, user_id).await?;
    if let Some(hit) = cached.filter(|row| is_fresh(row, now)) {
        return Ok(hit);
    }
    match fetch(state, user_id, server).await {
        Ok(fetched) => {
            matrix_remote_profile::upsert(&state.db, user_id, &fetched, now).await?;
            Ok(fetched)
        }
        Err(FederationError::Remote {
            status: 403, error, ..
        }) => {
            let message = if error.is_empty() {
                REFUSED_MESSAGE
            } else {
                error.as_str()
            };
            Err(MatrixError::forbidden(message))
        }
        Err(FederationError::Remote { status: 404, .. }) => {
            Err(MatrixError::not_found(NO_PROFILE_MESSAGE))
        }
        Err(_unreachable) => matrix_remote_profile::latest_member_profile(&state.db, user_id)
            .await?
            .ok_or_else(|| MatrixError::not_found(NO_PROFILE_MESSAGE)),
    }
}

/// Whether `row` was fetched within the cache lifetime before `now`.
fn is_fresh(row: &RemoteProfile, now: DateTime<Utc>) -> bool {
    row.fetched_at
        .is_some_and(|at| now.signed_duration_since(at) < Duration::seconds(CACHE_TTL_SECS))
}

/// Asks `server` for the whole profile of `user_id`.
async fn fetch(
    state: &AppState,
    user_id: &str,
    server: &str,
) -> Result<RemoteProfile, FederationError> {
    let matrix = state.matrix.as_ref().ok_or(FederationError::Disabled)?;
    let query: String = form_urlencoded::Serializer::new(String::new())
        .append_pair("user_id", user_id)
        .finish();
    let answer = matrix
        .federation
        .get_json(server, &format!("{QUERY_PATH}?{query}"))
        .await?;
    Ok(RemoteProfile {
        displayname: text_field(&answer, "displayname"),
        avatar_url: text_field(&answer, "avatar_url"),
        fetched_at: None,
    })
}

/// The string `name` of `answer`; `None` when it is absent, `null` or not a string.
fn text_field(answer: &Value, name: &str) -> Option<String> {
    answer.get(name).and_then(Value::as_str).map(str::to_owned)
}
