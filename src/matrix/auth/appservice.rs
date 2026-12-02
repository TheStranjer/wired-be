//! Authentication of an application service: identity assertion.
//!
//! A service presents its `as_token` where a client presents its access token
//! (application service API, "Identity assertion"). The request acts as the
//! service's `sender_localpart` user, created on first use, or as the user
//! `?user_id=` names, who must be that user or be in the service's user
//! namespaces (403 `M_FORBIDDEN`) and must exist (403 `M_FORBIDDEN`).
//! `?device_id=` acts as that user's device, 400 `M_UNKNOWN_DEVICE` when the
//! user has no such device; without it the request has no device.

use axum::http::{StatusCode, Uri, request::Parts};
use url::form_urlencoded;
use uuid::Uuid;

use super::{Found, Locks, MatrixUser, active_user, caller, open_account, record_seen};
use crate::{
    matrix::{
        appservice::{AppService, account::ensure_sender},
        error::MatrixError,
    },
    models::{
        matrix_account::{self, MatrixAccount},
        matrix_device::{self, MatrixDevice},
        user::{self, User},
    },
    state::AppState,
};

/// What a service is told about a user it may not act as.
const CANNOT_MASQUERADE: &str = "Application service cannot masquerade as this user";
/// What a service is told about a user of its namespace that does not exist.
const NOT_REGISTERED: &str = "Application service has not registered this user";

/// The identity a request of a service asserts in its query.
#[derive(Debug, Default, PartialEq, Eq)]
struct Asserted {
    /// The user to act as.
    user_id: Option<String>,
    /// The device of that user to act as.
    device_id: Option<String>,
}

impl Asserted {
    /// Reads `user_id` and `device_id` from the query of `uri`; the first of each wins.
    fn of(uri: &Uri) -> Self {
        let mut asserted = Self::default();
        for (key, value) in form_urlencoded::parse(uri.query().unwrap_or_default().as_bytes()) {
            let slot = match key.as_ref() {
                "user_id" => &mut asserted.user_id,
                "device_id" => &mut asserted.device_id,
                _ => continue,
            };
            let _first: &mut _ = slot.get_or_insert_with(|| value.into_owned());
        }
        asserted
    }
}

/// The registered service whose `as_token` is `raw`, if one is.
pub(super) fn service_of<'a>(state: &'a AppState, raw: &str) -> Option<&'a AppService> {
    state.matrix.as_deref()?.app_services.by_as_token(raw)
}

/// The service whose `as_token` a request presents, for a service's login type.
///
/// # Errors
///
/// 401 `M_MISSING_TOKEN` without a token, 401 `M_UNKNOWN_TOKEN` for a token no
/// service has.
pub(in crate::matrix) fn require_app_service<'a>(
    state: &'a AppState,
    token: Option<&str>,
) -> Result<&'a AppService, MatrixError> {
    let raw = token.ok_or_else(|| MatrixError::missing_token(super::MISSING_TOKEN_MESSAGE))?;
    service_of(state, raw).ok_or_else(super::unknown_token)
}

/// Refuses `service` the user `localpart` of this server unless it may have it.
///
/// It may have its own user, and a user of its namespaces that no other
/// service claims exclusively.
///
/// # Errors
///
/// 400 `M_EXCLUSIVE` for any other user.
pub(in crate::matrix) fn check_claim(
    state: &AppState,
    service: &AppService,
    localpart: &str,
) -> Result<(), MatrixError> {
    let user_id = format!("@{localpart}:{}", state.config.matrix.server_name);
    let reserved = state.matrix.as_deref().is_some_and(|matrix| {
        matrix
            .app_services
            .reserves_user(&user_id, Some(&service.id))
    });
    if service.is_sender(&user_id) || (service.is_interested_in_user(&user_id) && !reserved) {
        Ok(())
    } else {
        Err(MatrixError::exclusive(
            "This user ID is not in the application service's namespace",
        ))
    }
}

/// The account and Matrix identity `service` signs in to as `localpart`.
///
/// The service's own user is created on first use.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` for a user nobody registered and 403
/// `M_USER_DEACTIVATED` for a deactivated one.
pub(in crate::matrix) async fn login_account(
    state: &AppState,
    service: &AppService,
    localpart: &str,
) -> Result<(User, MatrixAccount), MatrixError> {
    let account = account_of(state, service, localpart).await?;
    if account.deactivated_at.is_some() {
        return Err(MatrixError::new(
            StatusCode::FORBIDDEN,
            "M_USER_DEACTIVATED",
            "This account has been deactivated",
        ));
    }
    let user = user::get_by_id(&state.db, account.user_id)
        .await?
        .ok_or_else(|| MatrixError::forbidden(NOT_REGISTERED))?;
    Ok((user, account))
}

/// The localpart of `user_id`, when `service` on `server_name` may act as that user.
fn controlled_localpart<'a>(
    server_name: &str,
    service: &AppService,
    user_id: &'a str,
) -> Option<&'a str> {
    let (localpart, server) = user_id.strip_prefix('@')?.split_once(':')?;
    (server == server_name && service.is_interested_in_user(user_id)).then_some(localpart)
}

/// The Matrix account `localpart` names, creating the service's own user on first use.
async fn account_of(
    state: &AppState,
    service: &AppService,
    localpart: &str,
) -> Result<MatrixAccount, MatrixError> {
    if let Some(found) = matrix_account::get_by_localpart(&state.db, localpart).await? {
        return Ok(found);
    }
    if localpart != service.sender_localpart {
        return Err(MatrixError::forbidden(NOT_REGISTERED));
    }
    Ok(ensure_sender(&state.db, &state.config, service).await?)
}

/// The device `device_id` of `user_id`, `None` when the request named none.
async fn asserted_device(
    state: &AppState,
    user_id: Uuid,
    device_id: Option<&str>,
) -> Result<Option<MatrixDevice>, MatrixError> {
    let Some(wanted) = device_id else {
        return Ok(None);
    };
    matrix_device::get(&state.db, user_id, wanted)
        .await?
        .map(Some)
        .ok_or_else(|| {
            MatrixError::new(
                StatusCode::BAD_REQUEST,
                "M_UNKNOWN_DEVICE",
                "Application service trying to use a device that does not exist",
            )
        })
}

/// Resolves a request of `service` into the caller it acts as.
pub(super) async fn authenticate(
    parts: &Parts,
    state: &AppState,
    service: &AppService,
    locks: Locks,
) -> Result<MatrixUser, MatrixError> {
    let asserted = Asserted::of(&parts.uri);
    let localpart = match asserted.user_id.as_deref() {
        Some(user_id) => controlled_localpart(&state.config.matrix.server_name, service, user_id)
            .ok_or_else(|| MatrixError::forbidden(CANNOT_MASQUERADE))?,
        None => service.sender_localpart.as_str(),
    };
    let named = account_of(state, service, localpart).await?;
    let user = active_user(state, named.user_id).await?;
    let account = open_account(state, &user, locks).await?;
    let device = asserted_device(state, user.id, asserted.device_id.as_deref()).await?;
    if let Some(found) = &device {
        record_seen(parts, state, found).await;
    }
    caller(
        state,
        Found {
            user,
            account,
            device,
            token: None,
            app_service: Some(service.id.clone()),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_of_each_asserted_parameter_wins() {
        let uri: Uri = "/x?user_id=%40a%3Aexample.org&device_id=D1&user_id=b&other=1"
            .parse()
            .expect("a URI");
        let asserted = Asserted::of(&uri);
        assert_eq!(asserted.user_id.as_deref(), Some("@a:example.org"));
        assert_eq!(asserted.device_id.as_deref(), Some("D1"));
        let bare: Uri = "/x".parse().expect("a URI");
        assert_eq!(Asserted::of(&bare), Asserted::default());
    }
}
