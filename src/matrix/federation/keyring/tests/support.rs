//! The fakes the key ring tests share: a canned transport and signed key documents.

use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
};

use futures::future::BoxFuture;
use ruma::serde::Base64;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Notify;

use crate::{
    config::MatrixSigningKey,
    matrix::{
        federation::keyring::{KeyRing, KeyTransport, TransportError},
        signing::to_canonical_object,
        signing_key::ServerSigningKey,
    },
    rate_limit::{Clock, ManualClock},
};

/// The origin server the tests ask about.
pub(super) const ORIGIN: &str = "remote.example";
/// The trusted notary.
pub(super) const NOTARY: &str = "notary.example";
/// The id of the keys the tests use.
pub(super) const KEY_ID: &str = "ed25519:a_key1";
/// A `valid_until_ts` far in the future.
pub(super) const FAR: i64 = 4_000_000_000_000;

/// A signing key of `server` with the id `a_key1` and a seed of `byte`s.
pub(super) fn key_of(server: &str, byte: u8) -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_key1".to_owned(),
        seed: [byte; 32],
    };
    ServerSigningKey::from_seed(server, &seed).expect("the seed is usable")
}

/// `document` with `key`'s signature added.
pub(super) fn signed(document: &Value, key: &ServerSigningKey) -> Value {
    let mut object = to_canonical_object(document).expect("canonical JSON");
    key.sign_json(&mut object).expect("the document signs");
    serde_json::to_value(object).expect("JSON")
}

/// The unsigned key document `key` would serve, valid until `valid_until_ts`.
pub(super) fn bare_document(key: &ServerSigningKey, valid_until_ts: i64) -> Value {
    json!({
        "server_name": key.server_name,
        "verify_keys": {key.key_id.clone(): {"key": key.public_key_base64()}},
        "old_verify_keys": {},
        "valid_until_ts": valid_until_ts,
    })
}

/// The self-signed key document of `key`, valid until `valid_until_ts`.
pub(super) fn own_document(key: &ServerSigningKey, valid_until_ts: i64) -> Value {
    signed(&bare_document(key, valid_until_ts), key)
}

/// A notary answer holding `documents`.
pub(super) fn answer(documents: &[Value]) -> Value {
    json!({"server_keys": documents})
}

/// Whether `key` is the public key of `signer`.
pub(super) fn is_key_of(key: &Base64, signer: &ServerSigningKey) -> bool {
    key.as_bytes() == signer.keypair.public_key()
}

/// A transport answering from tables and recording every request.
#[derive(Debug, Default)]
pub(super) struct FakeTransport {
    /// Origin documents by server; a server with none fails.
    origins: Mutex<HashMap<String, Value>>,
    /// Notary answers by notary; a notary with none fails.
    notaries: Mutex<HashMap<String, Value>>,
    /// Every request, as `origin <server>` or
    /// `notary <notary> <origin> <key id> <minimum_valid_until_ts>`.
    log: Mutex<Vec<String>>,
    /// When set, origin requests wait for a signal on it before answering.
    hold: Option<Arc<Notify>>,
}

impl FakeTransport {
    /// A transport whose origin requests wait for the returned `release`.
    pub(super) fn holding() -> (Self, Arc<Notify>) {
        let release = Arc::new(Notify::new());
        let transport = Self {
            hold: Some(Arc::clone(&release)),
            ..Self::default()
        };
        (transport, release)
    }

    /// Serves `document` as the keys of `server`.
    pub(super) fn serve_origin(&self, server: &str, document: Value) {
        drop(
            self.origins
                .lock()
                .expect("lock")
                .insert(server.to_owned(), document),
        );
    }

    /// Makes `notary` answer queries with `answer`.
    pub(super) fn serve_notary(&self, notary: &str, answer: Value) {
        drop(
            self.notaries
                .lock()
                .expect("lock")
                .insert(notary.to_owned(), answer),
        );
    }

    /// Every request made so far.
    pub(super) fn log(&self) -> Vec<String> {
        self.log.lock().expect("lock").clone()
    }

    /// How many origin requests were made for `server`.
    pub(super) fn origin_requests(&self, server: &str) -> usize {
        let wanted = format!("origin {server}");
        self.log().iter().filter(|line| **line == wanted).count()
    }
}

impl KeyTransport for FakeTransport {
    fn fetch_server_keys<'a>(
        &'a self,
        server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async move {
            self.log
                .lock()
                .expect("lock")
                .push(format!("origin {server}"));
            if let Some(release) = &self.hold {
                release.notified().await;
            }
            self.origins
                .lock()
                .expect("lock")
                .get(server)
                .cloned()
                .ok_or_else(|| TransportError(format!("{server} is unreachable")))
        })
    }

    fn query_notary<'a>(
        &'a self,
        notary: &'a str,
        origin: &'a str,
        key_id: &'a str,
        minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(async move {
            self.log.lock().expect("lock").push(format!(
                "notary {notary} {origin} {key_id} {minimum_valid_until_ts}"
            ));
            self.notaries
                .lock()
                .expect("lock")
                .get(notary)
                .cloned()
                .ok_or_else(|| TransportError(format!("{notary} is unreachable")))
        })
    }
}

/// A ring over `pool` and `transport` trusting the notary [`NOTARY`], with a clock it can move.
pub(super) fn ring(pool: &PgPool, transport: &Arc<FakeTransport>) -> (KeyRing, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new());
    let shared_transport = Arc::clone(transport);
    let dyn_transport: Arc<dyn KeyTransport> = shared_transport;
    let shared_clock = Arc::clone(&clock);
    let dyn_clock: Arc<dyn Clock> = shared_clock;
    let ring = KeyRing::with_parts(
        pool.clone(),
        dyn_transport,
        vec![NOTARY.to_owned()],
        dyn_clock,
    );
    (ring, clock)
}
