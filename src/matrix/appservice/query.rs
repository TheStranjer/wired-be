//! Lazy provisioning: asking a service to create a user or alias on first use.
//!
//! A local user or alias that does not exist, in the namespace of a service
//! with a `url`, is asked of that service
//! (`GET {url}/_matrix/app/v1/users/{userId}` and `.../rooms/{roomAlias}`).
//! The service creates it through the client API before answering 200, and it
//! is then read again. Any other answer, a connection failure and a timeout
//! all mean "not found". Nothing is asked about what exists.
//!
//! [`account`] serves profile lookups and invites of local users, [`alias`]
//! the resolution of local aliases.

use std::time::Duration;

use reqwest::{Method, StatusCode};
use tracing::warn;

use super::{
    AppService,
    request::{self, Call},
};
use crate::{
    error::AppResult,
    models::{
        matrix_account::{self, MatrixAccount},
        matrix_room_alias::{self, MatrixRoomAlias},
    },
    state::AppState,
};

/// The time a service is given to create what it is asked about.
const QUERY_TIMEOUT: Duration = Duration::from_secs(10);

/// The services with a `url` that `claims` picks.
fn claimants<P: Fn(&AppService) -> bool>(state: &AppState, claims: P) -> Vec<&AppService> {
    state.matrix.as_deref().map_or_else(Vec::new, |matrix| {
        matrix
            .app_services
            .services()
            .iter()
            .filter(|service| service.url.is_some() && claims(service))
            .collect()
    })
}

/// Whether `service` answers 200 for `name` of `collection` (`users` or `rooms`).
async fn knows(state: &AppState, service: &AppService, collection: &str, name: &str) -> bool {
    let Some(base) = &service.url else {
        return false;
    };
    let target = request::endpoint(base, &[collection, name]);
    let call = Call {
        method: &Method::GET,
        url: &target,
        body: None,
        timeout: QUERY_TIMEOUT,
    };
    match request::send(state, service, call).await {
        Ok(response) if response.status == StatusCode::OK.as_u16() => true,
        Ok(response) if response.status == StatusCode::NOT_FOUND.as_u16() => false,
        Ok(response) => {
            warn!(
                appservice = %service.id,
                status = response.status,
                "an application service query was refused"
            );
            false
        }
        Err(error) => {
            warn!(appservice = %service.id, %error, "an application service query failed");
            false
        }
    }
}

/// Asks `services` in turn until one knows `name`; whether one did.
async fn any_knows(
    state: &AppState,
    services: Vec<&AppService>,
    collection: &str,
    name: &str,
) -> bool {
    for service in services {
        if knows(state, service, collection, name).await {
            return true;
        }
    }
    false
}

/// The Matrix account of `user_id`, asking the services to register a missing local one.
///
/// A service's own user is never asked about.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn account(state: &AppState, user_id: &str) -> AppResult<Option<MatrixAccount>> {
    let Some((localpart, server)) = user_id
        .strip_prefix('@')
        .and_then(|rest| rest.split_once(':'))
    else {
        return Ok(None);
    };
    let found = matrix_account::get_by_localpart(&state.db, localpart).await?;
    let ours = server.eq_ignore_ascii_case(&state.config.matrix.server_name);
    let is_sender = state
        .matrix
        .as_deref()
        .is_some_and(|matrix| matrix.app_services.is_sender(user_id));
    if found.is_some() || !ours || is_sender {
        return Ok(found);
    }
    let services = claimants(state, |service| service.is_interested_in_user(user_id));
    if !any_knows(state, services, "users", user_id).await {
        return Ok(None);
    }
    matrix_account::get_by_localpart(&state.db, localpart).await
}

/// The row of the local alias `raw`, asking the services to create a missing one.
///
/// The caller has checked that `raw` is an alias of this server.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn alias(state: &AppState, raw: &str) -> AppResult<Option<MatrixRoomAlias>> {
    let found = matrix_room_alias::get(&state.db, raw).await?;
    if found.is_some() {
        return Ok(found);
    }
    let services = claimants(state, |service| service.is_interested_in_alias(raw));
    if !any_knows(state, services, "rooms", raw).await {
        return Ok(None);
    }
    matrix_room_alias::get(&state.db, raw).await
}
