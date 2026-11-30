//! Tests of `PUT /sendToDevice`: delivery, the wildcard, idempotency, remote routing, wakeups.

use std::{cell::RefCell, sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::*;
use crate::{
    config::Config,
    matrix::{state_handle::MatrixState, sync::notifier::WakeReason},
    models::{
        matrix_account, matrix_device,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    test_fixtures::local_user,
};

/// An app state with the Matrix state loaded over `pool`.
async fn app_state(pool: &PgPool) -> AppState {
    let config = Config::for_tests();
    let base = AppState::for_tests(pool.clone(), config);
    let matrix = MatrixState::load(pool, &base.config.matrix, &base.http_client)
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..base
    }
}

/// A signed-in Matrix user.
struct Actor {
    /// The account's row id.
    id: Uuid,
    /// The access token string.
    token: String,
    /// The Matrix user ID.
    user_id: String,
}

/// The Matrix user ID of `localpart` on the test server.
fn matrix_id(localpart: &str) -> String {
    format!("@{localpart}:{}", Config::for_tests().matrix.server_name)
}

/// A Matrix account `name` with a device for each of `devices`; no token.
async fn account(pool: &PgPool, name: &str, devices: &[&str]) -> Uuid {
    let user = local_user(pool, name).await;
    let wrote = matrix_account::insert_new(pool, user.id, name)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    for device in devices {
        let _device = matrix_device::upsert(pool, user.id, device, None)
            .await
            .expect("device");
    }
    user.id
}

/// A Matrix account `name` that signs in as device `device` with a token.
async fn actor(pool: &PgPool, name: &str, device: &str) -> Actor {
    let id = account(pool, name, &[device]).await;
    let app = create_app(
        pool,
        &NewOauthApp {
            client_name: "matrix-client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("app");
    let token = create_token(
        pool,
        &NewToken {
            user_id: Some(id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let bound = matrix_device::bind_token(pool, id, device, token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Actor {
        id,
        token: token.token,
        user_id: matrix_id(name),
    }
}

/// Sends a `PUT` of `body` to `uri` as `token`, reporting status and JSON body.
async fn put_json(
    state: &AppState,
    uri: &str,
    token: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut builder = Request::put(uri).header("content-type", "application/json");
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let response = router()
        .with_state(state.clone())
        .oneshot(builder.body(Body::from(body.to_string())).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Sends `messages` of type `m.test` as `from` with transaction `txn`.
async fn send(state: &AppState, from: &Actor, txn: &str, messages: &Value) -> (StatusCode, Value) {
    let uri = format!("/v3/sendToDevice/m.test/{txn}");
    put_json(
        state,
        &uri,
        Some(&from.token),
        &json!({ "messages": messages }),
    )
    .await
}

/// The events waiting in `device`'s inbox of `user`.
async fn inbox(pool: &PgPool, user: Uuid, device: &str) -> Vec<Value> {
    let (events, _position) = to_device::to_device_since(pool, user, device, 0, 100)
        .await
        .expect("fetch");
    events
}

/// A message to one device lands in that device's inbox as `{sender, type, content}`.
#[tokio::test]
async fn a_message_reaches_one_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_alice", "ALICEDEV").await;
    let bob = account(db.pool(), "td_bob", &["BOB1", "BOB2"]).await;

    let (status, body) = send(
        &state,
        &alice,
        "txn1",
        &json!({ matrix_id("td_bob"): { "BOB1": { "hello": "bob" } } }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({}), "an empty object");
    assert_eq!(
        inbox(db.pool(), bob, "BOB1").await,
        vec![json!({
            "sender": alice.user_id,
            "type": "m.test",
            "content": { "hello": "bob" },
        })],
        "BOB1's inbox"
    );
    assert!(
        inbox(db.pool(), bob, "BOB2").await.is_empty(),
        "BOB2 got nothing"
    );
}

/// `*` reaches every device of the user.
#[tokio::test]
async fn the_wildcard_reaches_every_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_wa", "ALICEDEV").await;
    let bob = account(db.pool(), "td_wb", &["BOB1", "BOB2"]).await;

    let (status, body) = send(
        &state,
        &alice,
        "txn1",
        &json!({ matrix_id("td_wb"): { "*": { "all": true } } }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    for device in ["BOB1", "BOB2"] {
        let events = inbox(db.pool(), bob, device).await;
        assert_eq!(events.len(), 1, "one event for {device}");
        assert_eq!(events[0]["content"], json!({ "all": true }), "{device}");
    }
}

/// An unknown user or device is skipped, not an error.
#[tokio::test]
async fn unknown_recipients_are_skipped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_ua", "ALICEDEV").await;
    let bob = account(db.pool(), "td_ub", &["BOB1"]).await;

    let (status, body) = send(
        &state,
        &alice,
        "txn1",
        &json!({
            matrix_id("td_ub"): { "BOB1": {"n": 1}, "GHOST": {"n": 2} },
            matrix_id("td_nobody"): { "*": {"n": 3} },
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(inbox(db.pool(), bob, "BOB1").await.len(), 1, "BOB1 only");
}

/// A repeated transaction id from the same device delivers nothing twice.
#[tokio::test]
async fn a_repeated_transaction_is_a_no_op() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_ta", "ALICEDEV").await;
    let bob = account(db.pool(), "td_tb", &["BOB1"]).await;
    let messages = json!({ matrix_id("td_tb"): { "BOB1": {"n": 1} } });

    let (first, first_body) = send(&state, &alice, "same", &messages).await;
    let (repeat, body) = send(&state, &alice, "same", &messages).await;
    assert_eq!(first, StatusCode::OK, "first send: {first_body}");
    assert_eq!(repeat, StatusCode::OK, "the repeat answers the same");
    assert_eq!(body, json!({}), "an empty object");
    assert_eq!(
        inbox(db.pool(), bob, "BOB1").await.len(),
        1,
        "delivered once"
    );

    let (fresh, fresh_body) = send(&state, &alice, "other", &messages).await;
    assert_eq!(fresh, StatusCode::OK, "a new id sends: {fresh_body}");
    assert_eq!(
        inbox(db.pool(), bob, "BOB1").await.len(),
        2,
        "delivered again"
    );
}

/// Two devices of one user may use the same transaction id.
#[tokio::test]
async fn transaction_ids_are_per_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_pa", "ALICEDEV").await;
    let carol = actor(db.pool(), "td_pc", "CAROLDEV").await;
    let bob = account(db.pool(), "td_pb", &["BOB1"]).await;
    let messages = json!({ matrix_id("td_pb"): { "BOB1": {"n": 1} } });

    let (from_alice, _alice_body) = send(&state, &alice, "same", &messages).await;
    let (from_carol, _carol_body) = send(&state, &carol, "same", &messages).await;

    assert_eq!(from_alice, StatusCode::OK, "alice's send");
    assert_eq!(from_carol, StatusCode::OK, "carol's send");
    assert_eq!(
        inbox(db.pool(), bob, "BOB1").await.len(),
        2,
        "both delivered"
    );
    assert_ne!(alice.id, carol.id, "two different senders");
}

/// Remote recipients are not stored locally, and the request succeeds.
#[tokio::test]
async fn remote_recipients_are_not_stored_locally() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_ra", "ALICEDEV").await;

    let (status, body) = send(
        &state,
        &alice,
        "txn1",
        &json!({ "@far:remote.example": { "*": {"n": 1} } }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_device_inbox")
        .fetch_one(db.pool())
        .await
        .unwrap();
    assert_eq!(rows, 0, "nothing in any local inbox");
}

/// The queued EDUs of the outbox: the destination and the EDU, oldest first.
async fn queued_edus(pool: &PgPool) -> Vec<(String, Value)> {
    sqlx::query_as(
        "SELECT destination, payload FROM matrix_federation_outbox WHERE kind = 'edu' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .expect("the outbox reads")
}

/// A remote recipient's messages are queued as one `m.direct_to_device` EDU per server.
#[tokio::test]
async fn remote_recipients_are_queued_as_an_edu() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_qa", "ALICEDEV").await;

    let (status, body) = send(
        &state,
        &alice,
        "txn1",
        &json!({
            "@far:remote.example": { "FARDEV": {"n": 1}, "*": {"n": 2} },
            "@other:remote.example": { "*": {"n": 3} },
            "@third:elsewhere.example": { "*": {"n": 4} },
        }),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let queued = queued_edus(db.pool()).await;
    let destinations: Vec<&str> = queued
        .iter()
        .map(|(server, _edu)| server.as_str())
        .collect();
    assert_eq!(
        destinations,
        ["elsewhere.example", "remote.example"],
        "one EDU per server"
    );
    assert_eq!(queued.len(), 2, "two EDUs");
    let (_server, edu) = &queued[1];
    assert_eq!(edu["edu_type"], "m.direct_to_device", "{edu}");
    let content = &edu["content"];
    assert_eq!(content["sender"], alice.user_id, "{content}");
    assert_eq!(content["type"], "m.test", "{content}");
    assert!(
        content["message_id"]
            .as_str()
            .is_some_and(|id| !id.is_empty()),
        "a message id: {content}"
    );
    assert_eq!(
        content["messages"],
        json!({
            "@far:remote.example": { "FARDEV": {"n": 1}, "*": {"n": 2} },
            "@other:remote.example": { "*": {"n": 3} },
        }),
        "the remote server's users and their content"
    );
    let other_id = queued[0].1["content"]["message_id"].clone();
    assert_ne!(other_id, content["message_id"], "message ids are unique");
}

/// A repeated transaction id queues nothing more.
#[tokio::test]
async fn a_repeated_txn_queues_no_second_edu() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_qr", "ALICEDEV").await;
    let messages = json!({ "@far:remote.example": { "*": {"n": 1} } });

    let _first = send(&state, &alice, "txn1", &messages).await;
    let _again = send(&state, &alice, "txn1", &messages).await;

    assert_eq!(queued_edus(db.pool()).await.len(), 1, "queued once");
}

/// Splitting sorts local and remote recipients, grouping the remote ones by server.
#[test]
fn recipients_split_into_local_and_remote() {
    let content = |n: u64| {
        let mut map = serde_json::Map::new();
        let _previous = map.insert("n".to_owned(), Value::from(n));
        BTreeMap::from([("*".to_owned(), map)])
    };
    let messages = Messages::from([
        ("@a:here.example".to_owned(), content(1)),
        ("@b:there.example".to_owned(), content(2)),
        ("@c:there.example".to_owned(), content(3)),
        ("@d:elsewhere.example".to_owned(), content(4)),
    ]);

    let plan = split_recipients("here.example", messages).expect("valid ids");

    let local: Vec<&str> = plan.local.iter().map(|(user, _)| user.as_str()).collect();
    assert_eq!(local, vec!["@a:here.example"], "the local recipient");
    let remote: Vec<(&str, Vec<&str>)> = plan
        .remote
        .iter()
        .map(|(server, users)| (server.as_str(), users.keys().map(String::as_str).collect()))
        .collect();
    assert_eq!(
        remote,
        vec![
            ("elsewhere.example", vec!["@d:elsewhere.example"]),
            (
                "there.example",
                vec!["@b:there.example", "@c:there.example"]
            ),
        ],
        "remote recipients by server"
    );
}

/// An ID that is not a Matrix user ID is a 400 `M_INVALID_PARAM`.
#[tokio::test]
async fn an_invalid_user_id_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_ia", "ALICEDEV").await;

    let (status, body) = send(
        &state,
        &alice,
        "txn1",
        &json!({ "not-a-user": { "*": {} } }),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_INVALID_PARAM", "{body}");
}

/// One recorded hook call: the server, the event type and the users.
type Call = (String, String, Vec<String>);

thread_local! {
    /// The calls the recording hook saw.
    static CALLS: RefCell<Vec<Call>> = const { RefCell::new(Vec::new()) };
}

/// A hook that records its calls in [`CALLS`].
fn record<'a>(
    _state: &'a AppState,
    server: &'a ServerName,
    messages: &'a RemoteMessages,
) -> BoxFuture<'a, AppResult<()>> {
    CALLS.with_borrow_mut(|calls| {
        calls.push((
            server.to_string(),
            messages.event_type.clone(),
            messages.messages.keys().cloned().collect(),
        ));
    });
    Box::pin(std::future::ready(Ok(())))
}

/// Each remote server gets one call to the hook, with its own users.
#[tokio::test]
async fn remote_recipients_are_routed_to_the_hook() {
    let sender = OwnedUserId::try_from("@alice:here.example").expect("a user id");
    let one = Messages::from([("@b:there.example".to_owned(), DeviceContents::new())]);
    let two = Messages::from([("@c:other.example".to_owned(), DeviceContents::new())]);
    let remote = BTreeMap::from([
        (
            OwnedServerName::try_from("there.example").expect("a server"),
            one,
        ),
        (
            OwnedServerName::try_from("other.example").expect("a server"),
            two,
        ),
    ]);

    let batch = Batch {
        sender: &sender,
        event_type: "m.room_key_request",
    };
    route_remote(&crate::test_support::lazy_state(), batch, remote, record).await;

    let calls = CALLS.with_borrow(Clone::clone);
    assert_eq!(
        calls,
        vec![
            (
                "other.example".to_owned(),
                "m.room_key_request".to_owned(),
                vec!["@c:other.example".to_owned()]
            ),
            (
                "there.example".to_owned(),
                "m.room_key_request".to_owned(),
                vec!["@b:there.example".to_owned()]
            ),
        ],
        "one call per server"
    );
}

/// A send wakes a `/sync` waiter of the recipient.
#[tokio::test]
async fn the_recipient_is_woken() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_na", "ALICEDEV").await;
    let _bob = account(db.pool(), "td_nb", &["BOB1"]).await;
    let notifier = state
        .matrix
        .as_ref()
        .expect("Matrix state")
        .notifier
        .clone();
    let bob_id = matrix_id("td_nb");
    let messages = json!({ matrix_id("td_nb"): { "BOB1": {"n": 1} } });

    let (reason, (status, body)) = tokio::join!(
        notifier.wait_for_change(&bob_id, &[], Duration::from_secs(30)),
        send(&state, &alice, "txn1", &messages),
    );

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(reason, WakeReason::Woken, "bob's waiter woke");
}

/// A request without a token is a 401 `M_MISSING_TOKEN`.
#[tokio::test]
async fn a_request_without_a_token_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;

    let (status, body) = put_json(
        &state,
        "/v3/sendToDevice/m.test/t",
        None,
        &json!({ "messages": {} }),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["errcode"], "M_MISSING_TOKEN", "{body}");
}

/// A body without `messages` is a 400 `M_BAD_JSON`.
#[tokio::test]
async fn a_body_without_messages_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool()).await;
    let alice = actor(db.pool(), "td_ma", "ALICEDEV").await;

    let (status, body) = put_json(
        &state,
        "/v3/sendToDevice/m.test/t",
        Some(&alice.token),
        &json!({}),
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_BAD_JSON", "{body}");
}
