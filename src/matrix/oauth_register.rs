//! `POST /oauth/register`: RFC 7591 dynamic client registration, the way the
//! Matrix OAuth 2.0 API has clients obtain a `client_id`.
//!
//! The endpoint takes no authentication and creates the same kind of
//! `oauth_apps` row as `POST /api/v1/apps`, with the RFC 7591 metadata
//! (`client_uri`, `logo_uri`, `tos_uri`, `policy_uri`) beside it
//! ([`client_metadata`]). Every client is public (`token_endpoint_auth_method`
//! is `none`), so the answer carries no secret. The row gets the default
//! scopes and is never `trusted`: a client chooses its scopes when it
//! authorizes, and anyone may register, so none may approve for others.
//!
//! Errors follow RFC 7591 section 3.2.2, not Matrix's: a 400
//! `{"error", "error_description"}` with `invalid_client_metadata` or
//! `invalid_redirect_uri`. The rules are in the `validate` submodule. The route runs in
//! the limiter's `oauth_app_creation` bucket, like app registration.
//!
//! `/oauth/register` is also the path of the external login's account
//! registration (`crate::api::oauth_external`), so the route cannot be mounted
//! beside it. That router sends the JSON requests that are not its own to
//! [`router`] while Matrix is enabled; with Matrix off, nothing changes.

mod validate;

use axum::{
    Json, Router,
    body::Bytes,
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde::Serialize;
use serde_json::json;

use self::validate::{AUTH_METHOD_NONE, Accepted, Invalid, Registration, validate};
use crate::{
    error::AppError,
    models::oauth_app::{
        NewOauthApp,
        client_metadata::{self, ClientMetadata},
    },
    oauth::scopes::Scopes,
    state::AppState,
};

/// The largest registration body accepted, in bytes.
const BODY_LIMIT: usize = 32 * 1024;
/// `error` of a field value that is not acceptable.
const INVALID_CLIENT_METADATA: &str = "invalid_client_metadata";
/// `error` of a redirect URI the client type may not use.
const INVALID_REDIRECT_URI: &str = "invalid_redirect_uri";

/// The `/oauth/register` router, which the external login's route calls into.
///
/// `state` is handed to the rate limiter's middleware layer.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/oauth/register",
            post(register).layer(crate::rate_limit::rate_limit(state, "oauth_app_creation")),
        )
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
}

/// A refusal of the registration, answered in RFC 7591's error format.
#[derive(Debug)]
enum Failure {
    /// A 400 `{"error", "error_description"}`.
    Rfc7591 {
        /// The RFC 7591 error code.
        error: &'static str,
        /// What was wrong.
        description: String,
    },
    /// Any other failure, answered as the rest of the API answers it.
    App(AppError),
}

impl From<Invalid> for Failure {
    fn from(invalid: Invalid) -> Self {
        let (error, description) = match invalid {
            Invalid::Metadata(description) => (INVALID_CLIENT_METADATA, description),
            Invalid::RedirectUri(description) => (INVALID_REDIRECT_URI, description),
        };
        Self::Rfc7591 { error, description }
    }
}

impl From<AppError> for Failure {
    fn from(err: AppError) -> Self {
        Self::App(err)
    }
}

impl IntoResponse for Failure {
    fn into_response(self) -> Response {
        match self {
            Self::Rfc7591 { error, description } => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": error, "error_description": description })),
            )
                .into_response(),
            Self::App(err) => err.into_response(),
        }
    }
}

/// The 201 body: the allocated `client_id` and the registered metadata.
#[derive(Debug, Serialize)]
struct Registered {
    /// The new application's OAuth client id.
    client_id: String,
    /// When the id was issued, in seconds since the epoch.
    client_id_issued_at: i64,
    /// The display name.
    client_name: String,
    /// The homepage.
    client_uri: String,
    /// The logo URL, when registered.
    #[serde(skip_serializing_if = "Option::is_none")]
    logo_uri: Option<String>,
    /// The terms of service URL, when registered.
    #[serde(skip_serializing_if = "Option::is_none")]
    tos_uri: Option<String>,
    /// The privacy policy URL, when registered.
    #[serde(skip_serializing_if = "Option::is_none")]
    policy_uri: Option<String>,
    /// The redirect URIs.
    redirect_uris: Vec<String>,
    /// Always `none`: public clients only.
    token_endpoint_auth_method: &'static str,
    /// The response types accepted.
    response_types: Vec<String>,
    /// The grant types accepted.
    grant_types: Vec<String>,
    /// `web` or `native`.
    application_type: &'static str,
}

/// `POST /oauth/register` — register a public client and answer 201.
///
/// The body is parsed here rather than by an extractor so that a malformed
/// one is answered in RFC 7591's format too.
async fn register(
    State(state): State<AppState>,
    body: Bytes,
) -> Result<(StatusCode, Json<Registered>), Failure> {
    let raw: Registration = serde_json::from_slice(&body).map_err(|_parse| {
        Failure::from(Invalid::Metadata(
            "the body must be a JSON object of client metadata".to_owned(),
        ))
    })?;
    let accepted = validate(&raw)?;
    let metadata = ClientMetadata {
        homepage: Some(accepted.client_uri.clone()),
        logo_uri: accepted.logo_uri.clone(),
        tos_uri: accepted.tos_uri.clone(),
        policy_uri: accepted.policy_uri.clone(),
    };
    let app = client_metadata::register(
        &state.db,
        &NewOauthApp {
            client_name: accepted.client_name.clone(),
            redirect_uris: accepted.redirect_uris.join("\n"),
            scopes: Scopes::default().to_string(),
            website: None,
            user_id: None,
        },
        &metadata,
    )
    .await?;
    Ok((
        StatusCode::CREATED,
        Json(registered(
            app.client_id,
            app.inserted_at.timestamp(),
            accepted,
        )),
    ))
}

/// The answer for the app registered as `client_id` at `issued_at`.
fn registered(client_id: String, issued_at: i64, accepted: Accepted) -> Registered {
    Registered {
        client_id,
        client_id_issued_at: issued_at,
        client_name: accepted.client_name,
        client_uri: accepted.client_uri,
        logo_uri: accepted.logo_uri,
        tos_uri: accepted.tos_uri,
        policy_uri: accepted.policy_uri,
        redirect_uris: accepted.redirect_uris,
        token_endpoint_auth_method: AUTH_METHOD_NONE,
        response_types: accepted.response_types,
        grant_types: accepted.grant_types,
        application_type: accepted.application_type.as_str(),
    }
}

#[cfg(test)]
mod tests;
