//! Server ACLs: a denied server is refused by every endpoint that names a room.

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::matrix::{federation::acl::ServerAcls, room_version::SupportedRoomVersion};

use super::{ALICE, BOB, OTHER, REMOTE, World, fed, last, world};
use crate::common::{
    matrix::assert_errcode,
    matrix_federation::{FakeRoom, store_room},
};

/// The type of a server ACL event.
const ACL: &str = "m.room.server_acl";

/// A request: its method, path and body.
type Call = (&'static str, String, Option<Value>);

/// A room of the remote server with Bob of [`OTHER`] in it, and `acl` as its ACL if given.
async fn room_with(world: &World, acl: Option<Value>) -> FakeRoom {
    let mut room = world.remote.make_room(SupportedRoomVersion::V10, ALICE);
    let _join = room.join(BOB);
    let _message = room.message(ALICE, "hello");
    if let Some(content) = acl {
        let _event = room.send(ALICE, ACL, Some(""), &content);
    }
    store_room(&world.fed.app.pool, &room).await;
    room
}

/// Every endpoint that names a room, as calls about `room`.
fn calls(room: &FakeRoom) -> Vec<Call> {
    let id = &last(room).event_id;
    let room_id = &room.room_id;
    vec![
        ("GET", fed(&format!("/v1/event/{id}")), None),
        (
            "GET",
            fed(&format!("/v1/state/{room_id}?event_id={id}")),
            None,
        ),
        (
            "GET",
            fed(&format!("/v1/state_ids/{room_id}?event_id={id}")),
            None,
        ),
        ("GET", fed(&format!("/v1/event_auth/{room_id}/{id}")), None),
        (
            "POST",
            fed(&format!("/v1/get_missing_events/{room_id}")),
            Some(json!({"earliest_events": [], "latest_events": [id]})),
        ),
        (
            "GET",
            fed(&format!("/v1/backfill/{room_id}?v={id}&limit=5")),
            None,
        ),
        (
            "GET",
            fed(&format!("/v1/timestamp_to_event/{room_id}?ts=0&dir=f")),
            None,
        ),
        (
            "GET",
            fed(&format!("/v1/make_join/{room_id}/{BOB}?ver=10")),
            None,
        ),
        (
            "PUT",
            fed(&format!("/v2/send_join/{room_id}/{id}")),
            Some(json!({})),
        ),
        ("GET", fed(&format!("/v1/make_leave/{room_id}/{BOB}")), None),
        (
            "PUT",
            fed(&format!("/v2/send_leave/{room_id}/{id}")),
            Some(json!({})),
        ),
    ]
}

/// A server the ACL denies is answered 403 `M_FORBIDDEN` by every endpoint that names a room.
#[tokio::test]
async fn a_denied_server_is_refused_by_every_endpoint() {
    let world = world().await;
    let room = room_with(&world, Some(json!({"allow": ["*"], "deny": [OTHER]}))).await;

    for (method, path, body) in &calls(&room) {
        let response = world
            .other
            .request(&world.fed.app, method, path, body.as_ref())
            .await;
        assert_errcode(&response, StatusCode::FORBIDDEN, "M_FORBIDDEN");
        assert!(
            response.1["error"]
                .as_str()
                .is_some_and(|text| text.contains("server ACL")),
            "{method} {path} was refused by the ACL: {}",
            response.1
        );
    }
}

/// A server the ACL does not deny is not refused by it, whichever endpoint it asks.
#[tokio::test]
async fn an_allowed_server_is_not_refused_by_the_acl() {
    let world = world().await;
    let room = room_with(&world, Some(json!({"allow": ["*"], "deny": [OTHER]}))).await;

    for (method, path, body) in &calls(&room) {
        let (status, answer) = world
            .remote
            .request(&world.fed.app, method, path, body.as_ref())
            .await;
        assert!(
            !answer["error"]
                .as_str()
                .is_some_and(|text| text.contains("server ACL")),
            "{REMOTE} was refused by the ACL on {method} {path}: {status} {answer}"
        );
    }
}

/// A room with no ACL event refuses nobody.
#[tokio::test]
async fn a_room_without_an_acl_refuses_nobody() {
    let world = world().await;
    let room = room_with(&world, None).await;

    for (method, path, body) in &calls(&room) {
        let (status, answer) = world
            .other
            .request(&world.fed.app, method, path, body.as_ref())
            .await;
        assert_ne!(
            status,
            StatusCode::FORBIDDEN,
            "{method} {path} was refused: {answer}"
        );
    }
}

/// An ACL that allows only some servers refuses the rest, and reads still work for those.
#[tokio::test]
async fn an_allow_list_refuses_the_servers_it_does_not_name() {
    let world = world().await;
    let room = room_with(&world, Some(json!({"allow": [REMOTE]}))).await;
    let id = &last(&room).event_id;

    let denied = world
        .other
        .request(
            &world.fed.app,
            "GET",
            &fed(&format!("/v1/event/{id}")),
            None,
        )
        .await;
    assert_errcode(&denied, StatusCode::FORBIDDEN, "M_FORBIDDEN");

    let allowed = world
        .remote
        .request(
            &world.fed.app,
            "GET",
            &fed(&format!("/v1/event/{id}")),
            None,
        )
        .await;
    assert_eq!(allowed.0, StatusCode::OK, "answered {}", allowed.1);
}

/// The ACL is read from the room's current state, and kept until its event changes.
#[tokio::test]
async fn the_acl_is_kept_until_its_event_changes() {
    let world = world().await;
    let mut room = world.remote.make_room(SupportedRoomVersion::V10, ALICE);
    let open = room
        .send(ALICE, ACL, Some(""), &json!({"allow": ["*"]}))
        .event_id
        .clone();
    let closed = room
        .send(
            ALICE,
            ACL,
            Some(""),
            &json!({"allow": ["*"], "deny": [OTHER]}),
        )
        .event_id
        .clone();
    store_room(&world.fed.app.pool, &room).await;
    let pool = &world.fed.app.pool;
    let acls = ServerAcls::default();

    assert!(
        !acls.server_allowed(pool, &room.room_id, OTHER).await,
        "the current ACL denies the server"
    );
    assert!(
        acls.server_allowed(pool, &room.room_id, REMOTE).await,
        "and allows the other"
    );

    sqlx::query(
        "UPDATE matrix_events SET json = jsonb_set(json, '{content}', $1) WHERE event_id = $2",
    )
    .bind(json!({"allow": ["*"]}))
    .bind(&closed)
    .execute(pool)
    .await
    .map(drop)
    .expect("the stored event changes");
    assert!(
        !acls.server_allowed(pool, &room.room_id, OTHER).await,
        "the kept ACL is used while the ACL event is the same"
    );

    sqlx::query(
        "UPDATE matrix_current_state SET event_id = $1 WHERE room_id = $2 AND \"type\" = $3",
    )
    .bind(&open)
    .bind(&room.room_id)
    .bind(ACL)
    .execute(pool)
    .await
    .map(drop)
    .expect("the current state changes");
    assert!(
        acls.server_allowed(pool, &room.room_id, OTHER).await,
        "another ACL event is read afresh"
    );
}

/// A room with no ACL event allows every server, and so does a room nobody knows.
#[tokio::test]
async fn no_acl_event_allows_every_server() {
    let world = world().await;
    let room = room_with(&world, None).await;
    let pool = &world.fed.app.pool;
    let acls = ServerAcls::default();

    for server in [OTHER, REMOTE, "1.2.3.4:8448", "[::1]"] {
        assert!(
            acls.server_allowed(pool, &room.room_id, server).await,
            "{server} is allowed in a room with no ACL"
        );
        assert!(
            acls.server_allowed(pool, "!nowhere:remote.test", server)
                .await,
            "{server} is allowed in an unknown room"
        );
    }
}

/// Only the servers the ACL allows are kept when a list of servers is filtered.
#[tokio::test]
async fn filtering_keeps_the_allowed_servers_in_order() {
    let world = world().await;
    let room = room_with(
        &world,
        Some(json!({"allow": ["*"], "deny": [OTHER], "allow_ip_literals": false})),
    )
    .await;
    let acls = ServerAcls::default();
    let servers: Vec<String> = ["b.test", OTHER, "9.9.9.9", REMOTE]
        .iter()
        .map(|server| (*server).to_owned())
        .collect();

    let kept = acls
        .filter_allowed(&world.fed.app.pool, &room.room_id, servers)
        .await;

    assert_eq!(
        kept,
        ["b.test", REMOTE],
        "the denied server and the IP literal are gone"
    );
}
