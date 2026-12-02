//! `m.login.application_service` login: a service signs in as one of its users.
//!
//! The `as_token` is the authority: no password and no second factor. The
//! session is an ordinary one, with a device and an access token.

use axum::{Json, http::StatusCode};
use serde_json::Value;

use super::{DeviceRequest, LoginBody, check_device_id, session_answer};
use crate::{
    api::oauth::check_account_ready,
    matrix::{
        appservice::{AppService, LOGIN_UNSUPPORTED},
        auth::{check_claim, login_account, require_app_service},
        error::MatrixError,
    },
    state::AppState,
};

/// The localpart `given` names for `service`, `None` for an ID of another server.
///
/// `given` is a localpart or a full ID. It is lowercased, except for the
/// service's own `sender_localpart`, which is kept as registered.
fn localpart_for(server_name: &str, service: &AppService, given: &str) -> Option<String> {
    let bare = match given.strip_prefix('@') {
        None => given,
        Some(full) => {
            let (localpart, server) = full.split_once(':')?;
            server
                .eq_ignore_ascii_case(server_name)
                .then_some(localpart)?
        }
    };
    Some(if bare == service.sender_localpart {
        bare.to_owned()
    } else {
        bare.to_lowercase()
    })
}

/// `POST /v3/login` with `type: m.login.application_service`.
///
/// # Errors
///
/// 401 without a service's `as_token`, 400 `M_APPSERVICE_LOGIN_UNSUPPORTED` for
/// a service with `io.element.msc4190`, 400 `M_EXCLUSIVE` for a user outside its
/// namespaces, 403 `M_FORBIDDEN` for one nobody registered or one that may not
/// sign in.
pub(super) async fn login(
    state: &AppState,
    token: Option<&str>,
    body: &LoginBody,
) -> Result<Json<Value>, MatrixError> {
    let service = require_app_service(state, token)?;
    if service.msc4190.get() {
        return Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            LOGIN_UNSUPPORTED,
            "This application service has MSC4190 enabled, so application service login \
             cannot be used",
        ));
    }
    let given = body
        .user_name()?
        .ok_or_else(|| MatrixError::missing_param("Missing user"))?;
    check_device_id(body.device_id.as_deref())?;
    let localpart = localpart_for(&state.config.matrix.server_name, service, given)
        .ok_or_else(|| MatrixError::exclusive("This user ID is not on this server"))?;
    check_claim(state, service, &localpart)?;
    let (owner, account) = login_account(state, service, &localpart).await?;
    check_account_ready(&owner)?;
    let device = DeviceRequest {
        device_id: body.device_id.as_deref(),
        display_name: body.initial_device_display_name.as_deref(),
        refresh_token: body.refresh_token == Some(true),
    };
    let answer = session_answer(state, &owner, &account.localpart, &device).await?;
    Ok(Json(answer))
}
