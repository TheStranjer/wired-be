//! Federation endpoints serving our users' devices and keys.
//!
//! Other servers read the end-to-end encryption keys of our users through
//! these:
//!
//! - `GET /v1/user/devices/{userId}`: a user's devices, device-list
//!   `stream_id` and master and self-signing keys;
//! - `POST /v1/user/keys/query`: device keys, master keys and self-signing
//!   keys of several users;
//! - `POST /v1/user/keys/claim`: one one-time key per device, or its fallback
//!   key, handed out at most once.
//!
//! The storage and the claim and query logic are those of the client API in
//! [`crate::matrix::e2ee`]. Only users of this server are answered about;
//! others in a request are ignored. A user-signing key is never served.
//!
//! Spec: server-server API, "Get all devices for a user", "Download device
//! identity keys" and "Claim one-time encryption keys".

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use ruma::OwnedUserId;
use serde::Deserialize;
use serde_json::{Value, json};

use super::auth::{FederationOrigin, FederationRequest};
use crate::{
    matrix::{
        e2ee::{
            claim::claim_keys,
            query::query_keys,
            remote::{ClaimRequest, DeviceFilter, NoRemoteKeys},
            user_devices::{UserDevices, user_devices},
        },
        error::MatrixError,
    },
    state::AppState,
};

/// The message of the 404 answered for a user this server does not have.
const UNKNOWN_USER_MESSAGE: &str = "Unknown user";

/// The body of `POST /v1/user/keys/query`.
#[derive(Clone, Debug, Deserialize)]
struct QueryBody {
    /// The users to query and their devices; an empty list means every device.
    device_keys: DeviceFilter,
}

/// The body of `POST /v1/user/keys/claim`.
#[derive(Clone, Debug, Deserialize)]
struct ClaimBody {
    /// Per user and device, the algorithm of the key wanted.
    one_time_keys: ClaimRequest,
}

/// The keys area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v1/user/devices/{user_id}", get(devices))
        .route("/v1/user/keys/query", post(query))
        .route("/v1/user/keys/claim", post(claim))
}

/// The entries of `wanted` for users of `server_name`.
fn local_only<T: Clone>(
    server_name: &str,
    wanted: &BTreeMap<OwnedUserId, T>,
) -> BTreeMap<OwnedUserId, T> {
    wanted
        .iter()
        .filter(|(user, _wanted)| user.server_name().as_str() == server_name)
        .map(|(user, value)| (user.clone(), value.clone()))
        .collect()
}

/// `GET /v1/user/devices/{userId}`: the devices and signing keys of a local user.
///
/// A user of another server, or one this server does not have, is 404
/// `M_NOT_FOUND`.
async fn devices(
    State(state): State<AppState>,
    Path(user_id): Path<String>,
    _origin: FederationOrigin,
) -> Result<Json<UserDevices>, MatrixError> {
    let user = OwnedUserId::try_from(user_id.as_str())
        .map_err(|_invalid| MatrixError::invalid_param("The user ID is not valid"))?;
    if user.server_name().as_str() != state.config.matrix.server_name {
        return Err(MatrixError::not_found(UNKNOWN_USER_MESSAGE));
    }
    let found = user_devices(&state.db, &user)
        .await?
        .ok_or_else(|| MatrixError::not_found(UNKNOWN_USER_MESSAGE))?;
    Ok(Json(found))
}

/// `POST /v1/user/keys/query`: device and cross-signing keys of local users.
///
/// Master and self-signing keys come with the device keys, with the stored
/// signatures merged in. There is no viewer, so no user-signing key is read,
/// and none is answered.
async fn query(
    State(state): State<AppState>,
    request: FederationRequest<QueryBody>,
) -> Result<Json<Value>, MatrixError> {
    let server_name = &state.config.matrix.server_name;
    let wanted = local_only(server_name, &request.body.device_keys);
    let answer = query_keys(&state.db, server_name, "", &NoRemoteKeys, &wanted).await?;
    Ok(Json(json!({
        "device_keys": answer.device_keys,
        "master_keys": answer.cross_signing.master,
        "self_signing_keys": answer.cross_signing.self_signing,
    })))
}

/// `POST /v1/user/keys/claim`: one one-time key per device, or its fallback key.
///
/// The claim is the client endpoint's: atomic, so a key goes to one caller.
async fn claim(
    State(state): State<AppState>,
    request: FederationRequest<ClaimBody>,
) -> Result<Json<Value>, MatrixError> {
    let server_name = &state.config.matrix.server_name;
    let wanted = local_only(server_name, &request.body.one_time_keys);
    let answer = claim_keys(&state.db, server_name, &NoRemoteKeys, &wanted).await?;
    Ok(Json(json!({ "one_time_keys": answer.one_time_keys })))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only users of the named server are kept.
    #[test]
    fn local_only_drops_other_servers() {
        let mut wanted: BTreeMap<OwnedUserId, u8> = BTreeMap::new();
        for (user, value) in [("@a:here.test", 1), ("@b:there.test", 2)] {
            let user = OwnedUserId::try_from(user).expect("a user id");
            let _previous = wanted.insert(user, value);
        }
        let kept = local_only("here.test", &wanted);
        let users: Vec<String> = kept.keys().map(ToString::to_string).collect();
        assert_eq!(users, ["@a:here.test"]);
    }

    /// The router builds with its routes.
    #[test]
    fn the_router_builds() {
        let _router: Router<AppState> = router();
    }
}
