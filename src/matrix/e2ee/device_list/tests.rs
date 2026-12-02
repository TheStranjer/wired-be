//! Tests of device-list change tracking and `GET /v3/keys/changes`.

use std::{sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tokio::{task::JoinHandle, time::timeout};
use tower::ServiceExt as _;

use super::*;
use crate::{
    matrix::{
        client::keys::router,
        state_handle::MatrixState,
        sync::{notifier::WakeReason, token::StreamPositions},
    },
    models::{
        matrix_event::{self, NewMatrixEvent},
        matrix_room_state::{StateChange, apply_current_state_delta},
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    test_fixtures::local_user,
    test_support::app_state,
};

mod federation_out;
mod join;

/// A room the tests share.
const ROOM: &str = "!room:test";
/// A second room.
const OTHER_ROOM: &str = "!other:test";
/// The wait a waiter that should be woken is given: a failsafe only.
const LONG: Duration = Duration::from_secs(60);
/// The real-time ceiling on a test that waits for a wakeup to arrive.
const FAILSAFE: Duration = Duration::from_secs(30);

/// A local account with a signed-in device.
struct Person {
    /// The Matrix user ID.
    id: String,
    /// The device's access token.
    token: String,
}

/// A state over `pool` that runs Matrix, so changes wake waiters.
async fn matrix_app(pool: &PgPool) -> AppState {
    let base = app_state(pool);
    let matrix = MatrixState::load(pool, &base.config.matrix, &base.http_client)
        .await
        .expect("the Matrix state loads");
    AppState {
        matrix: Some(Arc::new(matrix)),
        ..base
    }
}

/// A new account `nickname` with a Matrix identity and the device `DEVICE1`.
async fn person(state: &AppState, nickname: &str) -> Person {
    let pool = &state.db;
    let user = local_user(pool, nickname).await;
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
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
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Person {
        id: format!("@{nickname}:{}", state.config.matrix.server_name),
        token: token.token,
    }
}

/// Stores a membership event of `user` in `room` and applies it to the current state.
async fn set_membership(pool: &PgPool, room: &str, user: &str, membership: &str) {
    let event_id = format!("$member{}:test", Uuid::now_v7().simple());
    let pdu = json!({
        "type": "m.room.member",
        "state_key": user,
        "sender": user,
        "room_id": room,
        "content": { "membership": membership },
    });
    let mut conn = pool.acquire().await.expect("connection");
    let stored = matrix_event::insert(
        &mut conn,
        &NewMatrixEvent {
            event_id: &event_id,
            room_id: room,
            kind: "m.room.member",
            state_key: Some(user),
            sender: user,
            origin_server_ts: 0,
            depth: 1,
            topological_ordering: 1,
            json: &pdu,
            outlier: false,
            rejected_reason: None,
            soft_failed: false,
            prev_events: &[],
            auth_events: &[],
        },
    )
    .await
    .expect("the event is stored");
    assert!(stored.is_some(), "the event is new");
    apply_current_state_delta(
        &mut conn,
        room,
        &[StateChange {
            kind: "m.room.member",
            state_key: user,
            event_id: Some(&event_id),
        }],
    )
    .await
    .expect("the state delta applies");
}

/// The newest position of every stream.
async fn now(pool: &PgPool) -> StreamToken {
    StreamPositions::current(pool).await.expect("positions")
}

/// The users of the stream's rows, oldest first.
async fn stream_rows(pool: &PgPool) -> Vec<String> {
    sqlx::query_scalar("SELECT user_id FROM matrix_device_list_stream ORDER BY stream_id")
        .fetch_all(pool)
        .await
        .expect("the stream reads")
}

/// A set of user IDs.
fn set(users: &[&str]) -> BTreeSet<String> {
    users.iter().map(|user| (*user).to_owned()).collect()
}

/// Parks a wait for `user` on the state's notifier and returns once it waits.
async fn parked(state: &AppState, user: &str) -> JoinHandle<WakeReason> {
    let notifier = state
        .matrix
        .as_ref()
        .expect("the state runs Matrix")
        .notifier
        .clone();
    let user = user.to_owned();
    let waiter = tokio::spawn(async move { notifier.wait_for_change(&user, &[], LONG).await });
    tokio::task::yield_now().await;
    waiter
}

/// The answer of `request` through the keys router.
async fn answer(state: &AppState, request: Request<Body>) -> (StatusCode, Value) {
    let response = router()
        .with_state(state.clone())
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// `GET uri` as `who`.
async fn get(state: &AppState, who: Option<&Person>, uri: &str) -> (StatusCode, Value) {
    let mut builder = Request::get(uri);
    if let Some(who) = who {
        builder = builder.header(AUTHORIZATION, format!("Bearer {}", who.token));
    }
    answer(state, builder.body(Body::empty()).expect("request")).await
}

/// `POST /v3/keys/upload` with `body` as `who`, expecting success.
async fn upload(state: &AppState, who: &Person, body: &Value) {
    let request = Request::post("/v3/keys/upload")
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {}", who.token))
        .body(Body::from(body.to_string()))
        .expect("request");
    let (status, reply) = answer(state, request).await;
    assert_eq!(status, StatusCode::OK, "upload answers {reply}");
}

/// The device keys `who`'s `DEVICE1` uploads, `marker` standing for the content.
fn device_keys(who: &Person, marker: &str) -> Value {
    json!({
        "device_keys": {
            "user_id": who.id,
            "device_id": "DEVICE1",
            "algorithms": ["m.olm.v1.curve25519-aes-sha2"],
            "keys": { "curve25519:DEVICE1": marker, "ed25519:DEVICE1": "ed-key" },
            "signatures": { who.id.clone(): { "ed25519:DEVICE1": "sig" } },
        }
    })
}

/// A device change wakes the user and their local roommates, not strangers.
#[tokio::test]
async fn a_changed_device_list_wakes_roommates_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "alice").await;
    let bob = person(&state, "bob").await;
    let carol = person(&state, "carol").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;
    set_membership(db.pool(), ROOM, &bob.id, "join").await;
    set_membership(db.pool(), OTHER_ROOM, &carol.id, "join").await;
    let alice_wait = parked(&state, &alice.id).await;
    let bob_wait = parked(&state, &bob.id).await;
    let carol_wait = parked(&state, &carol.id).await;

    mark_device_list_changed(&state, &alice.id)
        .await
        .expect("the change is marked");

    for (name, waiter) in [("alice", alice_wait), ("bob", bob_wait)] {
        let reason = timeout(FAILSAFE, waiter)
            .await
            .expect("woken in time")
            .expect("the waiter finishes");
        assert_eq!(reason, WakeReason::Woken, "{name} is woken");
    }
    tokio::task::yield_now().await;
    assert!(!carol_wait.is_finished(), "a non-roommate is not woken");
    carol_wait.abort();
    assert_eq!(stream_rows(db.pool()).await, vec![alice.id], "one row");
}

/// Only joined, local roommates are told, each once, with the user themself.
#[tokio::test]
async fn local_sharers_are_the_joined_local_roommates() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "alice").await;
    let bob = person(&state, "bob").await;
    let carol = person(&state, "carol").await;
    let remote = "@remote:other.example";
    for room in [ROOM, OTHER_ROOM] {
        set_membership(db.pool(), room, &alice.id, "join").await;
        set_membership(db.pool(), room, &bob.id, "join").await;
    }
    set_membership(db.pool(), ROOM, remote, "join").await;
    set_membership(db.pool(), ROOM, &carol.id, "invite").await;

    let sharers = local_sharers(&state, &alice.id)
        .await
        .expect("the sharers load");

    let mut expected = vec![alice.id.clone(), bob.id.clone()];
    expected.sort();
    assert_eq!(sharers, expected, "joined local users, once each");
    let alone = local_sharers(&state, "@nobody:test")
        .await
        .expect("the sharers load");
    assert_eq!(alone, vec!["@nobody:test".to_owned()], "only themself");
}

/// Without Matrix running a change is still recorded, and nothing fails.
#[tokio::test]
async fn a_change_is_recorded_without_a_notifier() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    mark_device_list_changed(&state, "@alice:test")
        .await
        .expect("the change is marked");

    assert_eq!(stream_rows(db.pool()).await, vec!["@alice:test".to_owned()]);
    assert!(now(db.pool()).await.device_lists > 0, "the position moved");
}

/// A device change reaches roommates in the range, and nobody else's view.
#[tokio::test]
async fn changes_in_the_range_are_reported_to_roommates() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = person(&state, "alice").await;
    let bob = person(&state, "bob").await;
    let carol = person(&state, "carol").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;
    set_membership(db.pool(), ROOM, &bob.id, "join").await;
    set_membership(db.pool(), OTHER_ROOM, &carol.id, "join").await;
    let since = now(db.pool()).await;
    mark_device_list_changed(&state, &bob.id).await.unwrap();
    mark_device_list_changed(&state, &carol.id).await.unwrap();
    let until = now(db.pool()).await;

    let alices = device_list_changes(db.pool(), &alice.id, since, until)
        .await
        .unwrap();
    let carols = device_list_changes(db.pool(), &carol.id, since, until)
        .await
        .unwrap();
    let nothing = device_list_changes(db.pool(), &alice.id, until, until)
        .await
        .unwrap();

    assert_eq!(alices.changed, set(&[&bob.id]), "bob, not the stranger");
    assert!(alices.left.is_empty(), "nobody left");
    assert_eq!(carols.changed, set(&[&carol.id]), "only their own change");
    assert_eq!(nothing, DeviceListChanges::default(), "an empty range");
}

/// A user who joins a common room is in `changed`, and so are the room's members for a joiner.
#[tokio::test]
async fn a_newly_shared_room_puts_the_user_in_changed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = person(&state, "alice").await;
    let bob = person(&state, "bob").await;
    let carol = person(&state, "carol").await;
    let dave = person(&state, "dave").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;
    set_membership(db.pool(), OTHER_ROOM, &carol.id, "join").await;
    set_membership(db.pool(), OTHER_ROOM, &dave.id, "join").await;
    let since = now(db.pool()).await;
    set_membership(db.pool(), ROOM, &bob.id, "join").await;
    set_membership(db.pool(), OTHER_ROOM, &alice.id, "join").await;
    let until = now(db.pool()).await;

    let alices = device_list_changes(db.pool(), &alice.id, since, until)
        .await
        .unwrap();
    let bobs = device_list_changes(db.pool(), &bob.id, since, until)
        .await
        .unwrap();

    assert_eq!(
        alices.changed,
        set(&[&bob.id, &carol.id, &dave.id]),
        "the new roommate, and the members of the room alice joined"
    );
    assert!(alices.left.is_empty(), "nobody left");
    assert_eq!(bobs.changed, set(&[&alice.id]), "bob now shares with alice");
}

/// A user who shared no room before and shares none now is neither changed nor left.
#[tokio::test]
async fn joining_and_leaving_inside_the_range_changes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = person(&state, "alice").await;
    let bob = person(&state, "bob").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;
    let since = now(db.pool()).await;
    set_membership(db.pool(), ROOM, &bob.id, "join").await;
    mark_device_list_changed(&state, &bob.id).await.unwrap();
    set_membership(db.pool(), ROOM, &bob.id, "leave").await;
    let until = now(db.pool()).await;

    let alices = device_list_changes(db.pool(), &alice.id, since, until)
        .await
        .unwrap();

    assert_eq!(alices, DeviceListChanges::default(), "bob came and went");
}

/// Leaving the last shared room puts the user in `left`; leaving one of two does not.
#[tokio::test]
async fn leaving_the_last_shared_room_puts_the_user_in_left() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = person(&state, "alice").await;
    let bob = person(&state, "bob").await;
    for room in [ROOM, OTHER_ROOM] {
        set_membership(db.pool(), room, &alice.id, "join").await;
        set_membership(db.pool(), room, &bob.id, "join").await;
    }
    let start = now(db.pool()).await;
    set_membership(db.pool(), ROOM, &bob.id, "leave").await;
    let middle = now(db.pool()).await;
    mark_device_list_changed(&state, &bob.id).await.unwrap();
    set_membership(db.pool(), OTHER_ROOM, &bob.id, "leave").await;
    let end = now(db.pool()).await;

    let first = device_list_changes(db.pool(), &alice.id, start, middle)
        .await
        .unwrap();
    let second = device_list_changes(db.pool(), &alice.id, middle, end)
        .await
        .unwrap();
    let whole = device_list_changes(db.pool(), &alice.id, start, end)
        .await
        .unwrap();

    assert_eq!(
        first,
        DeviceListChanges::default(),
        "one room is still shared"
    );
    assert_eq!(second.left, set(&[&bob.id]), "the last shared room is gone");
    assert!(second.changed.is_empty(), "a user who left is not changed");
    assert_eq!(whole.left, set(&[&bob.id]), "also across both steps");
}

/// When the viewer leaves, everyone they shared rooms with is in `left`.
#[tokio::test]
async fn the_viewer_leaving_puts_their_roommates_in_left() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = person(&state, "alice").await;
    let bob = person(&state, "bob").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;
    set_membership(db.pool(), ROOM, &bob.id, "join").await;
    let since = now(db.pool()).await;
    set_membership(db.pool(), ROOM, &alice.id, "leave").await;
    let until = now(db.pool()).await;

    let alices = device_list_changes(db.pool(), &alice.id, since, until)
        .await
        .unwrap();

    assert_eq!(alices.left, set(&[&bob.id]), "bob is out of view");
    assert!(alices.changed.is_empty(), "nothing changed");
}

/// A device-key upload is a change, an identical re-upload is not.
#[tokio::test]
async fn uploading_device_keys_records_a_change_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = matrix_app(db.pool()).await;
    let alice = person(&state, "alice").await;
    let bob = person(&state, "bob").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;
    set_membership(db.pool(), ROOM, &bob.id, "join").await;
    let bob_wait = parked(&state, &bob.id).await;

    upload(&state, &alice, &device_keys(&alice, "curve-1")).await;

    let reason = timeout(FAILSAFE, bob_wait)
        .await
        .expect("woken in time")
        .expect("the waiter finishes");
    assert_eq!(reason, WakeReason::Woken, "the roommate is woken");
    assert_eq!(stream_rows(db.pool()).await, vec![alice.id.clone()]);
    upload(&state, &alice, &device_keys(&alice, "curve-1")).await;
    assert_eq!(
        stream_rows(db.pool()).await.len(),
        1,
        "identical: no change"
    );
    upload(&state, &alice, &device_keys(&alice, "curve-2")).await;
    assert_eq!(stream_rows(db.pool()).await.len(), 2, "different: a change");
}

/// `/keys/changes` answers the changed and left users between two sync tokens.
#[tokio::test]
async fn keys_changes_spans_two_tokens() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = person(&state, "alice").await;
    let bob = person(&state, "bob").await;
    set_membership(db.pool(), ROOM, &alice.id, "join").await;
    set_membership(db.pool(), ROOM, &bob.id, "join").await;
    let first = now(db.pool()).await;
    upload(&state, &bob, &device_keys(&bob, "curve-1")).await;
    let second = now(db.pool()).await;
    set_membership(db.pool(), ROOM, &bob.id, "leave").await;
    let third = now(db.pool()).await;

    let (changed_status, changed) = get(
        &state,
        Some(&alice),
        &format!("/v3/keys/changes?from={first}&to={second}"),
    )
    .await;
    assert_eq!(changed_status, StatusCode::OK, "{changed}");
    assert_eq!(changed, json!({"changed": [bob.id], "left": []}));

    let (left_status, left) = get(
        &state,
        Some(&alice),
        &format!("/v3/keys/changes?from={second}&to={third}"),
    )
    .await;
    assert_eq!(left_status, StatusCode::OK, "{left}");
    assert_eq!(left, json!({"changed": [], "left": [bob.id]}));

    let (whole_status, whole) = get(
        &state,
        Some(&alice),
        &format!("/v3/keys/changes?from={first}&to={third}"),
    )
    .await;
    assert_eq!(whole_status, StatusCode::OK, "{whole}");
    assert_eq!(whole, json!({"changed": [], "left": [bob.id]}));
}

/// `/keys/changes` needs both tokens, readable, and a signed-in caller.
#[tokio::test]
async fn keys_changes_refuses_bad_requests() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = person(&state, "alice").await;

    let (missing_to, to_body) = get(&state, Some(&alice), "/v3/keys/changes?from=s1").await;
    assert_eq!(missing_to, StatusCode::BAD_REQUEST, "{to_body}");
    assert_eq!(to_body["errcode"], "M_MISSING_PARAM", "{to_body}");
    let (missing_from, from_body) = get(&state, Some(&alice), "/v3/keys/changes?to=s1").await;
    assert_eq!(missing_from, StatusCode::BAD_REQUEST, "{from_body}");
    assert_eq!(from_body["errcode"], "M_MISSING_PARAM", "{from_body}");
    let (garbage, bad_body) = get(&state, Some(&alice), "/v3/keys/changes?from=x&to=s1").await;
    assert_eq!(garbage, StatusCode::BAD_REQUEST, "{bad_body}");
    assert_eq!(bad_body["errcode"], "M_INVALID_PARAM", "{bad_body}");
    let (anonymous, anon_body) = get(&state, None, "/v3/keys/changes?from=s1&to=s2").await;
    assert_eq!(anonymous, StatusCode::UNAUTHORIZED, "{anon_body}");
}

/// Only a user's Matrix token that names a new device is a device creation.
#[tokio::test]
async fn only_a_new_matrix_device_has_an_owner_to_tell() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = person(&state, "alice").await;
    let user = matrix_account::get_by_localpart(db.pool(), "alice")
        .await
        .expect("lookup")
        .expect("the account")
        .user_id;
    let api = Scopes::parse("urn:matrix:client:api:*");
    let new_device = Scopes::parse("urn:matrix:client:api:* urn:matrix:client:device:FRESH");
    let known = Scopes::parse("urn:matrix:client:api:* urn:matrix:client:device:DEVICE1");

    let unnamed = new_device_owner(&state, Some(user), &api).await.unwrap();
    let fresh = new_device_owner(&state, Some(user), &new_device)
        .await
        .unwrap();
    let existing = new_device_owner(&state, Some(user), &known).await.unwrap();
    let app_only = new_device_owner(&state, None, &api).await.unwrap();
    let not_matrix = new_device_owner(&state, Some(user), &Scopes::parse("read"))
        .await
        .unwrap();

    assert_eq!(unnamed, Some(alice.id.clone()), "a generated device is new");
    assert_eq!(fresh, Some(alice.id), "a named new device is new");
    assert_eq!(existing, None, "the device exists");
    assert_eq!(app_only, None, "no user");
    assert_eq!(not_matrix, None, "not a Matrix token");
}
