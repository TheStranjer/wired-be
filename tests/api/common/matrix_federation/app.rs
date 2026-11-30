//! The app a fake remote server talks to: federation on, no network.
//!
//! [`matrix_app_federating`] is [`matrix_app`](crate::common::matrix::matrix_app)
//! with `MATRIX_FEDERATION=true`, the Matrix state loaded, a key ring that
//! only knows the keys in `matrix_server_keys`, and an outbound `HttpClient`
//! whose target is an [`OutboundRecorder`]. Because no federation endpoint
//! requires `X-Matrix` yet, it also serves [`PROBE_PATH`], a test-only route
//! behind the real extractors.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
};

use axum::{Json, Router, http::StatusCode, routing::get};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use wired_be::{
    http_client::HttpClient,
    matrix::{
        federation::{
            auth::{FederationOrigin, FederationRequest},
            client::FederationClient,
            keyring::{KeyRing, KeyTransport, TransportError},
            resolve::{Dns, Resolver, SrvRecord},
        },
        signing_key::ServerSigningKey,
        state_handle::MatrixState,
        sync::notifier::MatrixNotifier,
    },
    state::AppState,
    test_db::TestDb,
};

use super::OutboundRecorder;
use crate::common::{
    TestRequest,
    matrix::{TestApp, matrix_config_with_federation},
    test_app_state,
};

/// The test-only route that answers with the verified origin.
///
/// `GET` names the caller; `PUT` echoes the caller and the JSON body.
pub const PROBE_PATH: &str = "/_matrix/federation/v1/test/probe";

/// The peer address every federation test request comes from.
const PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 9)), 4000);

/// The federating app, its state and the recorder of what it sends.
#[derive(Debug)]
pub struct FederatingApp {
    /// The router, including [`PROBE_PATH`], and its database pool.
    pub app: TestApp,
    /// The state the router serves, with the Matrix state loaded.
    pub state: AppState,
    /// Records every request the app's `http_client` sends to [`OutboundRecorder::url`].
    pub outbound: OutboundRecorder,
}

impl FederatingApp {
    /// The key the app signs with.
    ///
    /// # Panics
    ///
    /// Never: the Matrix state is always loaded.
    #[must_use]
    pub fn signing_key(&self) -> &ServerSigningKey {
        &self
            .state
            .matrix
            .as_ref()
            .expect("the federating app has Matrix state")
            .signing_key
    }
}

/// A key transport that reaches nobody: only keys already cached are known.
#[derive(Debug)]
struct OfflineKeys;

impl KeyTransport for OfflineKeys {
    fn fetch_server_keys<'a>(
        &'a self,
        server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async move { Err(TransportError(format!("{server} is offline in tests"))) })
    }

    fn query_notary<'a>(
        &'a self,
        notary: &'a str,
        origin: &'a str,
        key_id: &'a str,
        minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async move {
            Err(TransportError(format!(
                "{notary} is offline in tests ({origin} {key_id} {minimum_valid_until_ts})"
            )))
        })
    }
}

/// A DNS that knows no name, so the federation client resolves nothing.
#[derive(Debug)]
struct NoDns;

impl Dns for NoDns {
    fn srv<'a>(&'a self, _name: &'a str) -> BoxFuture<'a, Vec<SrvRecord>> {
        Box::pin(async { Vec::new() })
    }

    fn ips<'a>(&'a self, _host: &'a str) -> BoxFuture<'a, Vec<IpAddr>> {
        Box::pin(async { Vec::new() })
    }
}

/// `GET` of [`PROBE_PATH`]: names the verified origin.
async fn whoami(FederationOrigin(origin): FederationOrigin) -> Json<Value> {
    Json(json!({"origin": origin.as_str()}))
}

/// `PUT` of [`PROBE_PATH`]: echoes the verified origin and body.
async fn echo(request: FederationRequest<Value>) -> Json<Value> {
    Json(json!({"origin": request.origin.as_str(), "body": request.body}))
}

/// The app with `PROTOCOLS=activitypub,matrix`, federation on and the outbound client recorded.
///
/// The key ring never fetches: a test trusts a server with
/// [`FakeServer::trust`](super::FakeServer::trust), and any other origin's
/// key is unknown.
///
/// # Panics
///
/// If the loopback mock or the server signing key cannot be set up.
pub async fn matrix_app_federating(db: &TestDb) -> FederatingApp {
    let pool = db.pool().clone();
    let config = matrix_config_with_federation(true);
    let outbound = OutboundRecorder::start().await;
    let signing_key = Arc::new(
        ServerSigningKey::load_or_create(&pool, &config.matrix.server_name, None)
            .await
            .expect("the server signing key loads"),
    );
    let http_client = HttpClient::new_for_tests("WiredBE federation test");
    let federation = FederationClient::new(
        pool.clone(),
        http_client.clone(),
        Resolver::new(http_client.clone(), Arc::new(NoDns)),
        Arc::clone(&signing_key),
        &config.matrix,
    );
    let matrix = MatrixState {
        signing_key,
        federation,
        notifier: MatrixNotifier::new(&pool),
        key_ring: KeyRing::new(pool.clone(), Arc::new(OfflineKeys), Vec::new()),
        state_res_permits: Semaphore::new(1),
    };
    let state = AppState {
        http_client,
        matrix: Some(Arc::new(matrix)),
        ..test_app_state(pool.clone(), config)
    };
    let probe = Router::<AppState>::new()
        .route(PROBE_PATH, get(whoami).put(echo))
        .with_state(state.clone());
    FederatingApp {
        app: TestApp {
            router: probe.fallback_service(wired_be::app(state.clone())),
            pool,
        },
        state,
        outbound,
    }
}

/// Sends `method` `path` to `app` with `authorization` and `body`, and reads the answer.
///
/// The answer is the status and the JSON body (`null` when it has none). The
/// header is sent as given, so a test can tamper with it.
///
/// # Panics
///
/// If `method` is not `GET`, `PUT`, `POST` or `DELETE`.
pub async fn send_federation(
    app: &TestApp,
    method: &str,
    path: &str,
    authorization: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut request = match method {
        "GET" => TestRequest::get(path),
        "PUT" => TestRequest::put(path),
        "POST" => TestRequest::post(path),
        "DELETE" => TestRequest::delete(path),
        other => panic!("{other} is not a federation method this helper sends"),
    }
    .peer(PEER);
    if let Some(value) = authorization {
        request = request.header("authorization", value);
    }
    if let Some(content) = body {
        request = request.json(content);
    }
    let response = request.send(&app.router).await;
    (
        response.status,
        serde_json::from_slice(&response.body).unwrap_or(Value::Null),
    )
}
