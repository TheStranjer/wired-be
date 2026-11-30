//! `POST /v3/account/deactivate`: deactivates the caller's account behind user-interactive auth.
//!
//! A Matrix deactivation is permanent, so it is the departure `WiredBE`'s own
//! `POST /api/pleroma/delete_account` performs ([`start_deletion`]): the
//! account is deactivated, every token is revoked and the deletion sweep is
//! queued, which tells every protocol the account is gone. The Matrix side is
//! marked too: `matrix_accounts.deactivated_at`, and `erased` when the
//! request asked for `erase`. Like that endpoint, it is refused while
//! `ALLOW_ACCOUNT_DELETION` is off.

use axum::{Json, extract::State};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use super::password::NO_PASSWORD;
use crate::{
    api::helpers::start_deletion,
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        json::MatrixJson,
        uia::{Flow, PASSWORD, UiaContext, UiaSession, require_uia},
    },
    models::{matrix_account, matrix_device},
    state::AppState,
};

/// What a client is told when the instance does not let accounts go.
const DEACTIVATION_DISABLED: &str = "Account deactivation is disabled";
/// The flows of a deactivation: the password stage alone.
static FLOWS: [Flow; 1] = [Flow::new(&[PASSWORD])];

/// The body of `POST /v3/account/deactivate`, but for the `auth` member [`require_uia`] reads.
#[derive(Debug, Deserialize)]
struct DeactivateBody {
    /// Whether the account's data is to be erased too; false when absent.
    erase: Option<bool>,
}

/// `POST /v3/account/deactivate`: deactivates the caller's account.
///
/// Answers `id_server_unbind_result: "no-support"`: this server binds no
/// third-party identifiers to an identity server.
///
/// # Errors
///
/// 401 with the flows until the client has passed `m.login.password`, 403
/// `M_FORBIDDEN` when deactivation is disabled or the account has no password.
pub(super) async fn deactivate(
    State(state): State<AppState>,
    caller: MatrixUser,
    MatrixJson(body): MatrixJson<Value>,
) -> Result<Json<Value>, MatrixError> {
    let request = serde_json::from_value::<DeactivateBody>(body.clone())
        .map_err(|err| MatrixError::bad_json(&format!("Invalid JSON body: {err}")))?;
    if !state.config.allow_account_deletion.get() {
        return Err(MatrixError::forbidden(DEACTIVATION_DISABLED));
    }
    if caller.user.password_hash.is_none() {
        return Err(MatrixError::forbidden(NO_PASSWORD));
    }
    let ctx = UiaContext {
        state: &state,
        user: Some(&caller.user),
        now: Utc::now(),
    };
    let done = require_uia(&ctx, &FLOWS, &body).await?;
    start_deletion(&state, &caller.user).await?;
    matrix_account::deactivate(&state.db, caller.user.id, request.erase == Some(true))
        .await
        .map(drop)?;
    matrix_device::delete_all_for_user(&state.db, caller.user.id)
        .await
        .map(drop)?;
    UiaSession::delete(&state.db, &done.session_id).await?;
    Ok(Json(json!({"id_server_unbind_result": "no-support"})))
}
