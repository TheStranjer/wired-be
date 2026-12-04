//! Tests of `PUT /rooms/{roomId}/send/{eventType}/{txnId}`, through the area's own router.

use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
    time::Duration,
};

use axum::{
    Router,
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::{MAX_PDU_BYTES, router, txn_id_for};
use crate::{
    config::{Config, Toggle},
    matrix::{
        client::{membership, messages, rooms::create},
        media::test_rig::with_matrix,
        rate_limit::MATRIX_MESSAGE,
    },
    models::{
        matrix_account, matrix_device,
        matrix_room_state::current_state_event,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
        user::User,
    },
    rate_limit::{RateLimit, RateLimiter},
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// A Matrix account's device with an access token.
pub(super) struct Signed {
    /// The Matrix user ID of the account.
    pub(super) user_id: String,
    /// The device the token is bound to.
    pub(super) device_id: String,
    /// The `Authorization` header value of its token.
    pub(super) bearer: String,
}

/// Test state with Matrix on and the rate limiter off.
pub(super) fn quiet_state(pool: &PgPool) -> AppState {
    with_matrix(
        app_state_with(pool, |config: &mut Config| {
            config.rate_limit.enabled = Toggle::new(false);
        }),
        pool,
    )
}

/// Test state with Matrix on and a limit of one message per minute.
fn limited_state(pool: &PgPool) -> AppState {
    let mut config = Config::for_tests();
    config.rate_limit.enabled = Toggle::new(true);
    config.rate_limit.limits = BTreeMap::from([(
        MATRIX_MESSAGE.to_owned(),
        RateLimit {
            max: 1,
            window: Duration::from_secs(60),
        },
    )]);
    with_matrix(
        AppState {
            rate_limiter: Arc::new(RateLimiter::from_config(&config)),
            ..AppState::for_tests(pool.clone(), config)
        },
        pool,
    )
}

/// A local user named `nickname` with a Matrix identity.
pub(super) async fn account(pool: &PgPool, nickname: &str) -> User {
    let user = local_user(pool, nickname).await;
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    user
}

/// A token of `user` bound to a new device `device`.
pub(super) async fn signed(
    pool: &PgPool,
    state: &AppState,
    user: &User,
    nickname: &str,
    device: &str,
) -> Signed {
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
            user_id: Some(user.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let _device = matrix_device::upsert(pool, user.id, device, None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, device, token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
        device_id: device.to_owned(),
        bearer: format!("Bearer {}", token.token),
    }
}

/// A user named `nickname` with one device, `DEVICE1`.
pub(super) async fn user(pool: &PgPool, state: &AppState, nickname: &str) -> Signed {
    let account = account(pool, nickname).await;
    signed(pool, state, &account, nickname, "DEVICE1").await
}

/// The routes under test, with the room creation, joining and reading ones the tests use.
fn app(state: &AppState) -> Router {
    create::router(state)
        .merge(membership::router(state))
        .merge(router(state))
        .merge(messages::router())
        .with_state(state.clone())
}

/// Sends a request as `bearer`, reporting status and JSON body.
pub(super) async fn call(
    state: &AppState,
    method: &str,
    path: &str,
    bearer: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let response = app(state)
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header(CONTENT_TYPE, "application/json")
                .header(AUTHORIZATION, bearer)
                .body(Body::from(body.to_string()))
                .expect("a request"),
        )
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body reads")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A new private room made by `who`; returns its ID.
pub(super) async fn make_room(state: &AppState, who: &Signed) -> String {
    let (status, answer) = call(state, "POST", "/v3/createRoom", &who.bearer, &json!({})).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"].as_str().expect("a room_id").to_owned()
}

/// Sends `content` as `who` to `(room, event type, transaction ID)`.
async fn send_kind(
    state: &AppState,
    who: &Signed,
    (room_id, event_type, txn): (&str, &str, &str),
    content: &Value,
) -> (StatusCode, Value) {
    let path = format!("/v3/rooms/{room_id}/send/{event_type}/{txn}");
    call(state, "PUT", &path, &who.bearer, content).await
}

/// Sends the message `content` as `who` in `room_id` with the transaction `txn`.
pub(super) async fn send(
    state: &AppState,
    who: &Signed,
    room_id: &str,
    txn: &str,
    content: &Value,
) -> (StatusCode, Value) {
    send_kind(state, who, (room_id, "m.room.message", txn), content).await
}

/// A plain text message.
pub(super) fn text(body: &str) -> Value {
    json!({"msgtype": "m.text", "body": body})
}

/// How many accepted `m.room.message` events the room has.
pub(super) async fn message_count(state: &AppState, room_id: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM matrix_events
          WHERE room_id = $1 AND \"type\" = 'm.room.message' AND rejected_reason IS NULL",
    )
    .bind(room_id)
    .fetch_one(&state.db)
    .await
    .expect("the events count")
}

/// How many transactions are recorded.
pub(super) async fn txn_count(state: &AppState) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM matrix_event_txns")
        .fetch_one(&state.db)
        .await
        .expect("the transactions count")
}

#[tokio::test]
async fn a_sent_event_reads_back_with_its_transaction_id() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_read").await;
    let room = make_room(&state, &alice).await;

    let (status, answer) = send(&state, &alice, &room, "t1", &text("hi")).await;

    assert_eq!(status, StatusCode::OK, "the send answers: {answer}");
    let event_id = answer["event_id"].as_str().expect("an event_id");
    assert!(event_id.starts_with('$'), "an event ID: {event_id}");
    let path = format!("/v3/rooms/{room}/event/{event_id}");
    let (read_status, event) = call(&state, "GET", &path, &alice.bearer, &json!({})).await;
    assert_eq!(read_status, StatusCode::OK, "the event reads back: {event}");
    assert_eq!(event["content"], text("hi"), "the content");
    assert_eq!(event["sender"], alice.user_id, "the sender");
    assert_eq!(event["type"], "m.room.message", "the type");
    assert_eq!(
        event["unsigned"]["transaction_id"], "t1",
        "the sending device sees its transaction id"
    );
}

/// The event `event_id` in the `chunk` of a `/messages` page read as `who`.
async fn paged(state: &AppState, who: &Signed, room_id: &str, event_id: &str) -> Value {
    let path = format!("/v3/rooms/{room_id}/messages?dir=b&limit=50");
    let (status, page) = call(state, "GET", &path, &who.bearer, &json!({})).await;
    assert_eq!(status, StatusCode::OK, "/messages answers: {page}");
    page["chunk"]
        .as_array()
        .expect("a chunk")
        .iter()
        .find(|event| event["event_id"] == event_id)
        .expect("the event is in the chunk")
        .clone()
}

#[tokio::test]
async fn messages_shows_the_transaction_id_to_the_sending_device_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let account = account(db.pool(), "snd_paged").await;
    let phone = signed(db.pool(), &state, &account, "snd_paged", "PHONE").await;
    let laptop = signed(db.pool(), &state, &account, "snd_paged", "LAPTOP").await;
    let bob = user(db.pool(), &state, "snd_reader").await;
    let public = json!({"preset": "public_chat"});
    let (created, room_answer) =
        call(&state, "POST", "/v3/createRoom", &phone.bearer, &public).await;
    assert_eq!(created, StatusCode::OK, "createRoom answers: {room_answer}");
    let room = room_answer["room_id"].as_str().expect("a room_id");
    let join = format!("/v3/rooms/{room}/join");
    let (joined, join_answer) = call(&state, "POST", &join, &bob.bearer, &json!({})).await;
    assert_eq!(joined, StatusCode::OK, "bob joins: {join_answer}");
    let (sent, answer) = send(&state, &phone, room, "t1", &text("hi")).await;
    assert_eq!(sent, StatusCode::OK, "the send answers: {answer}");
    let event_id = answer["event_id"].as_str().expect("an event_id");

    let own = paged(&state, &phone, room, event_id).await;
    let other_device = paged(&state, &laptop, room, event_id).await;
    let other_user = paged(&state, &bob, room, event_id).await;

    assert_eq!(
        own["unsigned"]["transaction_id"], "t1",
        "the sending device sees its transaction id"
    );
    assert!(
        other_device["unsigned"].get("transaction_id").is_none(),
        "another device does not see it: {other_device}"
    );
    assert!(
        other_user["unsigned"].get("transaction_id").is_none(),
        "another user does not see it: {other_user}"
    );
}

#[tokio::test]
async fn a_retry_with_the_same_transaction_id_sends_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_retry").await;
    let room = make_room(&state, &alice).await;

    let first = send(&state, &alice, &room, "t1", &text("one")).await;
    let again = send(&state, &alice, &room, "t1", &text("one")).await;

    assert_eq!(first.0, StatusCode::OK, "the first send: {}", first.1);
    assert_eq!(again.0, StatusCode::OK, "the retry: {}", again.1);
    assert_eq!(first.1, again.1, "the same event ID comes back");
    assert_eq!(message_count(&state, &room).await, 1, "one event was sent");
    assert_eq!(txn_count(&state).await, 1, "one transaction is recorded");
}

#[tokio::test]
async fn another_device_with_the_same_transaction_id_sends_a_second_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let account = account(db.pool(), "snd_devices").await;
    let phone = signed(db.pool(), &state, &account, "snd_devices", "PHONE").await;
    let laptop = signed(db.pool(), &state, &account, "snd_devices", "LAPTOP").await;
    let room = make_room(&state, &phone).await;

    let from_phone = send(&state, &phone, &room, "t1", &text("a")).await;
    let from_laptop = send(&state, &laptop, &room, "t1", &text("b")).await;

    assert_eq!(from_phone.0, StatusCode::OK, "the phone: {}", from_phone.1);
    assert_eq!(
        from_laptop.0,
        StatusCode::OK,
        "the laptop: {}",
        from_laptop.1
    );
    assert_ne!(from_phone.1, from_laptop.1, "two different events");
    assert_eq!(message_count(&state, &room).await, 2, "both were sent");
    let phone_event = from_phone.1["event_id"].as_str().expect("an event_id");
    let path = format!("/v3/rooms/{room}/event/{phone_event}");
    let (_status, seen_by_laptop) = call(&state, "GET", &path, &laptop.bearer, &json!({})).await;
    assert!(
        seen_by_laptop["unsigned"].get("transaction_id").is_none(),
        "another device does not see the transaction id: {seen_by_laptop}"
    );
}

#[tokio::test]
async fn a_rejected_send_is_forbidden_and_records_no_transaction() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_owner").await;
    let bob = user(db.pool(), &state, "snd_outsider").await;
    let room = make_room(&state, &alice).await;

    let (status, answer) = send(&state, &bob, &room, "t1", &text("hi")).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "not in the room: {answer}");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "errcode");
    assert!(
        answer["error"]
            .as_str()
            .is_some_and(|text| !text.is_empty()),
        "the reason is given: {answer}"
    );
    assert_eq!(txn_count(&state).await, 0, "no transaction is recorded");
    assert_eq!(message_count(&state, &room).await, 0, "nothing was sent");
}

#[tokio::test]
async fn an_event_over_the_pdu_limit_is_too_large() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_big").await;
    let room = make_room(&state, &alice).await;

    let huge = "x".repeat(MAX_PDU_BYTES);
    let (status, answer) = send(&state, &alice, &room, "big", &text(&huge)).await;
    let roomy = "x".repeat(MAX_PDU_BYTES - 5_000);
    let (fits, fitting) = send(&state, &alice, &room, "ok", &text(&roomy)).await;

    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "too big: {answer}");
    assert_eq!(answer["errcode"], "M_TOO_LARGE", "errcode");
    assert_eq!(fits, StatusCode::OK, "room to spare fits: {fitting}");
    assert_eq!(message_count(&state, &room).await, 1, "only the small one");
    assert_eq!(
        txn_count(&state).await,
        1,
        "the refused send recorded nothing"
    );
}

/// The event ID of the room's current join rules.
async fn join_rules_event(state: &AppState, room_id: &str) -> String {
    current_state_event(&state.db, room_id, "m.room.join_rules", "")
        .await
        .expect("the state reads")
        .expect("the room has join rules")
        .event_id
}

#[tokio::test]
async fn a_state_type_sent_as_a_message_leaves_the_state_alone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_rules").await;
    let room = make_room(&state, &alice).await;
    let before = join_rules_event(&state, &room).await;
    let content = json!({"join_rule": "public"});

    let target = (room.as_str(), "m.room.join_rules", "j1");
    let (status, answer) = send_kind(&state, &alice, target, &content).await;

    assert_eq!(status, StatusCode::OK, "sent as a message: {answer}");
    let event_id = answer["event_id"].as_str().expect("an event_id");
    let path = format!("/v3/rooms/{room}/event/{event_id}");
    let (_status, event) = call(&state, "GET", &path, &alice.bearer, &json!({})).await;
    assert_eq!(event["content"], content, "the content is stored");
    assert!(
        event.get("state_key").is_none(),
        "not a state event: {event}"
    );
    assert_eq!(
        join_rules_event(&state, &room).await,
        before,
        "the join rule is unchanged"
    );
}

#[tokio::test]
async fn create_member_and_redaction_types_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_state").await;
    let room = make_room(&state, &alice).await;

    for kind in ["m.room.create", "m.room.member"] {
        let content = json!({"membership": "join"});
        let (status, answer) = send_kind(&state, &alice, (&room, kind, "s"), &content).await;
        assert_eq!(
            status,
            StatusCode::BAD_REQUEST,
            "{kind} is refused: {answer}"
        );
        assert_eq!(answer["errcode"], "M_INVALID_PARAM", "errcode of {kind}");
    }
    let target = (room.as_str(), "m.room.redaction", "r");
    let (status, answer) = send_kind(&state, &alice, target, &json!({})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "redactions: {answer}");
    assert_eq!(txn_count(&state).await, 0, "nothing was recorded");
}

#[tokio::test]
async fn encrypted_events_are_sent_with_opaque_content() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_enc").await;
    let room = make_room(&state, &alice).await;
    let opaque =
        json!({"algorithm": "m.megolm.v1.aes-sha2", "ciphertext": "abc", "session_id": "s"});

    let target = (room.as_str(), "m.room.encrypted", "e1");
    let (status, answer) = send_kind(&state, &alice, target, &opaque).await;

    assert_eq!(
        status,
        StatusCode::OK,
        "encrypted events are allowed: {answer}"
    );
    let event_id = answer["event_id"].as_str().expect("an event_id");
    let path = format!("/v3/rooms/{room}/event/{event_id}");
    let (_status, event) = call(&state, "GET", &path, &alice.bearer, &json!({})).await;
    assert_eq!(event["content"], opaque, "the content is stored as it came");
}

#[tokio::test]
async fn content_that_is_not_an_object_is_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_array").await;
    let room = make_room(&state, &alice).await;

    let (status, answer) = send(&state, &alice, &room, "a", &json!([1])).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "an array: {answer}");
    assert_eq!(answer["errcode"], "M_BAD_JSON", "errcode");
}

#[tokio::test]
async fn a_huge_integer_in_content_is_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_bigint").await;
    let room = make_room(&state, &alice).await;
    let content = json!({
        "msgtype": "m.text",
        "body": "big",
        "nested": [{"n": 9_007_199_254_740_992_i64}],
    });

    let (status, answer) = send(&state, &alice, &room, "big", &content).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "400: {answer}");
    assert_eq!(answer["errcode"], "M_BAD_JSON", "errcode");
    assert_eq!(txn_count(&state).await, 0, "no transaction is recorded");
    assert_eq!(message_count(&state, &room).await, 0, "nothing was sent");
}

#[tokio::test]
async fn an_unknown_room_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_nowhere").await;

    let (status, answer) = send(&state, &alice, "!nowhere:example.test", "t1", &text("hi")).await;

    assert_eq!(status, StatusCode::NOT_FOUND, "no such room: {answer}");
    assert_eq!(answer["errcode"], "M_NOT_FOUND", "errcode");
}

#[tokio::test]
async fn txn_id_for_finds_the_sending_devices_transaction_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let account = account(db.pool(), "snd_lookup").await;
    let phone = signed(db.pool(), &state, &account, "snd_lookup", "PHONE").await;
    let room = make_room(&state, &phone).await;
    let (_status, answer) = send(&state, &phone, &room, "t9", &text("a")).await;
    let event_id = answer["event_id"].as_str().expect("an event_id");

    let wanted = [event_id.to_owned(), "$unknown".to_owned()];

    let own = txn_id_for(&state.db, &phone.user_id, &phone.device_id, &wanted).await;
    let other_device = txn_id_for(&state.db, &phone.user_id, "LAPTOP", &wanted).await;
    let other_user = txn_id_for(&state.db, "@someone:example.test", "PHONE", &wanted).await;

    assert_eq!(
        own.expect("lookup"),
        HashMap::from([(event_id.to_owned(), "t9".to_owned())]),
        "the sender finds its event, and not the unknown one"
    );
    assert!(other_device.expect("lookup").is_empty(), "another device");
    assert!(other_user.expect("lookup").is_empty(), "another user");
}

#[tokio::test]
async fn sends_are_rate_limited_per_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = limited_state(db.pool());
    let alice = user(db.pool(), &state, "snd_rate_a").await;
    let bob = user(db.pool(), &state, "snd_rate_b").await;
    let room = make_room(&state, &alice).await;

    let first = send(&state, &alice, &room, "t1", &text("a")).await;
    let second = send(&state, &alice, &room, "t2", &text("b")).await;
    let other = send(&state, &bob, "!none:example.test", "t1", &text("c")).await;

    assert_eq!(first.0, StatusCode::OK, "the first fits: {}", first.1);
    assert_eq!(
        second.0,
        StatusCode::TOO_MANY_REQUESTS,
        "the second is over"
    );
    assert_eq!(second.1["errcode"], "M_LIMIT_EXCEEDED", "errcode");
    assert_ne!(
        other.0,
        StatusCode::TOO_MANY_REQUESTS,
        "another user has their own window"
    );
}

#[tokio::test]
async fn a_transaction_id_is_scoped_to_the_room_and_the_event_type() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "snd_scope").await;
    let room_a = make_room(&state, &alice).await;
    let room_b = make_room(&state, &alice).await;

    let in_a = send(&state, &alice, &room_a, "abc", &text("first")).await;
    let in_a_again = send(&state, &alice, &room_a, "abc", &text("second")).await;
    let in_b = send(&state, &alice, &room_b, "abc", &text("first")).await;
    let other_type = send_kind(
        &state,
        &alice,
        (&room_a, "m.room.notice", "abc"),
        &text("third"),
    )
    .await;

    assert_eq!(in_a.0, StatusCode::OK, "room A: {}", in_a.1);
    assert_eq!(
        in_a_again.1, in_a.1,
        "the same path and transaction id gives the first event, whatever the content"
    );
    assert_eq!(in_b.0, StatusCode::OK, "room B: {}", in_b.1);
    assert_ne!(in_b.1, in_a.1, "another room is another transaction");
    assert_eq!(other_type.0, StatusCode::OK, "other type: {}", other_type.1);
    assert_ne!(
        other_type.1, in_a.1,
        "another event type is another one too"
    );
    assert_eq!(
        message_count(&state, &room_a).await,
        1,
        "room A: one message"
    );
    assert_eq!(
        message_count(&state, &room_b).await,
        1,
        "room B: one message"
    );
}
