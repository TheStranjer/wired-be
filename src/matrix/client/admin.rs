//! Matrix admin endpoints under the client API.
//!
//! `GET /v3/admin/whois/{userId}` lists a local user's devices with where and
//! when each was last seen. The caller must be the user themself or a
//! `WiredBE` admin (`users.is_admin`); anyone else is 403 `M_FORBIDDEN`,
//! decided before the account is looked up, so a refusal reveals nothing about
//! which users exist. An admin asking after a user that is not on this server
//! gets 400 `M_INVALID_PARAM`, and one asking after a user with no Matrix
//! account gets 404 `M_NOT_FOUND`.
//!
//! The answer is `{user_id, devices: {device_id: {sessions: [{connections:
//! [{ip, last_seen, user_agent}]}]}}}`. Each device is one session with one
//! connection, built from the last-seen columns of `matrix_devices`: a device
//! that has made no request yet has no connection, and a member the device
//! has no value for is left out. `last_seen` is milliseconds since the epoch.
//!
//! Spec: client-server API, "Server administration".

#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    extract::{Path, State},
    routing::get,
};
use ruma::OwnedUserId;
use serde_json::{Map, Value, json};

use crate::{
    matrix::{auth::MatrixUser, error::MatrixError},
    models::{
        matrix_account,
        matrix_device::{self, MatrixDevice},
        user::admin::Role,
    },
    state::AppState,
};

/// The message of the 403 for a caller who may not look the user up.
const NOT_ALLOWED_MESSAGE: &str = "You are not allowed to look up this user";

/// The admin area's routes.
pub fn router() -> Router<AppState> {
    Router::new().route("/v3/admin/whois/{user_id}", get(whois))
}

/// The connection `device` last made, or `None` when it has made no request.
fn connection_json(device: &MatrixDevice) -> Option<Value> {
    let seen = device.last_seen_ts?;
    let optional = [
        ("ip", device.last_seen_ip.clone().map(Value::from)),
        (
            "user_agent",
            device.last_seen_user_agent.clone().map(Value::from),
        ),
    ];
    let mut fields = Map::new();
    fields.extend(
        optional
            .into_iter()
            .filter_map(|(key, value)| value.map(|present| (key.to_owned(), present))),
    );
    fields.extend([("last_seen".to_owned(), Value::from(seen.timestamp_millis()))]);
    Some(Value::Object(fields))
}

/// The `DeviceInfo` of `device`: its one session, with its last connection.
fn device_info(device: &MatrixDevice) -> Value {
    let connections: Vec<Value> = connection_json(device).into_iter().collect();
    json!({ "sessions": [{ "connections": connections }] })
}

/// The `whois` answer for `user_id` and its `devices`.
fn answer(user_id: &OwnedUserId, devices: &[MatrixDevice]) -> Value {
    let listed: Map<String, Value> = devices
        .iter()
        .map(|device| (device.device_id.clone(), device_info(device)))
        .collect();
    json!({ "user_id": user_id.as_str(), "devices": listed })
}

/// `GET /v3/admin/whois/{userId}`: the devices of a user, for an admin or the user.
async fn whois(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(raw): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let target = OwnedUserId::try_from(raw.as_str())
        .map_err(|_malformed| MatrixError::invalid_param("The user ID is not a valid Matrix ID"))?;
    if target != caller.user_id && !Role::Admin.holds(&caller.user) {
        return Err(MatrixError::forbidden(NOT_ALLOWED_MESSAGE));
    }
    if !target
        .server_name()
        .as_str()
        .eq_ignore_ascii_case(&state.config.matrix.server_name)
    {
        return Err(MatrixError::invalid_param(
            "Can only look up users of this server",
        ));
    }
    let account = matrix_account::get_by_localpart(&state.db, target.localpart())
        .await?
        .ok_or_else(|| MatrixError::not_found("Unknown user"))?;
    let devices = matrix_device::list_for_user(&state.db, account.user_id).await?;
    Ok(Json(answer(&target, &devices)))
}
