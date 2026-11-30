//! What the remote device tests share: a mock homeserver and a state wired to it.
//!
//! The mock speaks plain HTTP on loopback and the federation client is
//! switched to the `http` scheme; destinations are IP literals with a port,
//! which the resolver takes without DNS.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{Method, StatusCode, Uri},
};
use ruma::OwnedUserId;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::net::TcpListener;

use crate::{
    config::Config,
    http_client::HttpClient,
    matrix::{
        e2ee::remote::DeviceFilter, federation::client::FederationClient, state_handle::MatrixState,
    },
    models::matrix_remote_device::{self, CachedDevice, Snapshot},
    state::AppState,
    test_db::{TestDb, test_db},
};

/// The room the tests put a local and a remote user in.
const ROOM: &str = "!shared:test";
/// The `/user/keys/query` route.
pub(super) const QUERY_PATH: &str = "/_matrix/federation/v1/user/keys/query";
/// The `/user/keys/claim` route.
pub(super) const CLAIM_PATH: &str = "/_matrix/federation/v1/user/keys/claim";

/// What the mock saw of one request.
#[derive(Clone, Debug)]
pub(super) struct Seen {
    /// The verb.
    pub(super) method: String,
    /// The path, as sent.
    pub(super) path: String,
    /// The JSON body, if there was one.
    pub(super) body: Option<Value>,
}

/// A mock homeserver: canned answers by path, and a record of the requests.
#[derive(Debug, Default)]
pub(super) struct Mock {
    /// The body to answer each path with, status 200; others get a 404.
    answers: Mutex<HashMap<String, Value>>,
    /// Every request, in order.
    seen: Mutex<Vec<Seen>>,
}

impl Mock {
    /// Answers `path` with `body` and status 200.
    pub(super) fn serve(&self, path: &str, body: Value) {
        drop(
            self.answers
                .lock()
                .expect("lock")
                .insert(path.to_owned(), body),
        );
    }

    /// Every request made so far.
    pub(super) fn seen(&self) -> Vec<Seen> {
        self.seen.lock().expect("lock").clone()
    }
}

/// The mock's only handler: records the request and answers from the table.
async fn answer(
    State(mock): State<Arc<Mock>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    mock.seen.lock().expect("lock").push(Seen {
        method: method.to_string(),
        path: uri.path().to_owned(),
        body: serde_json::from_slice(&body).ok(),
    });
    let found = mock.answers.lock().expect("lock").get(uri.path()).cloned();
    found.map_or_else(
        || {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"errcode": "M_NOT_FOUND", "error": "no such route"})),
            )
        },
        |value| (StatusCode::OK, Json(value)),
    )
}

/// Starts `mock` on a free loopback port and returns its server name, `127.0.0.1:<port>`.
pub(super) async fn spawn(mock: &Arc<Mock>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let destination = listener.local_addr().expect("an address").to_string();
    let app = Router::new().fallback(answer).with_state(Arc::clone(mock));
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("mock homeserver stopped: {err}");
        }
    }));
    destination
}

/// A server name nobody listens on: a loopback port that was free a moment ago.
pub(super) async fn closed_destination() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let address = listener.local_addr().expect("an address").to_string();
    drop(listener);
    address
}

/// A state whose federation client reaches the mocks, and the database it holds.
pub(super) struct Rig {
    /// The state under test, running Matrix with federation on.
    pub(super) state: AppState,
    /// The database slot, held for the test.
    pub(super) db: TestDb,
}

impl Rig {
    /// The database pool.
    pub(super) const fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    /// This server's name.
    pub(super) fn server_name(&self) -> &str {
        &self.state.config.matrix.server_name
    }

    /// The ID of the local user `name`.
    pub(super) fn local(&self, name: &str) -> String {
        format!("@{name}:{}", self.server_name())
    }

    /// Puts `remote` and the local user `alice` in a joined room together.
    pub(super) async fn track(&self, remote: &OwnedUserId) {
        join(self.pool(), &self.local("alice"), ROOM).await;
        join(self.pool(), remote.as_str(), ROOM).await;
    }
}

/// A rig over a fresh database slot.
pub(super) async fn rig() -> Rig {
    let db = test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.matrix.federation = true.into();
    let http = HttpClient::from(&config);
    let mut matrix = MatrixState::load(db.pool(), &config.matrix, &http)
        .await
        .expect("the Matrix state loads");
    matrix.federation =
        FederationClient::for_tests(db.pool(), Arc::clone(&matrix.signing_key), &config.matrix)
            .with_plain_http();
    let mut state = AppState::for_tests(db.pool().clone(), config);
    state.matrix = Some(Arc::new(matrix));
    Rig { state, db }
}

/// Joins `user` to `room`.
async fn join(pool: &PgPool, user: &str, room: &str) {
    sqlx::query(
        "INSERT INTO matrix_memberships
             (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, 'join', $3, 1, $2)",
    )
    .bind(room)
    .bind(user)
    .bind(format!("$join{user}"))
    .execute(pool)
    .await
    .map(drop)
    .expect("the membership is stored");
}

/// The route of `GET /user/devices/{user}` for `user`.
pub(super) fn devices_path(user: &OwnedUserId) -> String {
    format!(
        "/_matrix/federation/v1/user/devices/{}",
        crate::matrix::e2ee::remote_devices::resync::encode(user.as_str())
    )
}

/// The user `name` on `server`.
pub(super) fn user(name: &str, server: &str) -> OwnedUserId {
    OwnedUserId::try_from(format!("@{name}:{server}")).expect("a valid user ID")
}

/// The device keys of `device` of `user`, marked with `marker`.
pub(super) fn device_keys(user: &OwnedUserId, device: &str, marker: &str) -> Value {
    json!({
        "user_id": user,
        "device_id": device,
        "algorithms": ["m.olm.v1.curve25519-aes-sha2"],
        "keys": {
            format!("curve25519:{device}"): marker,
            format!("ed25519:{device}"): "ed-key",
        },
        "signatures": {user.as_str(): {format!("ed25519:{device}"): "sig"}},
    })
}

/// A cross-signing key of `user` for `usage`.
pub(super) fn signing_key(user: &OwnedUserId, usage: &str) -> Value {
    json!({
        "user_id": user,
        "usage": [usage],
        "keys": {format!("ed25519:{usage}-public"): format!("{usage}-public")},
    })
}

/// Caches the device `D1`, named `Phone`, and a master key for `user`, current as of `stream_id`.
pub(super) async fn seed(pool: &PgPool, user: &OwnedUserId, stream_id: Option<i64>) {
    let device = CachedDevice {
        device_id: "D1".to_owned(),
        keys: device_keys(user, "D1", "cached"),
        display_name: Some("Phone".to_owned()),
    };
    let master = signing_key(user, "master");
    let mut conn = pool.acquire().await.expect("connection");
    matrix_remote_device::replace(
        &mut conn,
        user.as_str(),
        &Snapshot {
            stream_id,
            devices: &[device],
            master: Some(&master),
            self_signing: None,
        },
    )
    .await
    .expect("the cache is seeded");
}

/// A filter asking for every device of each of `users`.
pub(super) fn all_devices(users: &[&OwnedUserId]) -> DeviceFilter {
    users
        .iter()
        .map(|user| ((*user).clone(), Vec::new()))
        .collect()
}
