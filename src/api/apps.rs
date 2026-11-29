//! `POST /api/v1/apps` and `GET /api/v1/apps/verify_credentials`
//! (Pleroma's `AppController`,
//! `lib/pleroma/web/mastodon_api/controllers/app_controller.ex`).
//!
//! Registering is how a client obtains the `client_id`/`client_secret`
//! it later exchanges at `/oauth`: the endpoint takes no authentication.
//! The parameters are `client_name` (required), `redirect_uris`
//! (required, a string or a list), `scopes` (default `read`, validated
//! per `docs/ARCHITECTURE.md` decision 9) and `website` (optional), all
//! read through the [`ApiBody`] extractor (decision 10). Missing or
//! empty required fields, unknown scopes, and over-long or malformed
//! values are 422s (decision 8): the name is at most 60 characters, the
//! website an `http(s)` URL of at most 2000, and the redirect URIs at most
//! 2000 characters in total, each the OOB URN or an absolute URI with no
//! fragment and no `javascript`, `data` or `vbscript` scheme.
//!
//! `GET /api/v1/apps/verify_credentials` is the same
//! [`Application`] entity without its secrets, so a client can confirm
//! the token it was issued and learn which application it belongs to.
//! It authenticates with [`AppAuth`]: any valid bearer token —
//! user-bound or app-only — and no scope is required (Pleroma's
//! `verify_credentials` accepts both,
//! `AppController.verify_credentials`). A missing bearer token is the
//! 401 "Invalid credentials"; an unknown, expired or deactivated-owner
//! token is the 401 "The access token is invalid".
//!
//! An app whose every `redirect_uri` is on the origin of
//! `FRONTEND_BASE_URL` is registered `trusted` (WBE-822, see
//! [`crate::oauth::frontend_trust`]), so the first-party frontend's
//! per-browser app can approve authorizations at `POST /oauth/authorize`.
//!
//! Both responses carry `vapid_key`, the instance Web Push public key
//! (see [`crate::services::vapid`]) — the key push clients need before
//! they can register a subscription.
//!
//! The response shape of both lives in
//! [`crate::entities::application`].

use axum::{
    Json, Router,
    extract::State,
    routing::{get, post},
};
use serde::Deserialize;

use crate::{
    auth::AppAuth,
    entities::application::Application,
    error::{AppError, AppResult},
    extract::ApiBody,
    models::oauth_app::{self, AppChanges, NewOauthApp},
    oauth::{frontend_trust::on_frontend_origin, scopes::Scopes},
    protocols::ProtocolId,
    services::vapid,
    state::AppState,
};

/// The `/api/v1/apps` router, merged into [`crate::api::v1`].
///
/// `POST /apps` runs in the limiter's `oauth_app_creation` bucket
/// (Pleroma throttles app registration there, apart from sign-ups), so
/// `state` is handed to it for the middleware layer; see
/// [`crate::rate_limit`].
pub fn router(state: &AppState) -> Router<AppState> {
    Router::new()
        .route(
            "/apps",
            post(create_app).layer(crate::rate_limit::rate_limit(state, "oauth_app_creation")),
        )
        .route("/apps/verify_credentials", get(verify_credentials))
}

/// `POST /api/v1/apps` — register an application and hand back its OAuth
/// credentials. No authentication: this is where clients get their
/// credentials from.
///
/// # Errors
///
/// [`AppError::Unprocessable`] when `client_name` or `redirect_uris` is
/// missing, empty, too long or malformed, `website` is too long or no
/// `http(s)` URL, or a requested scope is unknown. Any database
/// failure arrives through `?` as [`AppError::Database`].
async fn create_app(
    State(state): State<AppState>,
    ApiBody(params): ApiBody<CreateAppParams>,
) -> AppResult<Json<Application>> {
    let matrix = state.config.protocols.contains(ProtocolId::Matrix);
    let scopes = resolve_scopes(params.scopes.as_deref(), matrix)?;
    let client_name = params.client_name.trim().to_owned();
    check_name(&client_name).map_err(|reason| field_error("client_name", &reason))?;
    if let Some(website) = params.website.as_deref() {
        check_website(website).map_err(|reason| field_error("website", &reason))?;
    }
    let redirect_uris = normalize_redirect_uris(params.redirect_uris);
    if redirect_uris.trim().is_empty() {
        return Err(AppError::Unprocessable(
            "redirect_uris must not be empty".to_owned(),
        ));
    }
    check_redirect_uris(&redirect_uris).map_err(|reason| field_error("redirect_uris", &reason))?;
    let trusted = on_frontend_origin(&redirect_uris, &state.config.frontend_base_url);
    let mut app = oauth_app::create(
        &state.db,
        &NewOauthApp {
            client_name,
            redirect_uris,
            scopes: scopes.to_string(),
            website: params.website,
            user_id: None,
        },
    )
    .await?;
    if trusted {
        let changes = AppChanges {
            trusted: Some(true),
            ..AppChanges::default()
        };
        if let Some(updated) = oauth_app::update(&state.db, app.id, &changes).await? {
            app = updated;
        }
    }
    // The VAPID read seeds the instance key pair on first use (see
    // [`vapid::vapid_public_key`]).
    let vapid_key = vapid::vapid_public_key(&state.db).await?;
    Ok(Json(Application::from_app(&app, true, Some(&vapid_key))))
}

/// `GET /api/v1/apps/verify_credentials` — the application behind the
/// presented bearer token, without its secrets.
///
/// [`AppAuth`] has already resolved the token to its issuing
/// application (rejecting missing, unknown, expired or deactivated-owner
/// tokens with a 401), so nothing can fail here but the VAPID read.
async fn verify_credentials(
    State(state): State<AppState>,
    AppAuth(app, _token): AppAuth,
) -> AppResult<Json<Application>> {
    let vapid_key = vapid::vapid_public_key(&state.db).await?;
    Ok(Json(Application::from_app(&app, false, Some(&vapid_key))))
}

/// The request parameters of `POST /api/v1/apps`.
#[derive(Debug, Deserialize)]
struct CreateAppParams {
    /// Human-facing application name; required.
    client_name: String,
    /// Redirect URI(s), one string or a list; required and non-empty.
    redirect_uris: RedirectUris,
    /// Scope string; absent or blank means [`Scopes::default`].
    #[serde(default)]
    scopes: Option<String>,
    /// Optional application homepage.
    #[serde(default)]
    website: Option<String>,
}

/// `redirect_uris` as clients send it: one string — which may itself
/// hold several space- or newline-separated URIs — or a list (a JSON
/// array, or form `redirect_uris[]=…` keys). Shared with the admin
/// app routes ([`crate::api::admin::apps_docs`]), which read the same
/// two spellings.
#[derive(Debug, Deserialize)]
#[serde(untagged)]
pub(crate) enum RedirectUris {
    /// A single string, passed through to storage verbatim.
    Single(String),
    /// A list of URIs, joined into the stored newline-separated form.
    Multiple(Vec<String>),
}

/// The stored spelling of `redirect_uris`: a list is trimmed, has its
/// blank entries dropped and is joined with newlines (Pleroma's
/// `normalize_redirect_uris`, `lib/pleroma/web/o_auth/app.ex`); a lone
/// string is kept as the client sent it. The empty or blank result this
/// can leave is what the endpoint rejects with 422.
pub(crate) fn normalize_redirect_uris(input: RedirectUris) -> String {
    match input {
        RedirectUris::Single(text) => text,
        RedirectUris::Multiple(uris) => uris
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|uri| !uri.is_empty())
            .collect::<Vec<&str>>()
            .join("\n"),
    }
}

/// Longest application name, in characters (Mastodon's `APP_NAME_LIMIT`).
pub(crate) const APP_NAME_LIMIT: usize = 60;
/// Longest stored `redirect_uris` text, in characters (Mastodon's
/// `APP_REDIRECT_URI_LIMIT`).
pub(crate) const APP_REDIRECT_URI_LIMIT: usize = 2_000;
/// Longest application website, in characters (Mastodon's
/// `APP_WEBSITE_LIMIT`).
pub(crate) const APP_WEBSITE_LIMIT: usize = 2_000;
/// The out-of-band redirect URI, valid although it is no hierarchical URL.
const OOB_REDIRECT_URI: &str = "urn:ietf:wg:oauth:2.0:oob";
/// Schemes a redirect URI must never use: the browser would run or render
/// the `Location` instead of navigating to a client.
const FORBIDDEN_REDIRECT_SCHEMES: [&str; 3] = ["javascript", "data", "vbscript"];

/// A 422 naming `field` and the `reason` it was refused.
fn field_error(field: &str, reason: &str) -> AppError {
    AppError::Unprocessable(format!("{field} {reason}"))
}

/// Checks an already-trimmed application name: non-empty and at most
/// [`APP_NAME_LIMIT`] characters.
///
/// # Errors
///
/// The reason the name is refused, phrased to follow the field name.
pub(crate) fn check_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("must not be empty".to_owned());
    }
    if name.chars().count() > APP_NAME_LIMIT {
        return Err(format!("must be at most {APP_NAME_LIMIT} characters"));
    }
    Ok(())
}

/// Checks a website: a blank one is "no website"; otherwise at most
/// [`APP_WEBSITE_LIMIT`] characters and an `http` or `https` URL.
///
/// # Errors
///
/// The reason the website is refused, phrased to follow the field name.
pub(crate) fn check_website(website: &str) -> Result<(), String> {
    let trimmed = website.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    if trimmed.chars().count() > APP_WEBSITE_LIMIT {
        return Err(format!("must be at most {APP_WEBSITE_LIMIT} characters"));
    }
    match url::Url::parse(trimmed) {
        Ok(parsed) if matches!(parsed.scheme(), "http" | "https") => Ok(()),
        _ => Err("must be an http or https URL".to_owned()),
    }
}

/// Checks stored-form `redirect_uris`: at most [`APP_REDIRECT_URI_LIMIT`]
/// characters in total, and every whitespace-separated entry either the
/// OOB URN or an absolute URL without a fragment whose scheme is not one
/// of [`FORBIDDEN_REDIRECT_SCHEMES`]. Custom schemes stay allowed.
///
/// # Errors
///
/// The reason the text is refused, phrased to follow the field name.
pub(crate) fn check_redirect_uris(uris: &str) -> Result<(), String> {
    if uris.chars().count() > APP_REDIRECT_URI_LIMIT {
        return Err(format!(
            "must be at most {APP_REDIRECT_URI_LIMIT} characters"
        ));
    }
    for uri in uris.split_whitespace() {
        if uri == OOB_REDIRECT_URI {
            continue;
        }
        let Ok(parsed) = url::Url::parse(uri) else {
            return Err("must be absolute URIs separated by whitespace".to_owned());
        };
        if parsed.fragment().is_some() {
            return Err("must not contain a fragment".to_owned());
        }
        if FORBIDDEN_REDIRECT_SCHEMES.contains(&parsed.scheme()) {
            return Err(format!("must not use the {} scheme", parsed.scheme()));
        }
    }
    Ok(())
}

/// The scopes to register: parsed from the request with
/// [`Scopes::parse`], defaulting to [`Scopes::default`] (`read`) when
/// absent or blank.
///
/// # Errors
///
/// [`AppError::Unprocessable`] naming the first scope
/// [`Scopes::validate_with`] rejects; the Matrix scopes pass only when
/// `matrix` says the Matrix protocol is enabled.
fn resolve_scopes(text: Option<&str>, matrix: bool) -> AppResult<Scopes> {
    let scopes = text
        .map(str::trim)
        .filter(|trimmed| !trimmed.is_empty())
        .map_or_else(Scopes::default, Scopes::parse);
    scopes
        .validate_with(matrix)
        .map_err(|reason| AppError::Unprocessable(format!("Invalid scopes: {reason}")))?;
    Ok(scopes)
}

#[cfg(test)]
mod tests {
    use axum::{
        extract::FromRequest as _,
        http::{Request, header::CONTENT_TYPE},
    };
    use serde_json::json;

    use super::*;
    use crate::extract::into_params;

    /// Media types the extractor parses, spelled as clients send them.
    const JSON_MIME: &str = "application/json";
    /// The urlencoded media type.
    const FORM_MIME: &str = "application/x-www-form-urlencoded";

    /// Parses `value` as the endpoint's parameters, as `ApiBody` would.
    fn params_of(value: serde_json::Value) -> AppResult<CreateAppParams> {
        into_params(value)
    }

    #[test]
    fn a_list_of_redirect_uris_is_trimmed_joined_and_stored() {
        let uris = RedirectUris::Multiple(vec![
            " https://a.example/cb ".to_owned(),
            String::new(),
            "https://b.example/cb".to_owned(),
        ]);
        assert_eq!(
            normalize_redirect_uris(uris),
            "https://a.example/cb\nhttps://b.example/cb",
            "blanks drop, the rest joins with newlines"
        );
    }

    #[test]
    fn a_single_redirect_uri_string_is_kept_verbatim() {
        let text = "https://a.example/cb https://b.example/cb";
        assert_eq!(
            normalize_redirect_uris(RedirectUris::Single(text.to_owned())),
            text,
            "space-separated input reaches storage as sent"
        );
    }

    #[test]
    fn an_all_blank_list_normalizes_to_empty() {
        let uris = RedirectUris::Multiple(vec!["  ".to_owned(), String::new()]);
        assert_eq!(
            normalize_redirect_uris(uris),
            "",
            "nothing left to store, which the endpoint rejects"
        );
    }

    #[test]
    fn names_are_non_empty_and_at_most_sixty_characters() {
        assert!(check_name("Client").is_ok(), "an ordinary name");
        assert!(check_name(&"a".repeat(60)).is_ok(), "60 is the limit");
        assert!(check_name("").is_err(), "empty refuses");
        assert!(check_name(&"a".repeat(61)).is_err(), "61 refuses");
        assert!(check_name(&"é".repeat(60)).is_ok(), "characters, not bytes");
    }

    #[test]
    fn websites_are_bounded_http_urls() {
        assert!(check_website("https://a.example").is_ok(), "https");
        assert!(check_website("http://a.example/x").is_ok(), "http");
        assert!(check_website("  ").is_ok(), "blank is no website");
        assert!(check_website("ftp://a.example").is_err(), "ftp refuses");
        assert!(check_website("not a url").is_err(), "junk refuses");
        let long = format!("https://a.example/{}", "a".repeat(1_990));
        assert!(check_website(&long).is_err(), "over 2000 refuses");
    }

    #[test]
    fn redirect_uris_must_be_absolute_fragmentless_and_safe() {
        for good in [
            "https://a.example/cb",
            "myapp://callback",
            "urn:ietf:wg:oauth:2.0:oob",
            "https://a.example/cb\nhttps://b.example/cb",
            "https://a.example/cb https://b.example/cb",
        ] {
            assert!(check_redirect_uris(good).is_ok(), "`{good}` is valid");
        }
        for bad in [
            "https://a.example/cb#frag",
            "https://a.example/cb#",
            "/relative",
            "javascript:alert(1)",
            "data:text/html,x",
            "VBScript:x",
            "https://a.example/cb /relative",
        ] {
            assert!(check_redirect_uris(bad).is_err(), "`{bad}` is refused");
        }
        let long = format!("https://a.example/{}", "a".repeat(2_000));
        assert!(check_redirect_uris(&long).is_err(), "over 2000 refuses");
    }

    #[test]
    fn scopes_default_to_read_when_absent_or_blank() {
        for absent in [None, Some(""), Some("   ")] {
            assert_eq!(
                resolve_scopes(absent, false).unwrap().to_string(),
                Scopes::default().to_string(),
                "`{absent:?}` falls back to the default scope"
            );
        }
    }

    #[test]
    fn requested_scopes_parse_and_validate() {
        let scopes = resolve_scopes(Some("read+write follow"), false).unwrap();
        assert_eq!(scopes.to_string(), "read write follow", "the list");
        assert_eq!(
            resolve_scopes(Some("read push"), false)
                .unwrap()
                .to_string(),
            "read push",
            "space-separated too"
        );
    }

    #[test]
    fn an_unknown_scope_is_unprocessable() {
        let err = resolve_scopes(Some("read bogus"), false).expect_err("bogus must fail");
        assert!(
            matches!(err, AppError::Unprocessable(_)),
            "a bad scope is a 422, got {err}"
        );
        assert!(
            err.to_string().contains("bogus"),
            "the message names the offender"
        );
    }

    #[test]
    fn matrix_scopes_register_only_with_matrix_enabled() {
        let text = "urn:matrix:client:api:* urn:matrix:client:device:ABC";
        assert_eq!(
            resolve_scopes(Some(text), true).unwrap().to_string(),
            text,
            "accepted with Matrix on"
        );
        let err = resolve_scopes(Some(text), false).expect_err("Matrix is off");
        assert!(
            matches!(err, AppError::Unprocessable(_)),
            "a Matrix scope without Matrix is a 422, got {err}"
        );
    }

    #[test]
    fn json_and_form_bodies_deserialize_to_the_same_params() {
        // The extractor turns both content types into this shape
        // (`src/extract.rs` covers the parsing itself).
        let json: CreateAppParams =
            params_of(json!({"client_name": "C", "redirect_uris": ["a", "b"]})).unwrap();
        assert!(
            matches!(json.redirect_uris, RedirectUris::Multiple(_)),
            "a json array is the list form"
        );
        assert!(
            json.scopes.is_none() && json.website.is_none(),
            "both optional"
        );

        let single: CreateAppParams =
            params_of(json!({"client_name": "C", "redirect_uris": "a b"})).unwrap();
        assert!(
            matches!(single.redirect_uris, RedirectUris::Single(_)),
            "a json string is the single form"
        );

        let form: CreateAppParams = params_of(json!({
            "client_name": "C",
            "redirect_uris": ["a", "b"],
            "scopes": "read",
        }))
        .unwrap();
        assert_eq!(form.scopes.as_deref(), Some("read"), "a form scopes field");
    }

    #[test]
    fn missing_required_fields_are_unprocessable() {
        let name_err =
            params_of(json!({"redirect_uris": "x"})).expect_err("client_name is required");
        assert!(
            matches!(name_err, AppError::Unprocessable(_)),
            "a missing client_name is a 422"
        );
        let uris_err =
            params_of(json!({"client_name": "x"})).expect_err("redirect_uris is required");
        assert!(
            matches!(uris_err, AppError::Unprocessable(_)),
            "missing redirect_uris is a 422"
        );
    }

    #[tokio::test]
    async fn an_empty_body_is_an_unprocessable_request() {
        // The `ApiBody` extractor sees `{}`; the required fields reject.
        let request = Request::post("/api/v1/apps")
            .header(CONTENT_TYPE, JSON_MIME)
            .body(axum::body::Body::empty())
            .unwrap();
        let err = ApiBody::<CreateAppParams>::from_request(request, &())
            .await
            .expect_err("no parameters at all");
        assert!(
            matches!(err, AppError::Unprocessable(_)),
            "an empty body is a 422, got {err}"
        );
    }

    #[tokio::test]
    async fn a_form_body_reaches_the_same_params() {
        let request = Request::post("/api/v1/apps")
            .header(CONTENT_TYPE, FORM_MIME)
            .body(axum::body::Body::from(
                "client_name=Form+Client&redirect_uris%5B%5D=a&redirect_uris%5B%5D=b",
            ))
            .unwrap();
        let ApiBody(params) = ApiBody::<CreateAppParams>::from_request(request, &())
            .await
            .unwrap();
        assert_eq!(params.client_name, "Form Client", "the form name decodes");
        assert_eq!(
            normalize_redirect_uris(params.redirect_uris),
            "a\nb",
            "list form keys join"
        );
    }
}
