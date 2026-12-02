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
//! - an account an admin disabled (`users.disabled_at`, the one `WiredBE`
//!   state that locks an owner out and nothing else): it is a Matrix *locked*
//!   account, 401 `M_USER_LOCKED` with `soft_logout: true`, on every endpoint
//!   but logout, which uses [`MatrixUserEvenIfLocked`];
//! - an account without a `matrix_accounts` row: 403 `M_FORBIDDEN`.
//!
//! An account `WiredBE` suspended (`users.suspended_at`) still authenticates:
//! the caller has [`MatrixUser::suspended`] set, and the endpoints the spec
//! forbids to a suspended user call [`deny_if_suspended`]. A deletion under
//! way is a deactivation, never a suspension.
//!
//! A request that passes also records the device's `last_seen`, which
//! [`matrix_device::touch_last_seen`] throttles itself.
//!
//! A token equal to the `as_token` of a registered application service
//! authenticates as that service instead, acting as the user the request
//! asserts (see the `appservice` submodule). Such a request has no OAuth token,
//! may have no device, and carries the service's ID in
//! [`MatrixUser::app_service`].

mod appservice;
#[cfg(test)]
mod tests;

use std::{convert::Infallible, future, net::SocketAddr};

use axum::{
    extract::{ConnectInfo, FromRequestParts},
    http::{StatusCode, header::USER_AGENT, request::Parts},
};
use chrono::Utc;
use ruma::{DeviceId, OwnedDeviceId, OwnedUserId};
use tracing::warn;
use uuid::Uuid;

pub(in crate::matrix) use self::appservice::{check_claim, login_account, require_app_service};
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

/// The message of an `M_MISSING_TOKEN` answer, Synapse's wording.
const MISSING_TOKEN_MESSAGE: &str = "Missing access token";
/// The message of an `M_UNKNOWN_TOKEN` answer, Synapse's wording.
const UNKNOWN_TOKEN_MESSAGE: &str = "Unrecognised access token";
/// The message of an `M_USER_DEACTIVATED` answer.
const DEACTIVATED_MESSAGE: &str = "This account has been deactivated";
/// The message of the `M_FORBIDDEN` answer for an account without a Matrix identity.
const NO_MATRIX_ACCOUNT_MESSAGE: &str = "This account has no Matrix identity";
/// The message of an `M_USER_LOCKED` answer.
const LOCKED_MESSAGE: &str = "This account has been locked";
/// The message of an `M_USER_SUSPENDED` answer.
const SUSPENDED_MESSAGE: &str = "You cannot perform this action while suspended.";
/// The message for a request that needs a device and was made without one.
const NEEDS_DEVICE_MESSAGE: &str = "This request needs a device: pass device_id";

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
    /// The device the request acts as: the one the token is bound to. `None`
    /// only for an application service that named no `device_id`.
    pub device_id: Option<OwnedDeviceId>,
    /// The access token the request authenticated with; `None` for an
    /// application service's `as_token`.
    pub token: Option<OauthToken>,
    /// The ID of the application service making the request, if one is.
    pub app_service: Option<String>,
    /// Whether `WiredBE` suspended the account: it may read, leave and
    /// redact its own events, but not write (see [`deny_if_suspended`]).
    pub suspended: bool,
}

impl MatrixUser {
    /// The device ID that scopes per-device data, empty without a device.
    ///
    /// For what an application service may do with no device: reading, and
    /// deduplicating transactions. What needs a real device uses
    /// [`require_device`](Self::require_device).
    #[must_use]
    pub fn device_key(&self) -> &str {
        self.device_id.as_deref().map_or("", DeviceId::as_str)
    }

    /// The device of the request, for an operation that cannot work without one.
    ///
    /// # Errors
    ///
    /// 400 `M_MISSING_PARAM` when the request has no device.
    pub fn require_device(&self) -> Result<&DeviceId, MatrixError> {
        self.device_id
            .as_deref()
            .ok_or_else(|| MatrixError::missing_param(NEEDS_DEVICE_MESSAGE))
    }
}

/// The bearer token a request presents, if any, not yet checked.
///
/// For the endpoints an application service calls with a login type instead of
/// an authenticated session. It holds a secret, so it has no `Debug`.
pub(in crate::matrix) struct BearerToken(
    /// The token, from the `Authorization` header or the query.
    pub(in crate::matrix) Option<String>,
);

impl FromRequestParts<AppState> for BearerToken {
    type Rejection = Infallible;

    fn from_request_parts(
        parts: &mut Parts,
        _state: &AppState,
    ) -> impl Future<Output = Result<Self, Self::Rejection>> + Send {
        future::ready(Ok(Self(bearer_string(parts))))
    }
}

/// The caller of an endpoint that a locked account may still use: logout.
///
/// Authenticates exactly like [`MatrixUser`], except that an account an admin
/// locked is let through instead of answered 401 `M_USER_LOCKED`.
#[derive(Debug)]
pub struct MatrixUserEvenIfLocked(
    /// The authenticated caller.
    pub MatrixUser,
);

/// Refuses a suspended caller with 403 `M_USER_SUSPENDED`.
///
/// Called by every endpoint the spec forbids to a suspended account.
///
/// # Errors
///
/// 403 `M_USER_SUSPENDED` when `caller` is suspended.
pub fn deny_if_suspended(caller: &MatrixUser) -> Result<(), MatrixError> {
    if caller.suspended {
        return Err(MatrixError::user_suspended(SUSPENDED_MESSAGE));
    }
    Ok(())
}

/// Whether an account may sign in as it is, or an admin limits it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Standing {
    /// Nothing limits the account.
    Normal,
    /// `WiredBE` suspended the account: read-only.
    Suspended,
    /// An admin disabled the account: every endpoint but logout is closed.
    Locked,
}

/// What an account's moderation state means on Matrix.
///
/// A disable outranks a suspension: it closes more.
const fn standing_of(user: &User) -> Standing {
    if user.is_disabled() {
        Standing::Locked
    } else if user.suspended_at.is_some() {
        Standing::Suspended
    } else {
        Standing::Normal
    }
}

/// Which accounts [`authenticate`] lets through.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Locks {
    /// A locked account is refused.
    Refuse,
    /// A locked account is let through.
    Allow,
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
        authenticate(parts, state, &raw, Locks::Refuse).await
    }
}

impl FromRequestParts<AppState> for MatrixUserEvenIfLocked {
    type Rejection = MatrixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let Some(raw) = bearer_string(parts) else {
            return Err(MatrixError::missing_token(MISSING_TOKEN_MESSAGE));
        };
        authenticate(parts, state, &raw, Locks::Allow)
            .await
            .map(Self)
    }
}

impl FromRequestParts<AppState> for MaybeMatrixUser {
    type Rejection = MatrixError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        match bearer_string(parts) {
            Some(raw) => authenticate(parts, state, &raw, Locks::Refuse)
                .await
                .map(Some)
                .map(Self),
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
    locks: Locks,
) -> Result<MatrixUser, MatrixError> {
    if let Some(service) = appservice::service_of(state, raw) {
        return appservice::authenticate(parts, state, service, locks).await;
    }
    let token = live_token(state, raw).await?;
    let Some(user_id) = token.user_id else {
        return Err(unknown_token());
    };
    let user = active_user(state, user_id).await?;
    let device = bound_device(state, &token).await?;
    let account = open_account(state, &user, locks).await?;
    record_seen(parts, state, &device).await;
    caller(
        state,
        Found {
            user,
            account,
            device: Some(device),
            token: Some(token),
            app_service: None,
        },
    )
}

/// The Matrix identity of `user`, provided it may be used.
async fn open_account(
    state: &AppState,
    user: &User,
    locks: Locks,
) -> Result<MatrixAccount, MatrixError> {
    let account = matrix_account::get(&state.db, user.id)
        .await?
        .ok_or_else(|| MatrixError::forbidden(NO_MATRIX_ACCOUNT_MESSAGE))?;
    if account.deactivated_at.is_some() {
        return Err(deactivated());
    }
    if standing_of(user) == Standing::Locked && locks == Locks::Refuse {
        return Err(MatrixError::user_locked(LOCKED_MESSAGE));
    }
    Ok(account)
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

/// The account `user_id`, provided it may still sign in.
///
/// A vanished account and one awaiting approval count as an unknown token; a
/// deactivated account, or one whose deletion started, is
/// `M_USER_DEACTIVATED`. A suspended or disabled account passes: what it may
/// do is [`standing_of`]'s to say.
async fn active_user(state: &AppState, user_id: Uuid) -> Result<User, MatrixError> {
    let Some(user) = user::get_by_id(&state.db, user_id).await? else {
        return Err(unknown_token());
    };
    if user.deleted_at.is_some() {
        return Err(deactivated());
    }
    if standing_of(&user) != Standing::Normal {
        return Ok(user);
    }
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

/// What authentication found out about a caller.
struct Found {
    /// The `WiredBE` account.
    user: User,
    /// Its Matrix identity.
    account: MatrixAccount,
    /// The device the request acts as.
    device: Option<MatrixDevice>,
    /// The OAuth token presented.
    token: Option<OauthToken>,
    /// The application service making the request.
    app_service: Option<String>,
}

/// Assembles the [`MatrixUser`] from what authentication found.
fn caller(state: &AppState, found: Found) -> Result<MatrixUser, MatrixError> {
    let Found {
        user,
        account,
        device,
        token,
        app_service,
    } = found;
    let suspended = standing_of(&user) == Standing::Suspended;
    let user_id = matrix_user_id(&state.config.matrix, &account.localpart).ok_or_else(|| {
        MatrixError::from(AppError::Internal(
            "a stored Matrix localpart does not form a user ID".to_owned(),
        ))
    })?;
    Ok(MatrixUser {
        user,
        localpart: account.localpart,
        user_id,
        device_id: device.map(|found_device| OwnedDeviceId::from(found_device.device_id)),
        token,
        app_service,
        suspended,
    })
}
