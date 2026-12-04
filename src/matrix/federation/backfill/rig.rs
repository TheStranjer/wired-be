//! A remote room and the servers that serve its history, for the backfill tests.
//!
//! [`world`] builds a room the way a remote server grew it: the creator's
//! events, then a local user's join, then more messages, all persisted in a
//! database as their own server would have. [`World::forget`] then removes
//! the room's oldest events, which leaves this server in the position of one
//! that joined a remote room: it holds the recent events and not their prevs.
//! The mock servers answer `/backfill` and `/state` with what the test tells
//! them to, over plain HTTP on loopback; their names are the `127.0.0.1:<port>`
//! addresses the client dials, and a server's users are named after it, so the
//! room's servers are the mocks.

use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    extract::State,
    http::{StatusCode, Uri},
};
use futures::future::{BoxFuture, ready};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::{net::TcpListener, sync::Semaphore};
use url::form_urlencoded;

use super::Backfills;
use crate::{
    config::{Config, MatrixSigningKey},
    matrix::{
        events::{
            builder::{BuildRequest, Pdu, build_create_event, build_event},
            check::Verdict,
            clock::FixedEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        federation::{
            client::FederationClient,
            keyring::{KeyRing, KeyTransport, TransportError},
            transactions::FederationHandlers,
        },
        room_version::SupportedRoomVersion,
        signing_key::ServerSigningKey,
        state_handle::MatrixState,
        sync::notifier::MatrixNotifier,
    },
    models::matrix_server_key::{self, NewServerKey},
    state::AppState,
    test_db::{TestDb, test_db},
};

/// The room version of the test room.
const VERSION: SupportedRoomVersion = SupportedRoomVersion::V11;

/// How many messages the room's creator sends before the local user joins.
pub const BEFORE_JOIN: usize = 3;

/// How many messages the room's creator sends after the local user joined.
pub const AFTER_JOIN: usize = 3;

/// How many state events open the room: create, join, power levels, join rules.
const OPENING: usize = 4;

/// The instant every built event is stamped with.
const NOW: i64 = 1_700_000_000_123;

/// A valid-until time far in the future.
const FAR_FUTURE_MS: i64 = 4_000_000_000_000;

/// The clock events are built with.
const CLOCK: FixedEventClock = FixedEventClock(NOW);

/// The local user's nickname, as the `caller` fixture of the history tests makes it.
pub const LOCAL_NICKNAME: &str = "bob";

/// A canned answer: the path fragment it answers to, then its status and body.
type Answer = (String, StatusCode, Value);

/// A mock homeserver: canned answers by path fragment, and a record of the requests.
#[derive(Debug, Default)]
pub struct Mock {
    /// The answers in order; the first fragment found in a request wins.
    answers: Mutex<Vec<Answer>>,
    /// The path and query of every request, in order.
    seen: Mutex<Vec<String>>,
}

impl Mock {
    /// Answers requests whose path or query contain `fragment` with `body` and status 200.
    ///
    /// # Panics
    ///
    /// If the lock of the answers is poisoned.
    pub fn serve(&self, fragment: &str, body: Value) {
        self.answers
            .lock()
            .expect("lock")
            .push((fragment.to_owned(), StatusCode::OK, body));
    }

    /// Every request made so far, as its path and query.
    ///
    /// # Panics
    ///
    /// If the lock of the requests is poisoned.
    #[must_use]
    pub fn seen(&self) -> Vec<String> {
        self.seen.lock().expect("lock").clone()
    }

    /// How many requests were made.
    ///
    /// # Panics
    ///
    /// If the lock of the requests is poisoned.
    #[must_use]
    pub fn hits(&self) -> usize {
        self.seen().len()
    }
}

/// The mock's only handler: records the request and answers from the table.
async fn answer(State(mock): State<Arc<Mock>>, uri: Uri) -> (StatusCode, Json<Value>) {
    let target = uri.to_string();
    mock.seen.lock().expect("lock").push(target.clone());
    let found = mock
        .answers
        .lock()
        .expect("lock")
        .iter()
        .find(|entry| target.contains(entry.0.as_str()))
        .map(|entry| (entry.1, entry.2.clone()));
    found.map_or_else(
        || {
            (
                StatusCode::NOT_FOUND,
                Json(json!({"errcode": "M_NOT_FOUND", "error": "no such route"})),
            )
        },
        |(status, body)| (status, Json(body)),
    )
}

/// A mock homeserver on a free loopback port.
#[derive(Debug)]
pub struct Server {
    /// The server name: `127.0.0.1:<port>`.
    pub name: String,
    /// The mock answering at that address.
    pub mock: Arc<Mock>,
    /// The key the server signs its events with.
    pub key: Arc<ServerSigningKey>,
}

/// Starts a mock server and gives it a signing key made from `byte`.
async fn spawn(byte: u8) -> Server {
    let mock = Arc::new(Mock::default());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let name = listener.local_addr().expect("an address").to_string();
    let router = Router::new().fallback(answer).with_state(Arc::clone(&mock));
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, router).await {
            tracing::debug!("mock homeserver stopped: {err}");
        }
    }));
    let key = Arc::new(key_of(&name, byte));
    Server { name, mock, key }
}

/// A signing key of `server` named `a_key1`, from a seed of `byte`s.
fn key_of(server: &str, byte: u8) -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_key1".to_owned(),
        seed: [byte; 32],
    };
    ServerSigningKey::from_seed(server, &seed).expect("the seed is usable")
}

/// A key transport that reaches nobody.
#[derive(Debug)]
struct NoKeys;

impl KeyTransport for NoKeys {
    fn fetch_server_keys<'a>(
        &'a self,
        _server: &'a str,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(ready(Err(TransportError("no network in tests".to_owned()))))
    }

    fn query_notary<'a>(
        &'a self,
        _notary: &'a str,
        _origin: &'a str,
        _key_id: &'a str,
        _minimum_valid_until_ts: i64,
    ) -> BoxFuture<'a, Result<Value, TransportError>> {
        Box::pin(ready(Err(TransportError("no network in tests".to_owned()))))
    }
}

/// A state over `pool` that signs as `key`, sends over plain HTTP and knows no key it was not given.
fn state_signing_as(pool: &PgPool, key: Arc<ServerSigningKey>) -> AppState {
    let mut config = Config::for_tests();
    config.matrix.federation = true.into();
    let federation =
        FederationClient::for_tests(pool, Arc::clone(&key), &config.matrix).with_plain_http();
    let matrix = MatrixState {
        signing_key: key,
        federation,
        notifier: MatrixNotifier::new(pool),
        key_ring: KeyRing::new(pool.clone(), Arc::new(NoKeys), Vec::new()),
        state_res_permits: Semaphore::new(2),
        federation_permits: Semaphore::new(1),
        inbound: FederationHandlers::default(),
        acls: crate::matrix::federation::acl::ServerAcls::default(),
        backfills: Backfills::new(2),
        app_services: crate::matrix::appservice::AppServiceRegistry::default(),
    };
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..AppState::for_tests(pool.clone(), config)
    }
}

/// Persists `pdu` as a regular event and checks it was accepted.
async fn store(state: &AppState, pdu: &Pdu) {
    let outcome = persist_event(state, VERSION, pdu, PersistOptions::default())
        .await
        .expect("the event persists");
    assert!(
        matches!(
            outcome,
            PersistOutcome::Persisted {
                verdict: Verdict::Accepted,
                ..
            }
        ),
        "{} is accepted: {outcome:?}",
        pdu.event_id
    );
}

/// Builds the event `request` describes as `state`'s server would send it, and persists it.
async fn add(state: &AppState, request: &BuildRequest<'_>) -> Pdu {
    let pdu = build_event(state, &CLOCK, request)
        .await
        .expect("the event builds");
    store(state, &pdu).await;
    pdu
}

/// The event `kind` of `sender` in `room_id`, with `content`.
const fn request<'a>(
    room_id: &'a str,
    sender: &'a str,
    kind: &'a str,
    content: &'a Value,
) -> BuildRequest<'a> {
    BuildRequest {
        room_id,
        sender,
        event_type: kind,
        state_key: None,
        content,
        redacts: None,
    }
}

/// The membership event in which `user` joins.
async fn join(state: &AppState, room_id: &str, user: &str) -> Pdu {
    let content = json!({"membership": "join"});
    let mut event = request(room_id, user, "m.room.member", &content);
    event.state_key = Some(user);
    add(state, &event).await
}

/// A text message of `creator`, number `number`.
async fn say(state: &AppState, room_id: &str, creator: &str, number: usize) -> Pdu {
    let content = json!({"msgtype": "m.text", "body": format!("message {number}")});
    add(
        state,
        &request(room_id, creator, "m.room.message", &content),
    )
    .await
}

/// The power levels and the join rules of the room, sent by `creator`.
async fn rules(state: &AppState, room_id: &str, creator: &str) -> Vec<Pdu> {
    let power = json!({"users": { (creator): 100 }});
    let public = json!({"join_rule": "public"});
    let mut sent = Vec::new();
    for (kind, content) in [
        ("m.room.power_levels", &power),
        ("m.room.join_rules", &public),
    ] {
        let mut event = request(room_id, creator, kind, content);
        event.state_key = Some("");
        sent.push(add(state, &event).await);
    }
    sent
}

/// The JSON of `pdu`, as a federation answer carries it.
///
/// # Panics
///
/// Never: a PDU is always JSON.
#[must_use]
pub fn json_of(pdu: &Pdu) -> Value {
    serde_json::to_value(&pdu.json).expect("a PDU is JSON")
}

/// A remote room, its servers and the local server that holds part of it.
#[derive(Debug)]
pub struct World {
    /// Keeps the database slot leased.
    pub db: TestDb,
    /// The server under test, which signs as the configured server name.
    pub local: AppState,
    /// The mock servers; the first is the room's creator's.
    pub servers: Vec<Server>,
    /// The room.
    pub room_id: String,
    /// The creator's events, oldest first: four state events, then the messages.
    pub history: Vec<Pdu>,
    /// The local user's join event, sent between the messages.
    pub local_join: Pdu,
}

/// A room as the first of `servers` mock servers grew it, in the database the local server uses.
///
/// The first server's user creates the room and sends [`BEFORE_JOIN`]
/// messages; the local user joins; the second server, if there is one, gets a
/// member; the creator sends [`AFTER_JOIN`] more messages. Every server's key
/// is cached so its signatures verify.
///
/// # Panics
///
/// If the database, a port or an event of the room cannot be set up.
pub async fn world(servers: usize) -> World {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let mut mocks = Vec::new();
    for byte in 0..servers {
        let seed = u8::try_from(byte).expect("a few servers").saturating_add(7);
        mocks.push(spawn(seed).await);
    }
    for server in &mocks {
        matrix_server_key::upsert(
            &pool,
            &NewServerKey {
                server_name: &server.name,
                key_id: &server.key.key_id,
                public_key: &server.key.public_key_base64(),
                valid_until_ts: FAR_FUTURE_MS,
                key_json: &json!({}),
            },
        )
        .await
        .expect("the key is cached");
    }
    let first = mocks.first().expect("at least one server");
    let creator = format!("@alice:{}", first.name);
    let remote = state_signing_as(&pool, Arc::clone(&first.key));
    let local_name = Config::for_tests().matrix.server_name;
    let local = state_signing_as(&pool, Arc::new(key_of(&local_name, 3)));
    let local_user = format!("@{LOCAL_NICKNAME}:{}", local.config.matrix.server_name);
    let create = build_create_event(&first.key, &CLOCK, VERSION, &creator, &json!({}))
        .expect("the create event builds");
    let room_id = create.room_id.clone();
    sqlx::query("INSERT INTO matrix_rooms (room_id, room_version, creator) VALUES ($1, $2, $3)")
        .bind(&room_id)
        .bind(VERSION.as_str())
        .bind(&creator)
        .execute(&pool)
        .await
        .map(drop)
        .expect("the room inserts");
    store(&remote, &create).await;
    let mut history = vec![create, join(&remote, &room_id, &creator).await];
    history.extend(rules(&remote, &room_id, &creator).await);
    for number in 0..BEFORE_JOIN {
        history.push(say(&remote, &room_id, &creator, number).await);
    }
    let local_join = join(&remote, &room_id, &local_user).await;
    if let Some(second) = mocks.get(1) {
        let member = format!("@carol:{}", second.name);
        let _carol = join(&remote, &room_id, &member).await;
    }
    for number in BEFORE_JOIN..BEFORE_JOIN + AFTER_JOIN {
        history.push(say(&remote, &room_id, &creator, number).await);
    }
    World {
        db,
        local,
        servers: mocks,
        room_id,
        history,
        local_join,
    }
}

impl World {
    /// The events older than the local user's join: the state events and the first messages.
    #[must_use]
    pub fn oldest(&self) -> &[Pdu] {
        self.history
            .get(..OPENING + BEFORE_JOIN)
            .unwrap_or_default()
    }

    /// The creator sends `more` messages, then the local user joins again; returns that join.
    ///
    /// The messages are added to [`Self::history`].
    ///
    /// # Panics
    ///
    /// If an event cannot be built or persisted.
    pub async fn grow(&mut self, more: usize) -> Pdu {
        let first = self.servers.first().expect("at least one server");
        let creator = format!("@alice:{}", first.name);
        let remote = state_signing_as(self.db.pool(), Arc::clone(&first.key));
        let sent = BEFORE_JOIN + AFTER_JOIN;
        for number in sent..sent + more {
            let message = say(&remote, &self.room_id, &creator, number).await;
            self.history.push(message);
        }
        join(&remote, &self.room_id, &self.local_user()).await
    }

    /// The messages sent after the local user's first join.
    #[must_use]
    pub fn since_join(&self) -> &[Pdu] {
        self.history
            .get(OPENING + BEFORE_JOIN..)
            .unwrap_or_default()
    }

    /// Removes `events` from the database, as if this server had never held them.
    ///
    /// # Panics
    ///
    /// If a delete fails.
    pub async fn forget(&self, events: &[Pdu]) {
        self.run_on(
            events,
            &[
                "DELETE FROM matrix_events WHERE event_id = ANY($1)",
                "DELETE FROM matrix_event_edges WHERE event_id = ANY($1)",
                "DELETE FROM matrix_event_auth WHERE event_id = ANY($1)",
                "DELETE FROM matrix_event_state WHERE event_id = ANY($1)",
            ],
        )
        .await;
    }

    /// Turns `events` into outliers, as a remote join leaves the events it was sent.
    ///
    /// # Panics
    ///
    /// If a statement fails.
    pub async fn demote(&self, events: &[Pdu]) {
        self.run_on(
            events,
            &[
                "UPDATE matrix_events SET outlier = true WHERE event_id = ANY($1)",
                "DELETE FROM matrix_event_state WHERE event_id = ANY($1)",
            ],
        )
        .await;
    }

    /// Runs each of `statements` with the IDs of `events` as `$1`.
    async fn run_on(&self, events: &[Pdu], statements: &[&'static str]) {
        let ids: Vec<String> = events.iter().map(|pdu| pdu.event_id.clone()).collect();
        for &statement in statements {
            sqlx::query(statement)
                .bind(ids.as_slice())
                .execute(self.db.pool())
                .await
                .map(drop)
                .expect("the statement runs");
        }
    }

    /// Makes server number `server` answer `/backfill` with `pdus`, as it would: newest first.
    pub fn serve_backfill(&self, server: usize, pdus: &[Value]) {
        self.answer_backfill(server, "/backfill/", pdus);
    }

    /// As [`Self::serve_backfill`], but only when asked from the event `from`.
    pub fn serve_backfill_from(&self, server: usize, from: &str, pdus: &[Value]) {
        let encoded: String = form_urlencoded::byte_serialize(from.as_bytes()).collect();
        self.answer_backfill(server, &format!("v={encoded}"), pdus);
    }

    /// Makes server number `server` answer requests containing `fragment` with `pdus`.
    fn answer_backfill(&self, server: usize, fragment: &str, pdus: &[Value]) {
        let answer = json!({
            "origin": self.name_of(server),
            "origin_server_ts": NOW,
            "pdus": pdus,
        });
        self.mock_of(server).serve(fragment, answer);
    }

    /// Makes server number `server` answer `/state` with `pdus` as the state and no auth chain.
    pub fn serve_state(&self, server: usize, pdus: &[Value]) {
        let answer = json!({"pdus": pdus, "auth_chain": []});
        self.mock_of(server).serve("/state/", answer);
    }

    /// The whole of the creator's history as `/backfill` sends it: newest first.
    #[must_use]
    pub fn history_newest_first(&self) -> Vec<Value> {
        self.history.iter().rev().map(json_of).collect()
    }

    /// The name of server number `server`.
    ///
    /// # Panics
    ///
    /// If there is no such server.
    #[must_use]
    pub fn name_of(&self, server: usize) -> &str {
        &self.servers.get(server).expect("that server exists").name
    }

    /// The mock of server number `server`.
    ///
    /// # Panics
    ///
    /// If there is no such server.
    #[must_use]
    pub fn mock_of(&self, server: usize) -> &Mock {
        &self.servers.get(server).expect("that server exists").mock
    }

    /// The local server's Matrix components.
    ///
    /// # Panics
    ///
    /// Never: the local server always has Matrix state.
    #[must_use]
    pub fn matrix(&self) -> &MatrixState {
        self.local
            .matrix
            .as_deref()
            .expect("the local server has Matrix state")
    }

    /// The local user's Matrix ID.
    #[must_use]
    pub fn local_user(&self) -> String {
        format!("@{LOCAL_NICKNAME}:{}", self.local.config.matrix.server_name)
    }
}
