//! Tests of the profile endpoints, through the area's own router.

use axum::{
    body::Body,
    http::{
        Method, Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::router;
use crate::{
    models::{
        matrix_account, matrix_device, matrix_profile,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
        user::{self, User},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::{app_state, app_state_with},
};

/// A Matrix-capable account with an access token.
struct Signed {
    /// The account.
    user: User,
    /// The Matrix user ID of the account.
    user_id: String,
    /// The `Authorization` header value of its token.
    bearer: String,
}

/// Sends one request to the profile router, reporting status and JSON body.
async fn send(
    state: &AppState,
    method: Method,
    path: &str,
    bearer: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(value) = bearer {
        builder = builder.header(AUTHORIZATION, value);
    }
    if body.is_some() {
        builder = builder.header(CONTENT_TYPE, "application/json");
    }
    let payload = body.map_or_else(Body::empty, |json| Body::from(json.to_string()));
    let response = router()
        .with_state(state.clone())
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

/// The JSON body of a successful unauthenticated `GET path`.
async fn get_ok(state: &AppState, path: &str) -> Value {
    let (status, body) = send(state, Method::GET, path, None, None).await;
    assert_eq!(status, StatusCode::OK, "GET {path} answers: {body}");
    body
}

/// An access token of `user_id`, as its string and row id.
async fn issue_token(pool: &PgPool, user_id: Uuid) -> (String, Uuid) {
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
            user_id: Some(user_id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    (token.token, token.id)
}

/// A user named `nickname` with a Matrix identity, a device and a token.
async fn signed(pool: &PgPool, state: &AppState, nickname: &str) -> Signed {
    let user = local_user(pool, nickname).await;
    let (token, token_id) = issue_token(pool, user.id).await;
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token_id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        user,
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
        bearer: format!("Bearer {token}"),
    }
}

/// Asserts a status and, for an error, its `errcode`.
fn assert_error(result: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(result.0, status, "status of {}", result.1);
    assert_eq!(result.1["errcode"], errcode, "errcode of {}", result.1);
}

/// The stored row of `user_id`.
async fn stored(pool: &PgPool, user_id: Uuid) -> User {
    user::get_by_id(pool, user_id)
        .await
        .expect("read")
        .expect("the row exists")
}

#[tokio::test]
async fn a_profile_without_an_avatar_falls_back_to_the_localpart() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_prof_plain").await;

    let path = format!("/v3/profile/{}", who.user_id);
    let whole = get_ok(&state, &path).await;
    assert_eq!(
        whole,
        json!({"displayname": "matrix_prof_plain"}),
        "profile"
    );

    let name = get_ok(&state, &format!("{path}/displayname")).await;
    assert_eq!(name, json!({"displayname": "matrix_prof_plain"}), "name");

    let avatar = get_ok(&state, &format!("{path}/avatar_url")).await;
    assert_eq!(avatar, json!({}), "no avatar is an empty object");
}

#[tokio::test]
async fn a_profile_with_an_avatar_and_a_name_serves_both() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_prof_full").await;
    let named = user::update_display_name(db.pool(), &who.user, "Full Profile")
        .await
        .expect("rename")
        .expect("the row exists");
    assert_eq!(named.name, "Full Profile", "renamed");
    matrix_profile::set_avatar_mxc(db.pool(), who.user.id, "mxc://test.example/abc123")
        .await
        .expect("avatar");

    let path = format!("/v3/profile/{}", who.user_id);
    let whole = get_ok(&state, &path).await;
    assert_eq!(
        whole,
        json!({"displayname": "Full Profile", "avatar_url": "mxc://test.example/abc123"}),
        "profile"
    );

    let avatar = get_ok(&state, &format!("{path}/avatar_url")).await;
    assert_eq!(
        avatar,
        json!({"avatar_url": "mxc://test.example/abc123"}),
        "avatar"
    );
}

#[tokio::test]
async fn unknown_foreign_and_malformed_users_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let server = state.config.matrix.server_name.clone();

    for path in [
        format!("/v3/profile/@nobody:{server}"),
        format!("/v3/profile/@nobody:{server}/displayname"),
        format!("/v3/profile/@nobody:{server}/avatar_url"),
        "/v3/profile/@someone:elsewhere.example".to_owned(),
        "/v3/profile/@someone:elsewhere.example/displayname".to_owned(),
        "/v3/profile/@someone:elsewhere.example/avatar_url".to_owned(),
    ] {
        let result = send(&state, Method::GET, &path, None, None).await;
        assert_error(&result, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    }

    let result = send(&state, Method::GET, "/v3/profile/not-a-user-id", None, None).await;
    assert_error(&result, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
}

#[tokio::test]
async fn a_deactivated_account_has_no_profile() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_prof_gone").await;
    sqlx::query("UPDATE matrix_accounts SET deactivated_at = now() WHERE user_id = $1")
        .bind(who.user.id)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("deactivate");

    let path = format!("/v3/profile/{}", who.user_id);
    let result = send(&state, Method::GET, &path, None, None).await;
    assert_error(&result, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

#[tokio::test]
async fn setting_the_displayname_updates_the_account() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_prof_name").await;
    let path = format!("/v3/profile/{}/displayname", who.user_id);

    let body = json!({"displayname": "  <b>Nova</b> Star "});
    let put = send(&state, Method::PUT, &path, Some(&who.bearer), Some(&body)).await;
    assert_eq!(put, (StatusCode::OK, json!({})), "the write is accepted");

    assert_eq!(
        stored(db.pool(), who.user.id).await.name,
        "Nova Star",
        "users.name"
    );
    let read_back = get_ok(&state, &path).await;
    assert_eq!(read_back, json!({"displayname": "Nova Star"}), "read back");
}

#[tokio::test]
async fn a_too_long_displayname_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state_with(db.pool(), |config| config.max_display_name_chars = 5);
    let who = signed(db.pool(), &state, "matrix_prof_long").await;
    let path = format!("/v3/profile/{}/displayname", who.user_id);

    let too_long = json!({"displayname": "abcdef"});
    let refused = send(
        &state,
        Method::PUT,
        &path,
        Some(&who.bearer),
        Some(&too_long),
    )
    .await;
    assert_error(&refused, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_eq!(stored(db.pool(), who.user.id).await.name, "", "unchanged");

    let at_limit = json!({"displayname": "abcde"});
    let allowed = send(
        &state,
        Method::PUT,
        &path,
        Some(&who.bearer),
        Some(&at_limit),
    )
    .await;
    assert_eq!(allowed.0, StatusCode::OK, "the limit itself is allowed");
}

#[tokio::test]
async fn a_displayname_body_without_the_field_is_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_prof_bad").await;
    let path = format!("/v3/profile/{}/displayname", who.user_id);

    let body = json!({"name": "x"});
    let result = send(&state, Method::PUT, &path, Some(&who.bearer), Some(&body)).await;
    assert_error(&result, StatusCode::BAD_REQUEST, "M_BAD_JSON");
}

#[tokio::test]
async fn setting_the_avatar_stores_the_mxc_uri() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_prof_avatar").await;
    let path = format!("/v3/profile/{}/avatar_url", who.user_id);

    for uri in ["mxc://test.example/first", "mxc://test.example/second"] {
        let body = json!({"avatar_url": uri});
        let put = send(&state, Method::PUT, &path, Some(&who.bearer), Some(&body)).await;
        assert_eq!(put, (StatusCode::OK, json!({})), "the write is accepted");
        let stored = matrix_profile::avatar_mxc(db.pool(), who.user.id)
            .await
            .expect("read");
        assert_eq!(stored.as_deref(), Some(uri), "matrix_profiles");
    }

    let read_back = get_ok(&state, &path).await;
    assert_eq!(
        read_back,
        json!({"avatar_url": "mxc://test.example/second"}),
        "read back"
    );
}

#[tokio::test]
async fn setting_an_avatar_of_this_server_updates_the_wiredbe_avatar() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let dir = tempfile::TempDir::new().expect("uploads directory");
    let path_buf = dir.path().to_path_buf();
    let state = app_state_with(db.pool(), |config| config.uploads_dir = path_buf);
    let who = signed(db.pool(), &state, "matrix_prof_adopt").await;
    let mut png = Vec::new();
    image::RgbaImage::from_pixel(2, 2, image::Rgba([1, 2, 3, 255]))
        .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
        .expect("the fixture encodes");
    let mxc = crate::matrix::media::store_upload(
        &state,
        &crate::matrix::media::NewUpload {
            owner: who.user.id,
            uploader: &who.user_id,
            filename: None,
            content_type: "image/png",
        },
        png.into(),
    )
    .await
    .expect("the upload is stored");

    let path = format!("/v3/profile/{}/avatar_url", who.user_id);
    let body = json!({ "avatar_url": mxc });
    let put = send(&state, Method::PUT, &path, Some(&who.bearer), Some(&body)).await;

    assert_eq!(put, (StatusCode::OK, json!({})), "the write is accepted");
    assert!(
        stored(db.pool(), who.user.id).await.avatar_url.is_some(),
        "the WiredBE avatar follows"
    );
    assert_eq!(
        get_ok(&state, &path).await,
        json!({ "avatar_url": mxc }),
        "Matrix serves the mxc that was set"
    );
}

#[tokio::test]
async fn another_users_profile_cannot_be_written() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), &state, "matrix_prof_alice").await;
    let bob = signed(db.pool(), &state, "matrix_prof_bob").await;

    let name = json!({"displayname": "Hijacked"});
    let name_path = format!("/v3/profile/{}/displayname", bob.user_id);
    let name_result = send(
        &state,
        Method::PUT,
        &name_path,
        Some(&alice.bearer),
        Some(&name),
    )
    .await;
    assert_error(&name_result, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_eq!(
        stored(db.pool(), bob.user.id).await.name,
        "",
        "name untouched"
    );

    let avatar = json!({"avatar_url": "mxc://test.example/hijack"});
    let avatar_path = format!("/v3/profile/{}/avatar_url", bob.user_id);
    let avatar_result = send(
        &state,
        Method::PUT,
        &avatar_path,
        Some(&alice.bearer),
        Some(&avatar),
    )
    .await;
    assert_error(&avatar_result, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    let kept = matrix_profile::avatar_mxc(db.pool(), bob.user.id)
        .await
        .expect("read");
    assert_eq!(kept, None, "avatar untouched");
}

#[tokio::test]
async fn any_avatar_string_up_to_1000_characters_is_kept() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_prof_mxc").await;
    let path = format!("/v3/profile/{}/avatar_url", who.user_id);

    let longest = "a".repeat(1000);
    for value in [
        "LemurLover",
        "https://test.example/avatar.png",
        "mxc://test.example/a/b",
        longest.as_str(),
    ] {
        let body = json!({"avatar_url": value});
        let put = send(&state, Method::PUT, &path, Some(&who.bearer), Some(&body)).await;
        assert_eq!(put, (StatusCode::OK, json!({})), "{value} is accepted");
        let kept = matrix_profile::avatar_mxc(db.pool(), who.user.id)
            .await
            .expect("read");
        assert_eq!(kept.as_deref(), Some(value), "{value} is stored");
        assert_eq!(get_ok(&state, &path).await, body, "{value} reads back");
    }

    let too_long = json!({"avatar_url": "a".repeat(1001)});
    let refused = send(
        &state,
        Method::PUT,
        &path,
        Some(&who.bearer),
        Some(&too_long),
    )
    .await;
    assert_error(&refused, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    let kept = matrix_profile::avatar_mxc(db.pool(), who.user.id)
        .await
        .expect("read");
    assert_eq!(
        kept.as_deref(),
        Some(longest.as_str()),
        "the old value stays"
    );

    let clear = json!({"avatar_url": ""});
    let cleared = send(&state, Method::PUT, &path, Some(&who.bearer), Some(&clear)).await;
    assert_eq!(
        cleared,
        (StatusCode::OK, json!({})),
        "the empty string clears"
    );
    let after_clear = matrix_profile::avatar_mxc(db.pool(), who.user.id)
        .await
        .expect("read");
    assert_eq!(after_clear, None, "no avatar");
    assert_eq!(get_ok(&state, &path).await, json!({}), "reads back empty");
}

#[tokio::test]
async fn writes_need_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_prof_anon").await;

    let body = json!({"displayname": "Anon"});
    let path = format!("/v3/profile/{}/displayname", who.user_id);
    let result = send(&state, Method::PUT, &path, None, Some(&body)).await;
    assert_error(&result, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}

#[tokio::test]
async fn custom_profile_fields_are_not_kept() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), &state, "matrix_prof_custom").await;
    let path = format!("/v3/profile/{}/m.tz", who.user_id);

    let read = send(&state, Method::GET, &path, None, None).await;
    assert_error(&read, StatusCode::NOT_FOUND, "M_NOT_FOUND");

    let body = json!({"m.tz": "Europe/London"});
    let write = send(&state, Method::PUT, &path, Some(&who.bearer), Some(&body)).await;
    assert_error(&write, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}
