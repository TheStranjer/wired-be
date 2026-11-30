//! The key ring: other servers' ed25519 signing keys, fetched and cached.
//!
//! [`KeyRing::get`] answers "what is this server's public key for this key
//! id?" for the verification of signed events and federation requests:
//!
//! 1. a cached row of `matrix_server_keys` valid at the asked time is used;
//! 2. otherwise the origin's `GET /_matrix/key/v2/server` is fetched, which
//!    must name the server and be signed by it with a key it lists, and
//!    every key in it (`old_verify_keys` too) is cached;
//! 3. if the origin fails, each trusted notary is asked in order
//!    (`POST /_matrix/key/v2/query`), and a document is accepted only when
//!    both the notary's signature and the origin's own verify.
//!
//! Concurrent fetches for one server share a single request, and a server
//! whose fetch failed is not asked again for 60 seconds.
//!
//! Spec: Server-Server API, "Retrieving server keys" and "Querying Keys
//! Through Another Server". Reference: Synapse `synapse/crypto/keyring.py`.

mod document;
mod transport;

#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, HashMap},
    error::Error,
    fmt,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use futures::{
    FutureExt as _,
    future::{BoxFuture, Shared},
};
use ruma::serde::Base64;
use serde_json::Value;
use sqlx::PgPool;

use self::document::{KeyDocument, parse_origin, verify_signature};
use crate::{
    models::matrix_server_key::{self, NewServerKey},
    rate_limit::{Clock, SystemClock},
};

pub use self::transport::{HttpTransport, KeyTransport, TransportError};

/// An ed25519 public key.
pub type PublicKey = Base64;

/// How long a server whose keys could not be fetched is left alone.
const FAILURE_TTL: Duration = Duration::from_secs(60);

/// Why [`KeyRing::get`] has no key.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KeyRingError {
    /// A fetch for this server failed less than a minute ago.
    RecentlyFailed(String),
    /// Neither the origin nor a notary gave the keys; the reasons.
    Fetch(String),
    /// The server's keys were fetched but the key id is not valid at the asked time.
    NotFound {
        /// The server asked about.
        server: String,
        /// The key id asked for.
        key_id: String,
    },
    /// The key cache could not be read or written.
    Database(String),
}

impl fmt::Display for KeyRingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RecentlyFailed(server) => {
                write!(f, "fetching the keys of {server} failed recently")
            }
            Self::Fetch(reasons) => write!(f, "could not fetch server keys: {reasons}"),
            Self::NotFound { server, key_id } => {
                write!(f, "{server} has no valid key {key_id}")
            }
            Self::Database(detail) => write!(f, "the key cache failed: {detail}"),
        }
    }
}

impl Error for KeyRingError {}

/// A fetch for one server, shared by every caller waiting on it.
type SharedFetch = Shared<BoxFuture<'static, Result<(), String>>>;

/// What the ring shares between clones.
struct Inner {
    /// The key cache.
    pool: PgPool,
    /// How other servers are reached.
    transport: Arc<dyn KeyTransport>,
    /// The trusted notaries, asked in order when the origin fails.
    notaries: Vec<String>,
    /// Ages the negative cache.
    clock: Arc<dyn Clock>,
    /// The fetches under way, by server.
    in_flight: Mutex<HashMap<String, SharedFetch>>,
    /// When each recently failed server may be tried again.
    failures: Mutex<HashMap<String, Instant>>,
}

impl fmt::Debug for Inner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeyRing")
            .field("notaries", &self.notaries)
            .finish_non_exhaustive()
    }
}

/// Fetches and caches the signing keys of other servers.
#[derive(Clone, Debug)]
pub struct KeyRing {
    /// The shared state.
    inner: Arc<Inner>,
}

/// The current time in milliseconds since the Unix epoch.
fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

impl KeyRing {
    /// A ring caching in `pool`, fetching through `transport`, and falling back to `notaries`.
    #[must_use]
    pub fn new(pool: PgPool, transport: Arc<dyn KeyTransport>, notaries: Vec<String>) -> Self {
        Self::with_parts(pool, transport, notaries, Arc::new(SystemClock))
    }

    /// As [`KeyRing::new`], with `clock` ageing the record of failed fetches.
    #[must_use]
    pub fn with_parts(
        pool: PgPool,
        transport: Arc<dyn KeyTransport>,
        notaries: Vec<String>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                pool,
                transport,
                notaries,
                clock,
                in_flight: Mutex::new(HashMap::new()),
                failures: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// The public key `server` signs with as `key_id`, valid until at least
    /// `minimum_valid_until_ts` (milliseconds since the Unix epoch).
    ///
    /// # Errors
    ///
    /// [`KeyRingError::RecentlyFailed`] while a failed fetch is remembered,
    /// [`KeyRingError::Fetch`] when the origin and every notary fail,
    /// [`KeyRingError::NotFound`] when the fetched keys lack a valid
    /// `key_id`, [`KeyRingError::Database`] when the cache fails.
    pub async fn get(
        &self,
        server: &str,
        key_id: &str,
        minimum_valid_until_ts: i64,
    ) -> Result<PublicKey, KeyRingError> {
        if let Some(key) = self
            .inner
            .cached(server, key_id, minimum_valid_until_ts)
            .await?
        {
            return Ok(key);
        }
        if self.inner.recently_failed(server) {
            return Err(KeyRingError::RecentlyFailed(server.to_owned()));
        }
        self.join_fetch(server, key_id, minimum_valid_until_ts)
            .await
            .map_err(KeyRingError::Fetch)?;
        let cached = self
            .inner
            .cached(server, key_id, minimum_valid_until_ts)
            .await?;
        cached.ok_or_else(|| {
            self.inner.note_failure(server);
            KeyRingError::NotFound {
                server: server.to_owned(),
                key_id: key_id.to_owned(),
            }
        })
    }

    /// The fetch for `server` under way, or a new one if there is none.
    fn join_fetch(&self, server: &str, key_id: &str, minimum_valid_until_ts: i64) -> SharedFetch {
        self.inner
            .in_flight()
            .entry(server.to_owned())
            .or_insert_with(|| {
                let inner = Arc::clone(&self.inner);
                let (name, key_id) = (server.to_owned(), key_id.to_owned());
                async move {
                    let outcome = inner.fetch(&name, &key_id, minimum_valid_until_ts).await;
                    drop(inner.in_flight().remove(&name));
                    outcome
                }
                .boxed()
                .shared()
            })
            .clone()
    }

    /// How many handles the fetch for `server` has, 0 when none is under way.
    #[cfg(test)]
    fn fetch_handles(&self, server: &str) -> usize {
        self.inner
            .in_flight()
            .get(server)
            .and_then(Shared::strong_count)
            .unwrap_or(0)
    }
}

impl Inner {
    /// The fetches under way; a panic cannot leave the map half-updated.
    fn in_flight(&self) -> MutexGuard<'_, HashMap<String, SharedFetch>> {
        self.in_flight
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The failure record; a panic cannot leave the map half-updated.
    fn failures(&self) -> MutexGuard<'_, HashMap<String, Instant>> {
        self.failures.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a fetch for `server` failed less than [`FAILURE_TTL`] ago.
    fn recently_failed(&self, server: &str) -> bool {
        let now = self.clock.now();
        self.failures()
            .get(server)
            .is_some_and(|retry_at| *retry_at > now)
    }

    /// Remembers that `server` could not be fetched, for [`FAILURE_TTL`].
    fn note_failure(&self, server: &str) {
        let now = self.clock.now();
        let mut failures = self.failures();
        failures.retain(|_, retry_at| *retry_at > now);
        if let Some(retry_at) = now.checked_add(FAILURE_TTL) {
            let _previous = failures.insert(server.to_owned(), retry_at);
        }
    }

    /// The cached key `key_id` of `server`, valid until `minimum_valid_until_ts`.
    async fn cached(
        &self,
        server: &str,
        key_id: &str,
        minimum_valid_until_ts: i64,
    ) -> Result<Option<PublicKey>, KeyRingError> {
        let stored =
            matrix_server_key::public_key(&self.pool, server, key_id, minimum_valid_until_ts)
                .await
                .map_err(|err| KeyRingError::Database(err.to_string()))?;
        stored
            .map(|text| {
                Base64::parse(&text).map_err(|err| {
                    KeyRingError::Database(format!("a cached key is unreadable: {err}"))
                })
            })
            .transpose()
    }

    /// Fetches the keys of `server` from its origin, else from the notaries, and caches them.
    async fn fetch(
        &self,
        server: &str,
        key_id: &str,
        minimum_valid_until_ts: i64,
    ) -> Result<(), String> {
        let Err(origin_failure) = self.fetch_origin(server).await else {
            return Ok(());
        };
        let mut reasons = vec![format!("origin: {origin_failure}")];
        for notary in self.notaries.iter().filter(|notary| *notary != server) {
            match self
                .fetch_notary(notary, server, key_id, minimum_valid_until_ts)
                .await
            {
                Ok(()) => return Ok(()),
                Err(reason) => reasons.push(format!("notary {notary}: {reason}")),
            }
        }
        self.note_failure(server);
        Err(reasons.join("; "))
    }

    /// `GET /_matrix/key/v2/server` of `server`, checked and cached.
    async fn fetch_origin(&self, server: &str) -> Result<(), String> {
        let document = self
            .transport
            .fetch_server_keys(server)
            .await
            .map_err(|err| format!("request failed: {err}"))?;
        let keys =
            parse_origin(server, &document).map_err(|err| format!("document refused: {err}"))?;
        self.store(server, &keys, &document).await
    }

    /// Asks `notary` for `server`'s `key_id`, caching each document that both verify.
    async fn fetch_notary(
        &self,
        notary: &str,
        server: &str,
        key_id: &str,
        minimum_valid_until_ts: i64,
    ) -> Result<(), String> {
        let answer = self
            .transport
            .query_notary(notary, server, key_id, minimum_valid_until_ts)
            .await
            .map_err(|err| format!("request failed: {err}"))?;
        let documents = answer
            .get("server_keys")
            .and_then(Value::as_array)
            .ok_or_else(|| "the answer has no server_keys list".to_owned())?;
        let mut any_accepted = false;
        let mut refusal = "the answer has no documents".to_owned();
        for document in documents {
            match self.accept_notarised(notary, server, document).await {
                Ok(()) => any_accepted = true,
                Err(reason) => refusal = reason,
            }
        }
        if any_accepted { Ok(()) } else { Err(refusal) }
    }

    /// Caches `document` of `server` if its origin and `notary` signatures verify.
    async fn accept_notarised(
        &self,
        notary: &str,
        server: &str,
        document: &Value,
    ) -> Result<(), String> {
        let keys =
            parse_origin(server, document).map_err(|err| format!("document refused: {err}"))?;
        let notary_keys = self.notary_keys(notary, document).await;
        if !verify_signature(document, notary, &notary_keys) {
            return Err(format!("the document is not signed by {notary}"));
        }
        self.store(server, &keys, document).await
    }

    /// The keys of `notary` that signed `document`, fetched from the notary itself.
    async fn notary_keys(&self, notary: &str, document: &Value) -> BTreeMap<String, Base64> {
        let key_ids: Vec<String> = document
            .get("signatures")
            .and_then(|all| all.get(notary))
            .and_then(Value::as_object)
            .map_or_default(|signed| signed.keys().cloned().collect());
        let mut keys = BTreeMap::new();
        for key_id in key_ids {
            if let Some(key) = self.direct_key(notary, &key_id).await {
                drop(keys.insert(key_id, key));
            }
        }
        keys
    }

    /// `server`'s key `key_id` from the cache, else from its origin: never a notary.
    async fn direct_key(&self, server: &str, key_id: &str) -> Option<PublicKey> {
        let now = now_ms();
        if let Ok(Some(key)) = self.cached(server, key_id, now).await {
            return Some(key);
        }
        self.fetch_origin(server).await.ok()?;
        self.cached(server, key_id, now).await.ok().flatten()
    }

    /// Caches every key of `keys`, which came in `document` from `server`.
    async fn store(
        &self,
        server: &str,
        keys: &KeyDocument,
        document: &Value,
    ) -> Result<(), String> {
        for key in &keys.keys {
            matrix_server_key::upsert(
                &self.pool,
                &NewServerKey {
                    server_name: server,
                    key_id: &key.key_id,
                    public_key: &key.public_key,
                    valid_until_ts: key.valid_until_ts,
                    key_json: document,
                },
            )
            .await
            .map_err(|err| format!("could not cache a key: {err}"))?;
        }
        Ok(())
    }
}
