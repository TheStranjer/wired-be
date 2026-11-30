//! [`RequestSpec`]: one outbound request described in full, for the callers
//! that need a body, a timeout of their own or a verb the dedicated
//! [`HttpClient`](super::HttpClient) methods are not spelled for.

use std::time::Duration;

use reqwest::Method;

/// An outbound request: what [`HttpClient::execute`](super::HttpClient::execute) sends.
#[derive(Debug)]
pub struct RequestSpec<'a> {
    /// The HTTP verb.
    pub method: Method,
    /// The absolute `http`/`https` URL.
    pub url: &'a str,
    /// Headers on top of the client defaults; a repeated name keeps its last value.
    pub headers: &'a [(&'a str, &'a str)],
    /// The request body, if any.
    pub body: Option<Vec<u8>>,
    /// The most response-body bytes buffered before the call fails with
    /// [`HttpError::TooLarge`](super::HttpError::TooLarge).
    pub max_bytes: usize,
    /// The total time allowed, response body included, in place of the
    /// client's own default; `None` keeps that default.
    pub timeout: Option<Duration>,
}
