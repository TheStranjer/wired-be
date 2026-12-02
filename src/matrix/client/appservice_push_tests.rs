//! Pushing to an application service: requests through the client router, and a
//! mock service on loopback that records the transactions it is sent.

mod e2ee;
mod ephemeral;

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    extract::{Path, State},
    http::{HeaderMap, StatusCode, header::AUTHORIZATION},
    routing::put,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::net::TcpListener;

use super::test_accounts::{Signed, call, quiet_state, user};
use crate::{
    jobs::{AttemptInfo, JobError},
    matrix::{
        appservice::{
            AppServiceRegistry,
            push::{Subject, event_committed, invite_received},
            send::{self, Outcome},
        },
        events::builder::Pdu,
        room_version::SupportedRoomVersion,
        signing,
    },
    models::matrix_appservice_outbox as outbox,
    state::AppState,
    test_db::{TestDb, test_db},
};

/// The `Authorization` header of the registered service.
const SERVICE: &str = "Bearer bridge-as-secret";
/// The ID of the registered service.
const ID: &str = "bridge";

/// One transaction the mock received.
#[derive(Clone, Debug)]
struct Received {
    /// The transaction ID from the path.
    txn_id: String,
    /// The `Authorization` header.
    authorization: String,
    /// The JSON body.
    body: Value,
}

impl Received {
    /// The events of the body.
    fn events(&self) -> Vec<Value> {
        self.body["events"].as_array().cloned().unwrap_or_default()
    }

    /// The event IDs of the body, in order.
    fn event_ids(&self) -> Vec<String> {
        self.events()
            .iter()
            .filter_map(|event| event["event_id"].as_str().map(str::to_owned))
            .collect()
    }
}

/// What the mock keeps and answers.
#[derive(Debug)]
struct MockState {
    /// Every transaction received, oldest first.
    received: Mutex<Vec<Received>>,
    /// The status to answer with.
    status: AtomicU16,
}

/// `PUT /_matrix/app/v1/transactions/{txn_id}` of the mock.
async fn put_transaction(
    State(mock): State<Arc<MockState>>,
    Path(txn_id): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let authorization = headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    mock.received.lock().expect("the log").push(Received {
        txn_id,
        authorization,
        body,
    });
    let status = StatusCode::from_u16(mock.status.load(Ordering::SeqCst))
        .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, Json(json!({})))
}

/// A server with one application service, its mock, and a local user.
struct Rig {
    /// Keeps the database slot leased.
    db: TestDb,
    /// The server.
    state: AppState,
    /// What the mock received and answers.
    mock: Arc<MockState>,
    /// A user outside every namespace.
    alice: Signed,
    /// The ID of a registered user of the service's namespace.
    bob: String,
}

/// Starts a mock service and returns its URL and state.
async fn start_mock() -> (String, Arc<MockState>) {
    let mock = Arc::new(MockState {
        received: Mutex::new(Vec::new()),
        status: AtomicU16::new(200),
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let url = format!("http://{}", listener.local_addr().expect("an address"));
    let app = Router::new()
        .route(
            "/_matrix/app/v1/transactions/{txn_id}",
            put(put_transaction),
        )
        .with_state(Arc::clone(&mock));
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("mock application service stopped: {err}");
        }
    }));
    (url, mock)
}

/// A rig whose registration has `(receive_ephemeral, push_ephemeral)`.
async fn rig(flags: (bool, bool)) -> Rig {
    rig_with(&json!({
        "receive_ephemeral": flags.0,
        "de.sorunome.msc2409.push_ephemeral": flags.1,
    }))
    .await
}

/// A rig whose registration also has the fields of `extra`.
async fn rig_with(extra: &Value) -> Rig {
    let db = test_db().await.expect("test database slot");
    let (url, mock) = start_mock().await;
    let mut registration = json!({
        "id": ID,
        "url": url,
        "as_token": "bridge-as-secret",
        "hs_token": "bridge-hs-secret",
        "sender_localpart": "bridgebot",
        "namespaces": {
            "users": [{"exclusive": true, "regex": "@_bridge_.*:.*"}],
            "aliases": [{"exclusive": false, "regex": "#_bridge_.*:.*"}],
        },
    });
    let fields = registration.as_object_mut().expect("an object");
    fields.extend(extra.as_object().cloned().expect("an object"));
    let mut state = quiet_state(db.pool());
    let dir = TempDir::new().expect("a directory");
    let path = dir.path().join("bridge.yaml");
    std::fs::write(&path, registration.to_string()).expect("the file writes");
    let registry = AppServiceRegistry::load(&[path], &state.config.matrix.server_name)
        .await
        .expect("the registration loads");
    let matrix = state.matrix.as_mut().and_then(Arc::get_mut);
    matrix.expect("the only handle").app_services = registry;
    let alice = user(db.pool(), &state, "alice").await;
    let body = json!({
        "type": "m.login.application_service",
        "username": "_bridge_bob",
        "inhibit_login": true,
    });
    let (status, answer) = call(&state, "POST", "/v3/register", SERVICE, &body).await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    let bob = format!("@_bridge_bob:{}", state.config.matrix.server_name);
    Rig {
        db,
        state,
        mock,
        alice,
        bob,
    }
}

impl Rig {
    /// Makes a request that must succeed.
    async fn ok(&self, method: &str, path: &str, bearer: &str, body: &Value) -> Value {
        let (status, answer) = call(&self.state, method, path, bearer, body).await;
        assert_eq!(status, StatusCode::OK, "{path}: {answer}");
        answer
    }

    /// A room of alice's made with `body`.
    async fn create_room(&self, body: &Value) -> String {
        let created = self
            .ok("POST", "/v3/createRoom", &self.alice.bearer, body)
            .await;
        created["room_id"].as_str().expect("a room").to_owned()
    }

    /// A room of alice's that invites bob.
    async fn invite_bob(&self) -> String {
        self.create_room(&json!({"preset": "private_chat", "invite": [self.bob]}))
            .await
    }

    /// Bob, through the service, joins `room`.
    async fn join_bob(&self, room: &str) {
        let path = format!("/v3/rooms/{room}/join?user_id={}", self.bob);
        let _joined = self.ok("POST", &path, SERVICE, &json!({})).await;
    }

    /// Alice sends `text` to `room` as the transaction `txn`; the event ID.
    async fn message(&self, room: &str, txn: &str, text: &str) -> String {
        let path = format!("/v3/rooms/{room}/send/m.room.message/{txn}");
        let content = json!({"msgtype": "m.text", "body": text});
        let sent = self.ok("PUT", &path, &self.alice.bearer, &content).await;
        sent["event_id"].as_str().expect("an event").to_owned()
    }

    /// Sends the service's queue.
    async fn deliver(&self) -> Outcome {
        send::send_queued(&self.state, ID)
            .await
            .expect("the send runs")
    }

    /// The transactions received so far.
    fn received(&self) -> Vec<Received> {
        self.mock.received.lock().expect("the log").clone()
    }

    /// The last transaction received.
    fn last(&self) -> Received {
        self.received().pop().expect("a transaction")
    }

    /// Makes the mock answer `status`.
    fn answer_with(&self, status: StatusCode) {
        self.mock.status.store(status.as_u16(), Ordering::SeqCst);
    }

    /// How many rows wait for the service.
    async fn waiting(&self) -> i64 {
        outbox::count(self.db.pool(), ID).await.expect("count")
    }
}

#[tokio::test]
async fn an_invite_and_the_rooms_events_arrive_in_order() {
    let rig = rig((false, false)).await;
    let room = rig.invite_bob().await;
    assert_eq!(rig.deliver().await, Outcome::Drained);

    let invite = rig.last();
    assert_eq!(invite.txn_id, "1");
    assert_eq!(invite.authorization, "Bearer bridge-hs-secret");
    let events = invite.events();
    assert_eq!(events.len(), 1, "only the invite: {events:?}");
    assert_eq!(events[0]["type"], "m.room.member");
    assert_eq!(events[0]["state_key"], rig.bob);
    assert_eq!(events[0]["room_id"], room);
    assert_eq!(events[0]["content"]["membership"], "invite");
    assert!(invite.body.get("ephemeral").is_none(), "not asked for");

    rig.join_bob(&room).await;
    let one = rig.message(&room, "t1", "one").await;
    let two = rig.message(&room, "t2", "two").await;
    assert_eq!(rig.deliver().await, Outcome::Drained);

    let next = rig.last();
    assert_eq!(next.txn_id, "2", "increasing");
    let ids = next.event_ids();
    assert_eq!(ids.len(), 3, "the join and the messages: {ids:?}");
    assert_eq!(ids[1..], [one, two], "in order");
    assert_eq!(rig.waiting().await, 0, "accepted rows are deleted");
}

#[tokio::test]
async fn a_failed_transaction_is_retried_unchanged_under_the_same_id() {
    let rig = rig((false, false)).await;
    let room = rig.invite_bob().await;
    rig.answer_with(StatusCode::INTERNAL_SERVER_ERROR);
    for seconds in [2, 4] {
        let outcome = rig.deliver().await;
        assert!(
            matches!(outcome, Outcome::Failed { retry_in, .. }
                if retry_in == Duration::from_secs(seconds)),
            "{outcome:?}"
        );
        rig.join_bob(&room).await;
    }
    rig.answer_with(StatusCode::OK);
    assert_eq!(rig.deliver().await, Outcome::Drained);

    let received = rig.received();
    let ids: Vec<&str> = received.iter().map(|r| r.txn_id.as_str()).collect();
    assert_eq!(ids, ["1", "1", "1", "2"]);
    assert_eq!(received[0].event_ids(), received[2].event_ids(), "frozen");
    assert_eq!(rig.waiting().await, 0);
}

#[tokio::test]
async fn only_followed_rooms_are_pushed() {
    let rig = rig((false, false)).await;
    let plain = rig.create_room(&json!({})).await;
    let _unseen = rig.message(&plain, "t1", "private").await;
    assert_eq!(rig.waiting().await, 0, "nobody there is the service's");

    let aliased = rig
        .create_room(&json!({"room_alias_name": "_bridge_chan"}))
        .await;
    let seen = rig.message(&aliased, "t2", "bridged").await;
    assert_eq!(rig.deliver().await, Outcome::Drained);
    assert!(rig.last().event_ids().contains(&seen), "by its alias");
}

#[tokio::test]
async fn a_transaction_carries_at_most_a_hundred_events() {
    let rig = rig((false, false)).await;
    for n in 0..101 {
        outbox::insert(
            rig.db.pool(),
            &[ID.to_owned()],
            outbox::KIND_EVENT,
            &json!({"event_id": format!("$e{n}")}),
        )
        .await
        .expect("queued");
    }
    assert_eq!(rig.deliver().await, Outcome::Drained);
    let sizes: Vec<usize> = rig.received().iter().map(|r| r.events().len()).collect();
    assert_eq!(sizes, [100, 1]);
}

#[tokio::test]
async fn a_federated_invite_is_pushed_once() {
    let rig = rig((false, false)).await;
    let json = json!({
        "type": "m.room.member",
        "state_key": rig.bob,
        "sender": "@carol:remote.test",
        "room_id": "!far:remote.test",
        "origin_server_ts": 1,
        "content": {"membership": "invite", "is_direct": true},
    });
    let pdu = Pdu {
        event_id: "$invite".to_owned(),
        room_id: "!far:remote.test".to_owned(),
        version: SupportedRoomVersion::V11,
        depth: 1,
        prev_events: Vec::new(),
        auth_events: Vec::new(),
        json: signing::to_canonical_object(&json).expect("canonical"),
    };
    let room_state = [json!({"type": "m.room.create", "state_key": "", "content": {}})];
    let registry = &rig.state.matrix.as_deref().expect("matrix").app_services;
    invite_received(&rig.state, registry, &pdu, &room_state).await;
    // The same event arriving again in a transaction, promoted to a live one.
    let subject = Subject {
        room_id: &pdu.room_id,
        event_id: &pdu.event_id,
        json: &json,
    };
    event_committed(&rig.state, registry, subject).await;

    assert_eq!(rig.waiting().await, 1, "not queued twice");
    assert_eq!(rig.deliver().await, Outcome::Drained);
    let events = rig.last().events();
    assert_eq!(events[0]["event_id"], "$invite");
    assert_eq!(events[0]["state_key"], rig.bob);
    assert_eq!(
        events[0]["unsigned"]["invite_room_state"],
        json!(room_state)
    );
}

#[tokio::test]
async fn the_jobs_retry_a_down_service_and_the_sweep_reschedules() {
    let rig = rig((false, false)).await;
    let _room = rig.invite_bob().await;
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: i32::MAX,
    };
    rig.answer_with(StatusCode::BAD_GATEWAY);
    let args = json!({"appservice": ID});
    let failed = send::handle_send(rig.state.clone(), attempt, args.clone()).await;
    assert!(
        matches!(&failed, Err(JobError::RetryAfter(wait, _)) if *wait == Duration::from_secs(2)),
        "{failed:?}"
    );
    rig.answer_with(StatusCode::OK);
    let sent = send::handle_send(rig.state.clone(), attempt, args).await;
    assert_eq!(sent, Ok(()));

    let jobs = "SELECT count(*) FROM jobs WHERE kind = 'matrix.appservice_send'";
    let count = async || -> i64 {
        sqlx::query_scalar(jobs)
            .fetch_one(rig.db.pool())
            .await
            .expect("counts")
    };
    assert_eq!(count().await, 1, "one job per service");
    let cleared = sqlx::query("DELETE FROM jobs")
        .execute(rig.db.pool())
        .await
        .expect("clears")
        .rows_affected();
    assert!(cleared > 0);
    outbox::insert(
        rig.db.pool(),
        &[ID.to_owned()],
        outbox::KIND_EVENT,
        &json!({}),
    )
    .await
    .expect("a stranded row");
    let swept = send::handle_sweep(rig.state.clone(), attempt, json!({})).await;
    assert_eq!(swept, Ok(()));
    assert_eq!(count().await, 1, "rescheduled");
    send::resume_pending(&rig.state).await;
    assert_eq!(count().await, 1, "still one");
}

#[test]
fn the_back_off_doubles_up_to_2_to_the_9() {
    assert_eq!(send::retry_delay(1), Duration::from_secs(2));
    assert_eq!(send::retry_delay(9), Duration::from_secs(512));
    assert_eq!(send::retry_delay(40), Duration::from_secs(512));
}
