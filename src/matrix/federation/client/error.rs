//! Why an outbound federation request failed.

use std::{error::Error, fmt};

use serde_json::Value;

use crate::{http_client::HttpError, matrix::federation::resolve::ResolveError};

/// The `errcode` assumed for an error response that does not carry one.
const UNKNOWN_ERRCODE: &str = "M_UNKNOWN";
/// The least status a server error has; those count against the destination.
const SERVER_ERROR_MIN: u16 = 500;
/// Fragments of a connection failure's message that say the DNS lookup failed.
const DNS_MARKERS: [&str; 4] = [
    "dns error",
    "failed to lookup address",
    "name or service not known",
    "no such host",
];
/// Fragments of a connection failure's message that say TLS failed.
const TLS_MARKERS: [&str; 6] = [
    "certificate",
    "handshake",
    "fatal alert",
    "rustls",
    "invalid peer",
    "tls error",
];

/// How a federation request failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FederationError {
    /// `MATRIX_FEDERATION` is off: nothing is sent.
    Disabled,
    /// The destination is this server, which never calls itself.
    OwnServer,
    /// The request itself is unusable (a path that is not absolute, a body
    /// that cannot be encoded); the reason.
    InvalidRequest(String),
    /// The destination is not a valid server name; the name.
    InvalidDestination(String),
    /// A local policy (the SSRF guard) refused the target; the reason.
    Blocked(String),
    /// The destination's name does not resolve; the detail.
    Dns(String),
    /// The server did not answer in time.
    Timeout,
    /// The TLS handshake failed or the certificate is not valid for the
    /// server; the detail.
    Tls(String),
    /// The connection failed or broke off; the detail.
    Network(String),
    /// The response was larger than the cap the caller allowed.
    TooLarge,
    /// The server answered with an error status.
    Remote {
        /// The HTTP status.
        status: u16,
        /// The Matrix `errcode`, `M_UNKNOWN` when the body has none.
        errcode: String,
        /// The `error` message, empty when the body has none.
        error: String,
    },
    /// The server answered with success but not with JSON; the detail.
    InvalidResponse(String),
    /// The request could not be signed; the detail.
    Signing(String),
    /// Shutdown began while a retrying send waited to try again.
    ///
    /// Says nothing about the destination: it is not backed off for it.
    Interrupted,
}

impl FederationError {
    /// The error response `status` and `body` of a server.
    ///
    /// A body that is not a Matrix error object still gives an error, with
    /// `M_UNKNOWN` and no message.
    #[must_use]
    pub fn from_response(status: u16, body: &[u8]) -> Self {
        let parsed = serde_json::from_slice::<Value>(body).ok();
        let field = |name: &str| {
            parsed
                .as_ref()
                .and_then(|value| value.get(name))
                .and_then(Value::as_str)
                .map(str::to_owned)
        };
        Self::Remote {
            status,
            errcode: field("errcode").unwrap_or_else(|| UNKNOWN_ERRCODE.to_owned()),
            error: field("error").unwrap_or_default(),
        }
    }

    /// A short, stable name of the failure, for logs.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::OwnServer => "own_server",
            Self::InvalidRequest(_) => "invalid_request",
            Self::InvalidDestination(_) => "invalid_destination",
            Self::Blocked(_) => "blocked",
            Self::Dns(_) => "dns",
            Self::Timeout => "timeout",
            Self::Tls(_) => "tls",
            Self::Network(_) => "network",
            Self::TooLarge => "too_large",
            Self::Remote { .. } => "remote",
            Self::InvalidResponse(_) => "invalid_response",
            Self::Signing(_) => "signing",
            Self::Interrupted => "interrupted",
        }
    }

    /// Whether the failure says the destination is down or unreachable.
    ///
    /// Those failures put the destination into back-off; a refusal on our
    /// side, a 4xx answer or a malformed one do not.
    #[must_use]
    pub const fn is_destination_failure(&self) -> bool {
        match self {
            Self::Dns(_) | Self::Timeout | Self::Tls(_) | Self::Network(_) => true,
            Self::Remote { status, .. } => *status >= SERVER_ERROR_MIN,
            Self::Disabled
            | Self::OwnServer
            | Self::InvalidRequest(_)
            | Self::InvalidDestination(_)
            | Self::Blocked(_)
            | Self::TooLarge
            | Self::InvalidResponse(_)
            | Self::Signing(_)
            | Self::Interrupted => false,
        }
    }

    /// Whether the failure is an answer from a live server (below 500).
    ///
    /// Such an answer ends a destination's back-off, as a success does.
    #[must_use]
    pub const fn is_live_answer(&self) -> bool {
        matches!(self, Self::Remote { status, .. } if *status < SERVER_ERROR_MIN)
    }
}

impl fmt::Display for FederationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Disabled => f.write_str("federation is disabled"),
            Self::OwnServer => f.write_str("the destination is this server"),
            Self::InvalidRequest(reason) => write!(f, "invalid request: {reason}"),
            Self::InvalidDestination(name) => write!(f, "{name} is not a valid server name"),
            Self::Blocked(reason) => write!(f, "destination is not a permitted target: {reason}"),
            Self::Dns(detail) => write!(f, "DNS failure: {detail}"),
            Self::Timeout => f.write_str("the request timed out"),
            Self::Tls(detail) => write!(f, "TLS failure: {detail}"),
            Self::Network(detail) => write!(f, "network failure: {detail}"),
            Self::TooLarge => f.write_str("the response is larger than allowed"),
            Self::Remote {
                status,
                errcode,
                error,
            } => write!(f, "the server answered {status} {errcode}: {error}"),
            Self::InvalidResponse(detail) => write!(f, "the response is not JSON: {detail}"),
            Self::Signing(detail) => write!(f, "the request could not be signed: {detail}"),
            Self::Interrupted => f.write_str("shutdown interrupted the retries"),
        }
    }
}

impl Error for FederationError {}

impl From<ResolveError> for FederationError {
    fn from(err: ResolveError) -> Self {
        let detail = err.to_string();
        match err {
            ResolveError::InvalidServerName(name) => Self::InvalidDestination(name),
            ResolveError::Blocked(reason) => Self::Blocked(reason),
            ResolveError::NoAddress(_) => Self::Dns(detail),
        }
    }
}

impl From<HttpError> for FederationError {
    fn from(err: HttpError) -> Self {
        match err {
            HttpError::Timeout => Self::Timeout,
            HttpError::TooLarge => Self::TooLarge,
            HttpError::Blocked(reason) => Self::Blocked(reason),
            HttpError::InvalidUrl => Self::InvalidRequest("the URL is not usable".to_owned()),
            HttpError::Status(code) => Self::Network(format!("answered {code}")),
            HttpError::Connect(detail) => classify_connect(detail),
        }
    }
}

/// A connection failure as [`Dns`](FederationError::Dns),
/// [`Tls`](FederationError::Tls) or [`Network`](FederationError::Network),
/// by what its message says.
fn classify_connect(detail: String) -> FederationError {
    let lowered = detail.to_lowercase();
    if DNS_MARKERS.iter().any(|marker| lowered.contains(marker)) {
        FederationError::Dns(detail)
    } else if TLS_MARKERS.iter().any(|marker| lowered.contains(marker)) {
        FederationError::Tls(detail)
    } else {
        FederationError::Network(detail)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A Matrix error body gives its code and message.
    #[test]
    fn parses_a_matrix_error_body() {
        let err = FederationError::from_response(
            403,
            br#"{"errcode":"M_FORBIDDEN","error":"You are not in the room"}"#,
        );
        assert_eq!(
            err,
            FederationError::Remote {
                status: 403,
                errcode: "M_FORBIDDEN".to_owned(),
                error: "You are not in the room".to_owned(),
            },
            "status, errcode and error"
        );
    }

    /// A body that is not a Matrix error still gives an error.
    #[test]
    fn a_foreign_body_is_an_unknown_error() {
        let bodies: [&[u8]; 4] = [b"<html>bad gateway</html>", b"", b"[1]", b"{}"];
        for body in bodies {
            assert_eq!(
                FederationError::from_response(502, body),
                FederationError::Remote {
                    status: 502,
                    errcode: "M_UNKNOWN".to_owned(),
                    error: String::new(),
                },
                "body {body:?}"
            );
        }
    }

    /// Connection failures are told apart by their message.
    #[test]
    fn connection_failures_are_classified() {
        let classify = |text: &str| FederationError::from(HttpError::Connect(text.to_owned()));
        assert!(
            matches!(
                classify("error sending request: dns error: failed to lookup address"),
                FederationError::Dns(_)
            ),
            "a DNS failure"
        );
        assert!(
            matches!(
                classify("error sending request: invalid peer certificate: UnknownIssuer"),
                FederationError::Tls(_)
            ),
            "a bad certificate"
        );
        assert!(
            matches!(
                classify("error sending request: received fatal alert: HandshakeFailure"),
                FederationError::Tls(_)
            ),
            "a failed handshake"
        );
        assert!(
            matches!(
                classify("error sending request: tcp connect error: Connection refused"),
                FederationError::Network(_)
            ),
            "a refused connection"
        );
    }

    /// The other transport outcomes keep their own variants.
    #[test]
    fn transport_outcomes_map_to_variants() {
        assert_eq!(
            FederationError::from(HttpError::Timeout),
            FederationError::Timeout,
            "timeout"
        );
        assert_eq!(
            FederationError::from(HttpError::TooLarge),
            FederationError::TooLarge,
            "size cap"
        );
        assert_eq!(
            FederationError::from(HttpError::Blocked("private".to_owned())),
            FederationError::Blocked("private".to_owned()),
            "SSRF guard"
        );
        assert_eq!(
            FederationError::from(ResolveError::NoAddress("a.test".to_owned())).kind(),
            "dns",
            "no address"
        );
        assert_eq!(
            FederationError::from(ResolveError::InvalidServerName("a b".to_owned())),
            FederationError::InvalidDestination("a b".to_owned()),
            "bad name"
        );
    }

    /// Only an unreachable or failing server counts against a destination.
    #[test]
    fn which_failures_back_a_destination_off() {
        let remote = |status| FederationError::from_response(status, b"{}");
        assert!(remote(500).is_destination_failure(), "a 500");
        assert!(remote(503).is_destination_failure(), "a 503");
        assert!(!remote(404).is_destination_failure(), "a 404");
        assert!(FederationError::Timeout.is_destination_failure(), "timeout");
        assert!(
            FederationError::Network(String::new()).is_destination_failure(),
            "network"
        );
        assert!(!FederationError::TooLarge.is_destination_failure(), "size");
        assert!(!FederationError::OwnServer.is_destination_failure(), "own");
        assert!(
            !FederationError::Interrupted.is_destination_failure(),
            "a shutdown is not the destination's fault"
        );
        assert!(
            !FederationError::Interrupted.is_live_answer(),
            "nor an answer from it"
        );
        assert!(
            remote(404).is_live_answer(),
            "a 404 came from a live server"
        );
        assert!(!remote(500).is_live_answer(), "a 500 did not");
        assert!(
            !FederationError::Timeout.is_live_answer(),
            "silence did not"
        );
    }

    /// Every variant has a distinct, non-empty log name and message.
    #[test]
    fn kinds_and_messages_are_distinct() {
        let all = [
            FederationError::Disabled,
            FederationError::OwnServer,
            FederationError::InvalidRequest("x".to_owned()),
            FederationError::InvalidDestination("x".to_owned()),
            FederationError::Blocked("x".to_owned()),
            FederationError::Dns("x".to_owned()),
            FederationError::Timeout,
            FederationError::Tls("x".to_owned()),
            FederationError::Network("x".to_owned()),
            FederationError::TooLarge,
            FederationError::from_response(404, b"{}"),
            FederationError::InvalidResponse("x".to_owned()),
            FederationError::Signing("x".to_owned()),
            FederationError::Interrupted,
        ];
        let mut kinds: Vec<&str> = all.iter().map(FederationError::kind).collect();
        kinds.sort_unstable();
        kinds.dedup();
        assert_eq!(kinds.len(), all.len(), "one kind per variant");
        assert!(
            all.iter().all(|err| !err.to_string().is_empty()),
            "every variant says something"
        );
    }
}
