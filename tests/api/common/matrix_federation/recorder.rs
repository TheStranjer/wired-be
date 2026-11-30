//! A loopback mock that records every request sent to it.
//!
//! The app's outbound `HttpClient` is pointed at it, so a test asserts what
//! the app sent (URL, headers, body) without a network.

use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::to_bytes,
    extract::{Request, State},
    http::HeaderMap,
};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

/// The most body bytes the mock reads from one request.
const BODY_LIMIT: usize = 1024 * 1024;

/// One request the mock received.
#[derive(Clone, Debug)]
pub struct RecordedRequest {
    /// The HTTP method.
    pub method: String,
    /// The path and query.
    pub uri: String,
    /// The request headers.
    pub headers: HeaderMap,
    /// The request body.
    pub body: Vec<u8>,
}

impl RecordedRequest {
    /// The text of header `name`, when it is present and visible ASCII.
    #[must_use]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|value| value.to_str().ok())
    }

    /// The body parsed as JSON; `null` when it is not.
    #[must_use]
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }
}

/// The requests received, oldest first.
type Log = Arc<Mutex<Vec<RecordedRequest>>>;

/// A mock server on a loopback port that answers `200 {}` to everything and records it.
///
/// The server stops when the recorder is dropped.
#[derive(Debug)]
pub struct OutboundRecorder {
    /// The address it listens on.
    addr: SocketAddr,
    /// What it received.
    log: Log,
    /// The task serving requests.
    server: JoinHandle<()>,
}

/// Records `request` and answers `200 {}`.
async fn record(State(log): State<Log>, request: Request) -> Json<Value> {
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, BODY_LIMIT).await.unwrap_or_default();
    let uri = parts
        .uri
        .path_and_query()
        .map_or_else(|| parts.uri.path().to_owned(), ToString::to_string);
    log.lock()
        .expect("the recorder log is not poisoned")
        .push(RecordedRequest {
            method: parts.method.to_string(),
            uri,
            headers: parts.headers,
            body: bytes.to_vec(),
        });
    Json(json!({}))
}

impl OutboundRecorder {
    /// Starts a mock on a free loopback port.
    ///
    /// # Panics
    ///
    /// If no loopback port can be bound.
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a free loopback port");
        let addr = listener.local_addr().expect("the bound address");
        let log = Log::default();
        let router = Router::new().fallback(record).with_state(Arc::clone(&log));
        let server = tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, router).await {
                tracing::debug!("the outbound recorder stopped: {err}");
            }
        });
        Self { addr, log, server }
    }

    /// The absolute URL of `path` on the mock.
    #[must_use]
    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// The requests received so far, oldest first.
    ///
    /// # Panics
    ///
    /// If the log's lock is poisoned.
    #[must_use]
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.log
            .lock()
            .expect("the recorder log is not poisoned")
            .clone()
    }
}

impl Drop for OutboundRecorder {
    fn drop(&mut self) {
        self.server.abort();
    }
}
