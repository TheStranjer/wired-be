//! Synapse's shared-secret registration, `/_synapse/admin/v1/register`.
//!
//! Test harnesses and operator scripts create accounts, admins included,
//! without user-interactive auth. `GET` hands out a single-use nonce that
//! lives [`NONCE_LIFETIME`]; `POST` carries the nonce with the account's
//! `username`, `password` and `admin` flag and a `mac`: the hex HMAC-SHA1 of
//! `nonce \0 username \0 password \0 ("admin" | "notadmin")` keyed with
//! `MATRIX_REGISTRATION_SHARED_SECRET`, compared in constant time. The
//! account is made by the code `POST /v3/register` runs, minus the auth and
//! the registration policy (so a localpart that is no valid nickname gets a
//! derived nickname), and signed in like a password login does.
//!
//! The routes exist only while the secret is configured; without it the path
//! is an `M_UNRECOGNIZED` 404 from the `/_synapse` family's fallback.
//!
//! The `send_server_notice` pair (see the `server_notice` submodule) is
//! always routed and answers by itself when server notices are off.
//!
//! Reference: Synapse's `UserRegisterServlet` in `rest/admin/users.py`.

mod nonce;
mod server_notice;
#[cfg(test)]
mod tests;

use axum::{Json, Router, extract::State, routing::get};
use chrono::Utc;
use hmac::{Hmac, KeyInit as _, Mac as _};
use serde::Deserialize;
use serde_json::{Value, json};
use sha1::Sha1;
use subtle::ConstantTimeEq as _;

pub use self::nonce::NONCE_LIFETIME;
use super::{
    client::{
        auth::{DeviceRequest, session_answer},
        register::{check_username, insert_account},
    },
    error::MatrixError,
    json::MatrixJson,
};
use crate::{
    api::accounts::profile_text::sanitized_name,
    models::user::{
        self, User,
        admin::{Role, set_approved, set_role},
        update_display_name,
    },
    state::AppState,
    util::token::to_hex,
};

/// The HMAC flavor of the registration's `mac`.
type HmacSha1 = Hmac<Sha1>;

/// What a client is told about a nonce that is unknown, expired or spent.
const UNKNOWN_NONCE: &str = "unrecognised nonce";
/// What a client is told about a `mac` that does not match.
const BAD_MAC: &str = "HMAC incorrect";
/// What a client is told about a path that is not served.
const NOT_SERVED: &str = "Unrecognized request";

/// The `/_synapse` routes: the server-notice pair, and the registration pair while the shared secret is set.
pub fn router(state: &AppState) -> Router<AppState> {
    let notices = server_notice::router();
    if state.config.matrix.registration_shared_secret.is_none() {
        return notices;
    }
    notices.route("/admin/v1/register", get(issue_nonce).post(register))
}

/// The body of `POST /admin/v1/register`.
///
/// It holds the password, so it has no `Debug`.
#[derive(Deserialize)]
struct RegisterBody {
    /// The nonce `GET` issued.
    nonce: Option<String>,
    /// The localpart to register.
    username: Option<String>,
    /// The account's password.
    password: Option<String>,
    /// Whether the account is a `WiredBE` admin; not one when absent.
    admin: Option<bool>,
    /// The name to show for the account.
    displayname: Option<String>,
    /// The hex HMAC-SHA1 proving the sender knows the shared secret.
    mac: Option<String>,
}

/// The fields the `mac` covers.
struct Signed<'a> {
    /// The nonce.
    nonce: &'a str,
    /// The localpart.
    username: &'a str,
    /// The password.
    password: &'a str,
    /// Whether the account is an admin.
    admin: bool,
}

/// The `mac` a sender who knows `secret` gives for `signed`, in lowercase hex.
///
/// `None` only for a key the HMAC constructor refuses, which HMAC cannot do.
fn expected_mac(secret: &str, signed: &Signed<'_>) -> Option<String> {
    let mut mac = HmacSha1::new_from_slice(secret.as_bytes()).ok()?;
    for part in [signed.nonce, signed.username, signed.password] {
        mac.update(part.as_bytes());
        mac.update(&[0]);
    }
    let role = if signed.admin { "admin" } else { "notadmin" };
    mac.update(role.as_bytes());
    Some(to_hex(&mac.finalize().into_bytes()))
}

/// Whether `given` is the `mac` for `signed`, compared in constant time.
fn mac_matches(secret: &str, signed: &Signed<'_>, given: &str) -> bool {
    expected_mac(secret, signed)
        .is_some_and(|want| bool::from(want.as_bytes().ct_eq(given.as_bytes())))
}

/// `GET /admin/v1/register`: a fresh nonce.
///
/// # Errors
///
/// 500 `M_UNKNOWN` for a database failure.
async fn issue_nonce(State(state): State<AppState>) -> Result<Json<Value>, MatrixError> {
    let nonce = nonce::issue(&state.db, Utc::now()).await?;
    Ok(Json(json!({ "nonce": nonce })))
}

/// The field `value` of the request, or the `M_MISSING_PARAM` that names it.
fn required<'a>(value: Option<&'a str>, name: &str) -> Result<&'a str, MatrixError> {
    value.ok_or_else(|| MatrixError::missing_param(&format!("{name} must be specified")))
}

/// Applies what the operator asked beyond a plain registration to `user`.
///
/// A shared-secret registration is the operator's own decision, so an account
/// that waits for a moderator is approved, the admin role is granted when
/// asked and the display name is stored. The row is read back so the caller
/// sees the result.
async fn finish_account(
    state: &AppState,
    user: User,
    admin: bool,
    displayname: Option<&str>,
) -> Result<User, MatrixError> {
    if user.approval_pending.get() {
        set_approved(&state.db, user.id).await.map(drop)?;
    }
    if admin {
        set_role(&state.db, user.id, Role::Admin, true).await?;
    }
    let mut current = user::get_by_id(&state.db, user.id)
        .await?
        .ok_or_else(|| MatrixError::unknown("The new account vanished"))?;
    if let Some(raw) = displayname {
        let name = sanitized_name(raw, state.config.max_display_name_chars)?;
        current = update_display_name(&state.db, &current, &name)
            .await?
            .ok_or_else(|| MatrixError::unknown("The new account vanished"))?;
    }
    Ok(current)
}

/// `POST /admin/v1/register`: creates an account for a sender who knows the shared secret.
///
/// # Errors
///
/// 400 `M_MISSING_PARAM` for a field that is absent, 403 `M_FORBIDDEN` for a
/// nonce that is unknown, expired or spent and for a `mac` that does not
/// match (the nonce is spent either way), 400 `M_USER_IN_USE` and
/// `M_INVALID_USERNAME` for the name, and 400 `M_WEAK_PASSWORD` for the password.
async fn register(
    State(state): State<AppState>,
    MatrixJson(body): MatrixJson<RegisterBody>,
) -> Result<Json<Value>, MatrixError> {
    let secret = state
        .config
        .matrix
        .registration_shared_secret
        .as_deref()
        .ok_or_else(|| MatrixError::unrecognized(NOT_SERVED))?;
    let signed = Signed {
        nonce: required(body.nonce.as_deref(), "nonce")?,
        username: required(body.username.as_deref(), "username")?,
        password: required(body.password.as_deref(), "password")?,
        admin: body.admin.unwrap_or(false),
    };
    let given = required(body.mac.as_deref(), "mac")?;
    if !nonce::consume(&state.db, signed.nonce, Utc::now()).await? {
        return Err(MatrixError::forbidden(UNKNOWN_NONCE));
    }
    if !mac_matches(secret, &signed, given) {
        return Err(MatrixError::forbidden(BAD_MAC));
    }
    let username = check_username(&state, signed.username).await?;
    let created = insert_account(&state, &username, signed.password, None).await?;
    let user = finish_account(&state, created, signed.admin, body.displayname.as_deref()).await?;
    let device = DeviceRequest {
        device_id: None,
        display_name: None,
        refresh_token: false,
    };
    let session = session_answer(&state, &user, &username.localpart, &device).await?;
    let field = |key: &str| session.get(key).cloned().unwrap_or(Value::Null);
    Ok(Json(json!({
        "access_token": field("access_token"),
        "user_id": field("user_id"),
        "home_server": field("home_server"),
        "device_id": field("device_id"),
    })))
}
