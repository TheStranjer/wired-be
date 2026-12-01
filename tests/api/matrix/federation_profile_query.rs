//! `GET /_matrix/federation/v1/query/profile`: a remote server asks for a local user's profile.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};
use url::form_urlencoded;
use wired_be::{models::matrix_account, test_db::TestDb};

use crate::common::{
    self,
    matrix::{MATRIX_TEST_SERVER_NAME, MatrixClient, assert_errcode, matrix_user},
    matrix_federation::{FakeServer, FederatingApp, matrix_app_federating, send_federation},
};

/// The name of the fake remote server.
const REMOTE: &str = "remote.test";

/// The path of a profile query for `user_id`, naming `field` when given.
fn query_path(user_id: &str, field: Option<&str>) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    let _bound: &mut _ = query.append_pair("user_id", user_id);
    if let Some(name) = field {
        let _field: &mut _ = query.append_pair("field", name);
    }
    format!("/_matrix/federation/v1/query/profile?{}", query.finish())
}

/// The Matrix user ID of the local `nickname`.
fn local_id(nickname: &str) -> String {
    format!("@{nickname}:{MATRIX_TEST_SERVER_NAME}")
}

/// A federating app, and the fake server it trusts.
async fn setup(db: &TestDb) -> (FederatingApp, FakeServer) {
    let fed = matrix_app_federating(db).await;
    let fake = FakeServer::new(REMOTE);
    fake.trust(&fed.app).await;
    (fed, fake)
}

/// A local user with a display name and an avatar.
async fn dressed_user(fed: &FederatingApp, nickname: &str) -> MatrixClient {
    let client = matrix_user(&fed.app, nickname).await;
    let named = client
        .put(
            &format!("/v3/profile/{}/displayname", client.user_id),
            &json!({"displayname": "Queried Person"}),
        )
        .await;
    assert_eq!(named.0, StatusCode::OK, "set the name: {}", named.1);
    let avatar = client
        .put(
            &format!("/v3/profile/{}/avatar_url", client.user_id),
            &json!({"avatar_url": "mxc://elsewhere.test/avatar123"}),
        )
        .await;
    assert_eq!(avatar.0, StatusCode::OK, "set the avatar: {}", avatar.1);
    client
}

/// Asks for the profile of `user_id` as the fake server.
async fn ask(
    fed: &FederatingApp,
    fake: &FakeServer,
    user_id: &str,
    field: Option<&str>,
) -> (StatusCode, Value) {
    fake.request(&fed.app, "GET", &query_path(user_id, field), None)
        .await
}

/// A local user's whole profile, and each field alone.
#[tokio::test]
async fn a_local_users_profile_is_answered_whole_or_by_field() {
    let db = common::test_db().await;
    let (fed, fake) = setup(&db).await;
    let client = dressed_user(&fed, "fedprofile").await;

    let whole = ask(&fed, &fake, &client.user_id, None).await;
    assert_eq!(whole.0, StatusCode::OK, "answered {}", whole.1);
    assert_eq!(
        whole.1,
        json!({"displayname": "Queried Person", "avatar_url": "mxc://elsewhere.test/avatar123"}),
        "both fields"
    );

    let name = ask(&fed, &fake, &client.user_id, Some("displayname")).await;
    assert_eq!(
        name,
        (StatusCode::OK, json!({"displayname": "Queried Person"})),
        "only the name"
    );

    let avatar = ask(&fed, &fake, &client.user_id, Some("avatar_url")).await;
    assert_eq!(
        avatar,
        (
            StatusCode::OK,
            json!({"avatar_url": "mxc://elsewhere.test/avatar123"})
        ),
        "only the avatar"
    );

    let other = ask(&fed, &fake, &client.user_id, Some("m.tz")).await;
    assert_eq!(other, (StatusCode::OK, json!({})), "a field we do not keep");
}

/// A user without an avatar has no `avatar_url` in the answer.
#[tokio::test]
async fn a_user_without_an_avatar_omits_it() {
    let db = common::test_db().await;
    let (fed, fake) = setup(&db).await;
    let client = matrix_user(&fed.app, "fedplain").await;

    let whole = ask(&fed, &fake, &client.user_id, None).await;
    assert_eq!(
        whole,
        (StatusCode::OK, json!({"displayname": "fedplain"})),
        "the name falls back to the localpart"
    );
    let avatar = ask(&fed, &fake, &client.user_id, Some("avatar_url")).await;
    assert_eq!(avatar, (StatusCode::OK, json!({})), "no avatar to give");
}

/// Unknown, deactivated and erased local users are 404; a user of another server is 400.
#[tokio::test]
async fn users_without_a_profile_are_not_found() {
    let db = common::test_db().await;
    let (fed, fake) = setup(&db).await;
    let gone = dressed_user(&fed, "fedgone").await;
    let erased = dressed_user(&fed, "federased").await;
    for (nickname, erase) in [("fedgone", false), ("federased", true)] {
        let account = matrix_account::get_by_localpart(&fed.app.pool, nickname)
            .await
            .expect("lookup")
            .expect("the account exists");
        let done = matrix_account::deactivate(&fed.app.pool, account.user_id, erase)
            .await
            .expect("deactivate");
        assert!(done, "{nickname} was deactivated");
    }

    for (what, user_id) in [
        ("an unknown user", local_id("nobodyhere")),
        ("a deactivated user", gone.user_id.clone()),
        ("an erased user", erased.user_id.clone()),
    ] {
        let answer = ask(&fed, &fake, &user_id, None).await;
        assert_errcode(&answer, StatusCode::NOT_FOUND, "M_NOT_FOUND");
        let by_field = ask(&fed, &fake, &user_id, Some("displayname")).await;
        assert_errcode(&by_field, StatusCode::NOT_FOUND, "M_NOT_FOUND");
        assert!(answer.1["error"].is_string(), "{what} has a message");
    }

    for user_id in ["@someone:elsewhere.test", "@user1:localhost:http"] {
        let answer = ask(&fed, &fake, user_id, None).await;
        assert_errcode(&answer, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
        let by_field = ask(&fed, &fake, user_id, Some("displayname")).await;
        assert_errcode(&by_field, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    }
}

/// The query needs a signed request and a `user_id`.
#[tokio::test]
async fn the_query_needs_a_signature_and_a_user() {
    let db = common::test_db().await;
    let (fed, fake) = setup(&db).await;
    let client = matrix_user(&fed.app, "fedauth").await;

    let unsigned = send_federation(
        &fed.app,
        "GET",
        &query_path(&client.user_id, None),
        None,
        None,
    )
    .await;
    assert_errcode(&unsigned, StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED");

    let path = "/_matrix/federation/v1/query/profile";
    let missing = fake.request(&fed.app, "GET", path, None).await;
    assert_errcode(&missing, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");

    let malformed = ask(&fed, &fake, "not a user id", None).await;
    assert_errcode(&malformed, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}
