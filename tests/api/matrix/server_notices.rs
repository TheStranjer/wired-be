//! Server notices: the admin send endpoint, the notices room and the leave rule.
//!
//! The first test walks the steps of Complement's `TestServerNotices`; the rest
//! pin the refusals, the room's shape and the account's invisibility.

#![cfg(test)]

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::Arc,
};

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::{
    config::ServerNoticesConfig, http_client::HttpClient, matrix::state_handle::MatrixState,
    models::user::get_by_nickname, state::AppState, test_db::TestDb,
};

use crate::common::{
    self, TestRequest,
    matrix::{MatrixClient, TestApp, assert_errcode, matrix_config, matrix_user},
};

/// The system user of the apps below (`@_server:test.example` in Complement).
const SYSTEM: &str = "@_server:test.example";
/// The path of the admin endpoint.
const SEND: &str = "/_synapse/admin/v1/send_server_notice";
/// The peer every request comes from.
const PEER: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 0, 2, 7)), 4000);

/// An app with server notices on, an admin and an ordinary user.
struct World {
    /// Keeps the database slot leased.
    _db: TestDb,
    /// The app.
    app: TestApp,
    /// A `WiredBE` admin with a Matrix token.
    admin: MatrixClient,
    /// The user the notices are for.
    alice: MatrixClient,
}

/// The app's config with notices on under `_server`, or off.
fn config(notices: bool) -> wired_be::config::Config {
    let mut config = matrix_config();
    if notices {
        config.matrix.server_notices = Some(ServerNoticesConfig {
            localpart: "_server".to_owned(),
            display_name: "Server Notices".to_owned(),
            room_name: "Notices Room".to_owned(),
        });
    }
    config
}

/// A world whose app has notices `on` or off.
async fn world(notices: bool) -> World {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let config = config(notices);
    let http_client = HttpClient::new_for_tests("WiredBE server notices test");
    let matrix = MatrixState::load(&pool, &config.matrix, &http_client)
        .await
        .expect("the Matrix state loads");
    let state = AppState {
        http_client,
        matrix: Some(Arc::new(matrix)),
        ..common::test_app_state(pool.clone(), config)
    };
    let app = TestApp {
        router: wired_be::app(state),
        pool,
    };
    let admin = matrix_user(&app, "root").await;
    let promoted = sqlx::query("UPDATE users SET is_admin = true WHERE nickname = 'root'")
        .execute(&app.pool)
        .await
        .expect("the admin role is set")
        .rows_affected();
    assert_eq!(promoted, 1, "one account was promoted");
    let alice = matrix_user(&app, "alice").await;
    World {
        _db: db,
        app,
        admin,
        alice,
    }
}

/// Calls the admin endpoint as `who`.
async fn admin_call(
    world: &World,
    who: &MatrixClient,
    (method, path): (&str, &str),
    body: &Value,
) -> (StatusCode, Value) {
    answer_of(world, bare_request(who, (method, path)).json(body)).await
}

/// A notice for alice.
fn notice(text: &str) -> Value {
    json!({
        "user_id": "@alice:test.example",
        "content": {"msgtype": "m.text", "body": text},
    })
}

/// Sends a notice for alice as the admin and returns its event ID.
async fn send_ok(world: &World, text: &str) -> String {
    let (status, body) = admin_call(world, &world.admin, ("POST", SEND), &notice(text)).await;
    assert_eq!(status, StatusCode::OK, "the notice was sent: {body}");
    body["event_id"]
        .as_str()
        .unwrap_or_else(|| panic!("an event_id in {body}"))
        .to_owned()
}

/// The IDs of the rooms in `section` (`invite`, `join`, `leave`) of alice's sync.
async fn synced_rooms(world: &World, section: &str) -> Vec<String> {
    let (status, body) = world.alice.get("/v3/sync").await;
    assert_eq!(status, StatusCode::OK, "sync answered: {body}");
    body["rooms"][section]
        .as_object()
        .map_or_default(|rooms| rooms.keys().cloned().collect())
}

/// The `body` of every message of `room_id`, newest first, as alice reads them.
async fn bodies(world: &World, room_id: &str) -> Vec<String> {
    let (status, body) = world
        .alice
        .get(&format!("/v3/rooms/{room_id}/messages?dir=b&limit=50"))
        .await;
    assert_eq!(status, StatusCode::OK, "messages answered: {body}");
    body["chunk"].as_array().map_or_default(|events| {
        events
            .iter()
            .filter(|event| event["type"] == "m.room.message")
            .filter_map(|event| event["content"]["body"].as_str().map(str::to_owned))
            .collect()
    })
}

/// Complement's `TestServerNotices`, step by step.
#[tokio::test]
async fn the_complement_server_notices_scenario() {
    let world = world(true).await;

    let refused = admin_call(&world, &world.alice, ("POST", SEND), &notice("not allowed")).await;
    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let first = send_ok(&world, "Hello, this is a server notice").await;
    assert!(first.starts_with('$'), "an event ID: {first}");

    let (_, synced) = world.alice.get("/v3/sync").await;
    let invites = synced["rooms"]["invite"]
        .as_object()
        .expect("an invite section");
    assert_eq!(invites.len(), 1, "one invite: {synced}");
    let (room_id, invite) = invites.iter().next().expect("one invite");
    assert_eq!(
        invite["invite_state"]["events"][0]["sender"], SYSTEM,
        "the first stripped event is from the system user: {invite}"
    );

    let rejected = world
        .alice
        .post(&format!("/v3/rooms/{room_id}/leave"), &json!({}))
        .await;
    assert_errcode(
        &rejected,
        StatusCode::FORBIDDEN,
        "M_CANNOT_LEAVE_SERVER_NOTICE_ROOM",
    );
    assert_eq!(
        synced_rooms(&world, "invite").await,
        std::slice::from_ref(room_id),
        "the invite stands"
    );

    let joined = world
        .alice
        .post(&format!("/v3/rooms/{room_id}/join"), &json!({}))
        .await;
    assert_eq!(joined.0, StatusCode::OK, "join answered {}", joined.1);
    assert_eq!(
        bodies(&world, room_id).await,
        ["Hello, this is a server notice"],
        "the notice is in the timeline"
    );

    let left = world
        .alice
        .post(&format!("/v3/rooms/{room_id}/leave"), &json!({}))
        .await;
    assert_eq!(left.0, StatusCode::OK, "leaving a joined room: {}", left.1);

    let _sent = send_ok(&world, "Second notice").await;
    assert_eq!(
        synced_rooms(&world, "invite").await,
        std::slice::from_ref(room_id),
        "the same room invites again"
    );
}

/// A `PUT` with a transaction ID already used answers with the first event.
#[tokio::test]
async fn a_repeated_transaction_returns_the_same_event() {
    let world = world(true).await;
    let path = format!("{SEND}/txn-1");
    let first = admin_call(&world, &world.admin, ("PUT", &path), &notice("once")).await;
    let second = admin_call(&world, &world.admin, ("PUT", &path), &notice("once")).await;
    assert_eq!(first.0, StatusCode::OK, "{}", first.1);
    assert_eq!(first, second, "the same answer");
    let other = admin_call(
        &world,
        &world.admin,
        ("PUT", &format!("{SEND}/txn-2")),
        &notice("twice"),
    )
    .await;
    assert_ne!(
        other.1["event_id"], first.1["event_id"],
        "a new transaction sends"
    );

    let room = synced_rooms(&world, "invite").await.remove(0);
    let joined = world
        .alice
        .post(&format!("/v3/rooms/{room}/join"), &json!({}))
        .await;
    assert_eq!(joined.0, StatusCode::OK, "{}", joined.1);
    assert_eq!(
        bodies(&world, &room).await,
        ["twice", "once"],
        "the repeat sent nothing"
    );
}

/// Concurrent retries of one `PUT` send one notice and all answer with it.
#[tokio::test]
async fn concurrent_retries_of_a_transaction_send_one_notice() {
    let world = world(true).await;
    let _sent = send_ok(&world, "first").await;
    let path = format!("{SEND}/txn-1");
    let body = notice("once");
    let request = || admin_call(&world, &world.admin, ("PUT", &path), &body);

    let all = async { tokio::join!(request(), request(), request(), request()) };
    let (a, b, c, d) = tokio::time::timeout(std::time::Duration::from_secs(60), all)
        .await
        .expect("the retries finish");

    assert_eq!(a.0, StatusCode::OK, "{}", a.1);
    assert!(a == b && a == c && a == d, "the same answer: {a:?} {b:?}");
    let room = synced_rooms(&world, "invite").await.remove(0);
    let joined = world
        .alice
        .post(&format!("/v3/rooms/{room}/join"), &json!({}))
        .await;
    assert_eq!(joined.0, StatusCode::OK, "{}", joined.1);
    assert_eq!(
        bodies(&world, &room).await,
        ["once", "first"],
        "one notice for the four requests"
    );
}

/// A non-admin cannot send a notice with a transaction ID either.
#[tokio::test]
async fn a_non_admin_cannot_put_a_notice() {
    let world = world(true).await;
    let refused = admin_call(
        &world,
        &world.alice,
        ("PUT", &format!("{SEND}/txn-1")),
        &notice("no"),
    )
    .await;
    assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// The two forms of the endpoint, as method and path.
fn send_routes() -> [(&'static str, String); 2] {
    [("POST", SEND.to_owned()), ("PUT", format!("{SEND}/txn-1"))]
}

/// A request to `path` as `who`, with no body yet.
fn bare_request(who: &MatrixClient, (method, path): (&str, &str)) -> TestRequest {
    let request = match method {
        "PUT" => TestRequest::put(path),
        _ => TestRequest::post(path),
    };
    request.peer(PEER).bearer(&who.token)
}

/// Sends `request` and reports its status and JSON body.
async fn answer_of(world: &World, request: TestRequest) -> (StatusCode, Value) {
    let response = request.send(&world.app.router).await;
    (
        response.status,
        serde_json::from_slice(&response.body).unwrap_or(Value::Null),
    )
}

/// A non-admin is refused before the body is read, whatever it holds.
#[tokio::test]
async fn a_non_admin_is_refused_before_the_body_is_parsed() {
    let world = world(true).await;
    for (method, path) in send_routes() {
        let route = (method, path.as_str());
        let requests = [
            bare_request(&world.alice, route),
            // A form body is not JSON.
            bare_request(&world.alice, route).form(&[("not", "json")]),
            bare_request(&world.alice, route).json(&notice("no")),
        ];
        for request in requests {
            let refused = answer_of(&world, request).await;
            assert_errcode(&refused, StatusCode::FORBIDDEN, "M_FORBIDDEN");
        }
    }
}

/// An admin's missing body is still `M_NOT_JSON`.
#[tokio::test]
async fn an_admin_without_a_body_gets_not_json() {
    let world = world(true).await;
    for (method, path) in send_routes() {
        let request = bare_request(&world.admin, (method, path.as_str()));
        let refused = answer_of(&world, request).await;
        assert_errcode(&refused, StatusCode::BAD_REQUEST, "M_NOT_JSON");
    }
}

/// Without a configured localpart the endpoint says notices are off.
#[tokio::test]
async fn notices_that_are_off_answer_400() {
    let world = world(false).await;
    let (status, body) = admin_call(&world, &world.admin, ("POST", SEND), &notice("hello")).await;
    assert_errcode(
        &(status, body.clone()),
        StatusCode::BAD_REQUEST,
        "M_UNKNOWN",
    );
    assert_eq!(body["error"], "Server notices are not enabled");
    let account = get_by_nickname(&world.app.pool, "internal.notices")
        .await
        .expect("lookup");
    assert!(account.is_none(), "no account was made");
}

/// Users that cannot receive a notice, and bodies that are no notice.
#[tokio::test]
async fn bad_requests_are_refused() {
    let world = world(true).await;
    let cases = [
        (
            json!({"user_id": "@bob:remote.test", "content": {"body": "x"}}),
            (StatusCode::BAD_REQUEST, "M_UNKNOWN"),
        ),
        (
            json!({"user_id": "@nobody:test.example", "content": {"body": "x"}}),
            (StatusCode::NOT_FOUND, "M_NOT_FOUND"),
        ),
        (
            json!({"user_id": "alice", "content": {"body": "x"}}),
            (StatusCode::BAD_REQUEST, "M_INVALID_PARAM"),
        ),
        (
            json!({"content": {"body": "x"}}),
            (StatusCode::BAD_REQUEST, "M_MISSING_PARAM"),
        ),
        (
            json!({"user_id": "@alice:test.example"}),
            (StatusCode::BAD_REQUEST, "M_MISSING_PARAM"),
        ),
        (
            json!({"user_id": "@alice:test.example", "content": "text"}),
            (StatusCode::BAD_REQUEST, "M_BAD_JSON"),
        ),
        (
            json!({
                "user_id": "@alice:test.example",
                "content": {"body": "x", "n": 9_007_199_254_740_992_i64},
            }),
            (StatusCode::BAD_REQUEST, "M_BAD_JSON"),
        ),
    ];
    for (body, (status, errcode)) in cases {
        let answer = admin_call(&world, &world.admin, ("POST", SEND), &body).await;
        assert_errcode(&answer, status, errcode);
    }
}

/// The room is named, tagged for the user, private and not writable by them.
#[tokio::test]
async fn the_notices_room_is_named_tagged_and_read_only() {
    let world = world(true).await;
    let _sent = send_ok(&world, "tagged").await;
    let room_id = synced_rooms(&world, "invite").await.remove(0);

    let tags = world
        .alice
        .get(&format!(
            "/v3/user/{}/rooms/{room_id}/tags",
            world.alice.user_id
        ))
        .await;
    assert_eq!(tags.0, StatusCode::OK, "{}", tags.1);
    assert!(
        tags.1["tags"]["m.server_notice"].is_object(),
        "the room is tagged m.server_notice: {}",
        tags.1
    );

    let joined = world
        .alice
        .post(&format!("/v3/rooms/{room_id}/join"), &json!({}))
        .await;
    assert_eq!(joined.0, StatusCode::OK, "{}", joined.1);
    let name = world
        .alice
        .get(&format!("/v3/rooms/{room_id}/state/m.room.name"))
        .await;
    assert_eq!(name.1["name"], "Notices Room");
    let reply = world
        .alice
        .put(
            &format!("/v3/rooms/{room_id}/send/m.room.message/t1"),
            &json!({"msgtype": "m.text", "body": "hi"}),
        )
        .await;
    assert_errcode(&reply, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// A second user gets a room of their own, and a notice may be any event type.
#[tokio::test]
async fn each_user_has_their_own_room_and_types_are_free() {
    let world = world(true).await;
    let bob = matrix_user(&world.app, "bob").await;
    let _sent = send_ok(&world, "for alice").await;
    let to_bob = admin_call(
        &world,
        &world.admin,
        ("POST", SEND),
        &json!({
            "user_id": "@bob:test.example",
            "type": "org.example.notice",
            "content": {"text": "custom"},
        }),
    )
    .await;
    assert_eq!(to_bob.0, StatusCode::OK, "{}", to_bob.1);
    let alice_rooms = synced_rooms(&world, "invite").await;
    let bob_rooms = bob.get("/v3/sync").await.1["rooms"]["invite"]
        .as_object()
        .map_or_default(|rooms| rooms.keys().cloned().collect::<Vec<_>>());
    assert_eq!(alice_rooms.len(), 1);
    assert_eq!(bob_rooms.len(), 1);
    assert_ne!(alice_rooms, bob_rooms, "one room per user");
}

/// Leaving an ordinary room, even while invited, is unaffected.
#[tokio::test]
async fn rejecting_an_ordinary_invite_still_works() {
    let world = world(true).await;
    let made = world
        .admin
        .post("/v3/createRoom", &json!({"invite": [world.alice.user_id]}))
        .await;
    assert_eq!(made.0, StatusCode::OK, "{}", made.1);
    let room_id = made.1["room_id"].as_str().expect("a room ID").to_owned();
    let left = world
        .alice
        .post(&format!("/v3/rooms/{room_id}/leave"), &json!({}))
        .await;
    assert_eq!(left.0, StatusCode::OK, "{}", left.1);
}

/// The notices account is not in the user directory, but its profile reads.
#[tokio::test]
async fn the_system_account_is_hidden() {
    let world = world(true).await;
    let _sent = send_ok(&world, "make the account").await;
    for term in ["_server", "Server Notices", "notices"] {
        let found = world
            .alice
            .post("/v3/user_directory/search", &json!({"search_term": term}))
            .await;
        assert_eq!(found.0, StatusCode::OK, "{}", found.1);
        let listed = found.1["results"].to_string();
        assert!(
            !listed.contains(SYSTEM),
            "{term:?} found the system user: {listed}"
        );
    }
    let profile = world.admin.get("/v3/profile/@_server:test.example").await;
    assert_eq!(profile.0, StatusCode::OK, "its profile is still readable");
    assert_eq!(profile.1["displayname"], "Server Notices");
}
