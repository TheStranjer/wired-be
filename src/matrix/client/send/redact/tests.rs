//! Tests of `PUT /rooms/{roomId}/redact/{eventId}/{txnId}`, through the area's own router.

use axum::{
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

use crate::{
    config::{Config, Toggle},
    matrix::{
        client::{rooms::create, send},
        events::{
            builder::{BuildRequest, build_event},
            check::Verdict,
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        media::test_rig::with_matrix,
        state::StateMap,
    },
    models::{
        matrix_account, matrix_device, matrix_event, matrix_room_state,
        matrix_state_group::{self, StateAt},
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// A Matrix-capable account with an access token.
struct Signed {
    /// The Matrix user ID of the account.
    user_id: String,
    /// The `Authorization` header value of its token.
    bearer: String,
}

/// Test state with Matrix on and the rate limiter off.
fn quiet_state(pool: &PgPool) -> AppState {
    with_matrix(
        app_state_with(pool, |config: &mut Config| {
            config.rate_limit.enabled = Toggle::new(false);
        }),
        pool,
    )
}

/// A user named `nickname` with a Matrix identity, a device and a token.
async fn signed(pool: &PgPool, state: &AppState, nickname: &str) -> Signed {
    let account = local_user(pool, nickname).await;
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
            user_id: Some(account.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let wrote = matrix_account::insert_new(pool, account.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, account.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, account.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
        bearer: format!("Bearer {}", token.token),
    }
}

/// Sends a request to the redaction and createRoom routes; reports status and JSON body.
async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    bearer: Option<&str>,
    body: &str,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(CONTENT_TYPE, "application/json");
    if let Some(value) = bearer {
        builder = builder.header(AUTHORIZATION, value);
    }
    let response = send::router(state)
        .merge(create::router(state))
        .with_state(state.clone())
        .oneshot(
            builder
                .body(Body::from(body.to_owned()))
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

/// Creates a room as `who` with `body` and returns its ID.
async fn create_room(state: &AppState, who: &Signed, body: &Value) -> String {
    let (status, answer) = call(
        state,
        "POST",
        "/v3/createRoom",
        Some(&who.bearer),
        &body.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"]
        .as_str()
        .expect("the answer has a room_id")
        .to_owned()
}

/// Sends the redaction of `target` in `room` as `who` with transaction `txn`.
async fn redact(
    state: &AppState,
    who: Option<&Signed>,
    (room, target, txn): (&str, &str, &str),
    body: &str,
) -> (StatusCode, Value) {
    let uri = format!("/v3/rooms/{room}/redact/{target}/{txn}");
    call(
        state,
        "PUT",
        &uri,
        who.map(|signed| signed.bearer.as_str()),
        body,
    )
    .await
}

/// Builds and persists an event by `sender`, which must be accepted; returns its ID.
async fn persist_as(
    state: &AppState,
    room: &str,
    sender: &str,
    (kind, state_key, content): (&str, Option<&str>, &Value),
) -> String {
    let pdu = build_event(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id: room,
            sender,
            event_type: kind,
            state_key,
            content,
            redacts: None,
        },
    )
    .await
    .expect("the event builds");
    let outcome = persist_event(state, pdu.version, &pdu, PersistOptions::default())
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
        "{kind} is accepted: {outcome:?}"
    );
    pdu.event_id
}

/// A message by `sender` in `room`.
async fn message(state: &AppState, room: &str, sender: &str, body: &str) -> String {
    persist_as(
        state,
        room,
        sender,
        ("m.room.message", None, &json!({"body": body})),
    )
    .await
}

/// Makes `who` join `room`, which must be open to them.
async fn join(state: &AppState, room: &str, who: &Signed) {
    let _id = persist_as(
        state,
        room,
        &who.user_id,
        (
            "m.room.member",
            Some(&who.user_id),
            &json!({"membership": "join"}),
        ),
    )
    .await;
}

/// The stored event `event_id`.
async fn row(state: &AppState, event_id: &str) -> matrix_event::MatrixEvent {
    matrix_event::get(&state.db, event_id)
        .await
        .expect("the event reads")
        .expect("the event is stored")
}

/// A public room by `alice` that `bob` joined, and `bob`'s power level there.
async fn shared_room(
    state: &AppState,
    alice: &Signed,
    bob: &Signed,
    bob_level: i64,
    version: &str,
) -> String {
    let room = create_room(
        state,
        alice,
        &json!({
            "preset": "public_chat",
            "room_version": version,
            "power_level_content_override": {"users": {bob.user_id.clone(): bob_level}},
        }),
    )
    .await;
    join(state, &room, bob).await;
    room
}

/// The room state just after the event `event_id`.
async fn state_after(state: &AppState, event_id: &str) -> StateMap {
    let mut conn = state.db.acquire().await.expect("a connection");
    matrix_state_group::state_for_event(&mut conn, event_id, StateAt::After)
        .await
        .expect("the state reads")
        .expect("the event has a state")
}

/// How many redaction events the room holds.
async fn redaction_count(state: &AppState, room: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM matrix_events WHERE room_id = $1 AND \"type\" = 'm.room.redaction'",
    )
    .bind(room)
    .fetch_one(&state.db)
    .await
    .expect("the count reads")
}

#[tokio::test]
async fn a_user_redacts_their_own_message_without_power() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_own_a").await;
    let bob = signed(db.pool(), &state, "rd_own_b").await;
    let room = shared_room(&state, &alice, &bob, 0, "11").await;
    let target = message(&state, &room, &bob.user_id, "oops").await;

    let (status, answer) = redact(
        &state,
        Some(&bob),
        (&room, &target, "t1"),
        &json!({"reason": "typo"}).to_string(),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    let redaction_id = answer["event_id"].as_str().expect("an event_id");
    assert_eq!(
        row(&state, &target).await.redacted_by.as_deref(),
        Some(redaction_id),
        "the message is marked"
    );
    let pdu = row(&state, redaction_id).await.json;
    assert_eq!(pdu["type"], "m.room.redaction", "the event type");
    assert_eq!(pdu["sender"], json!(bob.user_id), "sent by bob");
    assert_eq!(pdu["content"]["redacts"], json!(target), "v11 shape");
    assert_eq!(pdu["content"]["reason"], "typo", "the reason");
    assert!(pdu.get("redacts").is_none(), "no top-level redacts");
}

#[tokio::test]
async fn someone_elses_message_needs_power() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_other_a").await;
    let bob = signed(db.pool(), &state, "rd_other_b").await;
    let room = shared_room(&state, &alice, &bob, 0, "11").await;
    let target = message(&state, &room, &alice.user_id, "mine").await;

    let (status, answer) = redact(&state, Some(&bob), (&room, &target, "t1"), "{}").await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{answer}");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "the Matrix error");
    assert_eq!(row(&state, &target).await.redacted_by, None, "untouched");
    assert_eq!(redaction_count(&state, &room).await, 0, "nothing was sent");
}

#[tokio::test]
async fn a_moderator_and_the_creator_redact_anyones_message() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_mod_a").await;
    let bob = signed(db.pool(), &state, "rd_mod_b").await;
    let room = shared_room(&state, &alice, &bob, 50, "11").await;
    let by_alice = message(&state, &room, &alice.user_id, "from alice").await;
    let by_bob = message(&state, &room, &bob.user_id, "from bob").await;

    let (moderator, _) = redact(&state, Some(&bob), (&room, &by_alice, "t1"), "{}").await;
    let (creator, _) = redact(&state, Some(&alice), (&room, &by_bob, "t2"), "{}").await;

    assert_eq!(moderator, StatusCode::OK, "level 50 reaches redact");
    assert_eq!(creator, StatusCode::OK, "level 100");
    assert!(
        row(&state, &by_alice).await.redacted_by.is_some(),
        "alice's"
    );
    assert!(row(&state, &by_bob).await.redacted_by.is_some(), "bob's");
}

#[tokio::test]
async fn a_version_ten_room_gets_the_top_level_redacts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_v10_a").await;
    let bob = signed(db.pool(), &state, "rd_v10_b").await;
    let room = shared_room(&state, &alice, &bob, 0, "10").await;
    let target = message(&state, &room, &bob.user_id, "oops").await;

    let (status, answer) = redact(&state, Some(&bob), (&room, &target, "t1"), "{}").await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    let redaction_id = answer["event_id"].as_str().expect("an event_id");
    let pdu = row(&state, redaction_id).await.json;
    assert_eq!(pdu["redacts"], json!(target), "top-level in v10");
    assert!(
        pdu["content"].get("redacts").is_none(),
        "not in the content"
    );
    assert_eq!(
        row(&state, &target).await.redacted_by.as_deref(),
        Some(redaction_id),
        "the message is marked"
    );
}

#[tokio::test]
async fn a_retried_transaction_answers_with_the_first_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_txn_a").await;
    let room = create_room(&state, &alice, &json!({})).await;
    let target = message(&state, &room, &alice.user_id, "hello").await;
    let other = message(&state, &room, &alice.user_id, "other").await;

    let (_, first) = redact(&state, Some(&alice), (&room, &target, "txn"), "{}").await;
    let (status, retry) = redact(&state, Some(&alice), (&room, &target, "txn"), "{}").await;
    let (_, fresh) = redact(&state, Some(&alice), (&room, &target, "txn2"), "{}").await;
    let (_, elsewhere) = redact(&state, Some(&alice), (&room, &other, "txn3"), "{}").await;

    assert_eq!(status, StatusCode::OK, "{retry}");
    assert_eq!(first["event_id"], retry["event_id"], "same transaction");
    assert_ne!(first["event_id"], fresh["event_id"], "new transaction");
    assert_ne!(
        first["event_id"], elsewhere["event_id"],
        "another target in a new transaction"
    );
    assert_eq!(
        redaction_count(&state, &room).await,
        3,
        "no event for the retry"
    );
}

#[tokio::test]
async fn a_transaction_id_is_scoped_to_the_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_dev_a").await;
    let bob = signed(db.pool(), &state, "rd_dev_b").await;
    let room = shared_room(&state, &alice, &bob, 0, "11").await;
    let by_alice = message(&state, &room, &alice.user_id, "a").await;
    let by_bob = message(&state, &room, &bob.user_id, "b").await;

    let (_, first) = redact(&state, Some(&alice), (&room, &by_alice, "same"), "{}").await;
    let (status, second) = redact(&state, Some(&bob), (&room, &by_bob, "same"), "{}").await;

    assert_eq!(status, StatusCode::OK, "{second}");
    assert_ne!(first["event_id"], second["event_id"], "two senders");
}

#[tokio::test]
async fn an_unknown_target_is_pending_for_a_moderator_and_not_found_for_others() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_unk_a").await;
    let bob = signed(db.pool(), &state, "rd_unk_b").await;
    let room = shared_room(&state, &alice, &bob, 0, "11").await;
    let unknown = "$abcdefghijklmnopqrstuvwxyz0123456789ABCDEFG";

    let (moderator, answer) = redact(&state, Some(&alice), (&room, unknown, "t1"), "{}").await;
    let (powerless, missing) = redact(&state, Some(&bob), (&room, unknown, "t2"), "{}").await;

    assert_eq!(moderator, StatusCode::OK, "{answer}");
    let pending = crate::models::matrix_redaction::pending_for(&state.db, unknown)
        .await
        .expect("the pending redaction reads");
    assert_eq!(
        pending.as_deref(),
        answer["event_id"].as_str(),
        "the redaction waits for its target"
    );
    assert_eq!(powerless, StatusCode::NOT_FOUND, "{missing}");
    assert_eq!(missing["errcode"], "M_NOT_FOUND", "the Matrix error");
}

#[tokio::test]
async fn a_target_in_another_room_is_a_bad_request() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_cross_a").await;
    let here = create_room(&state, &alice, &json!({})).await;
    let there = create_room(&state, &alice, &json!({})).await;
    let target = message(&state, &there, &alice.user_id, "elsewhere").await;

    let (status, answer) = redact(&state, Some(&alice), (&here, &target, "t1"), "{}").await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(row(&state, &target).await.redacted_by, None, "untouched");
}

#[tokio::test]
async fn a_state_event_is_redacted_in_place() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_state_a").await;
    let room = create_room(&state, &alice, &json!({"topic": "plans"})).await;
    let topic = matrix_room_state::current_state_event(&state.db, &room, "m.room.topic", "")
        .await
        .expect("the state reads")
        .expect("the topic is set")
        .event_id;

    let (status, answer) = redact(&state, Some(&alice), (&room, &topic, "t1"), "{}").await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    let after = matrix_room_state::current_state_event(&state.db, &room, "m.room.topic", "")
        .await
        .expect("the state reads")
        .expect("the slot is still filled");
    assert_eq!(after.event_id, topic, "the state still points at the event");
    assert_eq!(
        after.redacted_by.as_deref(),
        answer["event_id"].as_str(),
        "marked redacted"
    );
    let held = state_after(&state, answer["event_id"].as_str().expect("an event_id")).await;
    assert!(
        held.values().any(|id| id.as_str() == topic),
        "the state after the redaction keeps the topic event"
    );
}

#[tokio::test]
async fn the_create_event_and_non_members_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_ref_a").await;
    let carol = signed(db.pool(), &state, "rd_ref_c").await;
    let room = create_room(&state, &alice, &json!({})).await;
    let create = matrix_room_state::current_state_event(&state.db, &room, "m.room.create", "")
        .await
        .expect("the state reads")
        .expect("the create event")
        .event_id;
    let target = message(&state, &room, &alice.user_id, "hello").await;

    let (of_create, create_answer) =
        redact(&state, Some(&alice), (&room, &create, "t1"), "{}").await;
    let (outsider, outsider_answer) =
        redact(&state, Some(&carol), (&room, &target, "t2"), "{}").await;

    assert_eq!(of_create, StatusCode::FORBIDDEN, "{create_answer}");
    assert_eq!(outsider, StatusCode::FORBIDDEN, "{outsider_answer}");
    assert_eq!(redaction_count(&state, &room).await, 0, "nothing was sent");
}

#[tokio::test]
async fn bad_requests_are_refused_in_the_matrix_shape() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "rd_bad_a").await;
    let room = create_room(&state, &alice, &json!({})).await;
    let target = message(&state, &room, &alice.user_id, "hello").await;

    let (anonymous, _) = redact(&state, None, (&room, &target, "t1"), "{}").await;
    let (bad_id, bad_id_answer) = redact(&state, Some(&alice), (&room, "nope", "t2"), "{}").await;
    let (not_json, not_json_answer) =
        redact(&state, Some(&alice), (&room, &target, "t3"), "{nope").await;
    let (bad_reason, bad_reason_answer) = redact(
        &state,
        Some(&alice),
        (&room, &target, "t4"),
        &json!({"reason": 4}).to_string(),
    )
    .await;
    let (unknown_room, _) = redact(
        &state,
        Some(&alice),
        ("!nowhere:example.org", &target, "t5"),
        "{}",
    )
    .await;
    let (empty, empty_answer) = redact(&state, Some(&alice), (&room, &target, "t6"), "").await;

    assert_eq!(anonymous, StatusCode::UNAUTHORIZED, "no token");
    assert_eq!(bad_id, StatusCode::BAD_REQUEST, "{bad_id_answer}");
    assert_eq!(bad_id_answer["errcode"], "M_INVALID_PARAM", "bad event id");
    assert_eq!(not_json, StatusCode::BAD_REQUEST, "{not_json_answer}");
    assert_eq!(not_json_answer["errcode"], "M_NOT_JSON", "not JSON");
    assert_eq!(bad_reason, StatusCode::BAD_REQUEST, "{bad_reason_answer}");
    assert_eq!(bad_reason_answer["errcode"], "M_BAD_JSON", "reason type");
    assert_eq!(unknown_room, StatusCode::FORBIDDEN, "a room we are not in");
    assert_eq!(
        empty,
        StatusCode::OK,
        "an empty body is allowed: {empty_answer}"
    );
}
