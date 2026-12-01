//! `GET` and `POST /_matrix/federation/v1/publicRooms`: a remote server lists the rooms we publish.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::test_db::TestDb;

use crate::common::{
    self,
    matrix::{MatrixClient, assert_errcode, matrix_app, matrix_user},
    matrix_federation::{FakeServer, FederatingApp, matrix_app_federating, send_federation},
};

/// The name of the fake remote server.
const REMOTE: &str = "remote.test";
/// The path of the directory.
const PATH: &str = "/_matrix/federation/v1/publicRooms";

/// A federating app, and the fake server it trusts.
async fn setup(db: &TestDb) -> (FederatingApp, FakeServer) {
    let fed = matrix_app_federating(db).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;
    (fed, fake)
}

/// `room` as it goes into a URL path.
fn encoded(room: &str) -> String {
    room.replace('!', "%21").replace(':', "%3A")
}

/// A published room made by `client`; `topic` is set when given.
async fn publish(client: &MatrixClient, name: &str, topic: Option<&str>) -> String {
    let mut body = json!({"visibility": "public", "preset": "public_chat", "name": name});
    if let Some(text) = topic {
        body["topic"] = json!(text);
    }
    let (status, answer) = client.post("/v3/createRoom", &body).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {answer}");
    answer["room_id"]
        .as_str()
        .expect("the answer has a room_id")
        .to_owned()
}

/// Has `client` join `room`.
async fn join(client: &MatrixClient, room: &str) {
    let (status, answer) = client
        .post(&format!("/v3/join/{}", encoded(room)), &json!({}))
        .await;
    assert_eq!(status, StatusCode::OK, "join answers: {answer}");
}

/// The room IDs of a directory answer, in order.
fn ids(answer: &Value) -> Vec<&str> {
    answer["chunk"]
        .as_array()
        .expect("the answer has a chunk")
        .iter()
        .map(|room| room["room_id"].as_str().expect("a room ID"))
        .collect()
}

/// Two published rooms, the busier made second, and one that is not published.
async fn three_rooms(fed: &FederatingApp) -> (String, String) {
    let alice = matrix_user(&fed.app, "fedpub_alice").await;
    let bob = matrix_user(&fed.app, "fedpub_bob").await;
    let quiet = publish(&alice, "Cats Club", Some("all about cats")).await;
    let busy = publish(&bob, "Dog Park", Some("walkies")).await;
    join(&alice, &busy).await;
    let (status, hidden) = alice
        .post("/v3/createRoom", &json!({"name": "Hidden Room"}))
        .await;
    assert_eq!(status, StatusCode::OK, "createRoom answers: {hidden}");
    (quiet, busy)
}

/// A remote server gets the published rooms, busiest first, and not the others.
#[tokio::test]
async fn the_directory_is_listed_to_other_servers() {
    let db = common::test_db().await;
    let (fed, fake) = setup(&db).await;
    let (quiet, busy) = three_rooms(&fed).await;

    let (status, answer) = fake.request(&fed.app, "GET", PATH, None).await;

    assert_eq!(status, StatusCode::OK, "answered {answer}");
    assert_eq!(
        ids(&answer),
        [busy.as_str(), quiet.as_str()],
        "busiest first"
    );
    assert_eq!(
        answer["total_room_count_estimate"], 2,
        "the unpublished room is not counted"
    );
    let first = &answer["chunk"][0];
    assert_eq!(first["name"], "Dog Park", "the name");
    assert_eq!(first["topic"], "walkies", "the topic");
    assert_eq!(first["num_joined_members"], 2, "both members");
    assert_eq!(first["join_rule"], "public", "the join rule");
    assert_eq!(first["world_readable"], false, "not world readable");
    assert_eq!(first["guest_can_join"], false, "no guests");
    assert!(answer.get("next_batch").is_none(), "one page holds it all");
}

/// `GET` pages by `limit` and `since`; the tokens come from the answers.
#[tokio::test]
async fn a_get_pages_by_limit_and_since() {
    let db = common::test_db().await;
    let (fed, fake) = setup(&db).await;
    let (quiet, busy) = three_rooms(&fed).await;

    let (status, first) = fake
        .request(&fed.app, "GET", &format!("{PATH}?limit=1"), None)
        .await;
    assert_eq!(status, StatusCode::OK, "answered {first}");
    assert_eq!(ids(&first), [busy.as_str()], "the first page");
    let next = first["next_batch"].as_str().expect("a next page");
    assert!(first.get("prev_batch").is_none(), "nothing before it");

    let (second_status, second) = fake
        .request(
            &fed.app,
            "GET",
            &format!("{PATH}?limit=1&since={next}"),
            None,
        )
        .await;
    assert_eq!(second_status, StatusCode::OK, "answered {second}");
    assert_eq!(ids(&second), [quiet.as_str()], "the second page");
    assert!(second.get("next_batch").is_none(), "the last page");
    assert!(second["prev_batch"].is_string(), "a way back");
}

/// `POST` filters by search term and room type, and pages.
#[tokio::test]
async fn a_post_filters_and_pages() {
    let db = common::test_db().await;
    let (fed, fake) = setup(&db).await;
    let (quiet, busy) = three_rooms(&fed).await;

    let (status, found) = fake
        .request(
            &fed.app,
            "POST",
            PATH,
            Some(&json!({"filter": {"generic_search_term": "CATS"}})),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "answered {found}");
    assert_eq!(
        ids(&found),
        [quiet.as_str()],
        "the search matches the topic, in any case"
    );

    let (typed_status, typed) = fake
        .request(
            &fed.app,
            "POST",
            PATH,
            Some(&json!({"filter": {"room_types": ["m.space"]}})),
        )
        .await;
    assert_eq!(typed_status, StatusCode::OK, "answered {typed}");
    assert!(ids(&typed).is_empty(), "neither room is a space");

    let (page_status, page) = fake
        .request(&fed.app, "POST", PATH, Some(&json!({"limit": 1})))
        .await;
    assert_eq!(page_status, StatusCode::OK, "answered {page}");
    assert_eq!(ids(&page), [busy.as_str()], "the first page");
    let next = page["next_batch"].as_str().expect("a next page");
    let (rest_status, rest) = fake
        .request(
            &fed.app,
            "POST",
            PATH,
            Some(&json!({"limit": 1, "since": next})),
        )
        .await;
    assert_eq!(rest_status, StatusCode::OK, "answered {rest}");
    assert_eq!(ids(&rest), [quiet.as_str()], "the second page");
}

/// The directory needs a signed request, and a request that makes sense.
#[tokio::test]
async fn the_directory_needs_a_signature_and_sense() {
    let db = common::test_db().await;
    let (fed, fake) = setup(&db).await;

    let unsigned = send_federation(&fed.app, "GET", PATH, None, None).await;
    assert_errcode(&unsigned, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");

    let unsigned_post = send_federation(&fed.app, "POST", PATH, None, Some(&json!({}))).await;
    assert_errcode(&unsigned_post, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");

    let junk_token = fake
        .request(&fed.app, "GET", &format!("{PATH}?since=junk"), None)
        .await;
    assert_errcode(&junk_token, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let junk_limit = fake
        .request(&fed.app, "GET", &format!("{PATH}?limit=many"), None)
        .await;
    assert_errcode(&junk_limit, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");

    let not_an_object = fake
        .request(&fed.app, "POST", PATH, Some(&json!([1, 2])))
        .await;
    assert_errcode(&not_an_object, StatusCode::BAD_REQUEST, "M_BAD_JSON");
}

/// With federation off the directory is 403, whoever asks.
#[tokio::test]
async fn the_directory_is_closed_when_federation_is_off() {
    let db = common::test_db().await;
    let app = matrix_app(&db);

    let get = send_federation(&app, "GET", PATH, None, None).await;
    let post = send_federation(&app, "POST", PATH, None, Some(&json!({}))).await;

    assert_errcode(&get, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_errcode(&post, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}
