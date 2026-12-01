//! Registration: `POST /v3/register`, `GET /v3/register/available` and the
//! registration token check.
//!
//! A Matrix registration creates a full `WiredBE` account through
//! [`create_local_user_without_email`], the path `POST /api/v1/accounts` takes:
//! the Matrix localpart is the account's nickname, every enabled protocol
//! claims an identity beside it, and an invite token spends the way it does
//! there. The policy is `MATRIX_REGISTRATION`: `open` asks for `m.login.dummy`,
//! `token` for `m.login.registration_token` (an invite token), `closed` refuses
//! everyone. A registration that still awaits a moderator's approval creates
//! the account and answers 403 with a message saying so. All three routes
//! count in the `matrix_registration` rate-limit bucket.

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;

use axum::{
    Json, Router,
    extract::{Query, State},
    routing::{get, post},
};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::{
    config::MatrixRegistration,
    error::AppError,
    matrix::{
        client::auth::{DeviceRequest, check_device_id, session_answer},
        error::MatrixError,
        json::MatrixJson,
        rate_limit::{MATRIX_REGISTRATION, matrix_rate_limit},
        uia::{
            Completed, DUMMY, Flow, REGISTRATION_TOKEN, UiaContext, UiaSession, require_uia_about,
            valid_invite,
        },
    },
    models::{
        invite_token::InviteToken,
        matrix_account,
        user::{
            User, nickname_taken,
            register::{
                FieldErrors, NICKNAME_FIELD, RegisterError, RegisterParams,
                create_local_user_without_email, validated_nickname,
            },
        },
    },
    protocols::{
        adapter::ProtocolAdapter as _,
        matrix::{Matrix, matrix_user_id},
    },
    state::AppState,
};

/// What a client is told about a refused registration policy.
const REGISTRATION_DISABLED: &str = "Registration is disabled";
/// What a client is told about a guest registration.
const GUEST_FORBIDDEN: &str = "Guest access is disabled";
/// What a client is told about a username that is taken.
const USERNAME_TAKEN: &str = "User ID already taken";
/// What a client is told about a registration token that does not work.
const INVALID_TOKEN: &str = "Invalid registration token";
/// What a client is told about an account that waits for a moderator.
const AWAITING_APPROVAL: &str = "Your registration was received and is waiting for a \
     moderator's approval; sign in once it is approved";
/// The message of the `users` rule that a nickname is not free, from the registration model.
const HAS_ALREADY_BEEN_TAKEN: &str = "has already been taken";
/// The random bytes behind a generated localpart.
const GENERATED_BYTES: usize = 12;

/// The flows of `MATRIX_REGISTRATION=open`.
static OPEN_FLOWS: [Flow; 1] = [Flow::new(&[DUMMY])];
/// The flows of `MATRIX_REGISTRATION=token`.
static TOKEN_FLOWS: [Flow; 1] = [Flow::new(&[REGISTRATION_TOKEN])];

/// The registration routes, each counted in the `matrix_registration` bucket.
///
/// `state` is handed to the rate limiters.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/v3/register",
            post(register).layer(matrix_rate_limit(state, MATRIX_REGISTRATION)),
        )
        .route(
            "/v3/register/available",
            get(available).layer(matrix_rate_limit(state, MATRIX_REGISTRATION)),
        )
        .route(
            "/v1/register/m.login.registration_token/validity",
            get(token_validity).layer(matrix_rate_limit(state, MATRIX_REGISTRATION)),
        )
}

/// The body of `POST /v3/register`, but for the `auth` member [`require_uia_about`] reads.
///
/// It holds the password, so it has no `Debug`.
#[derive(Deserialize)]
struct RegisterBody {
    /// The localpart wanted; one is generated when absent.
    username: Option<String>,
    /// The account's password.
    password: Option<String>,
    /// The device to sign in as; a fresh one when absent.
    device_id: Option<String>,
    /// The name to give the device.
    initial_device_display_name: Option<String>,
    /// Whether to register without signing in.
    inhibit_login: Option<bool>,
    /// Whether the client wants a refresh token.
    refresh_token: Option<bool>,
}

/// The flows `policy` offers.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when registration is closed.
fn flows_for(policy: MatrixRegistration) -> Result<&'static [Flow], MatrixError> {
    match policy {
        MatrixRegistration::Open => Ok(OPEN_FLOWS.as_slice()),
        MatrixRegistration::Token => Ok(TOKEN_FLOWS.as_slice()),
        MatrixRegistration::Closed => Err(MatrixError::forbidden(REGISTRATION_DISABLED)),
    }
}

/// Refuses a guest registration; `kind` is `user` when absent.
///
/// # Errors
///
/// 403 `M_GUEST_ACCESS_FORBIDDEN` for `guest`, 400 `M_INVALID_PARAM` for any
/// other kind than `user`.
fn check_kind(query: &BTreeMap<String, String>) -> Result<(), MatrixError> {
    match query.get("kind").map(String::as_str) {
        None | Some("user") => Ok(()),
        Some("guest") => Err(MatrixError::guest_access_forbidden(GUEST_FORBIDDEN)),
        Some(_) => Err(MatrixError::invalid_param("kind must be user or guest")),
    }
}

/// The localpart `raw` asks for, once it is acceptable and free.
///
/// It has to pass the Matrix adapter's rules and the nickname rules, since the
/// localpart is the account's nickname, and nobody may hold it already.
///
/// # Errors
///
/// 400 `M_INVALID_USERNAME` for a name no rule accepts and 400
/// `M_USER_IN_USE` for one that is taken.
pub async fn check_username(state: &AppState, raw: &str) -> Result<String, MatrixError> {
    let localpart = Matrix
        .validate_identifier(raw, &state.config)
        .map_err(|messages| MatrixError::invalid_username(&messages.join(", ")))?;
    let nickname = validated_nickname(&localpart)
        .map_err(|messages| MatrixError::invalid_username(&messages.join(", ")))?;
    let claimed = matrix_account::get_by_localpart(&state.db, &localpart)
        .await?
        .is_some();
    if claimed || nickname_taken(&state.db, &nickname).await? {
        return Err(MatrixError::user_in_use(USERNAME_TAKEN));
    }
    Ok(localpart)
}

/// The invite behind a completed `m.login.registration_token` stage, if the flow had one.
///
/// # Errors
///
/// 403 `M_FORBIDDEN` when the stage was passed but no valid token is in this
/// request's `auth`, which a spent token or a stage passed in an earlier
/// request gives.
async fn invite_of(
    state: &AppState,
    done: &Completed,
    body: &Value,
) -> Result<Option<InviteToken>, MatrixError> {
    if !done.has(REGISTRATION_TOKEN) {
        return Ok(None);
    }
    let text = body
        .pointer("/auth/token")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let invite = valid_invite(&state.db, text, Utc::now().date_naive()).await?;
    invite
        .map(Some)
        .ok_or_else(|| MatrixError::forbidden(INVALID_TOKEN))
}

/// The error a failed registration is answered with.
fn registration_error(error: RegisterError) -> MatrixError {
    match error {
        RegisterError::Invalid(fields) => invalid_fields(&fields),
        RegisterError::Failed(AppError::BadRequest(_)) => MatrixError::forbidden(INVALID_TOKEN),
        RegisterError::Failed(other) => other.into(),
    }
}

/// The Matrix error for the field errors of a registration.
///
/// A taken name is `M_USER_IN_USE`, any other fault of the name
/// `M_INVALID_USERNAME`, and the password's `M_WEAK_PASSWORD`.
fn invalid_fields(fields: &FieldErrors) -> MatrixError {
    for field in [NICKNAME_FIELD, Matrix.identifier_field()] {
        if let Some(messages) = fields.get(field) {
            return if messages
                .iter()
                .any(|message| message == HAS_ALREADY_BEEN_TAKEN)
            {
                MatrixError::user_in_use(USERNAME_TAKEN)
            } else {
                MatrixError::invalid_username(&messages.join(", "))
            };
        }
    }
    if let Some(messages) = fields.get("password") {
        return MatrixError::weak_password(&format!("Password {}", messages.join(", ")));
    }
    let all: Vec<String> = fields
        .iter()
        .map(|(field, messages)| format!("{field} {}", messages.join(", ")))
        .collect();
    MatrixError::invalid_param(&all.join("; "))
}

/// Creates the account `localpart` with `password`, spending `invite` when there is one.
///
/// # Errors
///
/// The registration's refusals as Matrix errors, 403 `M_FORBIDDEN` when the
/// account has to wait for a moderator.
async fn create_account(
    state: &AppState,
    localpart: &str,
    password: &str,
    invite: Option<&InviteToken>,
) -> Result<User, MatrixError> {
    let user = insert_account(state, localpart, password, invite).await?;
    if user.approval_pending.get() {
        return Err(MatrixError::forbidden(AWAITING_APPROVAL));
    }
    Ok(user)
}

/// Creates the account `localpart` with `password` and returns it as stored.
///
/// The row may still await a moderator's approval; the caller decides what
/// that means. The shared-secret admin registration reuses this.
///
/// # Errors
///
/// The registration's refusals as Matrix errors.
pub async fn insert_account(
    state: &AppState,
    localpart: &str,
    password: &str,
    invite: Option<&InviteToken>,
) -> Result<User, MatrixError> {
    let params = RegisterParams {
        nickname: localpart.to_owned(),
        email: None,
        password: password.to_owned(),
        name: None,
        bio: None,
        reason: None,
        provider_email_verified: false,
        identifiers: BTreeMap::new(),
    };
    create_local_user_without_email(state, params, invite)
        .await
        .map_err(registration_error)
}

/// `POST /v3/register`: registers an account behind user-interactive auth.
///
/// # Errors
///
/// 401 with the flows until the client has completed one, 403
/// `M_FORBIDDEN` when registration is closed, the token is no good or a
/// moderator has to approve the account, 403 `M_GUEST_ACCESS_FORBIDDEN` for
/// `kind=guest`, 400 `M_USER_IN_USE` and `M_INVALID_USERNAME` for the name, and
/// 429 `M_LIMIT_EXCEEDED` past the rate limit (answered before this runs).
async fn register(
    State(state): State<AppState>,
    Query(query): Query<BTreeMap<String, String>>,
    MatrixJson(body): MatrixJson<Value>,
) -> Result<Json<Value>, MatrixError> {
    check_kind(&query)?;
    let flows = flows_for(state.config.matrix.registration)?;
    let request = serde_json::from_value::<RegisterBody>(body.clone())
        .map_err(|err| MatrixError::bad_json(&format!("Invalid JSON body: {err}")))?;
    check_device_id(request.device_id.as_deref())?;
    let wanted = match request.username.as_deref() {
        Some(name) => Some(check_username(&state, name).await?),
        None => None,
    };
    let ctx = UiaContext {
        state: &state,
        user: None,
        now: Utc::now(),
    };
    let done = require_uia_about(&ctx, flows, &body, wanted.as_deref()).await?;
    let password = request
        .password
        .as_deref()
        .filter(|given| !given.is_empty())
        .ok_or_else(|| MatrixError::missing_param("Missing password"))?;
    let localpart = match wanted {
        Some(name) => name,
        None => check_username(&state, &generated_localpart()).await?,
    };
    let invite = invite_of(&state, &done, &body).await?;
    let user = create_account(&state, &localpart, password, invite.as_ref()).await?;
    UiaSession::delete(&state.db, &done.session_id).await?;
    if request.inhibit_login == Some(true) {
        let user_id = matrix_user_id(&state.config.matrix, &localpart)
            .ok_or_else(|| MatrixError::unknown("The account's Matrix ID is not valid"))?;
        return Ok(Json(json!({ "user_id": user_id })));
    }
    let device = DeviceRequest {
        device_id: request.device_id.as_deref(),
        display_name: request.initial_device_display_name.as_deref(),
        refresh_token: request.refresh_token == Some(true),
    };
    Ok(Json(
        session_answer(&state, &user, &localpart, &device).await?,
    ))
}

/// A random localpart for a registration that asked for none.
fn generated_localpart() -> String {
    crate::util::token::random_token(GENERATED_BYTES).to_lowercase()
}

/// `GET /v3/register/available`: whether the `username` can be registered.
///
/// # Errors
///
/// 400 `M_MISSING_PARAM` without a `username`, 400 `M_INVALID_USERNAME` for a
/// name no rule accepts and 400 `M_USER_IN_USE` for one that is taken.
async fn available(
    State(state): State<AppState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let username = query
        .get("username")
        .ok_or_else(|| MatrixError::missing_param("Missing username"))?;
    check_username(&state, username).await.map(drop)?;
    Ok(Json(json!({ "available": true })))
}

/// `GET /v1/register/m.login.registration_token/validity`: whether a token can register.
///
/// # Errors
///
/// 400 `M_MISSING_PARAM` without a `token`.
async fn token_validity(
    State(state): State<AppState>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<Json<Value>, MatrixError> {
    let token = query
        .get("token")
        .ok_or_else(|| MatrixError::missing_param("Missing token"))?;
    let valid = valid_invite(&state.db, token, Utc::now().date_naive())
        .await?
        .is_some();
    Ok(Json(json!({ "valid": valid })))
}
