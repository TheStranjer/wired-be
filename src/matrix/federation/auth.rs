//! `X-Matrix` request authentication of the server-server API.
//!
//! Every federation request carries
//! `Authorization: X-Matrix origin=...,destination=...,key=...,sig=...`. The
//! signature covers the canonical JSON of `{method, uri, origin, destination,
//! content?}`, where `uri` is the path and query as the sender wrote them and
//! `content` is the JSON body, when there is one.
//!
//! [`sign_request`] makes the header of an outbound request. [`FederationOrigin`]
//! and [`FederationRequest`] verify an inbound one, through the
//! [`KeyRing`](super::keyring::KeyRing), and name the server that sent it.
//! Both consume the body, so they must be the last argument of a handler:
//! a handler with a JSON body takes [`FederationRequest`], which hands the
//! verified body over, so it is never read twice.
//!
//! Rejections, in the order they are checked:
//!
//! - federation turned off (`MATRIX_FEDERATION=false`): 403 `M_FORBIDDEN`,
//!   before anything is verified;
//! - no usable `X-Matrix` header, an origin that is not a server name or is
//!   this server, a key that is not `ed25519:...`, an unknown key, or a bad
//!   signature: 401 `M_UNAUTHORIZED`;
//! - a `destination` that is not this server: 403 `M_FORBIDDEN`.
//!
//! A request that verifies shows its origin is up: if this server was backing
//! off from it, the back-off ends and its send job is woken (see
//! [`note_origin_is_up`]).
//!
//! Spec: Server-Server API, "Request Authentication". Reference: Synapse
//! `synapse/federation/transport/server/_base.py` (`Authenticator`).

mod header;

#[cfg(test)]
mod tests;

use axum::{
    body::Bytes,
    extract::{FromRequest, OriginalUri, Request},
    http::{Method, StatusCode, header::AUTHORIZATION, uri::PathAndQuery},
};
use ruma::{
    OwnedServerName,
    signatures::{PublicKeyMap, PublicKeySet},
};
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tracing::warn;

use self::header::XMatrix;
use super::{keyring::KeyRingError, sender::note_origin_is_up};
use crate::{
    matrix::{
        error::MatrixError,
        signing::{SigningError, sign_json, to_canonical_object, verify_json},
        signing_key::ServerSigningKey,
    },
    state::AppState,
};

/// The message of the 403 answered while federation is off.
const DISABLED_MESSAGE: &str = "Federation is disabled on this server";
/// The message of the 401 answered for a missing or malformed header.
const MISSING_MESSAGE: &str = "Missing or malformed X-Matrix Authorization header";
/// The message of the 401 answered when a signature does not verify.
const BAD_SIGNATURE_MESSAGE: &str = "Failed to verify the request signature";
/// The prefix of the only key algorithm Matrix has.
const KEY_PREFIX: &str = "ed25519:";

/// The server a verified federation request came from.
///
/// Consumes the request body (to verify it), so it must be the last argument
/// of a handler; a handler that needs the body takes [`FederationRequest`].
/// Rejections are those in the [module docs](self).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FederationOrigin(
    /// The server whose signature verified.
    pub OwnedServerName,
);

/// A verified federation request and its JSON body, deserialized into `T`.
///
/// Like [`FederationOrigin`] it must be the last argument of a handler. A
/// missing body is `M_NOT_JSON`, a body of the wrong shape `M_BAD_JSON`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FederationRequest<T> {
    /// The server whose signature verified.
    pub origin: OwnedServerName,
    /// The request body.
    pub body: T,
}

/// A request that passed verification.
struct Verified {
    /// The server whose signature verified.
    origin: OwnedServerName,
    /// The body, when the request carried one.
    content: Option<Value>,
}

/// The object an `X-Matrix` signature covers, without `signatures`.
fn request_object(
    method: &str,
    uri: &str,
    origin: &str,
    destination: Option<&str>,
    content: Option<&Value>,
) -> Map<String, Value> {
    let mut object: Map<String, Value> = [("method", method), ("uri", uri), ("origin", origin)]
        .into_iter()
        .map(|(name, value)| (name.to_owned(), Value::from(value)))
        .collect();
    if let Some(destination) = destination {
        object.extend([("destination".to_owned(), Value::from(destination))]);
    }
    if let Some(content) = content {
        object.extend([("content".to_owned(), content.clone())]);
    }
    object
}

/// The `Authorization` header value signing a request as `key`'s server.
///
/// `uri` is the path and query of the request as it is sent, `destination` the
/// server it goes to, and `content` its JSON body, if any.
///
/// # Errors
///
/// [`SigningError`] when `content` is not canonical JSON (a float, or an
/// integer outside ±(2^53−1)) or the signature cannot be made.
pub fn sign_request(
    key: &ServerSigningKey,
    method: &str,
    uri: &str,
    destination: &str,
    content: Option<&Value>,
) -> Result<String, SigningError> {
    let object = request_object(method, uri, &key.server_name, Some(destination), content);
    let mut canonical = to_canonical_object(&Value::Object(object))?;
    sign_json(&key.server_name, &key.keypair, &mut canonical)?;
    let signed =
        serde_json::to_value(&canonical).map_err(|err| SigningError::Sign(err.to_string()))?;
    let signature = signed
        .get("signatures")
        .and_then(|all| all.get(&key.server_name))
        .and_then(|own| own.get(&key.key_id))
        .and_then(Value::as_str)
        .ok_or_else(|| SigningError::Sign("the signature is missing".to_owned()))?;
    Ok(format!(
        "X-Matrix origin=\"{}\",destination=\"{destination}\",key=\"{}\",sig=\"{signature}\"",
        key.server_name, key.key_id
    ))
}

/// Whether requests with `method` may carry a body worth reading.
const fn may_have_body(method: &Method) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
}

/// The path and query the sender signed.
///
/// A nested router strips its prefix from the request URI; the original is in
/// [`OriginalUri`].
fn signed_uri(req: &Request) -> String {
    let uri = req
        .extensions()
        .get::<OriginalUri>()
        .map_or_else(|| req.uri(), |original| &original.0);
    uri.path_and_query()
        .map_or_else(|| uri.path(), PathAndQuery::as_str)
        .to_owned()
}

/// The `X-Matrix` header of `req`, parsed.
fn parse_header(req: &Request) -> Result<XMatrix, MatrixError> {
    let value = req
        .headers()
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .ok_or_else(|| MatrixError::unauthorized(MISSING_MESSAGE))?;
    header::parse(value).map_err(MatrixError::unauthorized)
}

/// Checks the header's origin, key and destination against this server.
fn check_header(header: &XMatrix, own_name: &str) -> Result<OwnedServerName, MatrixError> {
    if let Some(destination) = &header.destination
        && destination != own_name
    {
        return Err(MatrixError::forbidden(
            "The request is not addressed to this server",
        ));
    }
    let origin = OwnedServerName::try_from(header.origin.as_str())
        .map_err(|_invalid| MatrixError::unauthorized("The origin is not a server name"))?;
    if origin.as_str() == own_name {
        return Err(MatrixError::unauthorized(
            "The origin is this server, which does not call itself",
        ));
    }
    if !header.key.starts_with(KEY_PREFIX) {
        return Err(MatrixError::unauthorized(
            "Unsupported signing key algorithm",
        ));
    }
    Ok(origin)
}

/// The JSON body held in `bytes`; `None` for an empty one.
fn parse_content(bytes: &Bytes) -> Result<Option<Value>, MatrixError> {
    if bytes.is_empty() {
        return Ok(None);
    }
    serde_json::from_slice(bytes)
        .map(Some)
        .map_err(|err| MatrixError::not_json(&format!("Content not JSON: {err}")))
}

/// Reads the body of `req`, within the body size limit.
async fn read_body(req: Request, state: &AppState) -> Result<Bytes, MatrixError> {
    Bytes::from_request(req, state).await.map_err(|rejection| {
        if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
            MatrixError::too_large("Request body too large")
        } else {
            MatrixError::not_json("Could not read the request body")
        }
    })
}

/// The 401 or 500 a failed key lookup is answered with.
fn key_failure(err: &KeyRingError) -> MatrixError {
    match err {
        KeyRingError::Database(detail) => {
            warn!(%detail, "the Matrix key cache failed during request verification");
            MatrixError::unknown("Internal server error")
        }
        KeyRingError::RecentlyFailed(_)
        | KeyRingError::Fetch(_)
        | KeyRingError::NotFound { .. } => {
            MatrixError::unauthorized("Could not get the signing key of the origin")
        }
    }
}

/// What a request must match for its signature to verify.
struct Claim<'a> {
    /// The parsed header.
    header: &'a XMatrix,
    /// The origin the header names.
    origin: &'a OwnedServerName,
    /// The method of the request.
    method: &'a str,
    /// The path and query of the request.
    uri: &'a str,
    /// The body of the request, if any.
    content: Option<&'a Value>,
}

/// Checks the signature of `claim` against the origin's key from the key ring.
async fn verify_signature(state: &AppState, claim: &Claim<'_>) -> Result<(), MatrixError> {
    let matrix = state
        .matrix
        .as_ref()
        .ok_or_else(|| MatrixError::unknown("Matrix federation is not running"))?;
    let header = claim.header;
    let mut object = request_object(
        claim.method,
        claim.uri,
        claim.origin.as_str(),
        header.destination.as_deref(),
        claim.content,
    );
    object.extend([(
        "signatures".to_owned(),
        json!({ (claim.origin.as_str()): { (header.key.as_str()): header.sig } }),
    )]);
    let canonical = to_canonical_object(&Value::Object(object))
        .map_err(|err| MatrixError::bad_json(&format!("Content is not canonical JSON: {err}")))?;
    let public = matrix
        .key_ring
        .get(
            claim.origin.as_str(),
            &header.key,
            chrono::Utc::now().timestamp_millis(),
        )
        .await
        .map_err(|err| key_failure(&err))?;
    let keys = PublicKeyMap::from([(
        claim.origin.as_str().to_owned(),
        PublicKeySet::from([(header.key.clone(), public)]),
    )]);
    verify_json(&canonical, &keys)
        .map_err(|_failed| MatrixError::unauthorized(BAD_SIGNATURE_MESSAGE))
}

/// Verifies `req` as an `X-Matrix` request to this server.
async fn verify(req: Request, state: &AppState) -> Result<Verified, MatrixError> {
    let matrix_config = &state.config.matrix;
    if !matrix_config.federation.get() {
        return Err(MatrixError::forbidden(DISABLED_MESSAGE));
    }
    let header = parse_header(&req)?;
    let origin = check_header(&header, &matrix_config.server_name)?;
    let method = req.method().clone();
    let uri = signed_uri(&req);
    let content = if may_have_body(&method) {
        parse_content(&read_body(req, state).await?)?
    } else {
        None
    };
    let claim = Claim {
        header: &header,
        origin: &origin,
        method: method.as_str(),
        uri: &uri,
        content: content.as_ref(),
    };
    verify_signature(state, &claim).await?;
    note_origin_is_up(state, origin.as_str()).await;
    Ok(Verified { origin, content })
}

impl FromRequest<AppState> for FederationOrigin {
    type Rejection = MatrixError;

    async fn from_request(req: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        verify(req, state)
            .await
            .map(|verified| Self(verified.origin))
    }
}

impl<T> FromRequest<AppState> for FederationRequest<T>
where
    T: DeserializeOwned,
{
    type Rejection = MatrixError;

    async fn from_request(req: Request, state: &AppState) -> Result<Self, Self::Rejection> {
        let verified = verify(req, state).await?;
        let content = verified
            .content
            .ok_or_else(|| MatrixError::not_json("Content not JSON: the body is empty"))?;
        let body = serde_json::from_value(content)
            .map_err(|err| MatrixError::bad_json(&format!("Invalid JSON body: {err}")))?;
        Ok(Self {
            origin: verified.origin,
            body,
        })
    }
}
