//! Tests of `POST /createRoom`, through the area's own router.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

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

use super::router;
use crate::{
    config::{Config, Toggle},
    matrix::{media::test_rig::with_matrix, rate_limit::MATRIX_JOIN},
    models::{
        matrix_account, matrix_device, matrix_room_alias, matrix_room_state, matrix_state_group,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    rate_limit::{RateLimit, RateLimiter},
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// A Matrix-capable account with an access token.
pub(in crate::matrix::client::rooms) struct Signed {
    /// The Matrix user ID of the account.
    pub(in crate::matrix::client::rooms) user_id: String,
    /// The `Authorization` header value of its token.
    pub(in crate::matrix::client::rooms) bearer: String,
}

/// Test state with Matrix on and the rate limiter off.
pub(in crate::matrix::client::rooms) fn quiet_state(pool: &PgPool) -> AppState {
    with_matrix(
        app_state_with(pool, |config: &mut Config| {
            config.rate_limit.enabled = Toggle::new(false);
        }),
        pool,
    )
}

/// A user named `nickname` with a Matrix identity, a device and a token.
pub(in crate::matrix::client::rooms) async fn signed(
    pool: &PgPool,
    state: &AppState,
    nickname: &str,
) -> Signed {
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

/// Sends one `createRoom` request, reporting status and JSON body.
pub(super) async fn create(
    state: &AppState,
    bearer: Option<&str>,
    body: &Value,
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v3/createRoom")
        .header(CONTENT_TYPE, "application/json");
    if let Some(value) = bearer {
        builder = builder.header(AUTHORIZATION, value);
    }
    let response = router(state)
        .with_state(state.clone())
        .oneshot(
            builder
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

/// A successful request as `who`; returns the new room's ID.
pub(in crate::matrix::client::rooms) async fn create_ok(
    state: &AppState,
    who: &Signed,
    body: &Value,
) -> String {
    let (status, answer) = create(state, Some(&who.bearer), body).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"]
        .as_str()
        .expect("the answer has a room_id")
        .to_owned()
}

/// The content of the current state event in a slot of the room.
pub(in crate::matrix::client::rooms) async fn current(
    state: &AppState,
    room_id: &str,
    kind: &str,
    key: &str,
) -> Value {
    matrix_room_state::current_state_event(&state.db, room_id, kind, key)
        .await
        .expect("the current state reads")
        .unwrap_or_else(|| panic!("the room has no {kind} {key}"))
        .json["content"]
        .clone()
}

/// Whether the room has any current state event in the slot.
pub(in crate::matrix::client::rooms) async fn has_current(
    state: &AppState,
    room_id: &str,
    kind: &str,
    key: &str,
) -> bool {
    matrix_room_state::current_state_event(&state.db, room_id, kind, key)
        .await
        .expect("the current state reads")
        .is_some()
}

/// The `(type, state_key)` of every event of the room, in the order stored.
pub(in crate::matrix::client::rooms) async fn event_order(
    state: &AppState,
    room_id: &str,
) -> Vec<(String, String)> {
    sqlx::query_as::<_, (String, Option<String>)>(
        "SELECT \"type\", state_key FROM matrix_events WHERE room_id = $1
          ORDER BY stream_ordering",
    )
    .bind(room_id)
    .fetch_all(&state.db)
    .await
    .expect("the events read")
    .into_iter()
    .map(|(kind, key)| (kind, key.unwrap_or_default()))
    .collect()
}

/// Whether the room is published in the directory table.
async fn is_public(state: &AppState, room_id: &str) -> bool {
    sqlx::query_scalar::<_, bool>("SELECT is_public FROM matrix_rooms WHERE room_id = $1")
        .bind(room_id)
        .fetch_one(&state.db)
        .await
        .expect("the room row reads")
}

#[tokio::test]
async fn private_chat_is_the_default() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_private").await;

    let room = create_ok(&state, &alice, &json!({})).await;

    assert!(room.starts_with('!'), "a room ID: {room}");
    let create_event = current(&state, &room, "m.room.create", "").await;
    assert_eq!(create_event["room_version"], "11", "the default version");
    assert_eq!(
        current(&state, &room, "m.room.member", &alice.user_id).await,
        json!({"membership": "join", "displayname": "mk_private"}),
        "the creator joined, with their name"
    );
    assert_eq!(
        current(&state, &room, "m.room.join_rules", "").await,
        json!({"join_rule": "invite"}),
        "invite only"
    );
    assert_eq!(
        current(&state, &room, "m.room.history_visibility", "").await,
        json!({"history_visibility": "shared"}),
        "shared history"
    );
    assert_eq!(
        current(&state, &room, "m.room.guest_access", "").await,
        json!({"guest_access": "can_join"}),
        "guests may join"
    );
    let levels = current(&state, &room, "m.room.power_levels", "").await;
    assert_eq!(
        levels["users"],
        json!({alice.user_id.clone(): 100}),
        "creator"
    );
    assert_eq!(levels["invite"], 0, "anyone may invite");
    assert_eq!(levels["state_default"], 50, "state_default");
    assert_eq!(levels["events_default"], 0, "events_default");
    assert!(!is_public(&state, &room).await, "not in the directory");
}

#[tokio::test]
async fn public_visibility_marks_the_room_and_uses_public_chat() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_public").await;

    let room = create_ok(&state, &alice, &json!({"visibility": "public"})).await;

    assert!(is_public(&state, &room).await, "the room is public");
    assert_eq!(
        current(&state, &room, "m.room.join_rules", "").await,
        json!({"join_rule": "public"}),
        "anyone may join"
    );
    assert!(
        !has_current(&state, &room, "m.room.guest_access", "").await,
        "a public chat sends no guest_access event"
    );
    let levels = current(&state, &room, "m.room.power_levels", "").await;
    assert_eq!(levels["invite"], 50, "invites need a moderator");
}

#[tokio::test]
async fn explicit_preset_wins_over_visibility() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_preset").await;

    let room = create_ok(
        &state,
        &alice,
        &json!({"visibility": "public", "preset": "private_chat"}),
    )
    .await;

    assert!(is_public(&state, &room).await, "still listed");
    assert_eq!(
        current(&state, &room, "m.room.join_rules", "").await,
        json!({"join_rule": "invite"}),
        "the preset sets the rules"
    );
}

#[tokio::test]
async fn trusted_private_chat_makes_the_invitee_an_admin() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_trust_a").await;
    let bob = signed(db.pool(), &state, "mk_trust_b").await;

    let room = create_ok(
        &state,
        &alice,
        &json!({"preset": "trusted_private_chat", "invite": [bob.user_id]}),
    )
    .await;

    let levels = current(&state, &room, "m.room.power_levels", "").await;
    assert_eq!(
        levels["users"][&bob.user_id], 100,
        "the invitee is an admin"
    );
    assert_eq!(levels["users"][&alice.user_id], 100, "so is the creator");
}

#[tokio::test]
async fn initial_state_is_applied_and_its_power_levels_ignored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_initial").await;

    let room = create_ok(
        &state,
        &alice,
        &json!({
            "initial_state": [
                {"type": "m.room.encryption", "content": {"algorithm": "m.megolm.v1.aes-sha2"}},
                {"type": "m.room.power_levels", "content": {"ban": 1}},
                {"type": "m.room.history_visibility",
                 "content": {"history_visibility": "invited"}},
                {"type": "org.example.thing", "state_key": "k", "content": {"a": 1}},
            ],
        }),
    )
    .await;

    assert_eq!(
        current(&state, &room, "m.room.encryption", "").await,
        json!({"algorithm": "m.megolm.v1.aes-sha2"}),
        "the encryption event is set"
    );
    assert_eq!(
        current(&state, &room, "m.room.power_levels", "").await["ban"],
        50,
        "the power levels in initial_state are ignored"
    );
    assert_eq!(
        current(&state, &room, "m.room.history_visibility", "").await,
        json!({"history_visibility": "invited"}),
        "initial_state takes precedence over the preset"
    );
    assert_eq!(
        current(&state, &room, "org.example.thing", "k").await,
        json!({"a": 1}),
        "an arbitrary state event with a state key"
    );
}

#[tokio::test]
async fn name_and_topic_are_set_and_win_over_initial_state() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_naming").await;

    let room = create_ok(
        &state,
        &alice,
        &json!({
            "name": "The Pub",
            "topic": "Happy hour",
            "initial_state": [{"type": "m.room.name", "content": {"name": "Old"}}],
        }),
    )
    .await;

    assert_eq!(
        current(&state, &room, "m.room.name", "").await,
        json!({"name": "The Pub"}),
        "the name overwrites initial_state"
    );
    let topic = current(&state, &room, "m.room.topic", "").await;
    assert_eq!(topic["topic"], "Happy hour", "the plain topic");
    assert_eq!(
        topic["m.topic"]["m.text"][0]["body"], "Happy hour",
        "the rich topic"
    );
}

#[tokio::test]
async fn local_invites_are_recorded_with_is_direct() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_inv_a").await;
    let bob = signed(db.pool(), &state, "mk_inv_b").await;
    let remote = "@far:remote.example";

    let room = create_ok(
        &state,
        &alice,
        &json!({"invite": [bob.user_id, remote, alice.user_id], "is_direct": true}),
    )
    .await;

    assert_eq!(
        current(&state, &room, "m.room.member", &bob.user_id).await,
        json!({"membership": "invite", "is_direct": true, "displayname": "mk_inv_b"}),
        "the local invitee is invited"
    );
    assert!(
        !has_current(&state, &room, "m.room.member", remote).await,
        "a remote invite that cannot be sent (federation is off) is not stored, and the room is kept"
    );
    assert_eq!(
        current(&state, &room, "m.room.member", &alice.user_id).await["membership"],
        "join",
        "inviting yourself is skipped"
    );
}

#[tokio::test]
async fn power_level_override_is_applied() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_levels").await;

    let room = create_ok(
        &state,
        &alice,
        &json!({"power_level_content_override": {
            "events_default": 25,
            "events": {"m.room.name": 10},
        }}),
    )
    .await;

    let levels = current(&state, &room, "m.room.power_levels", "").await;
    assert_eq!(levels["events_default"], 25, "the override is applied");
    assert_eq!(levels["events"]["m.room.name"], 10, "also nested");
    assert_eq!(levels["events"]["m.room.avatar"], 50, "the rest is default");
    assert_eq!(levels["users"][&alice.user_id], 100, "the creator stays");
}

#[tokio::test]
async fn room_version_12_takes_its_id_from_the_create_event() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_v12").await;
    let carol = "@carol:remote.example";

    let room = create_ok(
        &state,
        &alice,
        &json!({
            "room_version": "12",
            "creation_content": {"additional_creators": [carol]},
        }),
    )
    .await;

    let create_event =
        matrix_room_state::current_state_event(&state.db, &room, "m.room.create", "")
            .await
            .expect("the create event reads")
            .expect("the room has a create event");
    assert_eq!(
        format!("!{}", create_event.event_id.trim_start_matches('$')),
        room,
        "the room ID is the create event's hash"
    );
    assert!(
        create_event.json.get("room_id").is_none(),
        "the v12 create event has no room_id"
    );
    assert_eq!(
        create_event.json["content"]["additional_creators"],
        json!([carol]),
        "additional creators come from the request"
    );
    let levels = current(&state, &room, "m.room.power_levels", "").await;
    assert_eq!(levels["users"], json!({}), "creators are implicit");
    assert_eq!(
        current(&state, &room, "m.room.member", &alice.user_id).await["membership"],
        "join",
        "the creator joined"
    );
}

#[tokio::test]
async fn unsupported_version_is_refused_and_nothing_is_stored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_badver").await;

    let (status, answer) = create(&state, Some(&alice.bearer), &json!({"room_version": "1"})).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "400");
    assert_eq!(answer["errcode"], "M_UNSUPPORTED_ROOM_VERSION", "errcode");
    let rooms: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_rooms")
        .fetch_one(db.pool())
        .await
        .expect("the count reads");
    assert_eq!(rooms, 0, "no room was made");
}

#[tokio::test]
async fn alias_name_makes_the_alias_and_publishes_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_alias").await;
    let alias = format!("#thepub:{}", state.config.matrix.server_name);

    let room = create_ok(&state, &alice, &json!({"room_alias_name": "thepub"})).await;

    let stored = matrix_room_alias::get(&state.db, &alias)
        .await
        .expect("the alias reads")
        .expect("the alias exists");
    assert_eq!(
        (stored.room_id.as_str(), stored.creator.as_str()),
        (room.as_str(), alice.user_id.as_str()),
        "the alias names the room and the creator"
    );
    assert_eq!(
        current(&state, &room, "m.room.canonical_alias", "").await,
        json!({"alias": alias}),
        "the canonical alias event names it"
    );
    let order = event_order(&state, &room).await;
    assert_eq!(
        order
            .iter()
            .map(|(kind, _)| kind.as_str())
            .take(4)
            .collect::<Vec<_>>(),
        [
            "m.room.create",
            "m.room.member",
            "m.room.power_levels",
            "m.room.canonical_alias"
        ],
        "the alias event follows the power levels"
    );
}

#[tokio::test]
async fn a_taken_alias_name_is_refused_before_a_room_is_made() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_alias_taken").await;
    let _first = create_ok(&state, &alice, &json!({"room_alias_name": "dup"})).await;

    let (status, answer) = create(
        &state,
        Some(&alice.bearer),
        &json!({"room_alias_name": "dup"}),
    )
    .await;

    assert_eq!(status, StatusCode::CONFLICT, "409");
    assert_eq!(answer["errcode"], "M_UNKNOWN", "errcode");
    assert_eq!(answer["error"], "Room alias already exists", "message");
    let rooms: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_rooms")
        .fetch_one(db.pool())
        .await
        .expect("the count reads");
    assert_eq!(rooms, 1, "only the first room exists");
}

#[tokio::test]
async fn a_bad_alias_name_is_refused_and_nothing_is_stored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_alias_bad").await;

    let too_long = "x".repeat(300);
    for name in ["with:colon", "nu\0ll", "", too_long.as_str()] {
        let (status, answer) = create(
            &state,
            Some(&alice.bearer),
            &json!({"room_alias_name": name}),
        )
        .await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{name:?}: 400");
        assert_eq!(answer["errcode"], "M_INVALID_PARAM", "{name:?}: errcode");
    }
    let events: i64 = sqlx::query_scalar("SELECT count(*) FROM matrix_events")
        .fetch_one(db.pool())
        .await
        .expect("the count reads");
    assert_eq!(events, 0, "nothing was sent");
}

#[tokio::test]
async fn events_are_sent_in_the_spec_order() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_order_a").await;
    let bob = signed(db.pool(), &state, "mk_order_b").await;

    let room = create_ok(
        &state,
        &alice,
        &json!({
            "name": "N",
            "topic": "T",
            "invite": [bob.user_id],
            "initial_state": [
                {"type": "m.room.encryption", "content": {"algorithm": "m.megolm.v1.aes-sha2"}},
            ],
        }),
    )
    .await;

    let order: Vec<(&str, &str)> = [
        ("m.room.create", ""),
        ("m.room.member", alice.user_id.as_str()),
        ("m.room.power_levels", ""),
        ("m.room.join_rules", ""),
        ("m.room.history_visibility", ""),
        ("m.room.guest_access", ""),
        ("m.room.encryption", ""),
        ("m.room.name", ""),
        ("m.room.topic", ""),
        ("m.room.member", bob.user_id.as_str()),
    ]
    .into();
    let stored = event_order(&state, &room).await;
    let stored: Vec<(&str, &str)> = stored
        .iter()
        .map(|(kind, key)| (kind.as_str(), key.as_str()))
        .collect();
    assert_eq!(stored, order, "the events come in the spec's order");
    let rejected: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM matrix_events WHERE room_id = $1 AND rejected_reason IS NOT NULL",
    )
    .bind(&room)
    .fetch_one(db.pool())
    .await
    .expect("the count reads");
    assert_eq!(rejected, 0, "every event was accepted");
}

#[tokio::test]
async fn each_event_chains_to_the_one_before() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_chain").await;

    let room = create_ok(&state, &alice, &json!({})).await;

    let rows: Vec<(String, i64)> = sqlx::query_as(
        "SELECT event_id, depth FROM matrix_events WHERE room_id = $1 ORDER BY stream_ordering",
    )
    .bind(&room)
    .fetch_all(db.pool())
    .await
    .expect("the events read");
    let depths: Vec<i64> = rows.iter().map(|(_, depth)| *depth).collect();
    assert_eq!(depths, [1, 2, 3, 4, 5, 6], "each event is one deeper");
    let extremities = crate::models::matrix_event::forward_extremities(&state.db, &room)
        .await
        .expect("the extremities read");
    let last = rows.last().map(|(id, _)| id.clone());
    assert_eq!(
        extremities,
        last.into_iter().collect::<Vec<_>>(),
        "one head"
    );
    let group = matrix_state_group::state_for_event(
        &mut db.pool().acquire().await.expect("a connection"),
        &rows.last().expect("events").0,
        matrix_state_group::StateAt::After,
    )
    .await
    .expect("the state reads")
    .expect("the last event has state");
    assert_eq!(group.len(), 6, "the state holds the six state events");
    assert!(
        has_current(&state, &room, "m.room.guest_access", "").await,
        "the current state is in step"
    );
}

#[tokio::test]
async fn requests_need_a_token_and_a_valid_body() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_auth").await;

    let anonymous = create(&state, None, &json!({})).await;
    assert_eq!(anonymous.0, StatusCode::UNAUTHORIZED, "no token");
    assert_eq!(anonymous.1["errcode"], "M_MISSING_TOKEN", "errcode");
    let bad_preset = create(&state, Some(&alice.bearer), &json!({"preset": "nope"})).await;
    assert_eq!(bad_preset.0, StatusCode::BAD_REQUEST, "a bad preset");
    assert_eq!(bad_preset.1["errcode"], "M_INVALID_PARAM", "errcode");
    let bad_shape = create(&state, Some(&alice.bearer), &json!({"invite": "bob"})).await;
    assert_eq!(
        bad_shape.1["errcode"], "M_BAD_JSON",
        "a body of the wrong shape"
    );
}

#[tokio::test]
async fn rejected_initial_state_is_a_forbidden_error() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = signed(db.pool(), &state, "mk_reject").await;

    let (status, answer) = create(
        &state,
        Some(&alice.bearer),
        &json!({"initial_state": [
            {"type": "m.room.member", "state_key": "@other:remote.example",
             "content": {"membership": "join"}},
        ]}),
    )
    .await;

    assert_eq!(status, StatusCode::FORBIDDEN, "the event is not allowed");
    assert_eq!(answer["errcode"], "M_FORBIDDEN", "errcode");
}

#[tokio::test]
async fn creating_rooms_is_rate_limited_per_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.rate_limit.enabled = Toggle::new(true);
    config.rate_limit.limits = BTreeMap::from([(
        MATRIX_JOIN.to_owned(),
        RateLimit {
            max: 1,
            window: Duration::from_secs(60),
        },
    )]);
    let state = with_matrix(
        AppState {
            rate_limiter: Arc::new(RateLimiter::from_config(&config)),
            ..AppState::for_tests(db.pool().clone(), config)
        },
        db.pool(),
    );
    let alice = signed(db.pool(), &state, "mk_rate_a").await;
    let bob = signed(db.pool(), &state, "mk_rate_b").await;

    let first = create(&state, Some(&alice.bearer), &json!({})).await;
    assert_eq!(first.0, StatusCode::OK, "the first room fits: {}", first.1);
    let second = create(&state, Some(&alice.bearer), &json!({})).await;
    assert_eq!(
        second.0,
        StatusCode::TOO_MANY_REQUESTS,
        "the second is over"
    );
    assert_eq!(second.1["errcode"], "M_LIMIT_EXCEEDED", "errcode");
    let other = create(&state, Some(&bob.bearer), &json!({})).await;
    assert_eq!(other.0, StatusCode::OK, "another user has their own window");
}
