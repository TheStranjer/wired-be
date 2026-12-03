//! What the tests of the receiving handler share: a remote room and a mock homeserver.
//!
//! The room is `!room:remote.test`, made by `@alice:remote.test`, with a local
//! user and `@bob:remote.test` joined; the local server persisted all of it.
//! The mock speaks plain HTTP on loopback and answers what the origin of a
//! PDU would be asked: its server name is the origin the tests give the
//! handler.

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
use serde_json::{Value, json};
use tokio::net::TcpListener;
use url::form_urlencoded;

use crate::{
    config::Config,
    matrix::{
        events::{
            builder::Pdu,
            check::Verdict,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        federation::transactions::{
            pdu::{PduHandler as _, PduOutcome},
            receive::ReceivingPduHandler,
        },
        media::test_rig::{key_of, trust, with_matrix},
        room_version::{SupportedRoomVersion, event_id_for},
        signing::{self, to_canonical_object},
        signing_key::ServerSigningKey,
    },
    models::matrix_event::{self, MatrixEvent},
    state::AppState,
    test_db::{TestDb, test_db},
};

/// The room version of the test room.
pub(super) const VERSION: SupportedRoomVersion = SupportedRoomVersion::V11;
/// The server of the room's creator.
pub(super) const REMOTE: &str = "remote.test";
/// The test room.
pub(super) const ROOM: &str = "!room:remote.test";
/// The creator of the room, with power level 100.
pub(super) const ALICE: &str = "@alice:remote.test";
/// A member of the room from the remote server.
pub(super) const BOB: &str = "@bob:remote.test";
/// The type of a message.
pub(super) const MESSAGE: &str = "m.room.message";
/// The type of a membership event.
const MEMBER: &str = "m.room.member";
/// The `origin_server_ts` of the first event; later ones take their depth more.
const FIRST_TS: i64 = 1_700_000_000_000;

/// What the mock saw of one request.
#[derive(Clone, Debug)]
pub(super) struct Seen {
    /// The HTTP method.
    pub(super) method: String,
    /// The path and query.
    pub(super) uri: String,
    /// The JSON body, if there was one.
    pub(super) body: Option<Value>,
}

/// A mock homeserver: canned answers by path and query, and a record of the requests.
#[derive(Debug, Default)]
pub(super) struct Mock {
    /// The body to answer each path and query with, status 200; others get a 404.
    answers: Mutex<HashMap<String, Value>>,
    /// Every request, in order.
    seen: Mutex<Vec<Seen>>,
}

impl Mock {
    /// Answers `path_and_query` with `body` and status 200.
    fn serve(&self, path_and_query: &str, body: Value) {
        drop(
            self.answers
                .lock()
                .expect("lock")
                .insert(path_and_query.to_owned(), body),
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
    let key = uri
        .path_and_query()
        .map_or_else(|| uri.path().to_owned(), ToString::to_string);
    mock.seen.lock().expect("lock").push(Seen {
        method: method.to_string(),
        uri: key.clone(),
        body: serde_json::from_slice(&body).ok(),
    });
    let found = mock.answers.lock().expect("lock").get(&key).cloned();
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
async fn spawn(mock: &Arc<Mock>) -> String {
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

/// `segment` percent-encoded for a URL path or query value, as the fetcher does it.
fn enc(segment: &str) -> String {
    form_urlencoded::byte_serialize(segment.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

/// What an event is to say, before it is hashed and signed.
#[derive(Clone, Debug)]
pub(super) struct Spec {
    /// The sender.
    sender: String,
    /// The event type.
    kind: String,
    /// The state key; `None` for a non-state event.
    state_key: Option<String>,
    /// The content.
    content: Value,
    /// The events it follows; its depth is one more than the deepest.
    prevs: Vec<Pdu>,
    /// The events that authorise it.
    auths: Vec<Pdu>,
}

impl Spec {
    /// An event of `kind` by `sender`, with no prevs and no auth events yet.
    pub(super) fn new(sender: &str, kind: &str, state_key: Option<&str>, content: Value) -> Self {
        Self {
            sender: sender.to_owned(),
            kind: kind.to_owned(),
            state_key: state_key.map(str::to_owned),
            content,
            prevs: Vec::new(),
            auths: Vec::new(),
        }
    }

    /// This event following `prevs`.
    #[must_use]
    pub(super) fn after(mut self, prevs: &[&Pdu]) -> Self {
        self.prevs = prevs.iter().map(|pdu| (*pdu).clone()).collect();
        self
    }

    /// This event authorised by `auths`.
    #[must_use]
    pub(super) fn authorised_by(mut self, auths: &[&Pdu]) -> Self {
        self.auths = auths.iter().map(|pdu| (*pdu).clone()).collect();
        self
    }
}

/// The IDs of `pdus`.
fn ids(pdus: &[Pdu]) -> Vec<String> {
    pdus.iter().map(|pdu| pdu.event_id.clone()).collect()
}

/// The event of `spec`, hashed and signed by `key`, in [`ROOM`].
pub(super) fn event(key: &ServerSigningKey, spec: &Spec) -> Pdu {
    let depth = spec
        .prevs
        .iter()
        .map(|prev| prev.depth)
        .max()
        .map_or(1, |deepest| deepest.saturating_add(1));
    let mut json = json!({
        "room_id": ROOM,
        "sender": spec.sender,
        "type": spec.kind,
        "content": spec.content,
        "origin_server_ts": FIRST_TS.saturating_add(depth),
        "depth": depth,
        "prev_events": ids(&spec.prevs),
        "auth_events": ids(&spec.auths),
    });
    if let Some(state_key) = &spec.state_key {
        json["state_key"] = json!(state_key);
    }
    let mut object = to_canonical_object(&json).expect("the event is an object");
    signing::hash_and_sign_event(
        &key.server_name,
        &key.keypair,
        &mut object,
        &VERSION.room_version_id(),
    )
    .expect("the event signs");
    Pdu {
        event_id: event_id_for(&object, VERSION).expect("the event is named"),
        room_id: ROOM.to_owned(),
        version: VERSION,
        depth,
        prev_events: ids(&spec.prevs),
        auth_events: ids(&spec.auths),
        json: object,
    }
}

/// `pdu` as the JSON another server sends.
pub(super) fn raw(pdu: &Pdu) -> Value {
    serde_json::to_value(&pdu.json).expect("a PDU is JSON")
}

/// The content of a join.
fn join() -> Value {
    json!({"membership": "join"})
}

/// Inserts the row of the room `room_id`, which `ALICE` created.
pub(super) async fn insert_room(state: &AppState, room_id: &str) {
    sqlx::query("INSERT INTO matrix_rooms (room_id, room_version, creator) VALUES ($1, $2, $3)")
        .bind(room_id)
        .bind(VERSION.as_str())
        .bind(ALICE)
        .execute(&state.db)
        .await
        .map(drop)
        .expect("the room inserts");
}

/// Persists `pdu` as a regular event and checks it was accepted.
pub(super) async fn persist_accepted(state: &AppState, pdu: &Pdu) {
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
        "{} is accepted",
        pdu.event_id
    );
}

/// The events a room starts with, in the order they were sent.
#[derive(Clone, Debug)]
pub(super) struct Room {
    /// The create event.
    pub(super) create: Pdu,
    /// Alice's join.
    pub(super) alice_join: Pdu,
    /// The power levels, where Alice has 100.
    pub(super) levels: Pdu,
    /// The join rules: public.
    pub(super) rules: Pdu,
    /// The join of a user of the local server.
    pub(super) local_join: Pdu,
    /// Bob's join, the newest event: the room's one forward extremity.
    pub(super) bob_join: Pdu,
}

impl Room {
    /// The room's first events, signed by `remote` and, for the local user's join, by `local`.
    fn new(remote: &ServerSigningKey, local: &ServerSigningKey) -> Self {
        let create = event(
            remote,
            &Spec::new(
                ALICE,
                "m.room.create",
                Some(""),
                json!({"room_version": "11"}),
            ),
        );
        let alice_join = event(
            remote,
            &Spec::new(ALICE, MEMBER, Some(ALICE), join())
                .after(&[&create])
                .authorised_by(&[&create]),
        );
        let power = json!({"users": {ALICE: 100}});
        let levels = event(
            remote,
            &Spec::new(ALICE, "m.room.power_levels", Some(""), power)
                .after(&[&alice_join])
                .authorised_by(&[&create, &alice_join]),
        );
        let public = json!({"join_rule": "public"});
        let rules = event(
            remote,
            &Spec::new(ALICE, "m.room.join_rules", Some(""), public)
                .after(&[&levels])
                .authorised_by(&[&create, &levels, &alice_join]),
        );
        let local_user = format!("@local:{}", local.server_name);
        let local_join = event(
            local,
            &Spec::new(&local_user, MEMBER, Some(local_user.as_str()), join())
                .after(&[&rules])
                .authorised_by(&[&create, &levels, &rules]),
        );
        let bob_join = event(
            remote,
            &Spec::new(BOB, MEMBER, Some(BOB), join())
                .after(&[&local_join])
                .authorised_by(&[&create, &levels, &rules]),
        );
        Self {
            create,
            alice_join,
            levels,
            rules,
            local_join,
            bob_join,
        }
    }
}

/// The local server's room with a mock origin and the handler under test.
pub(super) struct Rig {
    /// The state under test: Matrix on, federating over plain HTTP, keys of both servers trusted.
    pub(super) state: AppState,
    /// The key of `remote.test`, which signs the events of the room.
    pub(super) remote: ServerSigningKey,
    /// The mock homeserver the handler fetches from.
    pub(super) mock: Arc<Mock>,
    /// The mock's server name, which is the origin the handler is told.
    pub(super) origin: String,
    /// The handler under test.
    pub(super) handler: ReceivingPduHandler,
    /// The room's first events, all persisted.
    pub(super) room: Room,
    /// The database slot, held for the test.
    _db: TestDb,
}

impl Rig {
    /// The room, persisted: create, Alice's join, power levels, join rules, a local join, Bob's join.
    pub(super) async fn new() -> Self {
        let db = test_db().await.expect("test database slot");
        let mut config = Config::for_tests();
        config.matrix.federation = true.into();
        let state = with_matrix(AppState::for_tests(db.pool().clone(), config), db.pool());
        let remote = key_of(REMOTE, 11);
        trust(db.pool(), &remote).await;
        let local = Arc::clone(&state.matrix.as_ref().expect("Matrix is on").signing_key);
        trust(db.pool(), &local).await;
        insert_room(&state, ROOM).await;
        let room = Room::new(&remote, &local);
        for pdu in [
            &room.create,
            &room.alice_join,
            &room.levels,
            &room.rules,
            &room.local_join,
            &room.bob_join,
        ] {
            persist_accepted(&state, pdu).await;
        }
        let mock = Arc::new(Mock::default());
        let origin = spawn(&mock).await;
        Self {
            state,
            remote,
            mock,
            origin,
            handler: ReceivingPduHandler::default(),
            room,
            _db: db,
        }
    }

    /// A message-like event by Alice of `kind`, following `prevs`.
    pub(super) fn alice(
        &self,
        kind: &str,
        state_key: Option<&str>,
        content: Value,
        prevs: &[&Pdu],
    ) -> Spec {
        let room = &self.room;
        Spec::new(ALICE, kind, state_key, content)
            .after(prevs)
            .authorised_by(&[&room.create, &room.levels, &room.alice_join])
    }

    /// Alice's message `body`, following `prevs`, signed by the remote server.
    pub(super) fn message(&self, body: &str, prevs: &[&Pdu]) -> Pdu {
        let content = json!({"msgtype": "m.text", "body": body});
        event(&self.remote, &self.alice(MESSAGE, None, content, prevs))
    }

    /// Bob's message `body`, following `prevs`, signed by the remote server.
    pub(super) fn bob_message(&self, body: &str, prevs: &[&Pdu]) -> Pdu {
        let content = json!({"msgtype": "m.text", "body": body});
        let room = &self.room;
        let spec = Spec::new(BOB, MESSAGE, None, content)
            .after(prevs)
            .authorised_by(&[&room.create, &room.levels, &room.bob_join]);
        event(&self.remote, &spec)
    }

    /// Hands `raw` to the handler as sent by the mock's server.
    pub(super) async fn handle_raw(&self, raw: &Value) -> Option<PduOutcome> {
        self.handler
            .handle_pdu(&self.state, &self.origin, raw)
            .await
    }

    /// Hands `pdu` to the handler as sent by the mock's server.
    pub(super) async fn handle(&self, pdu: &Pdu) -> PduOutcome {
        self.handle_raw(&raw(pdu))
            .await
            .expect("the PDU has an event ID")
    }

    /// The stored row of `event_id`.
    pub(super) async fn row(&self, event_id: &str) -> Option<MatrixEvent> {
        matrix_event::get(&self.state.db, event_id)
            .await
            .expect("the event reads")
    }

    /// The room's forward extremities, sorted.
    pub(super) async fn extremities(&self) -> Vec<String> {
        let mut ids = matrix_event::forward_extremities(&self.state.db, ROOM)
            .await
            .expect("the extremities read");
        ids.sort();
        ids
    }

    /// Makes the mock answer `get_missing_events` with `events`.
    pub(super) fn serve_missing(&self, events: &[&Pdu]) {
        let path = format!("/_matrix/federation/v1/get_missing_events/{}", enc(ROOM));
        let events: Vec<Value> = events.iter().map(|pdu| raw(pdu)).collect();
        self.mock.serve(&path, json!({ "events": events }));
    }

    /// Makes the mock answer `get_missing_events` with the raw JSON `events`.
    pub(super) fn serve_missing_raw(&self, events: &[Value]) {
        let path = format!("/_matrix/federation/v1/get_missing_events/{}", enc(ROOM));
        self.mock.serve(&path, json!({ "events": events }));
    }

    /// Makes the mock answer `state_ids` at `at` with the state `state` and chain `chain`.
    pub(super) fn serve_state_ids(&self, at: &Pdu, state: &[&Pdu], chain: &[&Pdu]) {
        let path = format!(
            "/_matrix/federation/v1/state_ids/{}?event_id={}",
            enc(ROOM),
            enc(&at.event_id)
        );
        self.mock.serve(
            &path,
            json!({"pdu_ids": ids_of(state), "auth_chain_ids": ids_of(chain)}),
        );
    }

    /// Makes the mock answer `state` at `at` with the state `state` and an empty chain.
    pub(super) fn serve_state(&self, at: &Pdu, state: &[&Pdu]) {
        let path = format!(
            "/_matrix/federation/v1/state/{}?event_id={}",
            enc(ROOM),
            enc(&at.event_id)
        );
        let pdus: Vec<Value> = state.iter().map(|pdu| raw(pdu)).collect();
        self.mock
            .serve(&path, json!({"pdus": pdus, "auth_chain": []}));
    }

    /// Makes the mock answer `/event/{id}` with `pdu`.
    pub(super) fn serve_event(&self, pdu: &Pdu) {
        let path = format!("/_matrix/federation/v1/event/{}", enc(&pdu.event_id));
        let body = json!({"origin": REMOTE, "origin_server_ts": 1, "pdus": [raw(pdu)]});
        self.mock.serve(&path, body);
    }

    /// Makes the mock answer `event_auth` of `of` with `chain`.
    pub(super) fn serve_auth(&self, of: &Pdu, chain: &[&Pdu]) {
        let path = format!(
            "/_matrix/federation/v1/event_auth/{}/{}",
            enc(ROOM),
            enc(&of.event_id)
        );
        let chain: Vec<Value> = chain.iter().map(|pdu| raw(pdu)).collect();
        self.mock.serve(&path, json!({ "auth_chain": chain }));
    }
}

/// The IDs of `pdus`, given as references.
fn ids_of(pdus: &[&Pdu]) -> Vec<String> {
    pdus.iter().map(|pdu| pdu.event_id.clone()).collect()
}
