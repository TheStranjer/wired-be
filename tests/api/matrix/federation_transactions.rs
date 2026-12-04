//! `PUT /_matrix/federation/v1/send/{txnId}`: receiving transactions from a fake remote server.

#![cfg(test)]

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

use axum::http::StatusCode;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use sqlx::PgPool;
use wired_be::{
    matrix::{
        federation::{
            edu::{EduHandler, EduHandlers},
            transactions::{
                FederationHandlers,
                pdu::{AcceptingPduHandler, PduHandler, PduOutcome},
            },
        },
        room_version::SupportedRoomVersion,
    },
    state::AppState,
    test_db::TestDb,
};

use crate::common::{
    self,
    matrix::{assert_errcode, matrix_user},
    matrix_federation::{FakeServer, FederatingApp, matrix_app_federating_with},
};

/// The name of the fake remote server.
const REMOTE: &str = "remote.test";
/// A user of the fake server.
const ALICE: &str = "@alice:remote.test";
/// How many database round trips a handler makes, so other requests get to run meanwhile.
const ROUND_TRIPS: usize = 20;

/// A PDU and EDU handler that records what it is given.
///
/// A PDU is `{"event_id": ..}`, and fails when it also has a `fail` key.
#[derive(Debug)]
struct Recorder {
    /// Where the round trips go.
    pool: PgPool,
    /// The `(origin, pdu)` pairs received.
    pdus: Mutex<Vec<(String, Value)>>,
    /// The `(origin, content)` pairs of `m.typing` EDUs received.
    edus: Mutex<Vec<(String, Value)>>,
    /// The PDUs being handled right now.
    in_flight: AtomicUsize,
    /// The most PDUs that were being handled at once.
    max_in_flight: AtomicUsize,
}

impl Recorder {
    /// A recorder with nothing received.
    fn new(pool: &PgPool) -> Arc<Self> {
        Arc::new(Self {
            pool: pool.clone(),
            pdus: Mutex::new(Vec::new()),
            edus: Mutex::new(Vec::new()),
            in_flight: AtomicUsize::new(0),
            max_in_flight: AtomicUsize::new(0),
        })
    }

    /// How many PDUs were handled.
    fn pdu_count(&self) -> usize {
        self.pdus.lock().expect("the lock is not poisoned").len()
    }

    /// The `m.typing` EDUs received.
    fn edu_calls(&self) -> Vec<(String, Value)> {
        self.edus.lock().expect("the lock is not poisoned").clone()
    }
}

impl PduHandler for Recorder {
    fn handle_pdu<'a>(
        &'a self,
        _state: &'a AppState,
        origin: &'a str,
        pdu: &'a Value,
    ) -> BoxFuture<'a, Option<PduOutcome>> {
        Box::pin(async move {
            let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
            let _previous = self.max_in_flight.fetch_max(now, Ordering::SeqCst);
            for _ in 0..ROUND_TRIPS {
                let one = sqlx::query_scalar::<_, i32>("SELECT 1")
                    .fetch_one(&self.pool)
                    .await
                    .expect("the database answers");
                assert_eq!(one, 1, "the round trip");
            }
            let _left = self.in_flight.fetch_sub(1, Ordering::SeqCst);
            self.pdus
                .lock()
                .expect("the lock is not poisoned")
                .push((origin.to_owned(), pdu.clone()));
            let event_id = pdu.get("event_id")?.as_str()?.to_owned();
            let result = if pdu.get("fail").is_some() {
                Err("rejected by the test".to_owned())
            } else {
                Ok(())
            };
            Some(PduOutcome { event_id, result })
        })
    }
}

impl EduHandler for Recorder {
    fn handle_edu<'a>(
        &'a self,
        _state: &'a AppState,
        origin: &'a str,
        content: &'a Value,
    ) -> BoxFuture<'a, Result<(), String>> {
        self.edus
            .lock()
            .expect("the lock is not poisoned")
            .push((origin.to_owned(), content.clone()));
        Box::pin(std::future::ready(Ok(())))
    }
}

/// The federating app, with `recorder` taking the PDUs and the `m.typing` EDUs; the fake is trusted.
async fn setup(db: &TestDb, recorder: &Arc<Recorder>) -> (FederatingApp, FakeServer) {
    let mut edu = EduHandlers::default();
    let typing: Arc<dyn EduHandler> = Arc::<Recorder>::clone(recorder);
    edu.register("m.typing", typing);
    let handlers = FederationHandlers {
        pdu: Arc::<Recorder>::clone(recorder),
        edu,
    };
    let fed = matrix_app_federating_with(db, handlers).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;
    (fed, fake)
}

/// The path of the transaction `txn_id`.
fn path(txn_id: &str) -> String {
    format!("/_matrix/federation/v1/send/{txn_id}")
}

/// A transaction body from `origin` with `pdus` and `edus`.
fn body(origin: &str, pdus: &[Value], edus: &[Value]) -> Value {
    json!({
        "origin": origin,
        "origin_server_ts": 1_700_000_000_000_i64,
        "pdus": pdus,
        "edus": edus,
    })
}

/// A PDU the recorder names `id`.
fn pdu(id: &str) -> Value {
    json!({"event_id": id})
}

/// `count` copies of `edu`.
fn edus_of(edu: &Value, count: usize) -> Vec<Value> {
    vec![edu.clone(); count]
}

/// How many answers are stored for `origin`.
async fn stored(pool: &PgPool, origin: &str) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_federation_txns WHERE origin = $1")
        .bind(origin)
        .fetch_one(pool)
        .await
        .expect("the table is readable")
}

/// A transaction of real signed PDUs is answered `200` with each event's ID and `{}`.
///
/// The accepting handler names each PDU by its hash and stores nothing.
#[tokio::test]
async fn a_valid_transaction_is_answered_per_event() {
    let db = common::test_db().await;
    let handlers = FederationHandlers {
        pdu: Arc::new(AcceptingPduHandler),
        edu: EduHandlers::default(),
    };
    let fed = matrix_app_federating_with(&db, handlers).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;
    let mut room = fake.make_room(SupportedRoomVersion::DEFAULT, ALICE);
    let _said = room.message(ALICE, "hello");
    let ids: Vec<&str> = room
        .events
        .iter()
        .map(|event| event.event_id.as_str())
        .collect();

    let sent = body(REMOTE, &room.pdus(), &[]);
    let (status, answer) = fake
        .request(&fed.app, "PUT", &path("t1"), Some(&sent))
        .await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    let results = answer["pdus"].as_object().expect("a pdus object");
    assert_eq!(results.len(), ids.len(), "one result per PDU: {answer}");
    for id in ids {
        assert_eq!(results.get(id), Some(&json!({})), "{id} is accepted");
    }
}

/// With the default handlers, PDUs of a room this server is not in are left out of the answer.
#[tokio::test]
async fn the_default_handler_leaves_out_pdus_of_an_unknown_room() {
    let db = common::test_db().await;
    let fed = matrix_app_federating_with(&db, FederationHandlers::default()).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;
    let mut room = fake.make_room(SupportedRoomVersion::DEFAULT, ALICE);
    let said = room.message(ALICE, "hello").event_id.clone();

    let sent = body(REMOTE, &room.pdus(), &[]);
    let (status, answer) = fake
        .request(&fed.app, "PUT", &path("t1"), Some(&sent))
        .await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    assert_eq!(
        answer["pdus"].get(said.as_str()),
        None,
        "an event of an unknown room is left out: {answer}"
    );
    assert_eq!(answer["pdus"], json!({}), "nothing is answered");
}

/// A repeated transaction ID gets the stored answer and is not processed again.
#[tokio::test]
async fn a_repeated_transaction_returns_the_cached_response() {
    let db = common::test_db().await;
    let recorder = Recorder::new(db.pool());
    let (fed, fake) = setup(&db, &recorder).await;

    let first = body(REMOTE, &[pdu("$one")], &[]);
    let answered = fake
        .request(&fed.app, "PUT", &path("t1"), Some(&first))
        .await;
    assert_eq!(
        answered,
        (StatusCode::OK, json!({"pdus": {"$one": {}}})),
        "the first delivery is processed"
    );

    let again = body(REMOTE, &[pdu("$one"), pdu("$two")], &[]);
    let repeated = fake
        .request(&fed.app, "PUT", &path("t1"), Some(&again))
        .await;
    assert_eq!(repeated, answered, "the stored answer, not a new one");
    assert_eq!(recorder.pdu_count(), 1, "nothing was processed twice");
    assert_eq!(stored(&fed.app.pool, REMOTE).await, 1, "one row");

    let other = fake
        .request(&fed.app, "PUT", &path("t2"), Some(&again))
        .await;
    assert_eq!(
        other.1,
        json!({"pdus": {"$one": {}, "$two": {}}}),
        "a new ID is new"
    );
    assert_eq!(recorder.pdu_count(), 3, "the new transaction was processed");
}

/// An answer older than 24 hours is swept, so its transaction ID is processed afresh.
#[tokio::test]
async fn an_old_answer_is_swept() {
    let db = common::test_db().await;
    let recorder = Recorder::new(db.pool());
    let (fed, fake) = setup(&db, &recorder).await;
    let inserted = sqlx::query(
        "INSERT INTO matrix_federation_txns (origin, txn_id, response, inserted_at) \
         VALUES ($1, 'old', $2, now() - interval '25 hours')",
    )
    .bind(REMOTE)
    .bind(json!({"pdus": {"$stale": {}}}))
    .execute(&fed.app.pool)
    .await
    .expect("the old row is written")
    .rows_affected();
    assert_eq!(inserted, 1, "one old row");

    let sent = body(REMOTE, &[pdu("$fresh")], &[]);
    let answered = fake
        .request(&fed.app, "PUT", &path("old"), Some(&sent))
        .await;

    assert_eq!(
        answered.1,
        json!({"pdus": {"$fresh": {}}}),
        "not the stale answer"
    );
    assert_eq!(recorder.pdu_count(), 1, "processed again");
    assert_eq!(
        stored(&fed.app.pool, REMOTE).await,
        1,
        "the old row is gone, a new one kept"
    );
}

/// A body that names another origin than the signer is refused.
#[tokio::test]
async fn an_origin_mismatch_is_forbidden() {
    let db = common::test_db().await;
    let recorder = Recorder::new(db.pool());
    let (fed, fake) = setup(&db, &recorder).await;

    let sent = body("someone-else.test", &[pdu("$one")], &[]);
    let refused = fake
        .request(&fed.app, "PUT", &path("t1"), Some(&sent))
        .await;

    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_eq!(recorder.pdu_count(), 0, "nothing was processed");
    assert_eq!(stored(&fed.app.pool, REMOTE).await, 0, "nothing was stored");
}

/// 50 PDUs and 100 EDUs pass; one more of either is a 400.
#[tokio::test]
async fn the_limits_are_enforced() {
    let db = common::test_db().await;
    let recorder = Recorder::new(db.pool());
    let (fed, fake) = setup(&db, &recorder).await;
    let pdus_of = |n: usize| -> Vec<Value> { (0..n).map(|i| pdu(&format!("$p{i}"))).collect() };
    let edu = json!({"edu_type": "m.typing", "content": {"typing": true}});

    let at_the_limit = body(REMOTE, &pdus_of(50), &edus_of(&edu, 100));
    let (status, answer) = fake
        .request(&fed.app, "PUT", &path("full"), Some(&at_the_limit))
        .await;
    assert_eq!(status, StatusCode::OK, "answered {answer}");
    assert_eq!(
        answer["pdus"].as_object().map(serde_json::Map::len),
        Some(50),
        "every PDU is answered"
    );
    assert_eq!(recorder.edu_calls().len(), 100, "every EDU was dispatched");

    let handled = recorder.pdu_count();
    let pdu_flood = body(REMOTE, &pdus_of(51), &[]);
    let refused_pdus = fake
        .request(&fed.app, "PUT", &path("pdus"), Some(&pdu_flood))
        .await;
    assert_errcode(&refused_pdus, StatusCode::BAD_REQUEST, "M_TOO_LARGE");
    let edu_overflow = body(REMOTE, &[], &edus_of(&edu, 101));
    let answer_to_edus = fake
        .request(&fed.app, "PUT", &path("edus"), Some(&edu_overflow))
        .await;
    assert_errcode(&answer_to_edus, StatusCode::BAD_REQUEST, "M_TOO_LARGE");
    assert_eq!(
        recorder.pdu_count(),
        handled,
        "a refused transaction is not processed"
    );
    assert_eq!(recorder.edu_calls().len(), 100, "nor its EDUs");
}

/// An EDU goes to the handler of its type; an unknown type is ignored; a failed PDU is still a 200.
#[tokio::test]
async fn edus_are_dispatched_by_type_and_pdu_failures_are_reported() {
    let db = common::test_db().await;
    let recorder = Recorder::new(db.pool());
    let (fed, fake) = setup(&db, &recorder).await;
    let typing = json!({
        "edu_type": "m.typing",
        "content": {"room_id": "!r:remote.test", "user_id": ALICE, "typing": true},
    });
    let unknown = json!({"edu_type": "m.test.unknown", "content": {"a": 1}});
    let untyped = json!({"content": {}});
    let failing = json!({"event_id": "$bad", "fail": true});
    let sent = body(
        REMOTE,
        &[pdu("$good"), failing],
        &[typing.clone(), unknown, untyped],
    );

    let (status, answer) = fake
        .request(&fed.app, "PUT", &path("t1"), Some(&sent))
        .await;

    assert_eq!(
        status,
        StatusCode::OK,
        "a failed PDU does not fail the transaction"
    );
    assert_eq!(
        answer,
        json!({"pdus": {"$good": {}, "$bad": {"error": "rejected by the test"}}}),
        "per-event results"
    );
    assert_eq!(
        recorder.edu_calls(),
        vec![(REMOTE.to_owned(), typing["content"].clone())],
        "only the typing EDU was handled, with its content and origin"
    );
}

/// With the default handlers, a transaction of EDUs of every known type is accepted.
#[tokio::test]
async fn the_default_handlers_accept_every_known_edu() {
    let db = common::test_db().await;
    let fed = matrix_app_federating_with(&db, FederationHandlers::default()).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;
    let edus: Vec<Value> = [
        "m.typing",
        "m.receipt",
        "m.presence",
        "m.direct_to_device",
        "m.device_list_update",
        "m.signing_key_update",
        "m.unheard.of",
    ]
    .iter()
    .map(|edu_type| json!({"edu_type": edu_type, "content": {}}))
    .collect();

    let sent = body(REMOTE, &[], &edus);
    let answered = fake
        .request(&fed.app, "PUT", &path("t1"), Some(&sent))
        .await;

    assert_eq!(
        answered,
        (StatusCode::OK, json!({"pdus": {}})),
        "accepted, empty"
    );
}

/// How many to-device messages wait in the inboxes of the device `device_id`.
async fn inbox_count(pool: &PgPool, device_id: &str) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_device_inbox WHERE device_id = $1")
        .bind(device_id)
        .fetch_one(pool)
        .await
        .expect("the inbox is readable")
}

/// An `m.direct_to_device` EDU reaches the local device once, and a repeat in a later transaction does not.
#[tokio::test]
async fn a_direct_to_device_edu_is_delivered_once() {
    let db = common::test_db().await;
    let fed = matrix_app_federating_with(&db, FederationHandlers::default()).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;
    let bob = matrix_user(&fed.app, "edu_bob").await;
    let edu = json!({
        "edu_type": "m.direct_to_device",
        "content": {
            "sender": ALICE,
            "type": "m.room_key_request",
            "message_id": "message-1",
            "messages": { bob.user_id.clone(): { bob.device_id.clone(): {"action": "request"} } },
        },
    });

    for txn in ["t1", "t2"] {
        let sent = body(REMOTE, &[], std::slice::from_ref(&edu));
        let answered = fake.request(&fed.app, "PUT", &path(txn), Some(&sent)).await;
        assert_eq!(answered.0, StatusCode::OK, "{txn} answered {}", answered.1);
    }

    assert_eq!(
        inbox_count(&fed.app.pool, &bob.device_id).await,
        1,
        "delivered once"
    );
}

/// An `m.direct_to_device` EDU whose sender is not on the origin delivers nothing.
#[tokio::test]
async fn a_direct_to_device_edu_from_a_forged_sender_is_dropped() {
    let db = common::test_db().await;
    let fed = matrix_app_federating_with(&db, FederationHandlers::default()).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;
    let bob = matrix_user(&fed.app, "edu_bob2").await;
    let edu = json!({
        "edu_type": "m.direct_to_device",
        "content": {
            "sender": "@mallory:other.test",
            "type": "m.room_key_request",
            "message_id": "message-1",
            "messages": { bob.user_id.clone(): { "*": {"action": "request"} } },
        },
    });

    let sent = body(REMOTE, &[], &[edu]);
    let answered = fake
        .request(&fed.app, "PUT", &path("t1"), Some(&sent))
        .await;

    assert_eq!(
        answered.0,
        StatusCode::OK,
        "EDU failures do not fail the transaction"
    );
    assert_eq!(
        inbox_count(&fed.app.pool, &bob.device_id).await,
        0,
        "nothing delivered"
    );
}

/// Two transactions of one origin never run their handlers at the same time.
#[tokio::test]
async fn transactions_of_one_origin_run_one_at_a_time() {
    let db = common::test_db().await;
    let recorder = Recorder::new(db.pool());
    let (fed, fake) = setup(&db, &recorder).await;
    let first = body(REMOTE, &[pdu("$a1"), pdu("$a2")], &[]);
    let second = body(REMOTE, &[pdu("$b1"), pdu("$b2")], &[]);

    let path_first = path("a");
    let path_second = path("b");
    let (one, two) = tokio::join!(
        fake.request(&fed.app, "PUT", &path_first, Some(&first)),
        fake.request(&fed.app, "PUT", &path_second, Some(&second)),
    );

    assert_eq!(one.0, StatusCode::OK, "answered {}", one.1);
    assert_eq!(two.0, StatusCode::OK, "answered {}", two.1);
    assert_eq!(recorder.pdu_count(), 4, "every PDU was handled");
    assert_eq!(
        recorder.max_in_flight.load(Ordering::SeqCst),
        1,
        "the PDUs of the two transactions never overlapped"
    );
}
