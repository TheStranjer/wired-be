//! Tests of the federation query endpoints, through the whole Matrix router.
//!
//! The requests are signed by a remote server whose key the key ring holds.

use axum::{
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use tower::ServiceExt as _;

use super::*;
use crate::{
    matrix::{
        ephemeral::fixtures::join,
        federation::{auth::sign_request, fetch::encode},
        media::test_rig::{key_of, trust, with_matrix},
        signing_key::ServerSigningKey,
    },
    models::{matrix_account, matrix_room_alias},
    test_db::{TestDb, test_db},
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// The server that asks.
const ASKER: &str = "asker.test";
/// A server that sorts before any real one, whose member is in the room.
const EARLY_SERVER: &str = "000.early.test";
/// The room the alias names.
const ROOM: &str = "!hall:local.test";

/// A federating state with a room that has an alias, and the asker's key.
struct Rig {
    /// The state under test.
    state: AppState,
    /// The key the asking server signs with.
    asker: ServerSigningKey,
    /// The database slot, held for the test.
    db: TestDb,
}

impl Rig {
    /// This server's name.
    fn own(&self) -> &str {
        &self.state.config.matrix.server_name
    }

    /// The alias `#local:<this server>`.
    fn alias(&self, local: &str) -> String {
        format!("#{local}:{}", self.own())
    }
}

/// A rig over a fresh database slot.
async fn rig() -> Rig {
    let db = test_db().await.expect("test database slot");
    let state = with_matrix(
        app_state_with(db.pool(), |config| config.matrix.federation = true.into()),
        db.pool(),
    );
    let asker = key_of(ASKER, 5);
    trust(db.pool(), &asker).await;
    Rig { state, asker, db }
}

/// A rig whose room has the alias `#hall` and members on this server and on [`EARLY_SERVER`].
async fn rig_with_alias() -> Rig {
    let rig = rig().await;
    let ours = format!("@alice:{}", rig.own());
    join(rig.db.pool(), ROOM, &format!("@eve:{EARLY_SERVER}")).await;
    join(rig.db.pool(), ROOM, &ours).await;
    let made = matrix_room_alias::insert(rig.db.pool(), &rig.alias("hall"), ROOM, &ours)
        .await
        .expect("the alias is stored");
    assert!(made, "the alias was new");
    rig
}

/// Sends a `GET` of `uri` carrying `authorization`, if any.
async fn send(rig: &Rig, uri: &str, authorization: Option<String>) -> (StatusCode, Value) {
    let mut builder = Request::get(uri);
    if let Some(value) = authorization {
        builder = builder.header(AUTHORIZATION, value);
    }
    let response = crate::matrix::router(&rig.state)
        .with_state(rig.state.clone())
        .oneshot(builder.body(Body::empty()).expect("a request"))
        .await
        .expect("the router answers");
    let status = response.status();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("the body reads")
        .to_bytes();
    (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
}

/// Asks `/v1/query/directory` for `alias`, signed by the asking server.
async fn ask(rig: &Rig, alias: &str) -> (StatusCode, Value) {
    let uri = format!(
        "/_matrix/federation/v1/query/directory?room_alias={}",
        encode(alias)
    );
    let authorization =
        sign_request(&rig.asker, "GET", &uri, rig.own(), None).expect("the request signs");
    send(rig, &uri, Some(authorization)).await
}

/// The router builds with its routes.
#[test]
fn the_router_builds() {
    let _router: Router<AppState> = router();
}

/// Our alias gives its room and the servers in it, ours first.
#[tokio::test]
async fn our_alias_gives_the_room_and_servers_ours_first() {
    let rig = rig_with_alias().await;

    let (status, body) = ask(&rig, &rig.alias("hall")).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({"room_id": ROOM, "servers": [rig.own(), EARLY_SERVER]}),
        "the room, with this server before the early one"
    );
}

/// An alias of another server is not ours to answer.
#[tokio::test]
async fn a_foreign_alias_is_not_found() {
    let rig = rig_with_alias().await;

    let (status, body) = ask(&rig, "#hall:elsewhere.test").await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["errcode"], "M_NOT_FOUND", "the errcode");
}

/// An alias of ours that nobody holds is 404.
#[tokio::test]
async fn an_unknown_alias_of_ours_is_not_found() {
    let rig = rig_with_alias().await;

    let (status, body) = ask(&rig, &rig.alias("nobody")).await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["errcode"], "M_NOT_FOUND", "the errcode");
}

/// A string that is not an alias is 400.
#[tokio::test]
async fn a_malformed_alias_is_invalid() {
    let rig = rig_with_alias().await;

    let (status, body) = ask(&rig, "hall").await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_INVALID_PARAM", "the errcode");
}

/// An alias with any codepoint but `:` and NUL in its localpart is answered.
#[tokio::test]
async fn a_unicode_alias_is_answered() {
    let rig = rig_with_alias().await;
    let ours = format!("@alice:{}", rig.own());
    let unicode = rig.alias("老虎Â£я🤨👉ඞ");
    let made = matrix_room_alias::insert(rig.db.pool(), &unicode, ROOM, &ours)
        .await
        .expect("the alias is stored");
    assert!(made, "the alias was new");

    let (status, body) = ask(&rig, &unicode).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["room_id"], ROOM, "the room the alias names");
}

/// An alias with a NUL, or over 255 bytes, is 400.
#[tokio::test]
async fn an_alias_with_a_nul_or_too_long_is_invalid() {
    let rig = rig_with_alias().await;

    for local in ["nu\0ll".to_owned(), "x".repeat(300)] {
        let (status, body) = ask(&rig, &rig.alias(&local)).await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(body["errcode"], "M_INVALID_PARAM", "the errcode");
    }
}

/// Without `room_alias` the query is incomplete.
#[tokio::test]
async fn the_alias_parameter_is_required() {
    let rig = rig_with_alias().await;
    let uri = "/_matrix/federation/v1/query/directory";
    let authorization =
        sign_request(&rig.asker, "GET", uri, rig.own(), None).expect("the request signs");

    let (status, body) = send(&rig, uri, Some(authorization)).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["errcode"], "M_MISSING_PARAM", "the errcode");
}

/// A request nobody signed is refused.
#[tokio::test]
async fn an_unsigned_query_is_refused() {
    let rig = rig_with_alias().await;
    let uri = format!(
        "/_matrix/federation/v1/query/directory?room_alias={}",
        encode(&rig.alias("hall"))
    );

    let (status, body) = send(&rig, &uri, None).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{body}");
    assert_eq!(body["errcode"], "M_UNAUTHORIZED", "the errcode");
}

/// Asks `/v1/query/profile` for `user_id` (and `field`, if any), signed by the asking server.
async fn ask_profile(rig: &Rig, user_id: &str, field: Option<&str>) -> (StatusCode, Value) {
    let mut uri = format!(
        "/_matrix/federation/v1/query/profile?user_id={}",
        encode(user_id)
    );
    if let Some(name) = field {
        uri.push_str("&field=");
        uri.push_str(name);
    }
    let authorization =
        sign_request(&rig.asker, "GET", &uri, rig.own(), None).expect("the request signs");
    send(rig, &uri, Some(authorization)).await
}

/// An invalid or non-local user ID is 400, an unknown local one 404, a known one 200.
#[tokio::test]
async fn a_profile_query_tells_invalid_from_unknown() {
    let rig = rig().await;
    let alice = local_user(rig.db.pool(), "query_alice").await;
    let wrote = matrix_account::insert_new(rig.db.pool(), alice.id, "query_alice")
        .await
        .expect("the account is written");
    assert!(wrote, "the Matrix account was new");

    for invalid in [
        "@user1:localhost:http".to_owned(),
        "@someone:elsewhere.test".to_owned(),
        "not_a_user_id".to_owned(),
    ] {
        let (status, body) = ask_profile(&rig, &invalid, Some("displayname")).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{invalid}: {body}");
        assert_eq!(body["errcode"], "M_INVALID_PARAM", "{invalid}");
    }

    let unknown = format!("@nobody:{}", rig.own());
    let (status, body) = ask_profile(&rig, &unknown, None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["errcode"], "M_NOT_FOUND", "the errcode");

    let known = format!("@query_alice:{}", rig.own());
    let (known_status, known_body) = ask_profile(&rig, &known, Some("displayname")).await;
    assert_eq!(known_status, StatusCode::OK, "{known_body}");
    assert!(
        known_body.get("displayname").is_some(),
        "the display name: {known_body}"
    );
}
