//! Client API account endpoints.
//!
//! `GET /v3/account/whoami`, `GET /v3/capabilities`, the password change
//! (`POST /v3/account/password`), the deactivation (`POST
//! /v3/account/deactivate`) and the third-party identifier list (`GET
//! /v3/account/3pid`). A password change and a deactivation sit behind
//! user-interactive auth with the `m.login.password` stage and go through
//! the model code the Mastodon and Pleroma endpoints use, so every protocol
//! hears the usual account events. This server keeps no third-party
//! identifiers: the list is empty and every write to it is 403.
//!
//! Spec: client-server API, "Current account information", "Server
//! Capabilities", "Password management", "Account deactivation" and "Adding
//! Account Administrative Contact Information".

mod deactivate;
mod password;
#[cfg(test)]
mod tests;

use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::{
    matrix::{auth::MatrixUser, error::MatrixError, room_version::capabilities_room_versions},
    state::AppState,
};

/// What a client is told about a write to the third-party identifiers.
const THREEPID_FORBIDDEN: &str = "This server does not support third-party identifiers";

/// The account area's routes.
pub fn router() -> Router<AppState> {
    Router::new()
        .route("/v3/account/whoami", get(whoami))
        .route("/v3/capabilities", get(capabilities))
        .route("/v3/account/password", post(password::change))
        .route("/v3/account/deactivate", post(deactivate::deactivate))
        .route(
            "/v3/account/3pid",
            get(threepids)
                .post(threepid_forbidden)
                .delete(threepid_forbidden),
        )
        .route("/v3/account/3pid/add", post(threepid_forbidden))
        .route("/v3/account/3pid/bind", post(threepid_forbidden))
        .route("/v3/account/3pid/delete", post(threepid_forbidden))
        .route("/v3/account/3pid/unbind", post(threepid_forbidden))
}

/// `GET /v3/account/whoami`: who the access token belongs to.
async fn whoami(caller: MatrixUser) -> Json<Value> {
    let mut answer = json!({
        "user_id": caller.user_id,
        "is_guest": false,
    });
    if let (Some(device_id), Some(fields)) = (&caller.device_id, answer.as_object_mut()) {
        let _previous = fields.insert("device_id".to_owned(), json!(device_id));
    }
    Json(answer)
}

/// The `capabilities` object served to `caller`.
///
/// The password can be changed only by an account that has one; an account
/// that signed up through external login has none.
/// URL previews follow `MATRIX_URL_PREVIEWS`.
fn capabilities_document(state: &AppState, caller: &MatrixUser) -> Value {
    json!({
        "m.change_password": {"enabled": caller.user.password_hash.is_some()},
        "m.room_versions": capabilities_room_versions(),
        "m.set_displayname": {"enabled": true},
        "m.set_avatar_url": {"enabled": true},
        "m.3pid_changes": {"enabled": false},
        "m.get_login_token": {"enabled": false},
        "m.preview_url": {"enabled": state.config.matrix.url_previews.get()},
    })
}

/// `GET /v3/capabilities`: what this server lets the caller do.
async fn capabilities(State(state): State<AppState>, caller: MatrixUser) -> Json<Value> {
    Json(json!({"capabilities": capabilities_document(&state, &caller)}))
}

/// `GET /v3/account/3pid`: the caller's third-party identifiers, always none.
async fn threepids(_caller: MatrixUser) -> Json<Value> {
    Json(json!({"threepids": []}))
}

/// Every write to the third-party identifiers: always 403 `M_FORBIDDEN`.
///
/// # Errors
///
/// Always 403 `M_FORBIDDEN`, after the caller authenticated.
async fn threepid_forbidden(_caller: MatrixUser) -> Result<Json<Value>, MatrixError> {
    Err(MatrixError::forbidden(THREEPID_FORBIDDEN))
}
