//! The `/.well-known/matrix/*` discovery documents.
//!
//! Servers find this homeserver's federation endpoint through `server`,
//! clients find its base URL through `client`, and `support` names whom to
//! ask for help. The adapter hands [`routes`] to the discovery module, which
//! mounts them only while `matrix` is enabled.

use axum::{
    Json,
    extract::State,
    http::{HeaderValue, header::ACCESS_CONTROL_ALLOW_ORIGIN},
    response::{IntoResponse as _, Response},
    routing::{MethodRouter, get},
};
use serde_json::{Value, json};

use crate::{
    config::Config, matrix::error::MatrixError, services::runtime_config::RuntimeConfig,
    state::AppState,
};

/// The path of the server (federation) delegation document.
pub const SERVER_PATH: &str = "/.well-known/matrix/server";
/// The path of the client discovery document.
pub const CLIENT_PATH: &str = "/.well-known/matrix/client";
/// The path of the support contact document.
pub const SUPPORT_PATH: &str = "/.well-known/matrix/support";

/// The port `m.server` names when the public URL has none.
const DEFAULT_PORT: u16 = 443;

/// The spec's role of a contact who administers the server.
const ROLE_ADMIN: &str = "m.role.admin";

/// The message of the 404 `support` answers when the instance has no contact.
const NO_SUPPORT: &str = "No support information is available";

/// The three documents, each with its handler.
#[must_use]
pub fn routes() -> Vec<(&'static str, MethodRouter<AppState>)> {
    vec![
        (SERVER_PATH, get(server)),
        (CLIENT_PATH, get(client)),
        (SUPPORT_PATH, get(support)),
    ]
}

/// Whether `host` (a host or IP literal, optionally followed by `:port`) names a port.
fn has_port(host: &str) -> bool {
    host.rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
}

/// The public host and port as `host:port`, with port 443 when the public URL has none.
fn server_address(config: &Config) -> String {
    let host = config.web_host().trim_end_matches('/');
    if has_port(host) {
        host.to_owned()
    } else {
        format!("{host}:{DEFAULT_PORT}")
    }
}

/// The `m.server` document of `config`'s instance.
fn server_document(config: &Config) -> Value {
    json!({"m.server": server_address(config)})
}

/// The `m.homeserver` document of `config`'s instance.
///
/// The login answer carries it as its `well_known` member too.
pub(crate) fn client_document(config: &Config) -> Value {
    json!({"m.homeserver": {"base_url": config.base_url.trim_end_matches('/')}})
}

/// The `support` document for the contact `email`, or `None` when the instance has none.
fn support_document(email: Option<&str>) -> Option<Value> {
    let email = email.filter(|email| !email.is_empty())?;
    Some(json!({"contacts": [{"email_address": email, "role": ROLE_ADMIN}]}))
}

/// `GET /.well-known/matrix/server`: where federation traffic for this server goes.
async fn server(State(state): State<AppState>) -> Json<Value> {
    Json(server_document(&state.config))
}

/// `GET /.well-known/matrix/client`: the homeserver base URL, readable from any origin.
async fn client(State(state): State<AppState>) -> Response {
    (
        [(ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"))],
        Json(client_document(&state.config)),
    )
        .into_response()
}

/// `GET /.well-known/matrix/support`: the admin contact, or 404 when the instance has none.
///
/// # Errors
///
/// 404 `M_NOT_FOUND` without a contact; any database failure from reading the
/// instance settings.
async fn support(State(state): State<AppState>) -> Result<Json<Value>, MatrixError> {
    let config = RuntimeConfig::new(&state.db, &state.config)
        .effective_config()
        .await?;
    support_document(config.contact_email.as_deref())
        .map(Json)
        .ok_or_else(|| MatrixError::not_found(NO_SUPPORT))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A test config whose public URL is `base_url`.
    fn config_at(base_url: &str) -> Config {
        let mut config = Config::for_tests();
        base_url.clone_into(&mut config.base_url);
        config
    }

    /// Without a port in the URL, `m.server` names 443.
    #[test]
    fn the_server_address_defaults_to_443() {
        assert_eq!(
            server_document(&config_at("https://social.example")),
            json!({"m.server": "social.example:443"})
        );
    }

    /// A port in the public URL is kept.
    #[test]
    fn the_server_address_keeps_an_explicit_port() {
        assert_eq!(
            server_address(&config_at("http://localhost:4000")),
            "localhost:4000"
        );
        assert_eq!(
            server_address(&config_at("https://[::1]:8448")),
            "[::1]:8448"
        );
    }

    /// An IPv6 literal without a port is not mistaken for one that has it.
    #[test]
    fn an_ipv6_literal_without_a_port_gets_443() {
        assert_eq!(server_address(&config_at("https://[::1]")), "[::1]:443");
    }

    /// The client document carries the public URL as `base_url`.
    #[test]
    fn the_client_document_names_the_public_url() {
        assert_eq!(
            client_document(&config_at("https://social.example")),
            json!({"m.homeserver": {"base_url": "https://social.example"}})
        );
    }

    /// The support document lists the contact as admin, and is absent without one.
    #[test]
    fn the_support_document_needs_a_contact() {
        assert_eq!(
            support_document(Some("admin@social.example")),
            Some(json!({"contacts": [{
                "email_address": "admin@social.example",
                "role": "m.role.admin",
            }]}))
        );
        assert_eq!(support_document(None), None, "no contact");
        assert_eq!(support_document(Some("")), None, "blank contact");
    }

    /// The adapter-facing route list names the three paths.
    #[test]
    fn the_routes_name_the_three_paths() {
        let paths: Vec<&str> = routes().into_iter().map(|(path, _)| path).collect();
        assert_eq!(paths, [SERVER_PATH, CLIENT_PATH, SUPPORT_PATH]);
    }
}
