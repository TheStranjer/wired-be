//! `POST /v3/account/password`: changes the caller's password behind user-interactive auth.
//!
//! The change is `WiredBE`'s own: the new hash and the plaintext handed to
//! every protocol in one transaction, as `POST /api/pleroma/change_password`
//! does, then [`AccountEvent::PasswordChanged`]. With `logout_devices`, which
//! defaults to true, every other Matrix device and token of the account goes
//! in the same transaction; the caller's device and token stay.

use axum::{Json, extract::State};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    error::AppError,
    matrix::{
        auth::MatrixUser,
        error::MatrixError,
        json::MatrixJson,
        uia::{Flow, PASSWORD, UiaContext, UiaSession, require_uia},
    },
    models::{matrix_device, oauth_token, user},
    protocols::events::{self, AccountEvent},
    state::AppState,
    util::password::hash_password,
};

/// What a client is told about an account that has no password to change.
pub(super) const NO_PASSWORD: &str = "This account has no password";
/// The flows of a password change: the password stage alone.
static FLOWS: [Flow; 1] = [Flow::new(&[PASSWORD])];

/// The body of `POST /v3/account/password`, but for the `auth` member [`require_uia`] reads.
///
/// It holds the new password, so it has no `Debug`.
#[derive(Deserialize)]
struct PasswordBody {
    /// The new password.
    new_password: Option<String>,
    /// Whether to sign every other device out; true when absent.
    logout_devices: Option<bool>,
}

/// A database failure of this module's own, in Matrix's shape.
fn database(err: sqlx::Error) -> MatrixError {
    MatrixError::from(AppError::from(err))
}

/// The new password the body asks for, once it is acceptable.
///
/// # Errors
///
/// 400 `M_MISSING_PARAM` without one, 400 `M_WEAK_PASSWORD` for one shorter
/// than `MIN_PASSWORD_LENGTH`.
fn checked_password<'a>(
    state: &AppState,
    request: &'a PasswordBody,
) -> Result<&'a str, MatrixError> {
    let password = request
        .new_password
        .as_deref()
        .filter(|given| !given.is_empty())
        .ok_or_else(|| MatrixError::missing_param("Missing new_password"))?;
    if password.chars().count() < state.config.min_password_length {
        return Err(MatrixError::weak_password(&format!(
            "Password must be at least {} characters",
            state.config.min_password_length
        )));
    }
    Ok(password)
}

/// Writes `hash` as the caller's password and, when asked, signs out every other device.
///
/// One transaction: the hash, the plaintext handed to every protocol, and
/// the revocation. A protocol that refuses rolls the change back. Once it
/// commits every protocol hears [`AccountEvent::PasswordChanged`].
async fn write(
    state: &AppState,
    caller: &MatrixUser,
    new_password: &str,
    logout_devices: bool,
) -> Result<(), MatrixError> {
    let hash = hash_password(new_password)?;
    let mut tx = state.db.begin().await.map_err(database)?;
    user::set_password(&mut *tx, caller.user.id, &hash).await?;
    events::password_changed_in_tx(&mut tx, state, &caller.user, new_password).await?;
    if logout_devices {
        match &caller.token {
            Some(token) => {
                oauth_token::delete_matrix_for_user_except(&mut *tx, caller.user.id, token.id).await
            }
            None => oauth_token::delete_matrix_for_user(&mut *tx, caller.user.id).await,
        }
        .map(drop)?;
        matrix_device::delete_all_for_user_except(&mut *tx, caller.user.id, caller.device_key())
            .await
            .map(drop)?;
    }
    tx.commit().await.map_err(database)?;
    events::dispatch(state, &caller.user, AccountEvent::PasswordChanged).await;
    Ok(())
}

/// `POST /v3/account/password`: changes the caller's password.
///
/// # Errors
///
/// 401 with the flows until the client has passed `m.login.password`, 403
/// `M_FORBIDDEN` for an account without a password, 400 `M_MISSING_PARAM` and
/// `M_WEAK_PASSWORD` for the new password.
pub(super) async fn change(
    State(state): State<AppState>,
    caller: MatrixUser,
    MatrixJson(body): MatrixJson<Value>,
) -> Result<Json<Value>, MatrixError> {
    if caller.user.password_hash.is_none() {
        return Err(MatrixError::forbidden(NO_PASSWORD));
    }
    let request = serde_json::from_value::<PasswordBody>(body.clone())
        .map_err(|err| MatrixError::bad_json(&format!("Invalid JSON body: {err}")))?;
    let ctx = UiaContext {
        state: &state,
        user: Some(&caller.user),
        now: Utc::now(),
    };
    let done = require_uia(&ctx, &FLOWS, &body).await?;
    let new_password = checked_password(&state, &request)?;
    let logout_devices = request.logout_devices.unwrap_or(true);
    write(&state, &caller, new_password, logout_devices).await?;
    UiaSession::delete(&state.db, &done.session_id).await?;
    Ok(Json(json!({})))
}
