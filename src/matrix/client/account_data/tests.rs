//! Tests of the account data and tag endpoints, through their router.

use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{Method, Request, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use sqlx::PgPool;
use tower::ServiceExt as _;

use super::*;
use crate::{
    config::Config,
    matrix::{
        state_handle::MatrixState,
        sync::{account_data::account_data_since, notifier::WakeReason},
    },
    models::{
        matrix_account, matrix_device,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    test_fixtures::local_user,
    test_support::app_state,
};

/// A signed-in Matrix account.
struct Who {
    /// The access token.
    token: String,
    /// The full Matrix user ID.
    user_id: String,
}

impl Who {
    /// The user ID as it appears in a URL path.
    fn in_path(&self) -> String {
        escape(&self.user_id)
    }
}

/// `text` with the characters Matrix IDs use escaped for a URL path.
fn escape(text: &str) -> String {
    text.replace('@', "%40")
        .replace('!', "%21")
        .replace(':', "%3A")
}

/// A state over `pool` that runs Matrix, so writes notify.
async fn matrix_app(pool: &PgPool) -> AppState {
    let config = Config::for_tests();
    let http = app_state(pool).http_client;
    let matrix = MatrixState::load(pool, &config.matrix, &http)
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..app_state(pool)
    }
}

/// A user named `nickname` with a Matrix account and a device bound to a fresh token.
async fn signed(state: &AppState, nickname: &str) -> Who {
    let pool = &state.db;
    let user = local_user(pool, nickname).await;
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
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Who {
        token: token.token,
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
    }
}

/// Sends `method` `uri` with `body` as `token` (no `Authorization` without one).
async fn send(
    state: &AppState,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(value) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {value}"));
    }
    let payload = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
    let response = router()
        .with_state(state.clone())
        .oneshot(builder.body(payload).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// `GET uri` as `who`.
async fn get_as(state: &AppState, who: &Who, uri: &str) -> (StatusCode, Value) {
    send(state, Method::GET, uri, Some(&who.token), None).await
}

/// `PUT uri` with `body` as `who`.
async fn put_as(state: &AppState, who: &Who, uri: &str, body: &Value) -> (StatusCode, Value) {
    send(state, Method::PUT, uri, Some(&who.token), Some(body)).await
}

/// `DELETE uri` as `who`.
async fn delete_as(state: &AppState, who: &Who, uri: &str) -> (StatusCode, Value) {
    send(state, Method::DELETE, uri, Some(&who.token), None).await
}

/// The global account data URL of `who` for `event_type`.
fn global_uri(who: &Who, event_type: &str) -> String {
    format!("/v3/user/{}/account_data/{event_type}", who.in_path())
}

/// The per-room account data URL of `who` for `room` and `event_type`.
fn room_uri(who: &Who, room: &str, event_type: &str) -> String {
    format!(
        "/v3/user/{}/rooms/{}/account_data/{event_type}",
        who.in_path(),
        escape(room)
    )
}

/// The tags URL of `who` in `room`, with an optional `tag` suffix.
fn tags_uri(who: &Who, room: &str, tag: Option<&str>) -> String {
    let base = format!("/v3/user/{}/rooms/{}/tags", who.in_path(), escape(room));
    match tag {
        Some(name) => format!("{base}/{name}"),
        None => base,
    }
}

/// Asserts a response's status and `errcode`.
fn assert_error(result: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(result.0, status, "status of {}", result.1);
    assert_eq!(result.1["errcode"], errcode, "errcode of {}", result.1);
}

/// The room the tests write in.
const ROOM: &str = "!room:test";

#[tokio::test]
async fn global_account_data_is_set_and_read_back() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;
    let uri = global_uri(&alice, "m.direct");
    let content = json!({ "@bob:test": [ROOM] });

    let put = put_as(&state, &alice, &uri, &content).await;
    assert_eq!(put, (StatusCode::OK, json!({})), "the PUT answers {{}}");

    let got = get_as(&state, &alice, &uri).await;
    assert_eq!(
        got,
        (StatusCode::OK, content),
        "the GET returns the content"
    );
}

#[tokio::test]
async fn room_account_data_is_set_and_read_back() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;
    let uri = room_uri(&alice, ROOM, "org.example.note");
    let content = json!({ "note": "hello" });

    let put = put_as(&state, &alice, &uri, &content).await;
    assert_eq!(put, (StatusCode::OK, json!({})), "the PUT answers {{}}");

    let got = get_as(&state, &alice, &uri).await;
    assert_eq!(
        got,
        (StatusCode::OK, content),
        "the GET returns the content"
    );
    let global = get_as(&state, &alice, &global_uri(&alice, "org.example.note")).await;
    assert_error(&global, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

#[tokio::test]
async fn a_missing_entry_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;

    let global = get_as(&state, &alice, &global_uri(&alice, "org.example.none")).await;
    let room = get_as(&state, &alice, &room_uri(&alice, ROOM, "org.example.none")).await;

    assert_error(&global, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_error(&room, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

#[tokio::test]
async fn someone_elses_data_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;
    let bob = signed(&state, "bob").await;
    let secret = json!({ "secret": true });
    let stored = put_as(&state, &bob, &global_uri(&bob, "org.example.x"), &secret).await;
    assert_eq!(stored.0, StatusCode::OK, "Bob's own write works");

    for uri in [
        global_uri(&bob, "org.example.x"),
        room_uri(&bob, ROOM, "org.example.x"),
        tags_uri(&bob, ROOM, None),
    ] {
        let read = get_as(&state, &alice, &uri).await;
        assert_error(&read, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    }
    for uri in [
        global_uri(&bob, "org.example.x"),
        room_uri(&bob, ROOM, "org.example.x"),
        tags_uri(&bob, ROOM, Some("u.mine")),
    ] {
        let write = put_as(&state, &alice, &uri, &json!({})).await;
        assert_error(&write, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    }
    let removal = delete_as(&state, &alice, &tags_uri(&bob, ROOM, Some("u.mine"))).await;
    assert_error(&removal, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let intact = get_as(&state, &bob, &global_uri(&bob, "org.example.x")).await;
    assert_eq!(intact, (StatusCode::OK, secret), "Bob's data is untouched");
}

#[tokio::test]
async fn a_request_without_a_token_is_unauthorized() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;

    let result = send(
        &state,
        Method::GET,
        &global_uri(&alice, "m.direct"),
        None,
        None,
    )
    .await;

    assert_error(&result, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}

#[tokio::test]
async fn server_managed_types_cannot_be_set_by_clients() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;

    for event_type in ["m.fully_read", "m.push_rules"] {
        let global = put_as(&state, &alice, &global_uri(&alice, event_type), &json!({})).await;
        assert_error(&global, StatusCode::METHOD_NOT_ALLOWED, "M_BAD_JSON");
        let room = put_as(
            &state,
            &alice,
            &room_uri(&alice, ROOM, event_type),
            &json!({}),
        )
        .await;
        assert_error(&room, StatusCode::METHOD_NOT_ALLOWED, "M_BAD_JSON");
        let read = get_as(&state, &alice, &global_uri(&alice, event_type)).await;
        assert_error(&read, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    }
}

#[tokio::test]
async fn server_managed_types_can_still_be_read() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;
    let marker = json!({ "event_id": "$read:test" });
    let key = AccountDataKey {
        user_id: &alice.user_id,
        room_id: Some(ROOM),
        event_type: "m.fully_read",
    };
    set_account_data(&state, &key, &marker).await.unwrap();

    let got = get_as(&state, &alice, &room_uri(&alice, ROOM, "m.fully_read")).await;

    assert_eq!(
        got,
        (StatusCode::OK, marker),
        "the server's own write reads"
    );
}

#[tokio::test]
async fn a_body_that_is_not_an_object_is_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;

    let list = put_as(
        &state,
        &alice,
        &global_uri(&alice, "org.example.x"),
        &json!([1]),
    )
    .await;
    assert_error(&list, StatusCode::BAD_REQUEST, "M_BAD_JSON");
    let text = put_as(
        &state,
        &alice,
        &global_uri(&alice, "org.example.x"),
        &json!("a"),
    )
    .await;
    assert_error(&text, StatusCode::BAD_REQUEST, "M_BAD_JSON");

    let raw = Request::put(global_uri(&alice, "org.example.x"))
        .header(AUTHORIZATION, format!("Bearer {}", alice.token))
        .body(Body::from("{not json"))
        .unwrap();
    let response = router()
        .with_state(state.clone())
        .oneshot(raw)
        .await
        .unwrap();
    assert_eq!(
        response.status(),
        StatusCode::BAD_REQUEST,
        "unparseable body"
    );
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["errcode"], "M_NOT_JSON", "errcode of {body}");
}

#[tokio::test]
async fn an_invalid_room_id_is_an_invalid_param() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;

    for room in ["room:test", "!"] {
        let uri = format!(
            "/v3/user/{}/rooms/{room}/account_data/org.example.x",
            alice.in_path()
        );
        let read = get_as(&state, &alice, &uri).await;
        assert_error(&read, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
        let write = put_as(&state, &alice, &uri, &json!({})).await;
        assert_error(&write, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    }
    let tags = get_as(&state, &alice, &tags_uri(&alice, "nonsense", None)).await;
    assert_error(&tags, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

#[tokio::test]
async fn the_tag_lifecycle() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;

    let empty = get_as(&state, &alice, &tags_uri(&alice, ROOM, None)).await;
    assert_eq!(
        empty,
        (StatusCode::OK, json!({ "tags": {} })),
        "no tags yet"
    );

    let favourite = put_as(
        &state,
        &alice,
        &tags_uri(&alice, ROOM, Some("m.favourite")),
        &json!({ "order": 0.1 }),
    )
    .await;
    assert_eq!(
        favourite,
        (StatusCode::OK, json!({})),
        "the PUT answers {{}}"
    );
    let work = put_as(
        &state,
        &alice,
        &tags_uri(&alice, ROOM, Some("u.work")),
        &json!({}),
    )
    .await;
    assert_eq!(work.0, StatusCode::OK, "a tag without an order");

    let both = get_as(&state, &alice, &tags_uri(&alice, ROOM, None)).await;
    let expected = json!({ "tags": { "m.favourite": { "order": 0.1 }, "u.work": {} } });
    assert_eq!(both, (StatusCode::OK, expected.clone()), "both tags listed");
    let as_data = get_as(&state, &alice, &room_uri(&alice, ROOM, "m.tag")).await;
    assert_eq!(as_data, (StatusCode::OK, expected), "stored as m.tag data");

    let replaced = put_as(
        &state,
        &alice,
        &tags_uri(&alice, ROOM, Some("m.favourite")),
        &json!({ "order": 0.9 }),
    )
    .await;
    assert_eq!(replaced.0, StatusCode::OK, "a tag can be set again");
    let removed = delete_as(&state, &alice, &tags_uri(&alice, ROOM, Some("u.work"))).await;
    assert_eq!(
        removed,
        (StatusCode::OK, json!({})),
        "the DELETE answers {{}}"
    );
    let left = get_as(&state, &alice, &tags_uri(&alice, ROOM, None)).await;
    assert_eq!(
        left,
        (
            StatusCode::OK,
            json!({ "tags": { "m.favourite": { "order": 0.9 } } })
        ),
        "the replaced tag stays, the removed one is gone"
    );

    let again = delete_as(&state, &alice, &tags_uri(&alice, ROOM, Some("u.work"))).await;
    assert_eq!(again.0, StatusCode::OK, "removing a missing tag is fine");
    let elsewhere = get_as(&state, &alice, &tags_uri(&alice, "!other:test", None)).await;
    assert_eq!(
        elsewhere,
        (StatusCode::OK, json!({ "tags": {} })),
        "another room has no tags"
    );
}

#[tokio::test]
async fn a_tag_name_over_255_bytes_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(&state, "alice").await;
    let longest = "t".repeat(255);
    let too_long = "t".repeat(256);

    let fits = put_as(
        &state,
        &alice,
        &tags_uri(&alice, ROOM, Some(&longest)),
        &json!({}),
    )
    .await;
    assert_eq!(fits.0, StatusCode::OK, "255 bytes is allowed");
    let refused = put_as(
        &state,
        &alice,
        &tags_uri(&alice, ROOM, Some(&too_long)),
        &json!({}),
    )
    .await;
    assert_error(&refused, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

#[tokio::test]
async fn a_put_is_a_change_since_and_wakes_the_waiter() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = signed(&state, "alice").await;
    let notifier = state.matrix.as_ref().unwrap().notifier.clone();
    let user_id = alice.user_id.clone();
    let waiter = tokio::spawn(async move {
        notifier
            .wait_for_change(&user_id, &[], Duration::from_secs(60))
            .await
    });
    tokio::task::yield_now().await;

    let put = put_as(
        &state,
        &alice,
        &global_uri(&alice, "org.example.live"),
        &json!({ "v": 1 }),
    )
    .await;
    assert_eq!(put.0, StatusCode::OK, "the PUT works");

    let reason = tokio::time::timeout(Duration::from_secs(30), waiter)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reason, WakeReason::Woken, "the PUT woke the waiter");
    let changes = account_data_since(db.pool(), &alice.user_id, 0)
        .await
        .unwrap();
    assert_eq!(
        changes.global,
        vec![json!({ "type": "org.example.live", "content": { "v": 1 } })],
        "the write is a change since the start"
    );
}
