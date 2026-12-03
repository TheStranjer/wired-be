//! `GET /_matrix/federation/v1/hierarchy/{roomId}`: a remote server walks a local space.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::test_db::TestDb;

use crate::common::{
    self,
    matrix::{MATRIX_TEST_SERVER_NAME, MatrixClient, assert_errcode, matrix_user},
    matrix_federation::{FakeServer, FederatingApp, matrix_app_federating, send_federation},
};

/// The name of the fake remote server.
const REMOTE: &str = "remote.test";

/// `text` as one URL path segment.
fn enc(text: &str) -> String {
    text.replace('!', "%21").replace(':', "%3A")
}

/// The path of the hierarchy of `room`, with `query` (including its `?`).
fn path_of(room: &str, query: &str) -> String {
    format!("/_matrix/federation/v1/hierarchy/{}{query}", enc(room))
}

/// A federating app, and the fake server it trusts.
async fn setup(db: &TestDb) -> (FederatingApp, FakeServer) {
    let fed = matrix_app_federating(db).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;
    (fed, fake)
}

/// Creates a room with `body` as `who` and returns its ID.
async fn create(who: &MatrixClient, body: &Value) -> String {
    let (status, answer) = who.post("/v3/createRoom", body).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers {answer}");
    answer["room_id"].as_str().expect("a room_id").to_owned()
}

/// A public space.
async fn public_space(who: &MatrixClient) -> String {
    create(
        who,
        &json!({
            "name": "The Space",
            "topic": "Rooms of rooms",
            "preset": "public_chat",
            "creation_content": {"type": "m.space"},
        }),
    )
    .await
}

/// A room with `preset` and the extra `fields` of the create body.
async fn room(who: &MatrixClient, name: &str, preset: &str, fields: &Value) -> String {
    let mut body = json!({"name": name, "preset": preset});
    if let (Some(extra), Some(target)) = (fields.as_object(), body.as_object_mut()) {
        target.extend(extra.clone());
    }
    create(who, &body).await
}

/// A room only invited users join, with the join rule `allowing` rooms when it is restricted.
async fn restricted_room(who: &MatrixClient, allowed: &str) -> String {
    room(
        who,
        "Restricted",
        "private_chat",
        &json!({"initial_state": [{
            "type": "m.room.join_rules",
            "state_key": "",
            "content": {
                "join_rule": "restricted",
                "allow": [{"type": "m.room_membership", "room_id": allowed}],
            },
        }]}),
    )
    .await
}

/// Links `child` under `space` with `content`.
async fn link(who: &MatrixClient, space: &str, child: &str, content: &Value) {
    let path = format!(
        "/v3/rooms/{}/state/m.space.child/{}",
        enc(space),
        enc(child)
    );
    let (status, answer) = who.put(&path, content).await;
    assert_eq!(status, StatusCode::OK, "linking answers {answer}");
}

/// Gives a user of the fake server `membership` of `room`, as this server's table holds it.
async fn remote_membership(fed: &FederatingApp, room: &str, membership: &str) {
    sqlx::query(
        "INSERT INTO matrix_memberships
           (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, '@bob:remote.test', $2, '$bobjoin', 1, '@bob:remote.test')",
    )
    .bind(room)
    .bind(membership)
    .execute(&fed.app.pool)
    .await
    .map(drop)
    .expect("the membership row inserts");
}

/// Joins a user of the fake server to `room`.
async fn remote_member(fed: &FederatingApp, room: &str) {
    remote_membership(fed, room, "join").await;
}

/// The room IDs of `rooms`, in order.
fn room_ids(rooms: &Value) -> Vec<String> {
    rooms
        .as_array()
        .expect("a list")
        .iter()
        .map(|entry| entry["room_id"].as_str().expect("a room_id").to_owned())
        .collect()
}

#[tokio::test]
async fn a_public_space_gives_itself_its_visible_children_and_its_hidden_ones() {
    let db = common::test_db().await;
    let (fed, remote) = setup(&db).await;
    let alice = matrix_user(&fed.app, "hier_alice").await;
    let space = public_space(&alice).await;
    let open = room(&alice, "Open", "public_chat", &json!({})).await;
    let private = room(&alice, "Private", "private_chat", &json!({})).await;
    let via = json!({"via": [MATRIX_TEST_SERVER_NAME]});
    link(&alice, &space, &open, &via).await;
    link(&alice, &space, &private, &via).await;
    link(
        &alice,
        &space,
        "!far:elsewhere.test",
        &json!({"via": ["elsewhere.test"]}),
    )
    .await;

    let (status, answer) = remote
        .request(&fed.app, "GET", &path_of(&space, ""), None)
        .await;

    assert_eq!(status, StatusCode::OK, "answers {answer}");
    let room = &answer["room"];
    assert_eq!(room["room_id"], json!(space), "the space");
    assert_eq!(room["name"], json!("The Space"), "its name");
    assert_eq!(room["room_type"], json!("m.space"), "a space");
    assert_eq!(room["join_rule"], json!("public"), "its rule");
    assert_eq!(room["num_joined_members"], json!(1), "its size");
    let links = room["children_state"].as_array().expect("children_state");
    assert_eq!(links.len(), 3, "every link is in the space's state: {room}");
    assert!(
        links.iter().all(|event| event["origin_server_ts"].is_i64()),
        "each link has its timestamp: {room}"
    );
    assert_eq!(
        room_ids(&answer["children"]),
        [open],
        "the public child only"
    );
    assert_eq!(
        answer["inaccessible_children"],
        json!([private]),
        "the private child is named as out of reach; the remote one is left out"
    );
}

#[tokio::test]
async fn suggested_only_leaves_out_the_other_children() {
    let db = common::test_db().await;
    let (fed, remote) = setup(&db).await;
    let alice = matrix_user(&fed.app, "hier_sugg").await;
    let space = public_space(&alice).await;
    let wanted = room(&alice, "Wanted", "public_chat", &json!({})).await;
    let other = room(&alice, "Other", "public_chat", &json!({})).await;
    link(
        &alice,
        &space,
        &wanted,
        &json!({"via": [MATRIX_TEST_SERVER_NAME], "suggested": true}),
    )
    .await;
    link(
        &alice,
        &space,
        &other,
        &json!({"via": [MATRIX_TEST_SERVER_NAME]}),
    )
    .await;

    let (_, everything) = remote
        .request(&fed.app, "GET", &path_of(&space, ""), None)
        .await;
    let (status, suggested) = remote
        .request(
            &fed.app,
            "GET",
            &path_of(&space, "?suggested_only=true"),
            None,
        )
        .await;

    assert_eq!(
        room_ids(&everything["children"]).len(),
        2,
        "both by default"
    );
    assert_eq!(status, StatusCode::OK, "answers {suggested}");
    assert_eq!(
        room_ids(&suggested["children"]),
        [wanted],
        "only the suggested one"
    );
}

#[tokio::test]
async fn a_restricted_room_is_given_only_to_a_server_with_a_member_in_an_allowed_room() {
    let db = common::test_db().await;
    let (fed, remote) = setup(&db).await;
    let alice = matrix_user(&fed.app, "hier_restr").await;
    let space = public_space(&alice).await;
    let restricted = restricted_room(&alice, &space).await;
    link(
        &alice,
        &space,
        &restricted,
        &json!({"via": [MATRIX_TEST_SERVER_NAME]}),
    )
    .await;

    let hidden = remote
        .request(&fed.app, "GET", &path_of(&restricted, ""), None)
        .await;
    let (_, before) = remote
        .request(&fed.app, "GET", &path_of(&space, ""), None)
        .await;

    assert_errcode(&hidden, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(before["children"], json!([]), "not described: {before}");
    assert_eq!(
        before["inaccessible_children"],
        json!([restricted]),
        "named as out of reach"
    );

    remote_member(&fed, &space).await;
    let (status, answer) = remote
        .request(&fed.app, "GET", &path_of(&restricted, ""), None)
        .await;
    let (_, from_space) = remote
        .request(&fed.app, "GET", &path_of(&space, ""), None)
        .await;

    assert_eq!(status, StatusCode::OK, "asked for itself: {answer}");
    assert_eq!(answer["room"]["join_rule"], json!("restricted"), "its rule");
    assert_eq!(
        answer["room"]["allowed_room_ids"],
        json!([space]),
        "the rooms that let members in"
    );
    assert_eq!(answer["children"], json!([]), "not a space: no children");
    assert_eq!(answer["room"]["children_state"], json!([]), "and no links");
    assert_eq!(
        room_ids(&from_space["children"]),
        [restricted],
        "listed as a child of the space"
    );
    assert_eq!(
        from_space["inaccessible_children"],
        json!([]),
        "none hidden"
    );
}

#[tokio::test]
async fn a_private_room_is_given_only_to_a_server_that_has_a_member_in_it() {
    let db = common::test_db().await;
    let (fed, remote) = setup(&db).await;
    let alice = matrix_user(&fed.app, "hier_priv").await;
    let private = room(&alice, "Private", "private_chat", &json!({})).await;
    let other = FakeServer::new("other.test");
    other.trust(&fed.app).await;

    let hidden = remote
        .request(&fed.app, "GET", &path_of(&private, ""), None)
        .await;
    remote_member(&fed, &private).await;
    let (status, shown) = remote
        .request(&fed.app, "GET", &path_of(&private, ""), None)
        .await;
    let still_hidden = other
        .request(&fed.app, "GET", &path_of(&private, ""), None)
        .await;

    assert_errcode(&hidden, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_eq!(
        status,
        StatusCode::OK,
        "a server with a member sees it: {shown}"
    );
    assert_eq!(shown["room"]["room_id"], json!(private), "the room");
    assert_errcode(&still_hidden, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

#[tokio::test]
async fn a_private_room_is_given_to_a_server_with_an_invited_user() {
    let db = common::test_db().await;
    let (fed, remote) = setup(&db).await;
    let alice = matrix_user(&fed.app, "hier_inv").await;
    let private = room(&alice, "Private", "private_chat", &json!({})).await;
    remote_membership(&fed, &private, "invite").await;

    let (status, shown) = remote
        .request(&fed.app, "GET", &path_of(&private, ""), None)
        .await;

    assert_eq!(status, StatusCode::OK, "an invited server sees it: {shown}");
    assert_eq!(shown["room"]["room_id"], json!(private), "the room");
}

#[tokio::test]
async fn an_unknown_room_and_an_unsigned_request_are_refused() {
    let db = common::test_db().await;
    let (fed, remote) = setup(&db).await;

    let unknown = remote
        .request(&fed.app, "GET", &path_of("!nowhere:test.example", ""), None)
        .await;
    let unsigned = send_federation(
        &fed.app,
        "GET",
        &path_of("!nowhere:test.example", ""),
        None,
        None,
    )
    .await;

    assert_errcode(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_errcode(&unsigned, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");
}
