//! What the fetch tests share: signed events, a mock homeserver and a rig.
//!
//! The mock speaks plain HTTP on loopback and the client is switched to the
//! `http` scheme; destinations are IP literals with a port, which the
//! resolver takes without DNS. The remote server's signing key is put in the
//! key cache, so the key ring never needs the network.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::{StatusCode, Uri},
};
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::net::TcpListener;

use crate::{
    config::{Config, MatrixSigningKey},
    matrix::{
        federation::{
            client::FederationClient,
            fetch::Fetcher,
            keyring::{KeyRing, KeyTransport, TransportError},
        },
        room_version::{SupportedRoomVersion, event_id_for},
        signing::{self, to_canonical_object},
        signing_key::ServerSigningKey,
    },
    models::{
        matrix_destination::{self, Failure},
        matrix_server_key::{self, NewServerKey},
    },
    test_db::{TestDb, test_db},
};

/// The room version of the test events.
pub(super) const VERSION: SupportedRoomVersion = SupportedRoomVersion::V11;
/// The server that sent the events and signed them.
pub(super) const REMOTE: &str = "remote.example";
/// The room the events are in.
pub(super) const ROOM: &str = "!room:remote.example";
/// The id of the remote server's signing key.
const KEY_ID: &str = "ed25519:a_key1";
/// A `valid_until_ts` far in the future.
const FAR: i64 = 4_000_000_000_000;

/// A signing key of `server` named `a_key1`, from a seed of `byte`s.
pub(super) fn key_of(server: &str, byte: u8) -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_key1".to_owned(),
        seed: [byte; 32],
    };
    ServerSigningKey::from_seed(server, &seed).expect("the seed is usable")
}

/// The unsigned event number `n` of [`ROOM`], sent at depth `n`.
pub(super) fn event_in(room_id: &str, n: i64) -> Value {
    json!({
        "room_id": room_id,
        "sender": "@alice:remote.example",
        "type": "m.room.message",
        "content": {"msgtype": "m.text", "body": format!("message {n}")},
        "origin_server_ts": 1_000 + n,
        "depth": n,
        "prev_events": ["$previous"],
        "auth_events": ["$auth"],
    })
}

/// The unsigned event number `n` of [`ROOM`].
pub(super) fn event(n: i64) -> Value {
    event_in(ROOM, n)
}

/// `event` hashed and signed by `key`.
pub(super) fn sign(event: &Value, key: &ServerSigningKey) -> Value {
    let mut pdu = to_canonical_object(event).expect("the event is an object");
    signing::hash_and_sign_event(
        &key.server_name,
        &key.keypair,
        &mut pdu,
        &VERSION.room_version_id(),
    )
    .expect("the event signs");
    serde_json::to_value(pdu).expect("the event is JSON")
}

/// The event number `n`, signed by the remote server's real key.
pub(super) fn good(rig: &Rig, n: i64) -> Value {
    sign(&event(n), &rig.remote)
}

/// The event number `n`, signed with a key that is not the remote server's.
pub(super) fn forged(n: i64) -> Value {
    sign(&event(n), &key_of(REMOTE, 9))
}

/// The ID `pdu` has.
pub(super) fn id_of(pdu: &Value) -> String {
    let object = to_canonical_object(pdu).expect("the event is an object");
    event_id_for(&object, VERSION).expect("the event is named")
}

/// What the mock saw of one request.
#[derive(Clone, Debug)]
pub(super) struct Seen {
    /// The path and query.
    pub(super) uri: String,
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

    /// How many requests were made.
    pub(super) fn hits(&self) -> usize {
        self.seen().len()
    }
}

/// The mock's only handler: records the request and answers from the table.
async fn answer(State(mock): State<Arc<Mock>>, uri: Uri, body: Bytes) -> (StatusCode, Json<Value>) {
    mock.seen.lock().expect("lock").push(Seen {
        uri: uri.to_string(),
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

/// A key transport that reaches nobody.
#[derive(Debug)]
struct NoKeys;

impl KeyTransport for NoKeys {
    fn fetch_server_keys<'a>(
        &'a self,
        _server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async { Err(TransportError("no network in tests".to_owned())) })
    }

    fn query_notary<'a>(
        &'a self,
        _notary: &'a str,
        _origin: &'a str,
        _key_id: &'a str,
        _minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async { Err(TransportError("no network in tests".to_owned())) })
    }
}

/// A client, a key ring that knows the remote server's key, and the key itself.
pub(super) struct Rig {
    /// The client under the fetcher, with federation on.
    pub(super) client: FederationClient,
    /// The key ring, with the remote server's key cached.
    pub(super) ring: KeyRing,
    /// The key the remote server signs its events with.
    pub(super) remote: ServerSigningKey,
    /// The database slot, held for the test.
    pub(super) db: TestDb,
}

impl Rig {
    /// The fetcher under test.
    pub(super) const fn fetcher(&self) -> Fetcher<'_> {
        Fetcher::new(&self.client, &self.ring)
    }

    /// Puts `destination` into back-off for an hour.
    pub(super) async fn back_off(&self, destination: &str) {
        let failure = Failure {
            at_ms: chrono::Utc::now().timestamp_millis(),
            retry_interval_ms: 3_600_000,
        };
        matrix_destination::record_failure(self.db.pool(), destination, failure)
            .await
            .expect("the failure is recorded");
    }
}

/// A rig over a fresh database slot.
pub(super) async fn rig() -> Rig {
    let db = test_db().await.expect("test database slot");
    let mut config = Config::for_tests().matrix;
    config.federation = true.into();
    let local = Arc::new(key_of(&config.server_name, 3));
    let client = FederationClient::for_tests(db.pool(), local, &config).with_plain_http();
    let remote = key_of(REMOTE, 7);
    matrix_server_key::upsert(
        db.pool(),
        &NewServerKey {
            server_name: REMOTE,
            key_id: KEY_ID,
            public_key: &remote.public_key_base64(),
            valid_until_ts: FAR,
            key_json: &json!({}),
        },
    )
    .await
    .expect("the key is cached");
    let ring = KeyRing::new(db.pool().clone(), Arc::new(NoKeys), Vec::new());
    Rig {
        client,
        ring,
        remote,
        db,
    }
}
