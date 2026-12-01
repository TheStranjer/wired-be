//! Tests of looking aliases up on other servers: the cache, the client endpoints and joining by alias.

use std::time::Duration;

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tower::ServiceExt as _;

use super::support::{ROOM, Rig, rig, rig_with, start_mock};
use crate::matrix::{
    ephemeral::fixtures::signed,
    federation::{
        fetch::encode,
        remote_join::{ResolvedAlias, resolve_alias},
    },
};

/// Another room the alias's server may name later.
const OTHER_ROOM: &str = "!other:remote.example";

/// The name of a server that listens nowhere: a port that was free a moment ago.
async fn dead_destination() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("a free port");
    let name = listener.local_addr().expect("an address").to_string();
    drop(listener);
    name
}

/// What the alias's server answers for a room it names: the room and the servers in it.
fn names(room: &str, servers: &[&str]) -> Value {
    json!({"room_id": room, "servers": servers})
}

/// Sends a request through the client router over the rig's state.
async fn call(
    rig: &Rig,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    if body.is_some() {
        builder = builder.header(CONTENT_TYPE, "application/json");
    }
    let payload = body.map_or_else(Body::empty, |json| Body::from(json.to_string()));
    let response = crate::matrix::client::router(&rig.state)
        .with_state(rig.state.clone())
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

/// `GET /v3/directory/room/{alias}` without a token.
async fn resolve_through_client(rig: &Rig, alias: &str) -> (StatusCode, Value) {
    let uri = format!("/v3/directory/room/{}", encode(alias));
    call(rig, "GET", &uri, None, None).await
}

#[tokio::test]
async fn an_answer_is_remembered_for_five_minutes() {
    let rig = rig().await;
    let mock = start_mock().await;
    mock.answer_directory(200, names(ROOM, &["remote.example"]));
    let alias = "#room:remote.example";
    let expected = ResolvedAlias {
        room_id: ROOM.to_owned(),
        servers: vec!["remote.example".to_owned()],
    };

    let first = resolve_alias(rig.matrix(), alias, &mock.destination)
        .await
        .expect("the first lookup");
    rig.clock.advance(Duration::from_secs(299));
    mock.answer_directory(200, names(OTHER_ROOM, &[]));
    let cached = resolve_alias(rig.matrix(), alias, &mock.destination)
        .await
        .expect("the cached lookup");

    assert_eq!(first, expected, "what the server said");
    assert_eq!(cached, expected, "the same answer, a second before expiry");
    assert_eq!(mock.seen_with("/query/directory").len(), 1, "one query");

    rig.clock.advance(Duration::from_secs(2));
    let refreshed = resolve_alias(rig.matrix(), alias, &mock.destination)
        .await
        .expect("the lookup after expiry");

    assert_eq!(refreshed.room_id, OTHER_ROOM, "the new answer");
    assert_eq!(mock.seen_with("/query/directory").len(), 2, "asked again");
}

#[tokio::test]
async fn each_alias_has_its_own_cache_entry() {
    let rig = rig().await;
    let mock = start_mock().await;
    mock.answer_directory(200, names(ROOM, &[]));

    for alias in ["#one:remote.example", "#two:remote.example"] {
        let _found = resolve_alias(rig.matrix(), alias, &mock.destination)
            .await
            .expect("the lookup");
    }

    assert_eq!(
        mock.seen_with("/query/directory").len(),
        2,
        "two aliases, two queries"
    );
}

#[tokio::test]
async fn a_failed_lookup_is_not_remembered() {
    let rig = rig().await;
    let mock = start_mock().await;
    let alias = "#room:remote.example";

    let missing = resolve_alias(rig.matrix(), alias, &mock.destination)
        .await
        .expect_err("the server does not know the alias");
    mock.answer_directory(200, names(ROOM, &[]));
    let found = resolve_alias(rig.matrix(), alias, &mock.destination)
        .await
        .expect("the alias exists now");

    assert_eq!(missing.errcode, "M_NOT_FOUND", "the first answer");
    assert_eq!(found.room_id, ROOM, "the second answer is not the failure");
}

#[tokio::test]
async fn the_client_resolves_a_remote_alias_and_remembers_it() {
    let rig = rig().await;
    let mock = start_mock().await;
    mock.answer_directory(200, names(ROOM, &["remote.example", "other.example"]));
    let alias = format!("#room:{}", mock.destination);

    let (status, body) = resolve_through_client(&rig, &alias).await;
    let (again, again_body) = resolve_through_client(&rig, &alias).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        names(ROOM, &["remote.example", "other.example"]),
        "the room and the servers the other server listed"
    );
    assert_eq!((again, again_body), (status, body), "the same again");
    assert_eq!(mock.seen_with("/query/directory").len(), 1, "one query");
}

#[tokio::test]
async fn an_unknown_remote_alias_is_not_found() {
    let rig = rig().await;
    let mock = start_mock().await;
    let alias = format!("#gone:{}", mock.destination);

    let (status, body) = resolve_through_client(&rig, &alias).await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["errcode"], "M_NOT_FOUND", "the errcode");
}

#[tokio::test]
async fn an_unreachable_server_gives_not_found() {
    let rig = rig().await;
    let alias = format!("#room:{}", dead_destination().await);

    let (status, body) = resolve_through_client(&rig, &alias).await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["errcode"], "M_NOT_FOUND", "the errcode");
}

#[tokio::test]
async fn nothing_is_asked_while_federation_is_off() {
    let rig = rig_with(|config| config.matrix.federation = false.into()).await;
    let mock = start_mock().await;
    mock.answer_directory(200, names(ROOM, &[]));
    let alias = format!("#room:{}", mock.destination);

    let (status, body) = resolve_through_client(&rig, &alias).await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert!(mock.seen().is_empty(), "no request left this server");
}

#[tokio::test]
async fn a_remote_alias_is_joined_through_the_servers_it_lists() {
    let rig = rig().await;
    let resident = rig.serving(rig.room.good_answer()).await;
    let directory = start_mock().await;
    directory.answer_directory(200, names(ROOM, &[resident.destination.as_str()]));
    let user = signed(rig.db.pool(), &rig.state, "bob").await;
    let alias = format!("#room:{}", directory.destination);

    let (status, body) = call(
        &rig,
        "POST",
        &format!("/v3/join/{}", encode(&alias)),
        Some(&user.token),
        Some(&json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({"room_id": ROOM}), "the room the alias names");
    assert_eq!(
        directory.seen_with("/query/directory").len(),
        1,
        "the alias was asked of its own server"
    );
    assert!(
        directory.seen_with("/make_join/").is_empty(),
        "the alias's server does not have the room, and was not asked to join it"
    );
    assert_eq!(
        resident.seen_with("/make_join/").len(),
        1,
        "the server the lookup listed gave the join"
    );
    assert_eq!(resident.seen_with("/send_join/").len(), 1, "and took it");
}

#[tokio::test]
async fn a_remote_alias_nobody_holds_cannot_be_joined() {
    let rig = rig().await;
    let directory = start_mock().await;
    let user = signed(rig.db.pool(), &rig.state, "bob").await;
    let alias = format!("#gone:{}", directory.destination);

    let (status, body) = call(
        &rig,
        "POST",
        &format!("/v3/join/{}", encode(&alias)),
        Some(&user.token),
        Some(&json!({})),
    )
    .await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["errcode"], "M_NOT_FOUND", "the errcode");
    assert!(
        directory.seen_with("/make_join/").is_empty(),
        "no join was attempted"
    );
}
