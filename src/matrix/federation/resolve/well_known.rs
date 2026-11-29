//! Step 3 of server-name resolution: `GET /.well-known/matrix/server`.
//!
//! The request goes through [`HttpClient`], so its SSRF guard applies and
//! it follows at most five redirects. A response is parsed, then cached:
//! successes for the `Cache-Control` lifetime (24 h by default, 48 h at
//! most), everything else for one hour.

use std::{fmt, time::Duration};

use bytes::Bytes;
use futures::future::BoxFuture;
use reqwest::header::{CACHE_CONTROL, HeaderMap};
use serde_json::Value;
use tracing::debug;

use super::{
    ResolveError,
    cache::{WellKnownCache, WellKnownEntry},
    name::ServerName,
};
use crate::http_client::{HttpClient, HttpError, HttpResponse};

/// How long a valid response is cached when it names no lifetime.
const DEFAULT_TTL: Duration = Duration::from_hours(24);
/// The longest a response is cached, whatever it asks for.
const MAX_TTL: Duration = Duration::from_hours(48);
/// How long an error or invalid response is cached.
const ERROR_TTL: Duration = Duration::from_hours(1);
/// Largest well-known body read: 50 KiB, as Synapse allows.
const MAX_BODY_BYTES: usize = 50 * 1024;
/// What a URL template holds in place of the server name.
const HOST_PLACEHOLDER: &str = "<host>";
/// The URL of a server's well-known file; `<host>` is the server name.
const URL_TEMPLATE: &str = "https://<host>/.well-known/matrix/server";

/// Fetches the well-known file of a server: the seam tests replace.
pub trait WellKnownFetcher: fmt::Debug + Send + Sync {
    /// Fetches the file of `host`, following redirects.
    fn fetch<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<HttpResponse, HttpError>>;
}

/// The production [`WellKnownFetcher`], over [`HttpClient`].
#[derive(Clone, Debug)]
pub struct HttpFetcher {
    /// The client, with its SSRF guard.
    http: HttpClient,
    /// The URL to request, `<host>` standing for the server name.
    url_template: String,
}

impl HttpFetcher {
    /// A fetcher requesting `https://<host>/.well-known/matrix/server`.
    #[must_use]
    pub fn new(http: HttpClient) -> Self {
        Self {
            http,
            url_template: URL_TEMPLATE.to_owned(),
        }
    }

    /// A fetcher requesting `url_template` with `<host>` substituted, so a
    /// test can aim it at a local server.
    #[cfg(test)]
    #[must_use]
    pub fn with_url_template(http: HttpClient, url_template: &str) -> Self {
        Self {
            http,
            url_template: url_template.to_owned(),
        }
    }
}

impl WellKnownFetcher for HttpFetcher {
    /// A `GET` of the templated URL, with the body capped at 50 KiB.
    fn fetch<'a>(&'a self, host: &'a str) -> BoxFuture<'a, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let url = self.url_template.replace(HOST_PLACEHOLDER, host);
            self.http
                .get_limited(&url, &[("accept", "application/json")], MAX_BODY_BYTES)
                .await
        })
    }
}

/// The well-known outcome for `host`: from `cache` when fresh, else fetched
/// and cached.
///
/// # Errors
///
/// [`ResolveError::Blocked`] when the SSRF guard refuses the target. Any
/// other failure is not an error here: it is [`WellKnownEntry::Absent`].
pub(super) async fn lookup(
    fetcher: &dyn WellKnownFetcher,
    cache: &WellKnownCache,
    host: &str,
) -> Result<WellKnownEntry, ResolveError> {
    if let Some(entry) = cache.get(host) {
        return Ok(entry);
    }
    let (entry, ttl) = match fetcher.fetch(host).await {
        Ok(response) => interpret(&response),
        Err(HttpError::Blocked(reason)) => return Err(ResolveError::Blocked(reason)),
        Err(err) => {
            debug!(%host, %err, "well-known fetch failed");
            (WellKnownEntry::Absent, ERROR_TTL)
        }
    };
    cache.insert(host, entry.clone(), ttl);
    Ok(entry)
}

/// The outcome of `response` and how long to cache it.
fn interpret(response: &HttpResponse) -> (WellKnownEntry, Duration) {
    if response.status != 200 {
        return (WellKnownEntry::Absent, ERROR_TTL);
    }
    parse_delegation(&response.body).map_or((WellKnownEntry::Absent, ERROR_TTL), |delegated| {
        (
            WellKnownEntry::Delegated(delegated),
            success_ttl(&response.headers),
        )
    })
}

/// The `m.server` server name in `body`, if it is valid JSON naming one.
fn parse_delegation(body: &Bytes) -> Option<ServerName> {
    let json: Value = serde_json::from_slice(body).ok()?;
    ServerName::parse(json.get("m.server")?.as_str()?)
}

/// How long a valid response is cached: its `Cache-Control` lifetime,
/// else [`DEFAULT_TTL`], never more than [`MAX_TTL`].
fn success_ttl(headers: &HeaderMap) -> Duration {
    cache_control_lifetime(headers)
        .unwrap_or(DEFAULT_TTL)
        .min(MAX_TTL)
}

/// The lifetime `Cache-Control` grants: zero for `no-store`, else
/// `max-age`, else `None`.
fn cache_control_lifetime(headers: &HeaderMap) -> Option<Duration> {
    let mut max_age = None;
    let directives = headers
        .get_all(CACHE_CONTROL)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|text| text.split(','));
    for directive in directives {
        let (name, argument) = directive.split_once('=').unwrap_or((directive, ""));
        match name.trim().to_ascii_lowercase().as_str() {
            "no-store" => return Some(Duration::ZERO),
            "max-age" => {
                if let Ok(seconds) = argument.trim().trim_matches('"').parse::<u64>() {
                    max_age = Some(Duration::from_secs(seconds));
                }
            }
            _ => {}
        }
    }
    max_age
}

#[cfg(test)]
mod tests {
    use reqwest::header::HeaderValue;

    use super::*;

    /// Headers holding one `Cache-Control` value.
    fn cache_control(value: &'static str) -> HeaderMap {
        std::iter::once((CACHE_CONTROL, HeaderValue::from_static(value))).collect()
    }

    #[test]
    fn max_age_is_honoured() {
        assert_eq!(
            success_ttl(&cache_control("public, max-age=600")),
            Duration::from_mins(10),
            "max-age among other directives"
        );
        assert_eq!(
            success_ttl(&cache_control("MAX-AGE=\"90\"")),
            Duration::from_secs(90),
            "case-insensitive, quoted"
        );
    }

    #[test]
    fn max_age_is_capped_at_48_hours() {
        assert_eq!(
            success_ttl(&cache_control("max-age=9999999")),
            Duration::from_hours(48),
            "48 h cap"
        );
        assert_eq!(
            success_ttl(&cache_control("max-age=172800")),
            Duration::from_hours(48),
            "exactly 48 h passes"
        );
    }

    #[test]
    fn no_directive_means_24_hours() {
        assert_eq!(
            success_ttl(&HeaderMap::new()),
            Duration::from_hours(24),
            "no header"
        );
        assert_eq!(
            success_ttl(&cache_control("public")),
            Duration::from_hours(24),
            "no max-age"
        );
        assert_eq!(
            success_ttl(&cache_control("max-age=soon")),
            Duration::from_hours(24),
            "unparsable max-age"
        );
    }

    #[test]
    fn no_store_and_zero_max_age_mean_no_caching() {
        assert_eq!(
            success_ttl(&cache_control("no-store, max-age=600")),
            Duration::ZERO,
            "no-store wins"
        );
        assert_eq!(
            success_ttl(&cache_control("max-age=0")),
            Duration::ZERO,
            "max-age 0"
        );
    }

    #[test]
    fn delegation_needs_a_valid_m_server() {
        let parse = |text: &'static str| parse_delegation(&Bytes::from_static(text.as_bytes()));
        assert!(
            parse(r#"{"m.server":"matrix.example.org:443"}"#).is_some(),
            "valid"
        );
        assert!(parse("{oops").is_none(), "bad JSON");
        assert!(parse("{}").is_none(), "missing property");
        assert!(parse(r#"{"m.server":5}"#).is_none(), "not a string");
        assert!(parse(r#"{"m.server":"bad name"}"#).is_none(), "bad name");
    }
}
