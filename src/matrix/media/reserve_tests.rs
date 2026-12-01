//! Tests of asynchronous uploads, `GET /_matrix/media/v3/config` and the legacy thumbnail.
//!
//! Driven through the whole Matrix router.

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use sqlx::PgPool;

use super::{
    reserve::MAX_PENDING,
    test_rig::png,
    tests::{Answer, get, send, signed_in, state_with, upload_ok, upload_request},
};
use crate::state::AppState;

/// A `POST` to `/_matrix/media/v1/create` with `token`.
fn create_request(token: Option<&str>) -> Request<Body> {
    upload_request("/_matrix/media/v1/create", token, None, b"{}")
}

/// A `PUT` of `body` to the reserved `mxc://{server}/{id}` with `token`.
fn put_request(server: &str, id: &str, token: &str, query: &str, body: &[u8]) -> Request<Body> {
    Request::put(format!("/_matrix/media/v3/upload/{server}/{id}{query}"))
        .header(AUTHORIZATION, format!("Bearer {token}"))
        .header(CONTENT_TYPE, "text/plain")
        .body(Body::from(body.to_vec()))
        .expect("request")
}

/// Reserves an id as `token`, returning the `(server_name, media_id)` of the answered URI.
async fn reserve_ok(state: &AppState, token: &str) -> (String, String) {
    let answer = send(state, create_request(Some(token))).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    let value = answer.json();
    let uri = value["content_uri"].as_str().expect("content_uri");
    let rest = uri.strip_prefix("mxc://").expect("an mxc URI");
    let (server, id) = rest.split_once('/').expect("server/id");
    (server.to_owned(), id.to_owned())
}

/// Asserts `answer` has `status` and the Matrix `errcode`.
fn assert_error(answer: &Answer, status: StatusCode, errcode: &str) {
    assert_eq!(answer.status, status, "status: {}", answer.json());
    assert_eq!(answer.json()["errcode"], errcode, "errcode");
}

/// Makes the reservation of `id` lapse.
async fn expire(pool: &PgPool, id: &str) {
    sqlx::query(
        "UPDATE matrix_media_pending SET expires_at = now() - interval '1 hour' WHERE media_id = $1",
    )
    .bind(id)
    .execute(pool)
    .await
    .map(drop)
    .expect("the reservation is back-dated");
}

/// Reserve, upload, then download through the authenticated and the legacy route.
#[tokio::test]
async fn create_upload_download_round_trip() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "async_round").await;

    let created = send(&state, create_request(Some(&token))).await;
    let value = created.json();
    let expires = value["unused_expires_at"]
        .as_i64()
        .expect("unused_expires_at");
    let now = chrono::Utc::now().timestamp_millis();
    let uri = value["content_uri"]
        .as_str()
        .expect("content_uri")
        .to_owned();
    let (server, id) = uri
        .strip_prefix("mxc://")
        .and_then(|rest| rest.split_once('/'))
        .expect("server/id");
    let put = send(
        &state,
        put_request(server, id, &token, "?filename=hi.txt", b"hello"),
    )
    .await;
    let client = send(
        &state,
        get(
            &format!("/_matrix/client/v1/media/download/{server}/{id}"),
            Some(&token),
        ),
    )
    .await;
    let legacy = send(
        &state,
        get(&format!("/_matrix/media/v3/download/{server}/{id}"), None),
    )
    .await;

    assert_eq!(created.status, StatusCode::OK, "create");
    assert!(uri.starts_with("mxc://"), "an mxc URI: {uri}");
    assert!(
        (expires - now - 24 * 3_600_000).abs() < 60_000,
        "expires in 24 hours: {expires} vs {now}"
    );
    assert_eq!(put.status, StatusCode::OK, "{}", put.json());
    assert_eq!(put.json(), serde_json::json!({}), "an empty object");
    assert_eq!(client.status, StatusCode::OK, "client download");
    assert_eq!(client.body.as_ref(), b"hello", "client bytes");
    assert_eq!(client.header("content-type"), "text/plain", "type");
    assert_eq!(legacy.body.as_ref(), b"hello", "legacy bytes");
}

/// A reservation needs a token.
#[tokio::test]
async fn create_needs_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});

    let answer = send(&state, create_request(None)).await;

    assert_error(&answer, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}

/// A second upload to one id is 409 `M_CANNOT_OVERWRITE_MEDIA` and keeps the first bytes.
#[tokio::test]
async fn a_second_upload_is_a_conflict() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "async_twice").await;
    let (server, id) = reserve_ok(&state, &token).await;
    let first = send(&state, put_request(&server, &id, &token, "", b"first")).await;

    let second = send(&state, put_request(&server, &id, &token, "", b"second")).await;
    let download = send(
        &state,
        get(
            &format!("/_matrix/client/v1/media/download/{server}/{id}"),
            Some(&token),
        ),
    )
    .await;

    assert_eq!(first.status, StatusCode::OK, "first upload");
    assert_error(&second, StatusCode::CONFLICT, "M_CANNOT_OVERWRITE_MEDIA");
    assert_eq!(download.body.as_ref(), b"first", "the first bytes stay");
}

/// Another user's upload is 403 `M_FORBIDDEN`, before and after the owner's.
#[tokio::test]
async fn another_users_upload_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let owner = signed_in(db.pool(), "async_owner").await;
    let other = signed_in(db.pool(), "async_other").await;
    let (server, id) = reserve_ok(&state, &owner).await;

    let before = send(&state, put_request(&server, &id, &other, "", b"mine")).await;
    let uploaded = send(&state, put_request(&server, &id, &owner, "", b"owned")).await;
    let after = send(&state, put_request(&server, &id, &other, "", b"mine")).await;

    assert_error(&before, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_eq!(uploaded.status, StatusCode::OK, "the owner still uploads");
    assert_error(&after, StatusCode::FORBIDDEN, "M_FORBIDDEN");
}

/// An id nobody reserved, another server's id, and a lapsed reservation are 404.
#[tokio::test]
async fn unreserved_foreign_and_lapsed_ids_are_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "async_missing").await;
    let server = state.config.matrix.server_name.clone();
    let (_server, lapsed) = reserve_ok(&state, &token).await;
    expire(db.pool(), &lapsed).await;

    let unreserved = send(&state, put_request(&server, "nope", &token, "", b"x")).await;
    let foreign = send(&state, put_request("other.test", "abc", &token, "", b"x")).await;
    let expired = send(&state, put_request(&server, &lapsed, &token, "", b"x")).await;

    assert_error(&unreserved, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_error(&foreign, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_error(&expired, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// A refused body leaves the reservation usable.
#[tokio::test]
async fn an_empty_or_oversized_body_keeps_the_reservation() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |config| config.upload_limits.max_file_bytes = 4);
    let token = signed_in(db.pool(), "async_refused").await;
    let (server, id) = reserve_ok(&state, &token).await;

    let empty = send(&state, put_request(&server, &id, &token, "", b"")).await;
    let large = send(&state, put_request(&server, &id, &token, "", b"12345")).await;
    let fine = send(&state, put_request(&server, &id, &token, "", b"1234")).await;

    assert_error(&empty, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    assert_error(&large, StatusCode::PAYLOAD_TOO_LARGE, "M_TOO_LARGE");
    assert_eq!(fine.status, StatusCode::OK, "{}", fine.json());
}

/// A download before the upload is 504 `M_NOT_YET_UPLOADED`; a lapsed reservation is 404.
#[tokio::test]
async fn download_before_upload_is_not_yet_uploaded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "async_early").await;
    let (server, id) = reserve_ok(&state, &token).await;
    let uri = format!("/_matrix/client/v1/media/download/{server}/{id}");

    let early = send(&state, get(&uri, Some(&token))).await;
    let legacy = send(
        &state,
        get(&format!("/_matrix/media/v3/download/{server}/{id}"), None),
    )
    .await;
    expire(db.pool(), &id).await;
    let lapsed = send(&state, get(&uri, Some(&token))).await;

    assert_error(&early, StatusCode::GATEWAY_TIMEOUT, "M_NOT_YET_UPLOADED");
    assert_error(&legacy, StatusCode::GATEWAY_TIMEOUT, "M_NOT_YET_UPLOADED");
    assert_error(&lapsed, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// A user holds [`MAX_PENDING`] reservations; the next is 429 until one lapses or is used.
#[tokio::test]
async fn reservations_are_limited_per_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "async_limit").await;
    let other = signed_in(db.pool(), "async_limit_other").await;
    let mut ids = Vec::new();
    for _ in 0..MAX_PENDING {
        ids.push(reserve_ok(&state, &token).await);
    }

    let refused = send(&state, create_request(Some(&token))).await;
    let other_user = send(&state, create_request(Some(&other))).await;
    let (server, first) = ids.first().expect("a reservation").clone();
    let used = send(&state, put_request(&server, &first, &token, "", b"x")).await;
    let after_use = send(&state, create_request(Some(&token))).await;
    let blocked = send(&state, create_request(Some(&token))).await;
    for (_server, id) in &ids {
        expire(db.pool(), id).await;
    }
    let after_expiry = send(&state, create_request(Some(&token))).await;

    assert_error(&refused, StatusCode::TOO_MANY_REQUESTS, "M_LIMIT_EXCEEDED");
    assert!(
        refused.json()["retry_after_ms"].is_u64(),
        "a retry hint: {}",
        refused.json()
    );
    assert_eq!(
        other_user.status,
        StatusCode::OK,
        "another user is unaffected"
    );
    assert_eq!(used.status, StatusCode::OK, "an upload frees a slot");
    assert_eq!(after_use.status, StatusCode::OK, "the freed slot is usable");
    assert_error(&blocked, StatusCode::TOO_MANY_REQUESTS, "M_LIMIT_EXCEEDED");
    assert_eq!(
        after_expiry.status,
        StatusCode::OK,
        "lapsed ones do not count"
    );
}

/// `/_matrix/media/v3/config` answers what `/_matrix/client/v1/media/config` does, and needs a token.
#[tokio::test]
async fn v3_config_equals_v1_config() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |config| {
        config.upload_limits.max_file_bytes = 12_345;
    });
    let token = signed_in(db.pool(), "async_config").await;

    let v3 = send(&state, get("/_matrix/media/v3/config", Some(&token))).await;
    let v1 = send(&state, get("/_matrix/client/v1/media/config", Some(&token))).await;
    let anonymous = send(&state, get("/_matrix/media/v3/config", None)).await;

    assert_eq!(v3.status, StatusCode::OK, "v3");
    assert_eq!(v3.json(), v1.json(), "the same body");
    assert_eq!(v3.json()["m.upload.size"], 12_345, "the upload limit");
    assert_error(&anonymous, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}

/// The legacy thumbnail of a local PNG is a PNG of the asked size, with no token.
#[tokio::test]
async fn the_legacy_thumbnail_of_a_local_png() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "legacy_thumb").await;
    let (server, id) = upload_ok(&state, &token, "", Some("image/png"), &png(100, 100)).await;

    let thumb = send(
        &state,
        get(
            &format!("/_matrix/media/v3/thumbnail/{server}/{id}?width=32&height=32&method=crop"),
            None,
        ),
    )
    .await;
    let small = image::load_from_memory(&thumb.body).expect("an image");

    assert_eq!(thumb.status, StatusCode::OK, "{}", thumb.json());
    assert_eq!(thumb.header("content-type"), "image/png", "type");
    assert_eq!((small.width(), small.height()), (32, 32), "size");
}

/// The legacy thumbnail refuses bad queries, other servers' media and unknown ids.
#[tokio::test]
async fn the_legacy_thumbnail_refuses_what_it_cannot_serve() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "legacy_thumb_bad").await;
    let (server, id) = upload_ok(&state, &token, "", Some("image/png"), &png(10, 10)).await;

    let no_size = send(
        &state,
        get(&format!("/_matrix/media/v3/thumbnail/{server}/{id}"), None),
    )
    .await;
    let foreign = send(
        &state,
        get(
            &format!("/_matrix/media/v3/thumbnail/other.test/{id}?width=8&height=8"),
            None,
        ),
    )
    .await;
    let unknown = send(
        &state,
        get(
            &format!("/_matrix/media/v3/thumbnail/{server}/nope?width=8&height=8"),
            None,
        ),
    )
    .await;

    assert_error(&no_size, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    assert_error(&foreign, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    assert_error(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}
