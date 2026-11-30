//! Tests of the report endpoints, through the real router and database.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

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
    models::{
        matrix_account, matrix_device,
        matrix_event::{self, MatrixEvent, NewMatrixEvent},
        matrix_report::{self, MatrixReport, MatrixReportKind},
        matrix_room_state::{StateChange, apply_current_state_delta},
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    rate_limit::{MATRIX_REPORT, RateLimit, RateLimiter},
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// A private room the tests share.
const ROOM: &str = "!reports:example.test";

/// A user who can call the Matrix API.
struct Caller {
    /// The access token string.
    token: String,
    /// The Matrix user ID.
    mxid: String,
}

/// One event to store.
struct Stored<'a> {
    /// The room it belongs to.
    room: &'a str,
    /// Its ID.
    id: &'a str,
    /// Its type.
    kind: &'a str,
    /// Its state key, for a state event.
    state_key: Option<&'a str>,
    /// Who sent it.
    sender: &'a str,
    /// Its content.
    content: Value,
}

/// State with the rate limiter off, over `pool`.
fn quiet_state(pool: &PgPool) -> AppState {
    app_state_with(pool, |config: &mut Config| {
        config.rate_limit.enabled = Toggle::new(false);
    })
}

/// A user named `nickname` with a Matrix account and a token bound to a device.
async fn caller(pool: &PgPool, state: &AppState, nickname: &str) -> Caller {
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
    .expect("app fixture inserts");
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
    .expect("token fixture inserts");
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("the device inserts");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token.id)
        .await
        .expect("the token binds");
    assert!(bound, "the token was bound");
    Caller {
        token: token.token,
        mxid: format!("@{nickname}:{}", state.config.matrix.server_name),
    }
}

/// Stores `event` (and, for a state event, makes it the current state).
async fn store(pool: &PgPool, event: &Stored<'_>) -> MatrixEvent {
    let mut pdu = json!({
        "type": event.kind,
        "sender": event.sender,
        "room_id": event.room,
        "content": event.content,
        "origin_server_ts": 1_700_000_000_000_i64,
    });
    if let Some(key) = event.state_key {
        pdu["state_key"] = json!(key);
    }
    let new = NewMatrixEvent {
        event_id: event.id,
        room_id: event.room,
        kind: event.kind,
        state_key: event.state_key,
        sender: event.sender,
        origin_server_ts: 1_700_000_000_000,
        depth: 1,
        topological_ordering: 1,
        json: &pdu,
        outlier: false,
        rejected_reason: None,
        soft_failed: false,
        prev_events: &[],
        auth_events: &[],
    };
    let mut tx = pool.begin().await.expect("a transaction begins");
    let stored = matrix_event::insert(&mut tx, &new)
        .await
        .expect("the event inserts")
        .expect("the event was new");
    if let Some(key) = event.state_key {
        let change = StateChange {
            kind: event.kind,
            state_key: key,
            event_id: Some(event.id),
        };
        apply_current_state_delta(&mut tx, event.room, &[change])
            .await
            .expect("the state applies");
    }
    tx.commit().await.expect("the transaction commits");
    stored
}

/// Stores `user`'s membership event of `room`, `id` being its event ID.
async fn member(pool: &PgPool, room: &str, user: &str, membership: &str, id: &str) {
    let event = Stored {
        room,
        id,
        kind: "m.room.member",
        state_key: Some(user),
        sender: user,
        content: json!({ "membership": membership }),
    };
    let _stored = store(pool, &event).await;
}

/// Stores a state event of `room` with an empty state key.
async fn room_state(pool: &PgPool, room: &str, id: &str, kind: &str, content: Value) {
    let event = Stored {
        room,
        id,
        kind,
        state_key: Some(""),
        sender: "@admin:example.test",
        content,
    };
    let _stored = store(pool, &event).await;
}

/// Stores a text message of `room` from `sender`.
async fn message(pool: &PgPool, room: &str, id: &str, sender: &str) -> MatrixEvent {
    store(
        pool,
        &Stored {
            room,
            id,
            kind: "m.room.message",
            state_key: None,
            sender,
            content: json!({"msgtype": "m.text", "body": "buy my stuff"}),
        },
    )
    .await
}

/// Sends a `POST` of `body` to `/_matrix/client{path}`, with `token` when given.
async fn post(
    state: &AppState,
    path: &str,
    token: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let app = Router::new()
        .nest("/_matrix/client", router())
        .with_state(state.clone());
    let mut builder =
        Request::post(format!("/_matrix/client{path}")).header(CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder
        .body(Body::from(body.to_string()))
        .expect("the request is valid");
    let response = app.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body collects")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Every stored Matrix report, newest first.
async fn stored_reports(pool: &PgPool) -> Vec<MatrixReport> {
    matrix_report::list(pool, None, 50, 0)
        .await
        .expect("the reports list")
}

/// Asserts a Matrix error answer's status and `errcode`.
fn assert_error(answer: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(answer.0, status, "status of {}", answer.1);
    assert_eq!(answer.1["errcode"], errcode, "errcode of {}", answer.1);
}

/// An event the reporter can see is reported: `{}`, with the snapshot stored.
#[tokio::test]
async fn an_event_report_is_stored_with_a_snapshot() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = caller(db.pool(), &state, "report_alice").await;
    member(db.pool(), ROOM, &alice.mxid, "join", "$join_alice").await;
    let sent = message(db.pool(), ROOM, "$spam", &alice.mxid).await;

    let path = format!("/v3/rooms/{ROOM}/report/$spam");
    let answer = post(
        &state,
        &path,
        Some(&alice.token),
        &json!({"reason": "it is spam", "score": -80}),
    )
    .await;

    assert_eq!(
        answer,
        (StatusCode::OK, json!({})),
        "the spec's empty answer"
    );
    let rows = stored_reports(db.pool()).await;
    assert_eq!(rows.len(), 1, "one report");
    let row = rows.first().expect("the report");
    assert_eq!(row.kind, MatrixReportKind::Event, "an event report");
    assert_eq!(row.matrix_room_id.as_deref(), Some(ROOM), "the room");
    assert_eq!(row.matrix_event_id.as_deref(), Some("$spam"), "the event");
    assert_eq!(row.reason, "it is spam", "the reason");
    assert_eq!(row.score, Some(-80), "the score");
    let snapshot = row.event_snapshot.as_ref().expect("a snapshot");
    assert_eq!(snapshot["content"]["body"], "buy my stuff", "the content");
    assert_eq!(snapshot["event_id"], "$spam", "the event id");
    assert_eq!(snapshot["room_id"], ROOM, "the room id");
    assert_eq!(snapshot["sender"], sent.sender, "the sender");
}

/// The reason is optional for an event report and defaults to empty.
#[tokio::test]
async fn an_event_report_needs_no_reason() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = caller(db.pool(), &state, "report_noreason").await;
    member(db.pool(), ROOM, &alice.mxid, "join", "$join_alice").await;
    let _sent = message(db.pool(), ROOM, "$spam", &alice.mxid).await;

    let path = format!("/v3/rooms/{ROOM}/report/$spam");
    let answer = post(&state, &path, Some(&alice.token), &json!({})).await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    let rows = stored_reports(db.pool()).await;
    assert_eq!(
        rows.first().map(|row| row.reason.as_str()),
        Some(""),
        "empty"
    );
}

/// Events the reporter cannot see are the same 404 as events that do not exist.
#[tokio::test]
async fn hidden_events_are_a_404_and_store_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = caller(db.pool(), &state, "report_hider").await;
    let bob = caller(db.pool(), &state, "report_stranger").await;
    let carol = caller(db.pool(), &state, "report_latecomer").await;
    member(db.pool(), ROOM, &alice.mxid, "join", "$join_alice").await;
    room_state(
        db.pool(),
        ROOM,
        "$vis",
        "m.room.history_visibility",
        json!({"history_visibility": "joined"}),
    )
    .await;
    let _secret = message(db.pool(), ROOM, "$secret", &alice.mxid).await;
    member(db.pool(), ROOM, &carol.mxid, "join", "$join_carol").await;
    let redacted = message(db.pool(), ROOM, "$redacted", &alice.mxid).await;
    sqlx::query("UPDATE matrix_events SET redacted_by = $2 WHERE event_id = $1")
        .bind(&redacted.event_id)
        .bind("$redaction")
        .execute(db.pool())
        .await
        .map(drop)
        .expect("the redaction applies");
    let body = json!({"reason": "x"});

    for (who, path, why) in [
        (
            &bob,
            format!("/v3/rooms/{ROOM}/report/$secret"),
            "a stranger",
        ),
        (
            &carol,
            format!("/v3/rooms/{ROOM}/report/$secret"),
            "joined later",
        ),
        (
            &alice,
            format!("/v3/rooms/{ROOM}/report/$nope"),
            "an unknown event",
        ),
        (
            &alice,
            "/v3/rooms/!other:example.test/report/$secret".to_owned(),
            "another room",
        ),
        (
            &alice,
            format!("/v3/rooms/{ROOM}/report/$redacted"),
            "a redacted event",
        ),
    ] {
        let answer = post(&state, &path, Some(&who.token), &body).await;
        assert_eq!(answer.0, StatusCode::NOT_FOUND, "{why}: {}", answer.1);
        assert_eq!(answer.1["errcode"], "M_NOT_FOUND", "{why}");
    }
    assert!(stored_reports(db.pool()).await.is_empty(), "nothing stored");
}

/// A world-readable room's events can be reported by anyone.
#[tokio::test]
async fn world_readable_events_are_reportable_by_strangers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let bob = caller(db.pool(), &state, "report_reader").await;
    room_state(
        db.pool(),
        ROOM,
        "$vis",
        "m.room.history_visibility",
        json!({"history_visibility": "world_readable"}),
    )
    .await;
    let _sent = message(db.pool(), ROOM, "$open", "@someone:example.test").await;

    let path = format!("/v3/rooms/{ROOM}/report/$open");
    let answer = post(&state, &path, Some(&bob.token), &json!({"reason": "x"})).await;

    assert_eq!(answer.0, StatusCode::OK, "{}", answer.1);
    assert_eq!(stored_reports(db.pool()).await.len(), 1, "stored");
}

/// Rooms: one the reporter was in, a public one and an unknown one.
#[tokio::test]
async fn room_reports_need_membership_or_a_public_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = caller(db.pool(), &state, "report_leaver").await;
    let bob = caller(db.pool(), &state, "report_outsider").await;
    member(db.pool(), ROOM, &alice.mxid, "join", "$join_alice").await;
    member(db.pool(), ROOM, &alice.mxid, "leave", "$leave_alice").await;
    room_state(
        db.pool(),
        ROOM,
        "$rules",
        "m.room.join_rules",
        json!({"join_rule": "invite"}),
    )
    .await;
    let public = "!public:example.test";
    room_state(
        db.pool(),
        public,
        "$prules",
        "m.room.join_rules",
        json!({"join_rule": "public"}),
    )
    .await;
    let body = json!({"reason": "bad room"});

    let was_in = post(
        &state,
        &format!("/v3/rooms/{ROOM}/report"),
        Some(&alice.token),
        &body,
    )
    .await;
    assert_eq!(
        was_in,
        (StatusCode::OK, json!({})),
        "a former member may report"
    );
    let open = post(
        &state,
        &format!("/v3/rooms/{public}/report"),
        Some(&bob.token),
        &body,
    )
    .await;
    assert_eq!(
        open,
        (StatusCode::OK, json!({})),
        "anyone may report a public room"
    );
    let rows = stored_reports(db.pool()).await;
    assert_eq!(rows.len(), 2, "both stored");
    assert!(
        rows.iter().all(|row| row.kind == MatrixReportKind::Room),
        "room reports"
    );
    assert!(
        rows.iter().all(|row| row.matrix_event_id.is_none()),
        "no event"
    );

    let private = post(
        &state,
        &format!("/v3/rooms/{ROOM}/report"),
        Some(&bob.token),
        &body,
    )
    .await;
    assert_error(&private, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let unknown = post(
        &state,
        "/v3/rooms/!nowhere:example.test/report",
        Some(&bob.token),
        &body,
    )
    .await;
    assert_error(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(stored_reports(db.pool()).await.len(), 2, "no more stored");
}

/// Users: a remote one and a local one are stored, a local one with no account is a 404.
#[tokio::test]
async fn user_reports_are_stored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = caller(db.pool(), &state, "report_user_alice").await;
    let target = caller(db.pool(), &state, "report_user_target").await;
    let body = json!({"reason": "harassing me"});

    let remote = post(
        &state,
        "/v3/users/@mallory:remote.test/report",
        Some(&alice.token),
        &body,
    )
    .await;
    assert_eq!(remote, (StatusCode::OK, json!({})), "a remote user");
    let local = post(
        &state,
        &format!("/v3/users/{}/report", target.mxid),
        Some(&alice.token),
        &body,
    )
    .await;
    assert_eq!(local, (StatusCode::OK, json!({})), "a local user");
    let rows = stored_reports(db.pool()).await;
    assert_eq!(rows.len(), 2, "two stored");
    assert!(
        rows.iter().all(|row| row.kind == MatrixReportKind::User),
        "user reports"
    );
    let mut named: Vec<&str> = rows
        .iter()
        .filter_map(|row| row.matrix_user_id.as_deref())
        .collect();
    named.sort_unstable();
    let mut want = vec![target.mxid.as_str(), "@mallory:remote.test"];
    want.sort_unstable();
    assert_eq!(named, want, "targets");
    assert!(
        rows.iter().all(|row| row.reason == "harassing me"),
        "the reason"
    );

    let ghost = format!(
        "/v3/users/@ghost:{}/report",
        state.config.matrix.server_name
    );
    let missing = post(&state, &ghost, Some(&alice.token), &body).await;
    assert_error(&missing, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let malformed = post(
        &state,
        "/v3/users/not-a-user-id/report",
        Some(&alice.token),
        &body,
    )
    .await;
    assert_error(&malformed, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_eq!(
        stored_reports(db.pool()).await.len(),
        2,
        "nothing more stored"
    );
}

/// Bad bodies and anonymous requests are refused before anything is stored.
#[tokio::test]
async fn bad_requests_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = caller(db.pool(), &state, "report_badbody").await;
    member(db.pool(), ROOM, &alice.mxid, "join", "$join_alice").await;
    let room = format!("/v3/rooms/{ROOM}/report");

    let anonymous = post(&state, &room, None, &json!({"reason": "x"})).await;
    assert_error(&anonymous, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
    let no_reason = post(&state, &room, Some(&alice.token), &json!({})).await;
    assert_error(&no_reason, StatusCode::BAD_REQUEST, "M_BAD_JSON");
    let too_long = "x".repeat(state.config.max_report_comment + 1);
    let long = post(
        &state,
        &room,
        Some(&alice.token),
        &json!({"reason": too_long}),
    )
    .await;
    assert_error(&long, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert!(stored_reports(db.pool()).await.is_empty(), "nothing stored");
}

/// Reports are limited per user: the second one in the window is a 429.
#[tokio::test]
async fn reports_are_rate_limited_per_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.rate_limit.enabled = Toggle::new(true);
    config.rate_limit.limits = BTreeMap::from([(
        MATRIX_REPORT.to_owned(),
        RateLimit {
            max: 1,
            window: Duration::from_secs(60),
        },
    )]);
    let state = AppState {
        rate_limiter: Arc::new(RateLimiter::from_config(&config)),
        ..AppState::for_tests(db.pool().clone(), config)
    };
    let alice = caller(db.pool(), &state, "report_limited").await;
    let bob = caller(db.pool(), &state, "report_unlimited").await;
    let path = "/v3/users/@mallory:remote.test/report";
    let body = json!({"reason": "x"});

    let first = post(&state, path, Some(&alice.token), &body).await;
    assert_eq!(
        first.0,
        StatusCode::OK,
        "the first report fits: {}",
        first.1
    );
    let second = post(&state, path, Some(&alice.token), &body).await;
    assert_error(&second, StatusCode::TOO_MANY_REQUESTS, "M_LIMIT_EXCEEDED");
    assert!(
        second.1["retry_after_ms"].as_u64().is_some(),
        "a retry hint"
    );
    let other = post(&state, path, Some(&bob.token), &body).await;
    assert_eq!(other.0, StatusCode::OK, "another user has their own window");
    assert_eq!(
        stored_reports(db.pool()).await.len(),
        2,
        "the refused one is not stored"
    );
}
