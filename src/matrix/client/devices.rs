//! Client API device management endpoints.
//!
//! `GET /v3/devices`, `GET`, `PUT` and `DELETE /v3/devices/{deviceId}` and
//! `POST /v3/delete_devices`. A device is one signed-in client of the caller;
//! the endpoints never show or touch another account's. Deleting needs
//! user-interactive authentication with the account password, and goes
//! through [`delete_device_fully`], the cleanup `/logout` shares. A caller
//! whose account has no password (it signed in through OAuth only) cannot
//! pass that stage: it is answered 401 with the flows and a `msg` that points
//! to the account management page, where the sessions can be ended instead.
//! A new display name is a device-list change, like a deleted device.

#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{Path, State},
    http::StatusCode,
    routing::{get, post},
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use url::form_urlencoded::byte_serialize;

use super::auth::{account_management_uri, check_device_id};
use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser,
        e2ee::{
            device_list::{notify_device_list_change, record_device_update},
            devices::delete_device_fully,
        },
        error::MatrixError,
        json::MatrixJson,
        uia::{Completed, Flow, PASSWORD, UiaContext, UiaSession, require_uia},
    },
    models::matrix_device::{self, MatrixDevice},
    state::AppState,
};

/// The most characters a device display name may have, Synapse's limit.
const MAX_DISPLAY_NAME_CHARS: usize = 100;

/// The one way to authenticate a deletion: the account password.
const DELETE_FLOWS: [Flow; 1] = [Flow::new(&[PASSWORD])];

/// The devices area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/devices", get(list_devices))
        .route(
            "/v3/devices/{device_id}",
            get(get_device).put(update_device).delete(delete_device),
        )
        .route("/v3/delete_devices", post(delete_devices))
}

/// A database failure of this module's own, in Matrix's shape.
fn database(err: sqlx::Error) -> MatrixError {
    MatrixError::from(AppError::from(err))
}

/// The 404 for a device the caller does not have.
fn unknown_device() -> MatrixError {
    MatrixError::not_found("Unknown device")
}

/// The JSON of `device`; the members it has no value for are left out.
fn device_json(device: &MatrixDevice) -> Value {
    let mut fields = Map::new();
    fields.extend([(
        "device_id".to_owned(),
        Value::from(device.device_id.clone()),
    )]);
    let optional = [
        ("display_name", device.display_name.clone().map(Value::from)),
        ("last_seen_ip", device.last_seen_ip.clone().map(Value::from)),
        (
            "last_seen_ts",
            device
                .last_seen_ts
                .map(|seen| Value::from(seen.timestamp_millis())),
        ),
    ];
    fields.extend(
        optional
            .into_iter()
            .filter_map(|(key, value)| value.map(|present| (key.to_owned(), present))),
    );
    Value::Object(fields)
}

/// `GET /v3/devices`: every device of the caller, oldest first.
async fn list_devices(
    State(state): State<AppState>,
    caller: MatrixUser,
) -> Result<Json<Value>, MatrixError> {
    let devices = matrix_device::list_for_user(&state.db, caller.user.id).await?;
    let listed: Vec<Value> = devices.iter().map(device_json).collect();
    Ok(Json(json!({ "devices": listed })))
}

/// `GET /v3/devices/{deviceId}`: one device of the caller.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` for an unknown device and for another account's.
async fn get_device(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(device_id): Path<String>,
) -> Result<Json<Value>, MatrixError> {
    let device = matrix_device::get(&state.db, caller.user.id, &device_id)
        .await?
        .ok_or_else(unknown_device)?;
    Ok(Json(device_json(&device)))
}

/// The body of `PUT /v3/devices/{deviceId}`.
#[derive(Debug, Deserialize)]
struct UpdateDevice {
    /// The new display name; without it nothing changes.
    display_name: Option<String>,
}

/// Whether the caller is an application service with `io.element.msc4190`.
///
/// Such a service creates and deletes its users' devices itself.
fn manages_devices(state: &AppState, caller: &MatrixUser) -> bool {
    state.matrix.as_deref().is_some_and(|matrix| {
        matrix
            .app_services
            .manages_devices(caller.app_service.as_deref())
    })
}

/// Refuses a display name longer than [`MAX_DISPLAY_NAME_CHARS`].
fn check_display_name(name: Option<&str>) -> Result<(), MatrixError> {
    if name.is_some_and(|name| name.chars().count() > MAX_DISPLAY_NAME_CHARS) {
        return Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            "M_TOO_LARGE",
            "Device display name is too long (max 100)",
        ));
    }
    Ok(())
}

/// Creates the device `device_id` of the caller, without a token, and records the change.
async fn create(
    state: &AppState,
    caller: &MatrixUser,
    device_id: &str,
    display_name: Option<&str>,
) -> Result<(), MatrixError> {
    check_device_id(Some(device_id))?;
    check_display_name(display_name)?;
    let mut tx = state.db.begin().await.map_err(database)?;
    matrix_device::upsert(&mut *tx, caller.user.id, device_id, display_name)
        .await
        .map(drop)?;
    record_device_update(&mut *tx, caller.user_id.as_str(), device_id, false).await?;
    tx.commit().await.map_err(database)?;
    notify_device_list_change(state, caller.user_id.as_str()).await;
    Ok(())
}

/// `PUT /v3/devices/{deviceId}`: sets the display name of one device of the caller.
///
/// A display name that differs from the stored one is a device-list change. For
/// an application service with `io.element.msc4190` a missing device is
/// created, answered 201.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` for an unknown device and for another account's, 400
/// `M_TOO_LARGE` for a name over 100 characters, 400 `M_INVALID_PARAM` for a
/// new device whose id no device may have.
async fn update_device(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(device_id): Path<String>,
    MatrixJson(body): MatrixJson<UpdateDevice>,
) -> Result<(StatusCode, Json<Value>), MatrixError> {
    let name = body.display_name.as_deref();
    let Some(device) = matrix_device::get(&state.db, caller.user.id, &device_id).await? else {
        if !manages_devices(&state, &caller) {
            return Err(unknown_device());
        }
        create(&state, &caller, &device_id, name).await?;
        return Ok((StatusCode::CREATED, Json(json!({}))));
    };
    check_display_name(name)?;
    if let Some(name) = name
        && device.display_name.as_deref() != Some(name)
    {
        rename(&state, &caller, &device_id, name).await?;
    }
    Ok((StatusCode::OK, Json(json!({}))))
}

/// Gives the caller's device `device_id` the display name `name` and records the change.
async fn rename(
    state: &AppState,
    caller: &MatrixUser,
    device_id: &str,
    name: &str,
) -> Result<(), MatrixError> {
    let mut tx = state.db.begin().await.map_err(database)?;
    if !matrix_device::rename(&mut *tx, caller.user.id, device_id, name).await? {
        return Err(unknown_device());
    }
    record_device_update(&mut *tx, caller.user_id.as_str(), device_id, false).await?;
    tx.commit().await.map_err(database)?;
    notify_device_list_change(state, caller.user_id.as_str()).await;
    Ok(())
}

/// The request body, or `{}` for a request that sent none.
fn parse_body(bytes: &Bytes) -> Result<Value, MatrixError> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Ok(json!({}));
    }
    serde_json::from_slice(bytes)
        .map_err(|err| MatrixError::not_json(&format!("Content not JSON: {err}")))
}

/// The 401 for a caller whose account has no password to prove.
///
/// It carries the flows like any challenge, but no session: the stage cannot
/// be completed. `msg` sends the user to `manage_url` instead.
fn no_password(manage_url: &str) -> MatrixError {
    let mut fields = Map::new();
    fields.extend([
        ("flows".to_owned(), json!([{ "stages": [PASSWORD] }])),
        ("params".to_owned(), json!({ PASSWORD: {} })),
        ("completed".to_owned(), json!([])),
        (
            "msg".to_owned(),
            Value::from(format!(
                "This account has no password, so this action cannot be authorised from the \
                 client. Manage your sessions at {manage_url}"
            )),
        ),
    ]);
    MatrixError::uia_challenge(fields)
}

/// Requires the caller to pass the password stage in `body`'s `auth`.
///
/// `manage_url` is where a caller with no password is sent.
async fn authorise(
    state: &AppState,
    caller: &MatrixUser,
    body: &Value,
    manage_url: &str,
) -> Result<Completed, MatrixError> {
    if caller.user.password_hash.is_none() {
        return Err(no_password(manage_url));
    }
    let ctx = UiaContext {
        state,
        user: Some(&caller.user),
        now: Utc::now(),
    };
    require_uia(&ctx, &DELETE_FLOWS, body).await
}

/// Deletes the caller's devices `device_ids` with [`delete_device_fully`] in one transaction.
///
/// Ids the caller has no device for are skipped.
async fn remove_devices(
    state: &AppState,
    caller: &MatrixUser,
    device_ids: &[String],
) -> Result<(), MatrixError> {
    let mut tx = state.db.begin().await.map_err(database)?;
    let mut removed = false;
    for device_id in device_ids {
        removed |= delete_device_fully(&mut tx, caller.user.id, caller.user_id.as_str(), device_id)
            .await?;
    }
    tx.commit().await.map_err(database)?;
    if removed {
        notify_device_list_change(state, caller.user_id.as_str()).await;
    }
    Ok(())
}

/// `DELETE /v3/devices/{deviceId}`: deletes one device of the caller, after UIA.
///
/// The body is optional on the first request. A device the caller does not
/// have is not an error once the authentication is done, as in Synapse. An
/// application service with `io.element.msc4190` needs no UIA.
///
/// # Errors
///
/// 401 with the flows until the password stage is passed, and for an account
/// with no password; 400 `M_NOT_JSON` for a body that is not JSON.
async fn delete_device(
    State(state): State<AppState>,
    caller: MatrixUser,
    Path(device_id): Path<String>,
    body: Bytes,
) -> Result<Json<Value>, MatrixError> {
    let body = parse_body(&body)?;
    if manages_devices(&state, &caller) {
        remove_devices(&state, &caller, &[device_id]).await?;
        return Ok(Json(json!({})));
    }
    let encoded: String = byte_serialize(device_id.as_bytes()).collect();
    let manage_url = format!(
        "{}?action=org.matrix.session_end&device_id={encoded}",
        account_management_uri(&state.config)
    );
    let done = authorise(&state, &caller, &body, &manage_url).await?;
    remove_devices(&state, &caller, &[device_id]).await?;
    UiaSession::delete(&state.db, &done.session_id).await?;
    Ok(Json(json!({})))
}

/// The `devices` member of a `POST /v3/delete_devices` body.
fn device_ids(body: &Value) -> Result<Vec<String>, MatrixError> {
    let listed = body
        .get("devices")
        .ok_or_else(|| MatrixError::missing_param("Missing devices"))?
        .as_array()
        .ok_or_else(|| MatrixError::bad_json("devices must be an array"))?;
    listed
        .iter()
        .map(|entry| {
            entry
                .as_str()
                .map(str::to_owned)
                .ok_or_else(|| MatrixError::bad_json("devices must hold device ids"))
        })
        .collect()
}

/// `POST /v3/delete_devices`: deletes several devices of the caller, after UIA.
///
/// An application service with `io.element.msc4190` needs no UIA.
///
/// # Errors
///
/// 400 `M_MISSING_PARAM` without `devices`, 400 `M_BAD_JSON` when it is not a
/// list of strings, and the authentication errors of [`delete_device`].
async fn delete_devices(
    State(state): State<AppState>,
    caller: MatrixUser,
    MatrixJson(body): MatrixJson<Value>,
) -> Result<Json<Value>, MatrixError> {
    let ids = device_ids(&body)?;
    if manages_devices(&state, &caller) {
        remove_devices(&state, &caller, &ids).await?;
        return Ok(Json(json!({})));
    }
    let manage_url = format!(
        "{}?action=org.matrix.sessions_list",
        account_management_uri(&state.config)
    );
    let done = authorise(&state, &caller, &body, &manage_url).await?;
    remove_devices(&state, &caller, &ids).await?;
    UiaSession::delete(&state.db, &done.session_id).await?;
    Ok(Json(json!({})))
}
