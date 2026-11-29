//! Access-token authentication of the Matrix client API.
//!
//! [`MatrixUser`] is the extractor of every authenticated `/_matrix/client`
//! handler; [`MaybeMatrixUser`] is for the endpoints where authentication is
//! optional. Matrix clients sign in with `WiredBE`'s ordinary OAuth access
//! tokens (`oauth_tokens`), and a token may be used on the Matrix API only
//! when a `matrix_devices` row is bound to it.
//!
//! The token is read from `Authorization: Bearer <token>`, else from the
//! deprecated `access_token` query parameter (client-server spec, "Using
//! access tokens"). Every rejection is a [`MatrixError`], never an
//! [`AppError`]:
//!
//! - no token: 401 `M_MISSING_TOKEN`;
//! - an unknown or expired token, one bound to no device, or one of an
//!   account still awaiting approval: 401 `M_UNKNOWN_TOKEN` with
//!   `soft_logout: false`;
//! - a deactivated account: 401 `M_USER_DEACTIVATED`;
//! - an account without a `matrix_accounts` row: 403 `M_FORBIDDEN`.
//!
//! A request that passes also records the device's `last_seen`, which
//! [`matrix_device::touch_last_seen`] throttles itself.

use std::net::SocketAddr;

use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{StatusCode, header::USER_AGENT, request::Parts},
};
use chrono::Utc;
use ruma::{OwnedDeviceId, OwnedUserId};
use tracing::warn;

use super::error::MatrixError;
use crate::{
    auth::bearer_string,
    error::AppError,
    models::{
        matrix_account::{self, MatrixAccount},
        matrix_device::{self, MatrixDevice, Seen},
        oauth_token::{self, OauthToken},
        user::{self, AccountStatus, User},
    },
    protocols::matrix::matrix_user_id,
    state::AppState,
};

#[cfg(test)]
mod tests;

/// The message of an `M_MISSING_TOKEN` answer, Synapse's wording.
const MISSING_TOKEN_MESSAGE: &str = "Missing access token";
/// The message of an `M_UNKNOWN_TOKEN` answer, Synapse's wording.
const UNKNOWN_TOKEN_MESSAGE: &str = "Unrecognised access token";
/// The message of an `M_USER_DEACTIVATED` answer.
const DEACTIVATED_MESSAGE: &str = "This account has been deactivated";
/// The message of the `M_FORBIDDEN` answer for an account without a Matrix identity.
const NO_MATRIX_ACCOUNT_MESSAGE: &str = "This account has no Matrix identity";

/// The authenticated caller of a Matrix client request.
///
/// Rejections are those in the [module docs](self).
#[derive(Debug)]
pub struct MatrixUser {
    /// The `WiredBE` account the token belongs to.
    pub user: User,
    /// The localpart of the account's Matrix user ID.
    pub localpart: String,
    /// The account's full Matrix user ID, `@localpart:server_name`.
    pub user_id: OwnedUserId,
    /// The device the token is bound to.
    pub device_id: OwnedDeviceId,
    /// The access token the request authenticated with.
    pub token: OauthToken,
}

/// The caller of an endpoint where authentication is optional.
///
/// `None` when the request carries no token at all. A token that is present
/// but does not authenticate is still rejected, as for [`MatrixUser`]: it is
/// never silently ignored.
#[derive(Debug)]
pub struct MaybeMatrixUser(
    /// The authenticated caller, or `None` for an anonymous request.
    pub Option<MatrixUser>,
);

impl FromRequestParts<AppState> for MatrixUser {
    type Rejection = MatrixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let Some(raw) = bearer_string(parts) else {
            return Err(MatrixError::missing_token(MISSING_TOKEN_MESSAGE));
        };
        authenticate(parts, state, &raw).await
    }
}

impl FromRequestParts<AppState> for MaybeMatrixUser {
    type Rejection = MatrixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        match bearer_string(parts) {
            Some(raw) => authenticate(parts, state, &raw).await.map(Some).map(Self),
            None => Ok(Self(None)),
        }
    }
}

/// An `M_UNKNOWN_TOKEN` that tells the client its session is gone for good.
fn unknown_token() -> MatrixError {
    MatrixError::unknown_token(UNKNOWN_TOKEN_MESSAGE, false)
}

/// Resolves the access token `raw` into the caller it stands for.
async fn authenticate(
    parts: &Parts,
    state: &AppState,
    raw: &str,
) -> Result<MatrixUser, MatrixError> {
    let token = live_token(state, raw).await?;
    let user = active_user(state, &token).await?;
    let device = bound_device(state, &token).await?;
    let account = matrix_account::get(&state.db, user.id)
        .await?
        .ok_or_else(|| MatrixError::forbidden(NO_MATRIX_ACCOUNT_MESSAGE))?;
    if account.deactivated_at.is_some() {
        return Err(deactivated());
    }
    record_seen(parts, state, &device).await;
    caller(state, user, account, device, token)
}

/// The token row for `raw`, provided it exists and has not expired.
async fn live_token(state: &AppState, raw: &str) -> Result<OauthToken, MatrixError> {
    let Some((token, _app)) = oauth_token::get_with_app(&state.db, raw).await? else {
        return Err(unknown_token());
    };
    if token.valid_until <= Utc::now() {
        return Err(unknown_token());
    }
    Ok(token)
}

/// The account `token` acts as, provided it may still sign in.
///
/// An app-only token, a vanished account and one awaiting approval count as
/// an unknown token; a deactivated account is `M_USER_DEACTIVATED`.
async fn active_user(state: &AppState, token: &OauthToken) -> Result<User, MatrixError> {
    let Some(user_id) = token.user_id else {
        return Err(unknown_token());
    };
    let Some(user) = user::get_by_id(&state.db, user_id).await? else {
        return Err(unknown_token());
    };
    match user.account_status() {
        AccountStatus::Deactivated => Err(deactivated()),
        AccountStatus::ApprovalPending => Err(unknown_token()),
        AccountStatus::Active | AccountStatus::ConfirmationPending => Ok(user),
    }
}

/// The 401 `M_USER_DEACTIVATED` of an account that was shut down.
fn deactivated() -> MatrixError {
    MatrixError::new(
        StatusCode::UNAUTHORIZED,
        "M_USER_DEACTIVATED",
        DEACTIVATED_MESSAGE,
    )
}

/// The device `token` is bound to; a token with none is unknown to Matrix.
async fn bound_device(state: &AppState, token: &OauthToken) -> Result<MatrixDevice, MatrixError> {
    matrix_device::by_token(&state.db, token.id)
        .await?
        .ok_or_else(unknown_token)
}

/// Records that `device` made a request, never failing the request over it.
async fn record_seen(parts: &Parts, state: &AppState, device: &MatrixDevice) {
    let ip = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip().to_string());
    let user_agent = parts
        .headers
        .get(USER_AGENT)
        .and_then(|value| value.to_str().ok());
    let seen = Seen {
        ip: ip.as_deref(),
        user_agent,
        now: Utc::now(),
    };
    if let Err(err) =
        matrix_device::touch_last_seen(&state.db, device.user_id, &device.device_id, &seen).await
    {
        warn!(error = %err, "could not record a Matrix device's last_seen");
    }
}

/// Assembles the [`MatrixUser`] from what authentication found.
fn caller(
    state: &AppState,
    user: User,
    account: MatrixAccount,
    device: MatrixDevice,
    token: OauthToken,
) -> Result<MatrixUser, MatrixError> {
    let user_id = matrix_user_id(&state.config.matrix, &account.localpart).ok_or_else(|| {
        MatrixError::from(AppError::Internal(
            "a stored Matrix localpart does not form a user ID".to_owned(),
        ))
    })?;
    Ok(MatrixUser {
        user,
        localpart: account.localpart,
        user_id,
        device_id: OwnedDeviceId::from(device.device_id),
        token,
    })
}
