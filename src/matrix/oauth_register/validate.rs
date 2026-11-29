//! The metadata rules of `POST /oauth/register`: the Matrix OAuth 2.0 API's
//! "Client registration" section and RFC 7591.
//!
//! [`validate`] turns the client's JSON ([`Registration`]) into the
//! [`Accepted`] metadata, or the [`Invalid`] refusal RFC 7591 names:
//! `invalid_client_metadata` for a bad field, `invalid_redirect_uri` for a
//! redirect URI the client type may not use. Only public clients exist, so
//! `token_endpoint_auth_method` is `none` and no secret is ever issued.

use serde::Deserialize;
use url::Url;

use crate::api::apps::{APP_REDIRECT_URI_LIMIT, check_name};

/// Longest accepted URL field, in characters.
const MAX_URI_CHARS: usize = 2_000;
/// The authorization-code grant, which every Matrix client needs.
const GRANT_AUTHORIZATION_CODE: &str = "authorization_code";
/// The refresh-token grant.
const GRANT_REFRESH_TOKEN: &str = "refresh_token";
/// The grant types this server speaks; others a client lists are dropped.
const SUPPORTED_GRANTS: [&str; 2] = [GRANT_AUTHORIZATION_CODE, GRANT_REFRESH_TOKEN];
/// The only response type.
const RESPONSE_TYPE_CODE: &str = "code";
/// The only client authentication: none, since every client is public.
pub(super) const AUTH_METHOD_NONE: &str = "none";
/// The hosts a native client's loopback redirect URI may use.
const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "[::1]"];

/// The client metadata as it arrives; unknown (and localized) keys are ignored.
#[derive(Debug, Deserialize)]
pub(super) struct Registration {
    /// The client's display name.
    client_name: Option<String>,
    /// The client's homepage, https; the base of its redirect URIs.
    client_uri: Option<String>,
    /// A logo URL, https.
    logo_uri: Option<String>,
    /// A terms of service URL, https.
    tos_uri: Option<String>,
    /// A privacy policy URL, https.
    policy_uri: Option<String>,
    /// The redirect URIs; at least one.
    redirect_uris: Option<Vec<String>>,
    /// The grant types the client wants.
    grant_types: Option<Vec<String>>,
    /// The response types the client wants.
    response_types: Option<Vec<String>>,
    /// How the client authenticates at the token endpoint.
    token_endpoint_auth_method: Option<String>,
    /// `web` or `native`.
    application_type: Option<String>,
}

/// The kind of client, which decides its redirect URI rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApplicationType {
    /// A web client: https redirect URIs on the client's own domain.
    Web,
    /// A native client: loopback, private-use scheme or claimed https URIs.
    Native,
}

impl ApplicationType {
    /// The metadata spelling, `web` or `native`.
    #[must_use]
    pub(super) const fn as_str(self) -> &'static str {
        match self {
            Self::Web => "web",
            Self::Native => "native",
        }
    }
}

/// Metadata that passed every rule.
#[derive(Debug)]
pub(super) struct Accepted {
    /// The display name, trimmed.
    pub(super) client_name: String,
    /// The homepage.
    pub(super) client_uri: String,
    /// The logo URL, if given.
    pub(super) logo_uri: Option<String>,
    /// The terms of service URL, if given.
    pub(super) tos_uri: Option<String>,
    /// The privacy policy URL, if given.
    pub(super) policy_uri: Option<String>,
    /// The redirect URIs, as sent.
    pub(super) redirect_uris: Vec<String>,
    /// The grant types kept, `authorization_code` among them.
    pub(super) grant_types: Vec<String>,
    /// The response types kept: `code`.
    pub(super) response_types: Vec<String>,
    /// The kind of client.
    pub(super) application_type: ApplicationType,
}

/// A refusal, with the RFC 7591 error code it is answered under.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Invalid {
    /// `invalid_client_metadata`: a field value is not acceptable.
    Metadata(String),
    /// `invalid_redirect_uri`: a redirect URI breaks the client type's rules.
    RedirectUri(String),
}

/// An `invalid_client_metadata` refusal saying `message`.
fn bad(message: &str) -> Invalid {
    Invalid::Metadata(message.to_owned())
}

/// Checks every field of `raw`.
///
/// # Errors
///
/// [`Invalid::Metadata`] for the first bad field and [`Invalid::RedirectUri`]
/// for the first bad redirect URI.
pub(super) fn validate(raw: &Registration) -> Result<Accepted, Invalid> {
    let name = raw.client_name.as_deref().unwrap_or_default().trim();
    check_name(name).map_err(|reason| Invalid::Metadata(format!("client_name {reason}")))?;
    let client_uri_text = raw
        .client_uri
        .as_deref()
        .ok_or_else(|| bad("client_uri is required"))?;
    let client_uri = https_url("client_uri", client_uri_text)?;
    let auth_method = raw
        .token_endpoint_auth_method
        .as_deref()
        .unwrap_or(AUTH_METHOD_NONE);
    if auth_method != AUTH_METHOD_NONE {
        return Err(bad(
            "token_endpoint_auth_method must be none: only public clients are supported",
        ));
    }
    let application_type = application_type(raw.application_type.as_deref())?;
    let redirect_uris = raw.redirect_uris.clone().unwrap_or_default();
    check_redirect_uris(&redirect_uris, &client_uri, application_type)?;
    Ok(Accepted {
        client_name: name.to_owned(),
        client_uri: client_uri_text.to_owned(),
        logo_uri: optional_https("logo_uri", raw.logo_uri.as_deref())?,
        tos_uri: optional_https("tos_uri", raw.tos_uri.as_deref())?,
        policy_uri: optional_https("policy_uri", raw.policy_uri.as_deref())?,
        redirect_uris,
        grant_types: grant_types(raw.grant_types.as_deref())?,
        response_types: response_types(raw.response_types.as_deref())?,
        application_type,
    })
}

/// Whether `text` holds a character a stored URL list cannot carry.
fn has_blank_or_control(text: &str) -> bool {
    text.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Whether `url` carries a user name or a password.
fn has_credentials(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}

/// Parses `text` as an https URL with a host and no credentials.
fn https_url(field: &str, text: &str) -> Result<Url, Invalid> {
    let refusal = || Invalid::Metadata(format!("{field} must be an https URL"));
    if text.chars().count() > MAX_URI_CHARS || has_blank_or_control(text) {
        return Err(refusal());
    }
    let url = Url::parse(text).map_err(|_parse| refusal())?;
    if url.scheme() != "https" || url.host_str().is_none() || has_credentials(&url) {
        return Err(refusal());
    }
    Ok(url)
}

/// `text` as an https URL when present; `None` when absent.
fn optional_https(field: &str, text: Option<&str>) -> Result<Option<String>, Invalid> {
    text.map(|value| https_url(field, value).map(|_url| value.to_owned()))
        .transpose()
}

/// The `application_type`: `web` unless the client says `native`.
fn application_type(text: Option<&str>) -> Result<ApplicationType, Invalid> {
    match text {
        None | Some("web") => Ok(ApplicationType::Web),
        Some("native") => Ok(ApplicationType::Native),
        Some(_) => Err(bad("application_type must be web or native")),
    }
}

/// The supported grant types among those asked for, in order, without repeats.
///
/// No list means `authorization_code`, RFC 7591's default.
fn grant_types(asked: Option<&[String]>) -> Result<Vec<String>, Invalid> {
    let mut kept: Vec<String> = Vec::new();
    let default = [GRANT_AUTHORIZATION_CODE.to_owned()];
    for grant in asked.unwrap_or(&default) {
        if SUPPORTED_GRANTS.contains(&grant.as_str()) && !kept.contains(grant) {
            kept.push(grant.clone());
        }
    }
    if kept.iter().any(|grant| grant == GRANT_AUTHORIZATION_CODE) {
        Ok(kept)
    } else {
        Err(bad("grant_types must include authorization_code"))
    }
}

/// The response types: only `code`, which is also the default.
fn response_types(asked: Option<&[String]>) -> Result<Vec<String>, Invalid> {
    let valid = asked.is_none_or(|types| {
        !types.is_empty() && types.iter().all(|kind| kind == RESPONSE_TYPE_CODE)
    });
    if valid {
        Ok(vec![RESPONSE_TYPE_CODE.to_owned()])
    } else {
        Err(bad("response_types must be [\"code\"]"))
    }
}

/// Checks the redirect URIs: present, bounded, and each valid for `kind`.
fn check_redirect_uris(
    uris: &[String],
    client_uri: &Url,
    kind: ApplicationType,
) -> Result<(), Invalid> {
    if uris.is_empty() {
        return Err(bad("redirect_uris is required"));
    }
    if uris.join("\n").chars().count() > APP_REDIRECT_URI_LIMIT {
        return Err(Invalid::RedirectUri(format!(
            "redirect_uris must total at most {APP_REDIRECT_URI_LIMIT} characters"
        )));
    }
    let client_host = client_uri.host_str().unwrap_or_default();
    for uri in uris {
        redirect_rule(uri, client_host, kind)
            .map_err(|reason| Invalid::RedirectUri(format!("{uri}: {reason}")))?;
    }
    Ok(())
}

/// Why `uri` is no valid redirect URI for a `kind` client at `client_host`.
fn redirect_rule(uri: &str, client_host: &str, kind: ApplicationType) -> Result<(), &'static str> {
    if has_blank_or_control(uri) {
        return Err("must not contain whitespace");
    }
    let parsed = Url::parse(uri).map_err(|_parse| "must be an absolute URI")?;
    if parsed.fragment().is_some() {
        return Err("must not have a fragment");
    }
    match (parsed.scheme(), kind) {
        ("https", _) => on_client_domain(&parsed, client_host),
        ("http", ApplicationType::Native) => loopback(&parsed),
        (_, ApplicationType::Web) => Err("must use https"),
        (scheme, ApplicationType::Native) => private_use(uri, scheme, client_host),
    }
}

/// An https URI with no credentials on `client_host` or one of its subdomains.
fn on_client_domain(uri: &Url, client_host: &str) -> Result<(), &'static str> {
    if has_credentials(uri) {
        return Err("must not carry a user or password");
    }
    let host = uri.host_str().unwrap_or_default();
    let subdomain = host
        .strip_suffix(client_host)
        .is_some_and(|prefix| prefix.ends_with('.'));
    if host == client_host || subdomain {
        Ok(())
    } else {
        Err("must be on the client_uri host or a subdomain of it")
    }
}

/// An `http` URI on the loopback interface, any port.
fn loopback(uri: &Url) -> Result<(), &'static str> {
    let on_loopback = uri
        .host_str()
        .is_some_and(|host| LOOPBACK_HOSTS.contains(&host));
    if on_loopback && !has_credentials(uri) {
        Ok(())
    } else {
        Err("an http redirect URI must be on localhost, 127.0.0.1 or [::1]")
    }
}

/// A private-use scheme: the reversed `client_host`, or that plus a suffix, and no authority.
fn private_use(uri: &str, scheme: &str, client_host: &str) -> Result<(), &'static str> {
    let reversed = client_host.rsplit('.').collect::<Vec<_>>().join(".");
    let prefixed = scheme == reversed
        || scheme
            .strip_prefix(reversed.as_str())
            .is_some_and(|rest| rest.starts_with('.'));
    if !prefixed {
        return Err("a private-use scheme must start with the reversed client_uri host");
    }
    let after_scheme = uri.get(scheme.len() + 1..).unwrap_or_default();
    if after_scheme.starts_with("//") {
        return Err("a private-use URI must have no authority");
    }
    Ok(())
}

#[cfg(test)]
mod tests;
