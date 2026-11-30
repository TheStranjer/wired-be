//! A fake remote Matrix homeserver, so federation endpoints are tested without a network.
//!
//! [`FakeServer`] has its own ed25519 key. It signs requests (`X-Matrix`) and
//! PDUs as another server, so the app under test sees them as arriving from
//! that server. [`FakeServer::trust`] puts its key in the key cache, so the
//! key ring accepts it without fetching. [`FakeServer::make_room`] builds a
//! [`FakeRoom`], a room the fake owns whose events and state a test grows.
//!
//! [`matrix_app_federating`] builds the app these talk to: federation on, the
//! key ring offline, and the outbound `HttpClient` pointed at an
//! [`OutboundRecorder`], a loopback mock that records what the app sends.

mod app;
mod pdu;
mod recorder;
mod room;
mod store;

use std::sync::{
    Arc,
    atomic::{AtomicI64, Ordering},
};

use axum::http::StatusCode;
use rand::{RngCore as _, rngs::OsRng};
use ruma::signatures::{PublicKeyMap, PublicKeySet};
use serde_json::{Value, json};
use wired_be::{
    config::MatrixSigningKey,
    matrix::{
        events::builder::Pdu,
        federation::{auth::sign_request, keyring::PublicKey},
        room_version::SupportedRoomVersion,
        signing_key::ServerSigningKey,
    },
    models::matrix_server_key::{self, NewServerKey},
};

use self::pdu::sign_pdu;
pub use self::{
    app::{
        FederatingApp, PROBE_PATH, matrix_app_federating, matrix_app_federating_with,
        send_federation,
    },
    pdu::PduSpec,
    recorder::{OutboundRecorder, RecordedRequest},
    room::FakeRoom,
    store::store_room,
};
use super::matrix::{MATRIX_TEST_SERVER_NAME, TestApp};

/// The `valid_until_ts` of a trusted key: far in the future.
const FAR_FUTURE_MS: i64 = 4_000_000_000_000;

/// The `origin_server_ts` of the first event a fake server signs.
const FIRST_EVENT_TS: i64 = 1_700_000_000_000;

/// The id, after `ed25519:`, of every fake server's key.
const FAKE_KEY_ID: &str = "a_fake";

/// Another homeserver, as seen by the app under test.
///
/// Clones share the key and the clock of events, so they sign as one server.
#[derive(Clone, Debug)]
pub struct FakeServer {
    /// The server name it signs as.
    name: String,
    /// The key it signs with.
    key: Arc<ServerSigningKey>,
    /// The `origin_server_ts` of the next event; every event takes one more.
    clock: Arc<AtomicI64>,
}

impl FakeServer {
    /// A server called `name` with a fresh ed25519 key.
    ///
    /// # Panics
    ///
    /// Never: a 32-byte seed always makes a key.
    #[must_use]
    pub fn new(name: &str) -> Self {
        let mut seed = [0_u8; 32];
        OsRng.fill_bytes(&mut seed);
        let key = MatrixSigningKey {
            key_id: FAKE_KEY_ID.to_owned(),
            seed,
        };
        Self {
            name: name.to_owned(),
            key: Arc::new(
                ServerSigningKey::from_seed(name, &key).expect("a 32-byte seed makes a key"),
            ),
            clock: Arc::new(AtomicI64::new(FIRST_EVENT_TS)),
        }
    }

    /// The server name it signs as.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The full id of its key, `ed25519:a_fake`.
    #[must_use]
    pub fn key_id(&self) -> &str {
        &self.key.key_id
    }

    /// Its public key in the form `verify_event` takes, for checking what it signed.
    #[must_use]
    pub fn public_keys(&self) -> PublicKeyMap {
        let public = PublicKey::new(self.key.keypair.public_key().to_vec());
        PublicKeyMap::from([(
            self.name.clone(),
            PublicKeySet::from([(self.key.key_id.clone(), public)]),
        )])
    }

    /// Caches its public key in `matrix_server_keys`, so the app needs no fetch.
    ///
    /// The key ring then accepts its signatures without asking the network.
    ///
    /// # Panics
    ///
    /// If the key cannot be written.
    pub async fn trust(&self, app: &TestApp) {
        matrix_server_key::upsert(
            &app.pool,
            &NewServerKey {
                server_name: &self.name,
                key_id: &self.key.key_id,
                public_key: &self.key.public_key_base64(),
                valid_until_ts: FAR_FUTURE_MS,
                key_json: &json!({}),
            },
        )
        .await
        .expect("the fake server's key is cached");
    }

    /// The `Authorization` header value signing `method` `path` for `destination`.
    ///
    /// `path` includes the query, as the request line carries it.
    ///
    /// # Panics
    ///
    /// If `body` is not canonical JSON (a float, or a huge integer).
    #[must_use]
    pub fn authorization(
        &self,
        method: &str,
        path: &str,
        destination: &str,
        body: Option<&Value>,
    ) -> String {
        sign_request(&self.key, method, path, destination, body)
            .expect("the request is canonical JSON")
    }

    /// Sends `method` `path` with `body` to the app, correctly signed as this server.
    ///
    /// The request goes through the router with `oneshot`, so there is no network.
    /// The answer is the status and the JSON body (`null` when it has none).
    ///
    /// # Panics
    ///
    /// If `method` is not `GET`, `PUT`, `POST` or `DELETE`, or `body` is not canonical JSON.
    pub async fn request(
        &self,
        app: &TestApp,
        method: &str,
        path: &str,
        body: Option<&Value>,
    ) -> (StatusCode, Value) {
        let authorization = self.authorization(method, path, MATRIX_TEST_SERVER_NAME, body);
        send_federation(app, method, path, Some(&authorization), body).await
    }

    /// A PDU of `spec`, hashed, signed by this server and named by its reference hash.
    ///
    /// Each PDU is stamped one millisecond after the last this server made.
    ///
    /// # Panics
    ///
    /// If the PDU cannot be hashed or signed.
    #[must_use]
    pub fn pdu(&self, version: SupportedRoomVersion, spec: &PduSpec<'_>) -> Pdu {
        let origin_server_ts = self.clock.fetch_add(1, Ordering::Relaxed);
        sign_pdu(&self.key, origin_server_ts, version, spec)
    }

    /// A new room of `version` that `creator`, a user of this server, creates.
    ///
    /// It holds the create event, the creator's join, the power levels and the
    /// join rules (public), all signed by this server.
    ///
    /// # Panics
    ///
    /// If `creator` is not a user ID.
    #[must_use]
    pub fn make_room(&self, version: SupportedRoomVersion, creator: &str) -> FakeRoom {
        FakeRoom::create(self.clone(), version, creator)
    }
}
