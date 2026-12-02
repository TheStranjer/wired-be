//! A mock resident server and a rig around it, for the tests of leaving a room.
//!
//! The mock speaks plain HTTP on loopback and answers `make_leave`,
//! `send_leave`, `make_knock` and `send_knock` with what a test set; its server name is `127.0.0.1:<port>`,
//! which the resolver takes without DNS. The rig is an [`AppState`] whose
//! federation client sends to it over plain HTTP.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
};
use futures::future::{BoxFuture, ready};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Semaphore};

use crate::{
    config::{Config, MatrixSigningKey},
    matrix::{
        federation::{
            backfill::Backfills,
            client::FederationClient,
            keyring::{KeyRing, KeyTransport, TransportError},
            transactions::FederationHandlers,
        },
        signing_key::ServerSigningKey,
        state_handle::MatrixState,
        sync::notifier::MatrixNotifier,
    },
    rate_limit::ManualClock,
    state::AppState,
    test_db::{TestDb, test_db},
};

/// The room the mock's templates are for.
pub(in crate::matrix::federation) const ROOM: &str = "!room:remote.example";

/// One request the mock received.
#[derive(Clone, Debug)]
pub(in crate::matrix::federation) struct Seen {
    /// The HTTP method.
    pub(in crate::matrix::federation) method: String,
    /// The path and query.
    pub(in crate::matrix::federation) uri: String,
    /// The JSON body, if there was one.
    pub(in crate::matrix::federation) body: Option<Value>,
}

/// A mock resident server: canned answers for the two leave endpoints, and a log.
#[derive(Debug)]
pub(in crate::matrix::federation) struct Mock {
    /// Its server name: `127.0.0.1:<port>`.
    pub(in crate::matrix::federation) destination: String,
    /// The status and body of `make_leave`.
    make_leave: Mutex<(u16, Value)>,
    /// The status and body of `send_leave`.
    send_leave: Mutex<(u16, Value)>,
    /// The status and body of `make_knock`.
    make_knock: Mutex<(u16, Value)>,
    /// The status and body of `send_knock`.
    send_knock: Mutex<(u16, Value)>,
    /// Every request, in order.
    log: Mutex<Vec<Seen>>,
}

impl Mock {
    /// Answers `make_leave` with `status` and `body` from now on.
    pub(in crate::matrix::federation) fn answer_make_leave(&self, status: u16, body: Value) {
        *self.make_leave.lock().expect("the answer lock") = (status, body);
    }

    /// Answers `send_leave` with `status` and `body` from now on.
    pub(in crate::matrix::federation) fn answer_send_leave(&self, status: u16, body: Value) {
        *self.send_leave.lock().expect("the answer lock") = (status, body);
    }

    /// Answers `make_knock` with `status` and `body` from now on.
    pub(in crate::matrix::federation) fn answer_make_knock(&self, status: u16, body: Value) {
        *self.make_knock.lock().expect("the answer lock") = (status, body);
    }

    /// Answers `send_knock` with `status` and `body` from now on.
    pub(in crate::matrix::federation) fn answer_send_knock(&self, status: u16, body: Value) {
        *self.send_knock.lock().expect("the answer lock") = (status, body);
    }

    /// The body of the `send_knock` request, which must have been made.
    pub(in crate::matrix::federation) fn sent_knock(&self) -> Value {
        self.seen()
            .into_iter()
            .find(|request| request.uri.contains("/send_knock/"))
            .and_then(|request| request.body)
            .expect("a send_knock request with a body was made")
    }

    /// Every request received so far.
    pub(in crate::matrix::federation) fn seen(&self) -> Vec<Seen> {
        self.log.lock().expect("the log lock").clone()
    }

    /// The body of the `send_leave` request, which must have been made.
    pub(in crate::matrix::federation) fn sent_leave(&self) -> Value {
        self.seen()
            .into_iter()
            .find(|request| request.uri.contains("/send_leave/"))
            .and_then(|request| request.body)
            .expect("a send_leave request with a body was made")
    }
}

/// The template a resident server hands `user_id` for leaving `room_id`.
pub(in crate::matrix::federation) fn template(room_id: &str, user_id: &str) -> Value {
    json!({
        "room_version": "11",
        "event": {
            "room_id": room_id,
            "type": "m.room.member",
            "state_key": user_id,
            "sender": user_id,
            "origin": "remote.example",
            "origin_server_ts": 1_700_000_000_000_i64,
            "content": {"membership": "leave"},
            "depth": 5,
            "prev_events": ["$invite"],
            "auth_events": ["$create", "$power", "$invite"],
        },
    })
}

/// Records the request and answers from the table.
async fn answer(
    State(mock): State<Arc<Mock>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    mock.log.lock().expect("the log lock").push(Seen {
        method: method.to_string(),
        uri: uri.to_string(),
        body: serde_json::from_slice(&body).ok(),
    });
    let path = uri.path();
    let (status, value) = if path.contains("/make_leave/") {
        mock.make_leave.lock().expect("the answer lock").clone()
    } else if path.contains("/send_leave/") {
        mock.send_leave.lock().expect("the answer lock").clone()
    } else if path.contains("/make_knock/") {
        mock.make_knock.lock().expect("the answer lock").clone()
    } else if path.contains("/send_knock/") {
        mock.send_knock.lock().expect("the answer lock").clone()
    } else {
        (
            404,
            json!({"errcode": "M_UNRECOGNIZED", "error": "no such route"}),
        )
    };
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(value),
    )
}

/// Starts a mock that answers both endpoints `200 {}` until a test says otherwise.
pub(in crate::matrix::federation) async fn start_mock() -> Arc<Mock> {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let destination = listener.local_addr().expect("an address").to_string();
    let mock = Arc::new(Mock {
        destination,
        make_leave: Mutex::new((200, json!({}))),
        send_leave: Mutex::new((200, json!({}))),
        make_knock: Mutex::new((200, json!({}))),
        send_knock: Mutex::new((200, json!({}))),
        log: Mutex::new(Vec::new()),
    });
    let app = Router::new().fallback(answer).with_state(Arc::clone(&mock));
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("mock homeserver stopped: {err}");
        }
    }));
    mock
}

/// A server name that nothing listens on: a loopback port that was free a moment ago.
pub(in crate::matrix::federation) async fn closed_destination() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    listener.local_addr().expect("an address").to_string()
}

/// A key transport that reaches nobody.
#[derive(Debug)]
struct NoKeys;

impl KeyTransport for NoKeys {
    fn fetch_server_keys<'a>(
        &'a self,
        _server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(ready(Err(TransportError("offline".to_owned()))))
    }

    fn query_notary<'a>(
        &'a self,
        _notary: &'a str,
        _origin: &'a str,
        _key_id: &'a str,
        _minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(ready(Err(TransportError("offline".to_owned()))))
    }
}

/// An app state that federates with one mock.
pub(in crate::matrix::federation) struct Rig {
    /// The database slot, held for the test.
    pub(in crate::matrix::federation) db: TestDb,
    /// The state, with Matrix loaded and federation on.
    pub(in crate::matrix::federation) state: AppState,
    /// The mock resident server.
    pub(in crate::matrix::federation) mock: Arc<Mock>,
}

impl Rig {
    /// This server's name.
    pub(in crate::matrix::federation) fn server_name(&self) -> &str {
        self.matrix().signing_key.server_name.as_str()
    }

    /// The Matrix state.
    pub(in crate::matrix::federation) fn matrix(&self) -> &MatrixState {
        self.state.matrix.as_deref().expect("Matrix is loaded")
    }
}

/// A rig over a fresh database slot and a fresh mock.
pub(in crate::matrix::federation) async fn rig() -> Rig {
    rig_with(|_config| {}).await
}

/// A rig whose configuration `adjust` changes after federation is turned on.
pub(in crate::matrix::federation) async fn rig_with<F: FnOnce(&mut Config)>(adjust: F) -> Rig {
    let db = test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.matrix.federation = true.into();
    adjust(&mut config);
    let seed = MatrixSigningKey {
        key_id: "a_lve1".to_owned(),
        seed: [4_u8; 32],
    };
    let key = Arc::new(
        ServerSigningKey::from_seed(&config.matrix.server_name, &seed).expect("a usable seed"),
    );
    let federation = FederationClient::for_tests_over_http(
        db.pool(),
        Arc::clone(&key),
        &config.matrix,
        Arc::new(ManualClock::new()),
    );
    let matrix = MatrixState {
        signing_key: key,
        federation,
        notifier: MatrixNotifier::new(db.pool()),
        key_ring: KeyRing::new(db.pool().clone(), Arc::new(NoKeys), Vec::new()),
        state_res_permits: Semaphore::new(2),
        federation_permits: Semaphore::new(1),
        inbound: FederationHandlers::default(),
        acls: crate::matrix::federation::acl::ServerAcls::default(),
        backfills: Backfills::new(1),
        app_services: crate::matrix::appservice::AppServiceRegistry::default(),
    };
    let state = AppState {
        matrix: Some(Arc::new(matrix)),
        ..AppState::for_tests(db.pool().clone(), config)
    };
    Rig {
        db,
        state,
        mock: start_mock().await,
    }
}
