//! How the key ring talks to other servers: the [`KeyTransport`] seam.
//!
//! [`HttpTransport`] is the production side: it resolves the server name
//! with [`Resolver`] and sends the request through [`HttpClient`], so the
//! SSRF guard applies. Tests replace it with canned answers.

use std::{error::Error, fmt};

use futures::future::BoxFuture;
use serde_json::{Value, json};

use crate::{
    http_client::{DEFAULT_RESPONSE_BYTES, HttpClient},
    matrix::federation::resolve::{Destination, Resolver},
};

/// The path of a server's own keys.
const SERVER_PATH: &str = "/_matrix/key/v2/server";
/// The path of the notary query.
const QUERY_PATH: &str = "/_matrix/key/v2/query";

/// Why a request for keys failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TransportError(pub String);

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for TransportError {}

/// Fetches key documents from other servers.
pub trait KeyTransport: fmt::Debug + Send + Sync {
    /// `GET /_matrix/key/v2/server` on `server`: its own key document.
    fn fetch_server_keys<'a>(
        &'a self,
        server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>>;

    /// `POST /_matrix/key/v2/query` on `notary`, asking for `origin`'s key
    /// `key_id`, valid until at least `minimum_valid_until_ts`.
    fn query_notary<'a>(
        &'a self,
        notary: &'a str,
        origin: &'a str,
        key_id: &'a str,
        minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>>;
}

/// The production [`KeyTransport`], over [`HttpClient`].
#[derive(Clone, Debug)]
pub struct HttpTransport {
    /// The client, with its SSRF guard.
    http: HttpClient,
    /// Finds where a server name connects.
    resolver: Resolver,
}

impl HttpTransport {
    /// A transport sending over `http` to what `resolver` finds.
    #[must_use]
    pub const fn new(http: HttpClient, resolver: Resolver) -> Self {
        Self { http, resolver }
    }

    /// The URL of `path` on `server`, and the `Host` header to send with it.
    async fn endpoint(&self, server: &str, path: &str) -> Result<(String, String), TransportError> {
        let destination = self
            .resolver
            .resolve(server)
            .await
            .map_err(|err| TransportError(err.to_string()))?;
        Ok((
            format!("{}{path}", base_url(&destination)),
            destination.host_header,
        ))
    }
}

/// `https://host:port`, with an IPv6 literal bracketed.
fn base_url(destination: &Destination) -> String {
    let host = &destination.host;
    if host.contains(':') {
        format!("https://[{host}]:{}", destination.port)
    } else {
        format!("https://{host}:{}", destination.port)
    }
}

/// `response` as JSON, if it is a 200.
fn json_body(response: &crate::http_client::HttpResponse) -> Result<Value, TransportError> {
    if response.status != 200 {
        return Err(TransportError(format!("answered {}", response.status)));
    }
    response
        .json::<Value>()
        .map_err(|err| TransportError(format!("answered unreadable JSON: {err}")))
}

impl KeyTransport for HttpTransport {
    fn fetch_server_keys<'a>(
        &'a self,
        server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async move {
            let (url, host) = self.endpoint(server, SERVER_PATH).await?;
            let response = self
                .http
                .get_limited(
                    &url,
                    &[("host", &host), ("accept", "application/json")],
                    DEFAULT_RESPONSE_BYTES,
                )
                .await
                .map_err(|err| TransportError(err.to_string()))?;
            json_body(&response)
        })
    }

    fn query_notary<'a>(
        &'a self,
        notary: &'a str,
        origin: &'a str,
        key_id: &'a str,
        minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async move {
            let (url, host) = self.endpoint(notary, QUERY_PATH).await?;
            let body = json!({
                "server_keys": {
                    (origin): {(key_id): {"minimum_valid_until_ts": minimum_valid_until_ts}}
                }
            });
            let response = self
                .http
                .post_bytes(
                    &url,
                    &[
                        ("host", &host),
                        ("accept", "application/json"),
                        ("content-type", "application/json"),
                    ],
                    body.to_string().into_bytes(),
                    DEFAULT_RESPONSE_BYTES,
                )
                .await
                .map_err(|err| TransportError(err.to_string()))?;
            json_body(&response)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A destination at `host`:8448.
    fn destination(host: &str) -> Destination {
        Destination {
            host: host.to_owned(),
            port: 8448,
            host_header: "example.org".to_owned(),
            tls_server_name: "example.org".to_owned(),
        }
    }

    /// A name and an IPv4 literal are used as they are.
    #[test]
    fn base_url_keeps_names_and_ipv4() {
        assert_eq!(
            base_url(&destination("matrix.example.org")),
            "https://matrix.example.org:8448"
        );
        assert_eq!(
            base_url(&destination("93.184.216.34")),
            "https://93.184.216.34:8448"
        );
    }

    /// An IPv6 literal is bracketed.
    #[test]
    fn base_url_brackets_ipv6() {
        assert_eq!(
            base_url(&destination("2001:db8::1")),
            "https://[2001:db8::1]:8448"
        );
    }

    /// Only a 200 with JSON is an answer.
    #[test]
    fn json_body_wants_a_200_with_json() {
        let response = |status: u16, body: &str| crate::http_client::HttpResponse {
            status,
            headers: reqwest::header::HeaderMap::new(),
            url: url::Url::parse("https://example.org/").expect("a url"),
            body: bytes::Bytes::from(body.to_owned()),
        };
        assert_eq!(
            json_body(&response(200, r#"{"a":1}"#)),
            Ok(json!({"a": 1})),
            "a JSON 200"
        );
        assert!(json_body(&response(404, "{}")).is_err(), "a 404");
        assert!(json_body(&response(200, "nope")).is_err(), "not JSON");
    }
}
