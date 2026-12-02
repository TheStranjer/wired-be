//! Tests of the room state endpoints, through the create and state routers.

mod canonical_alias;
mod guards;
mod members;
mod rules;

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

use super::router;
use crate::{
    config::{Config, Toggle},
    matrix::{
        client::rooms::{create, members as listing},
        events::{
            builder::{BuildRequest, build_event},
            check::Verdict,
            clock::SystemEventClock,
            persist::{PersistOptions, PersistOutcome, persist_event},
        },
        media::test_rig::with_matrix,
    },
    models::{
        matrix_account, matrix_device, matrix_room_state,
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

/// `text` as one URL path segment.
fn enc(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte {
            b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'.' | b'-' | b'_' => {
                char::from(byte).to_string()
            }
            other => format!("%{other:02X}"),
        })
        .collect()
}

/// The path of the state slot `kind` / `key` of `room`.
fn slot_path(room: &str, kind: &str, key: &str) -> String {
    format!("/v3/rooms/{}/state/{kind}/{}", enc(room), enc(key))
}

/// Sends one request, reporting status and JSON body.
async fn call(
    state: &AppState,
    method: &str,
    uri: &str,
    who: &Signed,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let routes: Router = Router::new()
        .merge(create::router(state))
        .merge(listing::router())
        .merge(router())
        .with_state(state.clone());
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(AUTHORIZATION, &who.bearer)
        .header(CONTENT_TYPE, "application/json");
    let payload = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
    let response = routes
        .oneshot(builder.body(payload).expect("a request"))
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

/// A `GET` of `uri` as `who`, which must answer `want`; returns the body.
async fn get(state: &AppState, uri: &str, who: &Signed, want: StatusCode) -> Value {
    let (status, answer) = call(state, "GET", uri, who, None).await;
    assert_eq!(status, want, "GET {uri} answers: {answer}");
    answer
}

/// A `PUT` of `body` to `uri` as `who`, which must answer `want`; returns the body.
async fn put(state: &AppState, uri: &str, who: &Signed, body: &Value, want: StatusCode) -> Value {
    let (status, answer) = call(state, "PUT", uri, who, Some(body)).await;
    assert_eq!(status, want, "PUT {uri} answers: {answer}");
    answer
}

/// A room made by `who` from the `createRoom` body `body`; returns its ID.
async fn make_room(state: &AppState, who: &Signed, body: &Value) -> String {
    let (status, answer) = call(state, "POST", "/v3/createRoom", who, Some(body)).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"].as_str().expect("a room_id").to_owned()
}

/// Sends the state event `kind` / `key` as `sender`, bypassing the endpoint; returns its ID.
async fn send_as(
    state: &AppState,
    room: &str,
    sender: &str,
    slot: (&str, &str),
    content: &Value,
) -> String {
    let pdu = build_event(
        state,
        &SystemEventClock,
        &BuildRequest {
            room_id: room,
            sender,
            event_type: slot.0,
            state_key: Some(slot.1),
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
        "the event is accepted: {outcome:?}"
    );
    pdu.event_id
}

/// Invites `guest` to `room` as `host`, and has the guest join.
async fn bring_in(state: &AppState, room: &str, host: &Signed, guest: &Signed) {
    let slot = ("m.room.member", guest.user_id.as_str());
    let _invite = send_as(
        state,
        room,
        &host.user_id,
        slot,
        &json!({"membership": "invite"}),
    )
    .await;
    let _join = send_as(
        state,
        room,
        &guest.user_id,
        slot,
        &json!({"membership": "join"}),
    )
    .await;
}

/// The number of stored events of the room with the type `kind`.
async fn count_of(state: &AppState, room: &str, kind: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM matrix_events WHERE room_id = $1 AND \"type\" = $2",
    )
    .bind(room)
    .bind(kind)
    .fetch_one(&state.db)
    .await
    .expect("the count reads")
}

#[tokio::test]
async fn set_then_get_a_state_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_set").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let uri = slot_path(&room, "org.example.thing", "key one");

    let answer = put(&state, &uri, &alice, &json!({"a": 1}), StatusCode::OK).await;
    let event_id = answer["event_id"].as_str().expect("an event_id");
    let stored =
        matrix_room_state::current_state_event(&state.db, &room, "org.example.thing", "key one")
            .await
            .expect("the slot reads")
            .expect("the slot is set");
    assert_eq!(stored.event_id, event_id, "the answer names the new event");

    let content = get(&state, &uri, &alice, StatusCode::OK).await;
    assert_eq!(content, json!({"a": 1}), "the content only");
}

#[tokio::test]
async fn unchanged_content_sends_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_same").await;
    let room = make_room(&state, &alice, &json!({})).await;
    let uri = slot_path(&room, "m.room.topic", "");
    let body = json!({"topic": "Same"});

    let first = put(&state, &uri, &alice, &body, StatusCode::OK).await;
    let second = put(&state, &uri, &alice, &body, StatusCode::OK).await;

    assert_eq!(second["event_id"], first["event_id"], "the same event");
    assert_eq!(count_of(&state, &room, "m.room.topic").await, 1, "one send");
    let changed = json!({"topic": "New"});
    let other = put(&state, &uri, &alice, &changed, StatusCode::OK).await;
    assert_ne!(
        other["event_id"], first["event_id"],
        "new content, new event"
    );
    assert_eq!(
        count_of(&state, &room, "m.room.topic").await,
        2,
        "two sends"
    );
}

#[tokio::test]
async fn format_event_returns_the_whole_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_event").await;
    let room = make_room(&state, &alice, &json!({"name": "Named"})).await;
    let uri = slot_path(&room, "m.room.name", "");

    let as_event = format!("{uri}?format=event");
    let event = get(&state, &as_event, &alice, StatusCode::OK).await;
    assert_eq!(event["type"], "m.room.name");
    assert_eq!(event["state_key"], "");
    assert_eq!(event["sender"], alice.user_id.as_str());
    assert_eq!(event["room_id"], room.as_str());
    assert_eq!(event["content"], json!({"name": "Named"}));
    assert!(event["event_id"].is_string(), "an event ID: {event}");

    let as_content = format!("{uri}?format=content");
    let content = get(&state, &as_content, &alice, StatusCode::OK).await;
    assert_eq!(content, json!({"name": "Named"}), "the content only");
    let unknown = format!("{uri}?format=nope");
    let bad = get(&state, &unknown, &alice, StatusCode::BAD_REQUEST).await;
    assert_eq!(bad["errcode"], "M_INVALID_PARAM");
}

#[tokio::test]
async fn an_absent_slot_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_absent").await;
    let room = make_room(&state, &alice, &json!({})).await;

    let uri = slot_path(&room, "m.room.topic", "");
    let body = get(&state, &uri, &alice, StatusCode::NOT_FOUND).await;

    assert_eq!(body["errcode"], "M_NOT_FOUND");
}

#[tokio::test]
async fn the_state_list_has_every_current_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "st_list").await;
    let room = make_room(&state, &alice, &json!({"name": "Listed", "topic": "Up"})).await;
    let uri = format!("/v3/rooms/{}/state", enc(&room));

    let list = get(&state, &uri, &alice, StatusCode::OK).await;

    let events = list.as_array().expect("an array");
    let expected = matrix_room_state::current_state_entries(&state.db, &room)
        .await
        .expect("the current state reads");
    assert_eq!(events.len(), expected.len(), "one event per slot: {list}");
    let found = |kind: &str, key: &str| {
        events
            .iter()
            .find(|event| event["type"] == kind && event["state_key"] == key)
    };
    for (kind, key) in [
        ("m.room.create", ""),
        ("m.room.power_levels", ""),
        ("m.room.join_rules", ""),
        ("m.room.name", ""),
        ("m.room.topic", ""),
        ("m.room.member", alice.user_id.as_str()),
    ] {
        assert!(found(kind, key).is_some(), "{kind} {key} is listed: {list}");
    }
    let name = found("m.room.name", "").expect("the name is listed");
    assert_eq!(name["content"], json!({"name": "Listed"}));
    assert!(name["event_id"].is_string(), "client events carry IDs");
}
