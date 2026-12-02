//! `GET` and `POST /v3/login`: the login flows and the password login.
//!
//! A password login ends in an ordinary `WiredBE` OAuth token pair carrying
//! the Matrix API scope and the scope of one device, issued to the internal
//! application [`APP_NAME`]; [`crate::api::oauth::issue::issue_token`] binds
//! the token to its `matrix_devices` row. The account is found like the
//! password grant finds it and gated like it: readiness first, then the
//! second factor, which Matrix has no flow for. An application service signs
//! in as one of its users with `m.login.application_service` instead (see the
//! `appservice` submodule).

mod appservice;

use axum::{Json, extract::State, http::StatusCode};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};
use sqlx::PgPool;

use crate::{
    api::oauth::{check_account_ready, issue::issue_token, mfa},
    config::MatrixConfig,
    error::AppResult,
    matrix::{
        appservice::LOGIN_TYPE as APP_SERVICE_TYPE, auth::BearerToken, error::MatrixError,
        json::MatrixJson, well_known::client_document,
    },
    models::{
        matrix_account::{self, MatrixAccount},
        matrix_device,
        oauth_app::{NewOauthApp, OauthApp, internal},
        oauth_token::{self, OauthToken},
        user::{self, User, register},
    },
    oauth::{
        matrix_scopes::{self, API, DEVICE_PREFIX},
        scopes::Scopes,
    },
    protocols::matrix::matrix_user_id,
    state::AppState,
};

/// The name of the application that password logins are issued to.
pub(super) const APP_NAME: &str = "Matrix password login";

/// The only login type this server accepts.
const PASSWORD_TYPE: &str = "m.login.password";
/// The only login identifier type this server accepts.
const USER_IDENTIFIER: &str = "m.id.user";
/// The flow type of an external login.
const SSO_TYPE: &str = "m.login.sso";

/// The message of every refusal that is about the credentials.
const INVALID_CREDENTIALS: &str = "Invalid username or password";
/// The message of the refusal of an account with two-factor authentication.
const MFA_MESSAGE: &str = "This account uses two-factor authentication, which Matrix password \
     login does not support: sign in with OAuth instead";

/// The redirect URI the internal application is registered with: none is ever followed.
const NO_REDIRECT: &str = "urn:ietf:wg:oauth:2.0:oob";

/// The `identifier` of a login request.
#[derive(Deserialize)]
struct Identifier {
    /// The identifier type, `m.id.user` for the only one accepted.
    #[serde(rename = "type")]
    kind: String,
    /// The localpart or full Matrix user ID.
    user: Option<String>,
}

/// The body of `POST /v3/login`.
///
/// It holds the password, so it has no `Debug`.
#[derive(Deserialize)]
pub(super) struct LoginBody {
    /// The login type.
    #[serde(rename = "type")]
    login_type: Option<String>,
    /// The structured way to say who logs in.
    identifier: Option<Identifier>,
    /// The deprecated, flat way to say who logs in.
    user: Option<String>,
    /// The account's password.
    password: Option<String>,
    /// The device to log in as; a fresh one when absent.
    device_id: Option<String>,
    /// The name to give the device.
    initial_device_display_name: Option<String>,
    /// Whether the client wants a refresh token.
    refresh_token: Option<bool>,
}

/// What a request has to say before anything is looked up.
struct Request<'a> {
    /// The localpart or full user ID given.
    user: &'a str,
    /// The password given.
    password: &'a str,
}

impl LoginBody {
    /// The credentials of a well-formed password login request.
    fn request(&self) -> Result<Request<'_>, MatrixError> {
        let Some(login_type) = self.login_type.as_deref() else {
            return Err(MatrixError::missing_param("Missing login type"));
        };
        if login_type != PASSWORD_TYPE {
            return Err(MatrixError::new(
                StatusCode::BAD_REQUEST,
                "M_UNRECOGNIZED",
                "Unknown login type",
            ));
        }
        let user = self
            .user_name()?
            .ok_or_else(|| MatrixError::missing_param("Missing user"))?;
        let password = self
            .password
            .as_deref()
            .ok_or_else(|| MatrixError::missing_param("Missing password"))?;
        check_device_id(self.device_id.as_deref())?;
        Ok(Request { user, password })
    }

    /// The user the request names, by `identifier` or else the deprecated `user`.
    fn user_name(&self) -> Result<Option<&str>, MatrixError> {
        match &self.identifier {
            Some(identifier) if identifier.kind != USER_IDENTIFIER => {
                Err(MatrixError::invalid_param("Unknown login identifier type"))
            }
            Some(identifier) => Ok(identifier.user.as_deref()),
            None => Ok(self.user.as_deref()),
        }
    }
}

/// Whether the `device_id` asked for, if any, fits a device scope.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for an id a device scope cannot carry.
pub fn check_device_id(device_id: Option<&str>) -> Result<(), MatrixError> {
    match device_id {
        Some(id) if !matrix_scopes::is_valid_device_id(id) => Err(MatrixError::invalid_param(
            "device_id must be 1-255 characters of A-Z, a-z, 0-9, '.', '_', '~' and '-'",
        )),
        Some(_) | None => Ok(()),
    }
}

/// `GET /v3/login`: the login flows this server offers.
///
/// Password login always; the external login only when the instance has a
/// provider configured, and the application service login only when a service
/// is registered.
pub(super) async fn flows(State(state): State<AppState>) -> Json<Value> {
    let mut flows = vec![json!({"type": PASSWORD_TYPE})];
    if !state.config.oauth_providers.is_empty() {
        flows.push(json!({"type": SSO_TYPE}));
    }
    if state
        .matrix
        .as_deref()
        .is_some_and(|matrix| !matrix.app_services.services().is_empty())
    {
        flows.push(json!({"type": APP_SERVICE_TYPE}));
    }
    Json(json!({ "flows": flows }))
}

/// The refusal for credentials that do not log in.
fn invalid_credentials() -> MatrixError {
    MatrixError::forbidden(INVALID_CREDENTIALS)
}

/// The lowercase localpart `user` names on this server.
///
/// `user` is a bare localpart or a full ID `@localpart:server_name`; an ID of
/// another server names nobody here.
#[must_use]
pub fn localpart_of(config: &MatrixConfig, user: &str) -> Option<String> {
    let Some(full) = user.strip_prefix('@') else {
        return Some(user.to_lowercase());
    };
    let (localpart, server) = full.split_once(':')?;
    server
        .eq_ignore_ascii_case(&config.server_name)
        .then(|| localpart.to_lowercase())
}

/// The name the password check finds `localpart`'s account under.
///
/// The account's nickname when the localpart is claimed; the localpart itself
/// otherwise, which then fails the check on [`authenticated`]'s last step.
async fn login_name(pool: &PgPool, localpart: &str) -> AppResult<String> {
    let Some(account) = matrix_account::get_by_localpart(pool, localpart).await? else {
        return Ok(localpart.to_owned());
    };
    let claimed_by = user::get_by_id(pool, account.user_id).await?;
    Ok(claimed_by.map_or_else(|| localpart.to_owned(), |claimant| claimant.nickname))
}

/// The account and Matrix identity `localpart` logs in to with `password`.
///
/// Any wrong or unknown name, a wrong password and a deactivated Matrix
/// account all give the same refusal.
async fn authenticated(
    state: &AppState,
    localpart: &str,
    password: &str,
) -> Result<(User, MatrixAccount), MatrixError> {
    let name = login_name(&state.db, localpart).await?;
    let Some(owner) = register::authenticate_any_status(&state.db, &name, password).await else {
        return Err(invalid_credentials());
    };
    matrix_account::get(&state.db, owner.id)
        .await?
        .filter(|account| account.localpart == localpart && account.deactivated_at.is_none())
        .map(|account| (owner, account))
        .ok_or_else(invalid_credentials)
}

/// The internal application password logins are issued to, created on demand.
async fn login_app(pool: &PgPool) -> AppResult<OauthApp> {
    internal::get_or_create(
        pool,
        &NewOauthApp {
            client_name: APP_NAME.to_owned(),
            redirect_uris: NO_REDIRECT.to_owned(),
            scopes: API.to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
}

/// `POST /v3/login`: logs a user in with a password.
///
/// # Errors
///
/// 400 for a body that is not a password login, 403 `M_FORBIDDEN` for
/// credentials that do not log in and for an account with two-factor
/// authentication or one that may not sign in yet, and 429
/// `M_LIMIT_EXCEEDED` past the rate limit (answered before this runs).
pub(super) async fn login(
    State(state): State<AppState>,
    BearerToken(token): BearerToken,
    MatrixJson(body): MatrixJson<LoginBody>,
) -> Result<Json<Value>, MatrixError> {
    if body.login_type.as_deref() == Some(APP_SERVICE_TYPE) {
        return appservice::login(&state, token.as_deref(), &body).await;
    }
    let request = body.request()?;
    let Some(localpart) = localpart_of(&state.config.matrix, request.user) else {
        return Err(invalid_credentials());
    };
    let (owner, account) = authenticated(&state, &localpart, request.password).await?;
    check_account_ready(&owner)?;
    if mfa::required(&owner) {
        return Err(MatrixError::forbidden(MFA_MESSAGE));
    }
    let device = DeviceRequest {
        device_id: body.device_id.as_deref(),
        display_name: body.initial_device_display_name.as_deref(),
        refresh_token: body.refresh_token == Some(true),
    };
    let answer = session_answer(&state, &owner, &account.localpart, &device).await?;
    Ok(Json(answer))
}

/// What a client asks of the session it signs in to.
#[derive(Debug, Clone, Copy)]
pub struct DeviceRequest<'a> {
    /// The device to sign in as; a fresh one when `None`.
    pub device_id: Option<&'a str>,
    /// The name to give the device, when the client sent one.
    pub display_name: Option<&'a str>,
    /// Whether the answer carries a refresh token.
    pub refresh_token: bool,
}

/// Signs `owner` in to the device `device` asks for and renders the session body.
///
/// `localpart` is the owner's Matrix localpart. The body is the one of a
/// login: `user_id`, `access_token`, `device_id`, `home_server`,
/// `expires_in_ms`, `well_known` and, when asked for, `refresh_token`.
///
/// # Errors
///
/// 400 `M_INVALID_PARAM` for a `device_id` a device scope cannot carry, and
/// 500 `M_UNKNOWN` for a database failure or an ID that does not parse.
pub async fn session_answer(
    state: &AppState,
    owner: &User,
    localpart: &str,
    device: &DeviceRequest<'_>,
) -> Result<Value, MatrixError> {
    check_device_id(device.device_id)?;
    let user_id = matrix_user_id(&state.config.matrix, localpart)
        .ok_or_else(|| MatrixError::unknown("The account's Matrix ID is not valid"))?;
    let device_id = device
        .device_id
        .map_or_else(matrix_device::generate_device_id, str::to_owned);
    let token = sign_in(state, owner, &device_id, device.display_name).await?;
    let mut answer = json!({
        "user_id": user_id,
        "access_token": token.token,
        "device_id": device_id,
        "home_server": state.config.matrix.server_name,
        "expires_in_ms": token.valid_until.signed_duration_since(Utc::now()).num_milliseconds(),
        "well_known": client_document(&state.config),
    });
    if device.refresh_token
        && let Some(fields) = answer.as_object_mut()
    {
        let _previous: Option<Value> =
            fields.insert("refresh_token".to_owned(), Value::from(token.refresh_token));
    }
    Ok(answer)
}

/// Issues the token pair of `device_id` to `owner` and settles the device.
///
/// The token is bound to the device by the issuing code. A device that
/// existed keeps its row, loses its old token for good and takes the new
/// display name when the request has one.
async fn sign_in(
    state: &AppState,
    owner: &User,
    device_id: &str,
    display_name: Option<&str>,
) -> Result<OauthToken, MatrixError> {
    let replaced = matrix_device::get(&state.db, owner.id, device_id)
        .await?
        .and_then(|device| device.oauth_token_id);
    let app = login_app(&state.db).await?;
    let scopes = Scopes::parse(&format!("{API} {DEVICE_PREFIX}{device_id}"));
    let token = issue_token(state, Some(owner), &app, scopes).await?;
    if let Some(display_name) = display_name {
        matrix_device::upsert(&state.db, owner.id, device_id, Some(display_name))
            .await
            .map(drop)?;
    }
    if let Some(old) = replaced {
        oauth_token::delete_token(&state.db, old).await?;
    }
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The server name the tests' config uses.
    fn matrix_config(server_name: &str) -> MatrixConfig {
        let mut config = crate::config::Config::for_tests();
        server_name.clone_into(&mut config.matrix.server_name);
        config.matrix
    }

    /// A bare localpart and a full ID of this server name the same account.
    #[test]
    fn a_localpart_and_a_local_id_are_the_same_account() {
        let config = matrix_config("example.org");
        for user in ["Alice", "alice", "@alice:example.org", "@Alice:EXAMPLE.org"] {
            assert_eq!(
                localpart_of(&config, user),
                Some("alice".to_owned()),
                "{user} names alice"
            );
        }
    }

    /// An ID of another server, or a malformed one, names nobody here.
    #[test]
    fn other_servers_and_malformed_ids_name_nobody() {
        let config = matrix_config("example.org");
        for user in ["@alice:other.example", "@alice", "@alice:example.org:8448"] {
            assert_eq!(localpart_of(&config, user), None, "{user} names nobody");
        }
    }

    /// A server name with a port is matched whole.
    #[test]
    fn a_server_name_with_a_port_is_matched_whole() {
        let config = matrix_config("example.org:8448");
        assert_eq!(
            localpart_of(&config, "@alice:example.org:8448"),
            Some("alice".to_owned()),
            "the whole name matches"
        );
        assert_eq!(
            localpart_of(&config, "@alice:example.org"),
            None,
            "the host alone does not"
        );
    }
}
