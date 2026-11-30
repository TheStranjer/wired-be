//! `POST /v3/refresh`: a new token pair for a refresh token.
//!
//! Only the refresh tokens of password logins ([`APP_NAME`]'s application)
//! are taken here; the pair of an OAuth login is refreshed at
//! `POST /oauth/token`. The rotation is the OAuth refresh grant's, so the
//! device stays the same and the old pair stops working.

use axum::{Json, extract::State};
use chrono::Utc;
use serde::Deserialize;
use serde_json::{Value, json};

use super::login::APP_NAME;
use crate::{
    api::oauth::issue::refresh_pair,
    error::AppError,
    matrix::{error::MatrixError, json::MatrixJson},
    models::oauth_app::internal,
    state::AppState,
};

/// The message of the refusal of a refresh token that is no good.
const INVALID_REFRESH_TOKEN: &str = "Invalid refresh token";

/// The body of `POST /v3/refresh`.
///
/// It holds a credential, so it has no `Debug`.
#[derive(Deserialize)]
pub(super) struct RefreshBody {
    /// The refresh token to redeem.
    refresh_token: Option<String>,
}

/// `POST /v3/refresh`: redeems a refresh token, once.
///
/// # Errors
///
/// 400 `M_MISSING_PARAM` without a `refresh_token`, 401 `M_UNKNOWN_TOKEN`
/// for one that is unknown, used up, lapsed or not a password login's, and
/// 403 `M_FORBIDDEN` for an account that may not sign in at present.
pub(super) async fn refresh(
    State(state): State<AppState>,
    MatrixJson(body): MatrixJson<RefreshBody>,
) -> Result<Json<Value>, MatrixError> {
    let Some(refresh_token) = body.refresh_token.as_deref() else {
        return Err(MatrixError::missing_param("Missing refresh_token"));
    };
    let Some(app) = internal::find_by_name(&state.db, APP_NAME).await? else {
        return Err(invalid_refresh_token());
    };
    let fresh = match refresh_pair(&state, &app, refresh_token).await {
        Ok((fresh, _owner)) => fresh,
        Err(AppError::BadRequest(_)) => return Err(invalid_refresh_token()),
        Err(refusal) => return Err(refusal.into()),
    };
    Ok(Json(json!({
        "access_token": fresh.token,
        "refresh_token": fresh.refresh_token,
        "expires_in_ms": fresh.valid_until.signed_duration_since(Utc::now()).num_milliseconds(),
    })))
}

/// The 401 `M_UNKNOWN_TOKEN` of a refresh token that does not redeem.
fn invalid_refresh_token() -> MatrixError {
    MatrixError::unknown_token(INVALID_REFRESH_TOKEN, false)
}
