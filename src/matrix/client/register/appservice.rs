//! `m.login.application_service` registration: a service registers its users.
//!
//! No user-interactive auth, whatever `MATRIX_REGISTRATION` says: the
//! `as_token` is the authority. The account is the internal, Matrix-only kind
//! [`create_user`] writes.

use axum::{Json, http::StatusCode};
use serde_json::{Value, json};

use super::{RegisterBody, USERNAME_TAKEN, parsed_body};
use crate::{
    matrix::{
        appservice::{AppService, LOGIN_UNSUPPORTED, account::create_user},
        auth::{check_claim, require_app_service},
        client::auth::{DeviceRequest, check_device_id, session_answer},
        error::MatrixError,
    },
    protocols::{adapter::ProtocolAdapter as _, matrix::Matrix},
    state::AppState,
};

/// The localpart `service` asks for with `wanted`.
///
/// Its own `sender_localpart` is taken as registered; any other name has to
/// pass the Matrix rules.
fn localpart_for(
    state: &AppState,
    service: &AppService,
    wanted: &str,
) -> Result<String, MatrixError> {
    if wanted == service.sender_localpart {
        return Ok(wanted.to_owned());
    }
    Matrix
        .validate_identifier(wanted, &state.config)
        .map_err(|messages| MatrixError::invalid_username(&messages.join(", ")))
}

/// `POST /v3/register` with `type: m.login.application_service`.
///
/// # Errors
///
/// 401 without a service's `as_token`, 400 `M_EXCLUSIVE` for a name outside the
/// service's namespaces, 400 `M_USER_IN_USE` and `M_INVALID_USERNAME` for the
/// name, 400 `M_MISSING_PARAM` without one and 400
/// `M_APPSERVICE_LOGIN_UNSUPPORTED` for a service with `io.element.msc4190`
/// that does not send `inhibit_login: true`.
pub(super) async fn register(
    state: &AppState,
    token: Option<&str>,
    body: Value,
) -> Result<Json<Value>, MatrixError> {
    let service = require_app_service(state, token)?;
    let request: RegisterBody = parsed_body(body)?;
    if service.msc4190.get() && request.inhibit_login != Some(true) {
        return Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            LOGIN_UNSUPPORTED,
            "This application service has MSC4190 enabled, so inhibit_login must be true",
        ));
    }
    check_device_id(request.device_id.as_deref())?;
    let wanted = request
        .username
        .as_deref()
        .ok_or_else(|| MatrixError::missing_param("Missing username"))?;
    let localpart = localpart_for(state, service, wanted)?;
    check_claim(state, service, &localpart)?;
    let user = create_user(&state.db, &state.config, &service.id, &localpart)
        .await?
        .ok_or_else(|| MatrixError::user_in_use(USERNAME_TAKEN))?;
    if request.inhibit_login == Some(true) {
        let server_name = &state.config.matrix.server_name;
        return Ok(Json(json!({
            "user_id": format!("@{localpart}:{server_name}"),
            "home_server": server_name,
        })));
    }
    let device = DeviceRequest {
        device_id: request.device_id.as_deref(),
        display_name: request.initial_device_display_name.as_deref(),
        refresh_token: request.refresh_token == Some(true),
    };
    Ok(Json(
        session_answer(state, &user, &localpart, &device).await?,
    ))
}
