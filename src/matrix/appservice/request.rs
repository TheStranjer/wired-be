//! One request to an application service, authenticated with its `hs_token`.
//!
//! The registered URL is the operator's choice, and bridges usually listen on
//! loopback or a private network: only it is exempt from the SSRF guard.

use std::time::Duration;

use reqwest::Method;
use serde_json::Value;
use url::Url;

use super::AppService;
use crate::{
    http_client::{
        DEFAULT_RESPONSE_BYTES, HttpClient, HttpError, HttpResponse, RequestSpec, user_agent,
    },
    state::AppState,
};

/// What to ask a service.
#[derive(Clone, Copy, Debug)]
pub(super) struct Call<'a> {
    /// The HTTP verb.
    pub method: &'a Method,
    /// The absolute URL, under the service's registered `url`.
    pub url: &'a str,
    /// The JSON body, if any.
    pub body: Option<&'a Value>,
    /// The time allowed for the whole exchange.
    pub timeout: Duration,
}

/// The URL of `segments` under `/_matrix/app/v1` of `base`, each segment percent-encoded.
pub(super) fn endpoint(base: &Url, segments: &[&str]) -> String {
    let mut target = base.clone();
    if let Ok(mut path) = target.path_segments_mut() {
        let _bound: &mut _ = path
            .pop_if_empty()
            .extend(["_matrix", "app", "v1"])
            .extend(segments);
    }
    target.to_string()
}

/// Sends `call` to `service`; any status is an answer.
///
/// No redirect is followed.
///
/// # Errors
///
/// As [`HttpClient::execute`].
pub(super) async fn send(
    state: &AppState,
    service: &AppService,
    call: Call<'_>,
) -> Result<HttpResponse, HttpError> {
    let client = HttpClient::for_operator_endpoint(&user_agent(
        &state.config.base_url,
        state.config.contact_email.as_deref(),
    ));
    let authorization = format!("Bearer {}", service.hs_token);
    let mut headers = vec![("authorization", authorization.as_str())];
    if call.body.is_some() {
        headers.push(("content-type", "application/json"));
    }
    client
        .execute(RequestSpec {
            method: call.method.clone(),
            url: call.url,
            headers: &headers,
            body: call.body.map(|body| body.to_string().into_bytes()),
            max_bytes: DEFAULT_RESPONSE_BYTES,
            timeout: Some(call.timeout),
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segments_are_encoded_under_the_registered_path() {
        for (base, want) in [
            (
                "http://127.0.0.1:9000",
                "http://127.0.0.1:9000/_matrix/app/v1/rooms/%23a%2Fb%3F:x.test",
            ),
            (
                "https://bridge.test/hook/",
                "https://bridge.test/hook/_matrix/app/v1/rooms/%23a%2Fb%3F:x.test",
            ),
        ] {
            let base = Url::parse(base).expect("a URL");
            assert_eq!(endpoint(&base, &["rooms", "#a/b?:x.test"]), want);
        }
    }
}
