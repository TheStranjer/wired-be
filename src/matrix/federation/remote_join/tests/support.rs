//! What the remote join tests share: a fake room, a mock resident server and a rig.
//!
//! The mock speaks plain HTTP on loopback and answers `make_join` and
//! `send_join` with what a test set; its server name is `127.0.0.1:<port>`,
//! which the resolver takes without DNS. The fake room is a room of the
//! server `remote.example` whose events are signed with that server's key;
//! the key is in the key cache, so the key ring never needs the network.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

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
            remote_join::RemoteJoin,
            transactions::FederationHandlers,
        },
        room_version::{SupportedRoomVersion, event_id_for},
        signing::{self, to_canonical_object},
        signing_key::ServerSigningKey,
        state_handle::MatrixState,
        sync::notifier::MatrixNotifier,
    },
    models::matrix_server_key::{self, NewServerKey},
    rate_limit::ManualClock,
    state::AppState,
    test_db::{TestDb, test_db},
};

/// The server that hosts the fake room and signs its events.
pub(in crate::matrix) const REMOTE: &str = "remote.example";
/// The fake room.
pub(in crate::matrix) const ROOM: &str = "!room:remote.example";
/// The room's founder.
pub(in crate::matrix) const ALICE: &str = "@alice:remote.example";
/// Another member of the room.
pub(in crate::matrix) const CAROL: &str = "@carol:remote.example";
/// The room version of the fake room.
pub(in crate::matrix) const VERSION: SupportedRoomVersion = SupportedRoomVersion::V11;
/// A `valid_until_ts` far in the future.
const FAR: i64 = 4_000_000_000_000;

/// A signing key of `server` named `a_key1`, from a seed of `byte`s.
pub(in crate::matrix) fn key_of(server: &str, byte: u8) -> ServerSigningKey {
    let seed = MatrixSigningKey {
        key_id: "a_key1".to_owned(),
        seed: [byte; 32],
    };
    ServerSigningKey::from_seed(server, &seed).expect("the seed is usable")
}

/// An event to build: the fields a test varies.
pub(in crate::matrix) struct Spec<'a> {
    /// The event type.
    pub(in crate::matrix) kind: &'a str,
    /// The state key.
    pub(in crate::matrix) state_key: &'a str,
    /// The sender.
    pub(in crate::matrix) sender: &'a str,
    /// The content.
    pub(in crate::matrix) content: Value,
    /// The depth; also the timestamp's offset.
    pub(in crate::matrix) depth: i64,
    /// The `prev_events`.
    pub(in crate::matrix) prev: &'a [String],
    /// The `auth_events`.
    pub(in crate::matrix) auth: &'a [String],
}

/// The event of `spec` hashed and signed by `key`, in a room of [`VERSION`].
pub(in crate::matrix) fn signed(spec: &Spec<'_>, key: &ServerSigningKey) -> Value {
    signed_in(VERSION, spec, key)
}

/// The event of `spec` hashed and signed by `key`, in a room of `version`.
pub(in crate::matrix) fn signed_in(
    version: SupportedRoomVersion,
    spec: &Spec<'_>,
    key: &ServerSigningKey,
) -> Value {
    let event = json!({
        "room_id": ROOM,
        "sender": spec.sender,
        "type": spec.kind,
        "state_key": spec.state_key,
        "content": spec.content,
        "origin_server_ts": 1_700_000_000_000_i64 + spec.depth,
        "depth": spec.depth,
        "prev_events": spec.prev,
        "auth_events": spec.auth,
    });
    let mut pdu = to_canonical_object(&event).expect("the event is an object");
    signing::hash_and_sign_event(
        &key.server_name,
        &key.keypair,
        &mut pdu,
        &version.room_version_id(),
    )
    .expect("the event signs");
    serde_json::to_value(pdu).expect("the event is JSON")
}

/// The ID `pdu` has in a room of [`VERSION`].
pub(in crate::matrix) fn id_of(pdu: &Value) -> String {
    id_in(VERSION, pdu)
}

/// The ID `pdu` has in a room of `version`.
pub(in crate::matrix) fn id_in(version: SupportedRoomVersion, pdu: &Value) -> String {
    let object = to_canonical_object(pdu).expect("the event is an object");
    event_id_for(&object, version).expect("the event is named")
}

/// The content of the room's power levels: the founder at 100, everyone else at the defaults.
fn levels_content() -> Value {
    json!({
        "users": {ALICE: 100},
        "users_default": 0,
        "events_default": 0,
        "state_default": 50,
        "ban": 50,
        "kick": 50,
        "invite": 0,
        "redact": 50,
        "events": {},
    })
}

/// A room of the remote server: create, founder's join, power levels, join rules.
pub(in crate::matrix) struct FakeRoom {
    /// The key the remote server signs with.
    pub(in crate::matrix) key: ServerSigningKey,
    /// The create event.
    pub(in crate::matrix) create: Value,
    /// The founder's join.
    pub(in crate::matrix) founder: Value,
    /// The power levels.
    pub(in crate::matrix) levels: Value,
    /// The join rules (public).
    pub(in crate::matrix) rules: Value,
}

impl FakeRoom {
    /// A public room, signed by the remote server's real key.
    pub(in crate::matrix) fn new() -> Self {
        Self::with_join_rule("public")
    }

    /// A room whose join rule is `rule`, signed by the remote server's real key.
    pub(in crate::matrix) fn with_join_rule(rule: &str) -> Self {
        let key = key_of(REMOTE, 7);
        let create = signed(
            &Spec {
                kind: "m.room.create",
                state_key: "",
                sender: ALICE,
                content: json!({"room_version": "11"}),
                depth: 1,
                prev: &[],
                auth: &[],
            },
            &key,
        );
        let create_id = id_of(&create);
        let founder = signed(
            &Spec {
                kind: "m.room.member",
                state_key: ALICE,
                sender: ALICE,
                content: json!({"membership": "join"}),
                depth: 2,
                prev: std::slice::from_ref(&create_id),
                auth: std::slice::from_ref(&create_id),
            },
            &key,
        );
        let founder_id = id_of(&founder);
        let levels = signed(
            &Spec {
                kind: "m.room.power_levels",
                state_key: "",
                sender: ALICE,
                content: levels_content(),
                depth: 3,
                prev: std::slice::from_ref(&founder_id),
                auth: &[create_id.clone(), founder_id.clone()],
            },
            &key,
        );
        let levels_id = id_of(&levels);
        let rules = signed(
            &Spec {
                kind: "m.room.join_rules",
                state_key: "",
                sender: ALICE,
                content: json!({"join_rule": rule}),
                depth: 4,
                prev: std::slice::from_ref(&levels_id),
                auth: &[create_id, levels_id.clone(), founder_id],
            },
            &key,
        );
        Self {
            key,
            create,
            founder,
            levels,
            rules,
        }
    }

    /// The IDs a join by a new member names as its `auth_events`.
    pub(in crate::matrix) fn join_auth(&self) -> Vec<String> {
        vec![id_of(&self.create), id_of(&self.levels), id_of(&self.rules)]
    }

    /// A join by `user` that is signed by `key`, as a member of this room.
    pub(in crate::matrix) fn member(&self, user: &str, key: &ServerSigningKey) -> Value {
        signed(
            &Spec {
                kind: "m.room.member",
                state_key: user,
                sender: user,
                content: json!({"membership": "join"}),
                depth: 5,
                prev: &[id_of(&self.rules)],
                auth: &self.join_auth(),
            },
            key,
        )
    }

    /// A topic event signed by `key`.
    pub(in crate::matrix) fn topic(&self, key: &ServerSigningKey) -> Value {
        signed(
            &Spec {
                kind: "m.room.topic",
                state_key: "",
                sender: ALICE,
                content: json!({"topic": "hello"}),
                depth: 5,
                prev: &[id_of(&self.rules)],
                auth: &[
                    id_of(&self.create),
                    id_of(&self.levels),
                    id_of(&self.founder),
                ],
            },
            key,
        )
    }

    /// The events of the room's state before a join.
    pub(in crate::matrix) fn state(&self) -> Vec<Value> {
        vec![
            self.create.clone(),
            self.founder.clone(),
            self.levels.clone(),
            self.rules.clone(),
        ]
    }

    /// The auth chain of that state: the events other events name.
    pub(in crate::matrix) fn chain(&self) -> Vec<Value> {
        vec![
            self.create.clone(),
            self.founder.clone(),
            self.levels.clone(),
        ]
    }

    /// What `make_join` answers a join by `user` with.
    pub(in crate::matrix) fn template(&self, user: &str) -> Value {
        json!({
            "room_version": "11",
            "event": {
                "room_id": ROOM,
                "type": "m.room.member",
                "state_key": user,
                "sender": user,
                "origin": REMOTE,
                "origin_server_ts": 1_700_000_000_000_i64,
                "content": {"membership": "join"},
                "depth": 5,
                "prev_events": [id_of(&self.rules)],
                "auth_events": self.join_auth(),
            },
        })
    }

    /// What `send_join` answers with, holding `state` and `chain`.
    pub(in crate::matrix) fn answer(state: &[Value], chain: &[Value]) -> Value {
        json!({
            "origin": REMOTE,
            "state": state,
            "auth_chain": chain,
            "members_omitted": false,
        })
    }

    /// What `send_join` answers with when it leaves the members out, naming `servers` as in the room.
    pub(in crate::matrix) fn partial_answer(&self, servers: &[&str]) -> Value {
        json!({
            "origin": REMOTE,
            "state": self.state(),
            "auth_chain": self.chain(),
            "members_omitted": true,
            "servers_in_room": servers,
        })
    }

    /// The joined member number `index` of the room, signed by the remote server.
    pub(in crate::matrix) fn numbered_member(&self, index: usize) -> Value {
        self.member(&format!("@member{index}:{REMOTE}"), &self.key)
    }

    /// What `send_join` answers with when nothing is wrong.
    pub(in crate::matrix) fn good_answer(&self) -> Value {
        Self::answer(&self.state(), &self.chain())
    }
}

/// One request the mock received.
#[derive(Clone, Debug)]
pub(in crate::matrix) struct Seen {
    /// The HTTP method.
    pub(in crate::matrix) method: String,
    /// The path and query.
    pub(in crate::matrix) uri: String,
    /// The JSON body, if there was one.
    pub(in crate::matrix) body: Option<Value>,
}

/// A canned answer: the status and the JSON body.
type Canned = (u16, Value);

/// A mock resident server: canned answers for the two join endpoints, and a log.
#[derive(Debug)]
pub(in crate::matrix) struct Mock {
    /// Its server name: `127.0.0.1:<port>`.
    pub(in crate::matrix) destination: String,
    /// The status and body of `make_join`.
    make_join: Mutex<(u16, Value)>,
    /// The status and body of `send_join`.
    send_join: Mutex<(u16, Value)>,
    /// The status and body of the alias directory query.
    directory: Mutex<(u16, Value)>,
    /// The status and body of the space hierarchy query.
    hierarchy: Mutex<(u16, Value)>,
    /// Answers for the paths that contain a text: the first match wins.
    paths: Mutex<Vec<(String, Canned)>>,
    /// Whether `send_join` also answers with the event it was sent, as `event`.
    echo_event: AtomicBool,
    /// Every request, in order.
    log: Mutex<Vec<Seen>>,
}

impl Mock {
    /// Answers `make_join` with `status` and `body` from now on.
    pub(in crate::matrix) fn answer_make_join(&self, status: u16, body: Value) {
        *self.make_join.lock().expect("the answer lock") = (status, body);
    }

    /// Answers `send_join` with `status` and `body` from now on.
    pub(in crate::matrix) fn answer_send_join(&self, status: u16, body: Value) {
        *self.send_join.lock().expect("the answer lock") = (status, body);
    }

    /// Answers the alias directory query with `status` and `body` from now on.
    pub(in crate::matrix) fn answer_directory(&self, status: u16, body: Value) {
        *self.directory.lock().expect("the answer lock") = (status, body);
    }

    /// Answers the space hierarchy query with `status` and `body` from now on.
    pub(in crate::matrix) fn answer_hierarchy(&self, status: u16, body: Value) {
        *self.hierarchy.lock().expect("the answer lock") = (status, body);
    }

    /// Answers every request whose path contains `part` with `status` and `body`.
    ///
    /// Such answers come before the join endpoints'.
    pub(in crate::matrix) fn answer_path(&self, part: &str, status: u16, body: Value) {
        self.paths
            .lock()
            .expect("the answer lock")
            .push((part.to_owned(), (status, body)));
    }

    /// Makes `send_join` send the event it received back as `event`.
    pub(in crate::matrix) fn echo_the_join(&self) {
        self.echo_event.store(true, Ordering::SeqCst);
    }

    /// Every request received so far.
    pub(in crate::matrix) fn seen(&self) -> Vec<Seen> {
        self.log.lock().expect("the log lock").clone()
    }

    /// The requests whose path contains `part`.
    pub(in crate::matrix) fn seen_with(&self, part: &str) -> Vec<Seen> {
        self.seen()
            .into_iter()
            .filter(|request| request.uri.contains(part))
            .collect()
    }
}

/// The answer for `path` from the join endpoints' table.
fn join_answer(mock: &Mock, path: &str) -> Canned {
    if path.contains("/make_join/") {
        mock.make_join.lock().expect("the answer lock").clone()
    } else if path.contains("/send_join/") {
        mock.send_join.lock().expect("the answer lock").clone()
    } else if path.contains("/query/directory") {
        mock.directory.lock().expect("the answer lock").clone()
    } else if path.contains("/hierarchy/") {
        mock.hierarchy.lock().expect("the answer lock").clone()
    } else {
        (
            404,
            json!({"errcode": "M_UNRECOGNIZED", "error": "no such route"}),
        )
    }
}

/// Records the request and answers from the table.
async fn answer(
    State(mock): State<Arc<Mock>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> (StatusCode, Json<Value>) {
    let sent: Option<Value> = serde_json::from_slice(&body).ok();
    mock.log.lock().expect("the log lock").push(Seen {
        method: method.to_string(),
        uri: uri.to_string(),
        body: sent.clone(),
    });
    let path = uri.path();
    let extra = mock
        .paths
        .lock()
        .expect("the answer lock")
        .iter()
        .find(|(part, _)| path.contains(part.as_str()))
        .map(|(_, answer)| answer.clone());
    let (status, mut value) = extra.unwrap_or_else(|| join_answer(&mock, path));
    if status == 200
        && path.contains("/send_join/")
        && mock.echo_event.load(Ordering::SeqCst)
        && let Some(event) = sent
        && let Some(object) = value.as_object_mut()
    {
        drop(object.insert("event".to_owned(), event));
    }
    (
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR),
        Json(value),
    )
}

/// Starts a mock that answers every join endpoint `404 M_NOT_FOUND` until a test says otherwise.
pub(in crate::matrix) async fn start_mock() -> Arc<Mock> {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let destination = listener.local_addr().expect("an address").to_string();
    let nothing = (
        404,
        json!({"errcode": "M_NOT_FOUND", "error": "not in this room"}),
    );
    let mock = Arc::new(Mock {
        destination,
        make_join: Mutex::new(nothing.clone()),
        send_join: Mutex::new(nothing.clone()),
        directory: Mutex::new(nothing.clone()),
        hierarchy: Mutex::new(nothing),
        paths: Mutex::new(Vec::new()),
        echo_event: AtomicBool::new(false),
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

/// An app state that federates with mocks, and the room they serve.
pub(in crate::matrix) struct Rig {
    /// The database slot, held for the test.
    pub(in crate::matrix) db: TestDb,
    /// The state, with Matrix loaded and federation on.
    pub(in crate::matrix) state: AppState,
    /// The room the mocks serve.
    pub(in crate::matrix) room: FakeRoom,
    /// The clock the federation client reads, which a test moves by hand.
    pub(in crate::matrix) clock: Arc<ManualClock>,
}

impl Rig {
    /// The local user who joins.
    pub(in crate::matrix) fn user(&self) -> String {
        format!("@bob:{}", self.state.config.matrix.server_name)
    }

    /// The Matrix state.
    pub(in crate::matrix) fn matrix(&self) -> &MatrixState {
        self.state.matrix.as_deref().expect("Matrix is loaded")
    }

    /// The local user's wish to join the room through `via`.
    pub(in crate::matrix) fn wish(&self, via: &[&String]) -> RemoteJoin {
        RemoteJoin {
            user_id: self.user(),
            room_id: ROOM.to_owned(),
            via: via.iter().copied().cloned().collect(),
            alias_server: None,
            named_by_client: false,
            content: serde_json::from_value(json!({
                "membership": "join",
                "displayname": "Bob",
            }))
            .expect("an object"),
        }
    }

    /// A mock that serves the room: the template for the local user and `answer`.
    pub(in crate::matrix) async fn serving(&self, answer: Value) -> Arc<Mock> {
        let mock = start_mock().await;
        mock.answer_make_join(200, self.room.template(&self.user()));
        mock.answer_send_join(200, answer);
        mock
    }
}

/// A rig over a fresh database slot, with the default configuration.
pub(in crate::matrix) async fn rig() -> Rig {
    rig_with(|_config| {}).await
}

/// A rig whose configuration `edit` changes first.
pub(in crate::matrix) async fn rig_with<F: FnOnce(&mut Config)>(edit: F) -> Rig {
    let db = test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.matrix.federation = true.into();
    edit(&mut config);
    let seed = MatrixSigningKey {
        key_id: "a_loc1".to_owned(),
        seed: [4_u8; 32],
    };
    let key = Arc::new(
        ServerSigningKey::from_seed(&config.matrix.server_name, &seed).expect("a usable seed"),
    );
    let clock = Arc::new(ManualClock::new());
    let federation = FederationClient::for_tests_over_http(
        db.pool(),
        Arc::clone(&key),
        &config.matrix,
        Arc::<ManualClock>::clone(&clock),
    );
    let room = FakeRoom::new();
    matrix_server_key::upsert(
        db.pool(),
        &NewServerKey {
            server_name: REMOTE,
            key_id: &room.key.key_id,
            public_key: &room.key.public_key_base64(),
            valid_until_ts: FAR,
            key_json: &json!({}),
        },
    )
    .await
    .expect("the remote key is cached");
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
        room,
        clock,
    }
}
