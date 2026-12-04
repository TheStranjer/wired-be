//! Tests of the sender against mock homeservers on loopback.
//!
//! A [`Mock`] speaks plain HTTP and records the transactions it receives;
//! names are IP literals with a port, which the resolver takes without DNS.
//! The client's clock is a [`ManualClock`], so back-off and EDU expiry never
//! wait.

mod catch_up;
mod handler;
mod queueing;
mod retry;
mod sending;
mod shutdown;
mod wake;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::StatusCode,
    routing::put,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{
    net::TcpListener,
    sync::{Semaphore, mpsc},
};

use super::Sender;
use crate::{
    config::{Config, MatrixConfig, MatrixSigningKey},
    matrix::{federation::client::FederationClient, signing_key::ServerSigningKey},
    rate_limit::ManualClock,
    test_db::{TestDb, test_db},
};

/// One transaction a mock received.
#[derive(Clone, Debug)]
struct Received {
    /// The transaction ID from the path.
    txn_id: String,
    /// The JSON body.
    body: Value,
}

impl Received {
    /// How many items the body's `key` array holds.
    fn count(&self, key: &str) -> usize {
        self.body[key].as_array().map_or(0, Vec::len)
    }

    /// The event IDs of the PDUs, in order.
    fn event_ids(&self) -> Vec<String> {
        self.body["pdus"].as_array().map_or_default(|pdus| {
            pdus.iter()
                .filter_map(|pdu| pdu["event_id"].as_str().map(str::to_owned))
                .collect()
        })
    }

    /// The numbers [`edu`] put in the EDUs, in order.
    fn edu_numbers(&self) -> Vec<i64> {
        self.body["edus"].as_array().map_or_default(|items| {
            items
                .iter()
                .filter_map(|item| item["content"]["n"].as_i64())
                .collect()
        })
    }
}

/// A gate that holds a mock's requests until a test lets them go, and counts how many are held.
#[derive(Debug)]
struct Gate {
    /// How many requests are being held now.
    in_flight: AtomicUsize,
    /// The most requests held at once.
    max_in_flight: AtomicUsize,
    /// A permit per request to let go.
    release: Semaphore,
    /// Told the transaction ID of each request as it arrives.
    arrivals: mpsc::UnboundedSender<String>,
}

impl Gate {
    /// A gate that tells `arrivals` of each request, and lets none go.
    fn new(arrivals: mpsc::UnboundedSender<String>) -> Self {
        Self {
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
            release: Semaphore::new(0),
            arrivals,
        }
    }

    /// Holds the request `txn_id` until a permit is released.
    async fn pass(&self, txn_id: &str) {
        let held = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        let _peak = self.max_in_flight.fetch_max(held, Ordering::SeqCst);
        let _told = self.arrivals.send(txn_id.to_owned());
        if let Ok(permit) = self.release.acquire().await {
            permit.forget();
        }
        let _left = self.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}

/// What a mock serves and keeps.
#[derive(Debug)]
struct MockState {
    /// Every transaction received, oldest first.
    received: Mutex<Vec<Received>>,
    /// The status to answer with.
    status: AtomicU16,
    /// How many of the next requests are answered 500, whatever the status.
    fail_next: AtomicUsize,
    /// The body to answer with.
    answer: Mutex<Value>,
    /// Holds each request, if set.
    gate: Option<Arc<Gate>>,
}

/// `PUT /_matrix/federation/v1/send/{txn_id}` of a mock.
async fn put_send(
    State(mock): State<Arc<MockState>>,
    Path(txn_id): Path<String>,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    mock.received.lock().expect("the log").push(Received {
        txn_id: txn_id.clone(),
        body,
    });
    let failing = mock
        .fail_next
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
            left.checked_sub(1)
        })
        .is_ok();
    if failing {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"errcode": "M_UNKNOWN", "error": "restarting"})),
        );
    }
    if let Some(gate) = &mock.gate {
        gate.pass(&txn_id).await;
    }
    let status = StatusCode::from_u16(mock.status.load(Ordering::SeqCst))
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    let answer = mock.answer.lock().expect("the answer").clone();
    (status, Json(answer))
}

/// A mock homeserver that accepts transactions.
struct Mock {
    /// Its server name: `127.0.0.1:<port>`.
    destination: String,
    /// What it serves and keeps.
    state: Arc<MockState>,
}

impl Mock {
    /// Starts a mock, holding its requests at `gate` if given.
    async fn start(gate: Option<Arc<Gate>>) -> Self {
        let state = Arc::new(MockState {
            received: Mutex::new(Vec::new()),
            status: AtomicU16::new(200),
            fail_next: AtomicUsize::new(0),
            answer: Mutex::new(json!({"pdus": {}})),
            gate,
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
        let destination = listener.local_addr().expect("a local address").to_string();
        let app = Router::new()
            .route("/_matrix/federation/v1/send/{txn_id}", put(put_send))
            .with_state(Arc::clone(&state));
        drop(tokio::spawn(async move {
            if let Err(err) = axum::serve(listener, app).await {
                tracing::debug!("mock homeserver stopped: {err}");
            }
        }));
        Self { destination, state }
    }

    /// The transactions received so far.
    fn received(&self) -> Vec<Received> {
        self.state.received.lock().expect("the log").clone()
    }

    /// Answers the next `count` requests with a 500, then as before.
    fn fail_next(&self, count: usize) {
        self.state.fail_next.store(count, Ordering::SeqCst);
    }

    /// Answers with `status` and the Matrix error body of a failure from now on.
    fn fail_with(&self, status: u16) {
        self.state.status.store(status, Ordering::SeqCst);
        *self.state.answer.lock().expect("the answer") =
            json!({"errcode": "M_UNKNOWN", "error": "no"});
    }

    /// Answers with 200 and `answer` from now on.
    fn succeed_with(&self, answer: Value) {
        self.state.status.store(200, Ordering::SeqCst);
        *self.state.answer.lock().expect("the answer") = answer;
    }
}

/// A server key for `server`.
fn key_for(server: &str) -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_snd1".to_owned(),
        seed: [5_u8; 32],
    };
    ServerSigningKey::from_seed(server, &seed).expect("the seed makes a key")
}

/// A sender's world: a client, a mock, a clock and a database.
struct Rig {
    /// The database slot, held for the test.
    db: TestDb,
    /// The client the sender sends through.
    client: FederationClient,
    /// The permits the sender takes.
    permits: Semaphore,
    /// The client's clock.
    clock: Arc<ManualClock>,
    /// A mock homeserver.
    mock: Mock,
}

impl Rig {
    /// The sender under test.
    fn sender(&self) -> Sender<'_> {
        Sender::new(self.db.pool(), &self.client, &self.permits)
    }

    /// The database pool.
    fn pool(&self) -> &PgPool {
        self.db.pool()
    }

    /// How many rows wait in the queue of `destination`.
    async fn queued(&self, destination: &str) -> i64 {
        crate::models::matrix_federation_outbox::count(self.pool(), destination)
            .await
            .expect("the count")
    }
}

/// A rig with federation on and permits for a thousand destinations.
async fn rig() -> Rig {
    rig_with(1_000, |_| ()).await
}

/// A rig with `permits` permits, its Matrix config adjusted by `tweak` (federation on before).
async fn rig_with<F>(permits: usize, tweak: F) -> Rig
where
    F: FnOnce(&mut MatrixConfig),
{
    build_rig(permits, 0, tweak).await
}

/// A rig whose client tries a failed send again `retries` times, without pausing.
async fn rig_retrying(retries: usize) -> Rig {
    build_rig(1_000, retries, |_| ()).await
}

/// A rig with `permits` permits, `retries` instant retries, and its config adjusted by `tweak`.
async fn build_rig<F>(permits: usize, retries: usize, tweak: F) -> Rig
where
    F: FnOnce(&mut MatrixConfig),
{
    let db = test_db().await.expect("test database slot");
    let mut config = Config::for_tests().matrix;
    config.federation = true.into();
    tweak(&mut config);
    let clock = Arc::new(ManualClock::new());
    let client = FederationClient::for_tests_over_http(
        db.pool(),
        Arc::new(key_for(&config.server_name)),
        &config,
        Arc::<ManualClock>::clone(&clock),
    )
    .with_send_retry_delays(&[Duration::ZERO].repeat(retries));
    Rig {
        db,
        client,
        permits: Semaphore::new(permits),
        clock,
        mock: Mock::start(None).await,
    }
}

/// The event ID of event number `n`.
fn event_id(n: i32) -> String {
    format!("$e{n}:x.test")
}

/// Stores events number 1 to `count`, with the IDs [`event_id`] makes.
async fn store_events(pool: &PgPool, count: i32) {
    sqlx::query(
        "INSERT INTO matrix_events
             (event_id, room_id, \"type\", sender, origin_server_ts, depth,
              topological_ordering, json)
         SELECT '$e' || n::text || ':x.test', '!r:x.test', 'm.room.message', '@a:x.test', n, n, n,
                jsonb_build_object('event_id', '$e' || n::text || ':x.test', 'type', 'm.room.message')
           FROM generate_series(1, $1::int) AS n",
    )
    .bind(count)
    .execute(pool)
    .await
    .map(drop)
    .expect("the events are stored");
}

/// An EDU numbered `n`.
fn edu(n: i32) -> Value {
    json!({"edu_type": "m.typing", "content": {"n": n}})
}
