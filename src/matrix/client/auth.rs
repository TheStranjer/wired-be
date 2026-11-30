//! Client API login and session endpoints.
//!
//! Holds `GET /auth_metadata`, the OAuth 2.0 server metadata document clients
//! read to sign in, and the password login for bots, test suites and older
//! clients: `/v3/login`, `/v3/logout`, `/v3/logout/all` and `/v3/refresh`.

mod login;
mod logout;
mod refresh;
#[cfg(test)]
mod session_tests;

pub use login::{DeviceRequest, check_device_id, localpart_of, session_answer};

use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use serde_json::{Value, json};

use crate::{
    config::{Config, MatrixRegistration},
    matrix::rate_limit::matrix_rate_limit,
    state::AppState,
};

/// The rate-limit bucket of the login endpoint, the one the OAuth password grant uses too.
const AUTHENTICATION_BUCKET: &str = "authentication";

/// The account management actions the frontend's account page supports.
const ACCOUNT_MANAGEMENT_ACTIONS: [&str; 5] = [
    "org.matrix.profile",
    "org.matrix.sessions_list",
    "org.matrix.session_view",
    "org.matrix.session_end",
    "org.matrix.cross_signing_reset",
];

/// The auth area's routes.
///
/// `state` is handed to the rate limiter of `POST /v3/login`.
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route("/v1/auth_metadata", get(auth_metadata))
        .route("/v3/login", get(login::flows))
        .route(
            "/v3/login",
            post(login::login).layer(matrix_rate_limit(state, AUTHENTICATION_BUCKET)),
        )
        .route("/v3/logout", post(logout::logout))
        .route("/v3/logout/all", post(logout::logout_all))
        .route("/v3/refresh", post(refresh::refresh))
}

/// The absolute URL of `path` on the instance, `path` starting with a slash.
fn endpoint(config: &Config, path: &str) -> String {
    format!("{}{path}", config.base_url.trim_end_matches('/'))
}

/// The account management URL of the frontend, where a user manages their sessions.
#[must_use]
pub fn account_management_uri(config: &Config) -> String {
    format!(
        "{}/matrix/account",
        config.frontend_base_url.trim_end_matches('/')
    )
}

/// The OAuth 2.0 server metadata document of `config`'s instance.
fn metadata_document(config: &Config) -> Value {
    let mut document = json!({
        "issuer": format!("{}/", config.base_url.trim_end_matches('/')),
        "authorization_endpoint": endpoint(config, "/oauth/authorize"),
        "token_endpoint": endpoint(config, "/oauth/token"),
        "revocation_endpoint": endpoint(config, "/oauth/revoke"),
        "registration_endpoint": endpoint(config, "/oauth/register"),
        "response_types_supported": ["code"],
        "response_modes_supported": ["query", "fragment"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "code_challenge_methods_supported": ["S256"],
        "account_management_uri": account_management_uri(config),
        "account_management_actions_supported": ACCOUNT_MANAGEMENT_ACTIONS,
    });
    if config.matrix.registration == MatrixRegistration::Open
        && let Some(fields) = document.as_object_mut()
    {
        let _previous: Option<Value> =
            fields.insert("prompt_values_supported".to_owned(), json!(["create"]));
    }
    document
}

/// `GET /v1/auth_metadata`: needs no authentication and cannot fail.
async fn auth_metadata(State(state): State<AppState>) -> Json<Value> {
    Json(metadata_document(&state.config))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test config whose public URL is `base_url` and whose Matrix registration is `registration`.
    fn config_with(base_url: &str, registration: MatrixRegistration) -> Config {
        let mut config = Config::for_tests();
        base_url.clone_into(&mut config.base_url);
        config.matrix.registration = registration;
        config
    }

    /// Every field of the document, with registration closed so no prompt is offered.
    #[test]
    fn the_document_has_every_field() {
        let mut config = config_with("https://social.example", MatrixRegistration::Closed);
        "https://app.example".clone_into(&mut config.frontend_base_url);
        assert_eq!(
            metadata_document(&config),
            json!({
                "issuer": "https://social.example/",
                "authorization_endpoint": "https://social.example/oauth/authorize",
                "token_endpoint": "https://social.example/oauth/token",
                "revocation_endpoint": "https://social.example/oauth/revoke",
                "registration_endpoint": "https://social.example/oauth/register",
                "response_types_supported": ["code"],
                "response_modes_supported": ["query", "fragment"],
                "grant_types_supported": ["authorization_code", "refresh_token"],
                "code_challenge_methods_supported": ["S256"],
                "account_management_uri": "https://app.example/matrix/account",
                "account_management_actions_supported": [
                    "org.matrix.profile",
                    "org.matrix.sessions_list",
                    "org.matrix.session_view",
                    "org.matrix.session_end",
                    "org.matrix.cross_signing_reset",
                ],
            })
        );
    }

    /// Open registration adds the `create` prompt; token and closed do not.
    #[test]
    fn the_create_prompt_follows_open_registration() {
        let open = metadata_document(&config_with("https://a.example", MatrixRegistration::Open));
        assert_eq!(
            open["prompt_values_supported"],
            json!(["create"]),
            "open registration"
        );
        for registration in [MatrixRegistration::Token, MatrixRegistration::Closed] {
            let document = metadata_document(&config_with("https://a.example", registration));
            assert!(
                document.get("prompt_values_supported").is_none(),
                "no prompt for {registration:?}"
            );
        }
    }

    /// A trailing slash on the public URL does not double up.
    #[test]
    fn a_trailing_slash_on_the_base_url_is_not_doubled() {
        let document = metadata_document(&config_with(
            "https://a.example/",
            MatrixRegistration::Closed,
        ));
        assert_eq!(document["issuer"], "https://a.example/", "issuer");
        assert_eq!(
            document["token_endpoint"], "https://a.example/oauth/token",
            "token endpoint"
        );
    }

    /// The router builds with its routes.
    #[tokio::test]
    async fn the_router_builds() {
        let _router: Router<AppState> = router(&crate::test_support::lazy_state());
    }
}
