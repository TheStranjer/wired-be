//! Tests of the content repository, driven through the whole Matrix router.

use axum::{
    body::Body,
    http::{
        HeaderMap, Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE},
    },
};
use bytes::Bytes;
use http_body_util::BodyExt as _;
use serde_json::Value;
use sqlx::PgPool;
use tempfile::TempDir;
use tower::ServiceExt as _;
use uuid::Uuid;

use crate::{
    config::Config,
    models::{
        matrix_account, matrix_device, matrix_media,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// The first bytes of a PNG file, enough for `infer` to name it.
const PNG_BYTES: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR\0\0\0\x01\0\0\0\x01\x08\x06\0\0\0";

/// What a request answered: status, headers and body.
pub(super) struct Answer {
    /// The status line's code.
    pub(super) status: StatusCode,
    /// The response headers.
    pub(super) headers: HeaderMap,
    /// The response body.
    pub(super) body: Bytes,
}

impl Answer {
    /// The body parsed as JSON.
    pub(super) fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// A header's value as text, `""` when absent.
    pub(super) fn header(&self, name: &str) -> &str {
        self.headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default()
    }
}

/// A test state storing uploads in a throwaway directory, after `tweak` adjusted the config.
pub(super) fn state_with<F>(pool: &PgPool, tweak: F) -> (AppState, TempDir)
where
    F: FnOnce(&mut Config),
{
    let dir = TempDir::new().expect("uploads directory");
    let path = dir.path().to_path_buf();
    let state = app_state_with(pool, |config| {
        config.uploads_dir = path;
        tweak(config);
    });
    (state, dir)
}

/// Sends `request` through the Matrix router over `state`.
pub(super) async fn send(state: &AppState, request: Request<Body>) -> Answer {
    let response = crate::matrix::router(state)
        .with_state(state.clone())
        .oneshot(request)
        .await
        .expect("the router answers");
    let status = response.status();
    let headers = response.headers().clone();
    let body = response
        .into_body()
        .collect()
        .await
        .expect("body")
        .to_bytes();
    Answer {
        status,
        headers,
        body,
    }
}

/// A `GET` of `uri`, with a bearer token when `token` is given.
pub(super) fn get(uri: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::get(uri);
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::empty()).expect("request")
}

/// An upload of `body` to `uri` as `content_type`, authenticated with `token`.
pub(super) fn upload_request(
    uri: &str,
    token: Option<&str>,
    content_type: Option<&str>,
    body: &[u8],
) -> Request<Body> {
    let mut builder = Request::post(uri);
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    if let Some(content_type) = content_type {
        builder = builder.header(CONTENT_TYPE, content_type);
    }
    builder.body(Body::from(body.to_vec())).expect("request")
}

/// Issues an access token for `user_id`, returning its string and row id.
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

/// A Matrix-capable account named `nickname`; returns its access token.
pub(super) async fn signed_in(pool: &PgPool, nickname: &str) -> String {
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
    token
}

/// Uploads `body` and returns the `(server_name, media_id)` of the answered `mxc://` URI.
pub(super) async fn upload_ok(
    state: &AppState,
    token: &str,
    query: &str,
    content_type: Option<&str>,
    body: &[u8],
) -> (String, String) {
    let uri = format!("/_matrix/media/v3/upload{query}");
    let answer = send(state, upload_request(&uri, Some(token), content_type, body)).await;
    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    let value = answer.json();
    let content_uri = value["content_uri"].as_str().expect("content_uri");
    let rest = content_uri.strip_prefix("mxc://").expect("an mxc URI");
    let (server, id) = rest.split_once('/').expect("server/id");
    (server.to_owned(), id.to_owned())
}

/// An upload comes back through the authenticated download, byte for byte.
#[tokio::test]
async fn upload_and_download_round_trip() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "media_round").await;

    let (server, id) = upload_ok(
        &state,
        &token,
        "?filename=cat.png",
        Some("image/png"),
        PNG_BYTES,
    )
    .await;

    assert_eq!(
        server, state.config.matrix.server_name,
        "this server's name"
    );
    assert_eq!(id.len(), 24, "24 characters");
    assert!(
        id.chars().all(|c| c.is_ascii_alphanumeric()),
        "URL-safe characters: {id}"
    );
    let row = matrix_media::get(db.pool(), &server, &id)
        .await
        .expect("row")
        .expect("the upload is recorded");
    assert_eq!(row.content_type, "image/png", "stored type");
    assert_eq!(row.filename.as_deref(), Some("cat.png"), "stored filename");
    assert_eq!(
        row.size,
        i64::try_from(PNG_BYTES.len()).expect("small"),
        "size"
    );
    assert_eq!(
        row.uploader,
        format!("@media_round:{}", state.config.matrix.server_name),
        "uploader"
    );

    let uri = format!("/_matrix/client/v1/media/download/{server}/{id}");
    let answer = send(&state, get(&uri, Some(&token))).await;

    assert_eq!(answer.status, StatusCode::OK, "download");
    assert_eq!(answer.body.as_ref(), PNG_BYTES, "the same bytes");
    assert_eq!(answer.header(CONTENT_TYPE.as_str()), "image/png", "type");
    assert_eq!(
        answer.header(CONTENT_DISPOSITION.as_str()),
        "inline; filename=\"cat.png\"",
        "disposition"
    );
}

/// An upload without a bearer token is refused.
#[tokio::test]
async fn upload_needs_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});

    let answer = send(
        &state,
        upload_request(
            "/_matrix/media/v3/upload",
            None,
            Some("image/png"),
            PNG_BYTES,
        ),
    )
    .await;

    assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "status");
    assert_eq!(answer.json()["errcode"], "M_MISSING_TOKEN", "errcode");
}

/// A body over the configured limit is 413 `M_TOO_LARGE`; one at the limit is stored.
#[tokio::test]
async fn upload_over_the_limit_is_too_large() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |config| config.upload_limits.max_file_bytes = 8);
    let token = signed_in(db.pool(), "media_limit").await;

    let over = send(
        &state,
        upload_request(
            "/_matrix/media/v3/upload",
            Some(&token),
            Some("text/plain"),
            b"123456789",
        ),
    )
    .await;
    let mut declared = upload_request(
        "/_matrix/media/v3/upload",
        Some(&token),
        Some("text/plain"),
        b"12",
    );
    let _previous = declared
        .headers_mut()
        .insert(CONTENT_LENGTH, "9".parse().expect("value"));
    let declared = send(&state, declared).await;
    let at_limit = send(
        &state,
        upload_request(
            "/_matrix/media/v3/upload",
            Some(&token),
            Some("text/plain"),
            b"12345678",
        ),
    )
    .await;

    assert_eq!(over.status, StatusCode::PAYLOAD_TOO_LARGE, "streamed body");
    assert_eq!(over.json()["errcode"], "M_TOO_LARGE", "errcode");
    assert_eq!(
        declared.status,
        StatusCode::PAYLOAD_TOO_LARGE,
        "declared length"
    );
    assert_eq!(
        declared.json()["errcode"],
        "M_TOO_LARGE",
        "declared errcode"
    );
    assert_eq!(at_limit.status, StatusCode::OK, "exactly the limit");
}

/// An empty upload is a 400 `M_MISSING_PARAM`.
#[tokio::test]
async fn an_empty_upload_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "media_empty").await;

    let answer = send(
        &state,
        upload_request("/_matrix/media/v3/upload", Some(&token), None, b""),
    )
    .await;

    assert_eq!(answer.status, StatusCode::BAD_REQUEST, "status");
    assert_eq!(answer.json()["errcode"], "M_MISSING_PARAM", "errcode");
}

/// Without a usable `Content-Type` the bytes are sniffed, and unknown bytes are octet-stream.
#[tokio::test]
async fn the_type_is_sniffed_when_the_client_sent_none() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "media_sniff").await;

    let (server, png_id) = upload_ok(&state, &token, "", None, PNG_BYTES).await;
    let (_, octet_id) = upload_ok(
        &state,
        &token,
        "",
        Some("application/octet-stream"),
        b"just bytes",
    )
    .await;

    let png = matrix_media::get(db.pool(), &server, &png_id)
        .await
        .expect("row");
    let octet = matrix_media::get(db.pool(), &server, &octet_id)
        .await
        .expect("row");
    assert_eq!(png.expect("png").content_type, "image/png", "sniffed");
    assert_eq!(
        octet.expect("octet").content_type,
        "application/octet-stream",
        "unknown bytes"
    );
}

/// `GET /media/config` answers the upload limit to an authenticated caller only.
#[tokio::test]
async fn config_reports_the_upload_limit() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |config| {
        config.upload_limits.max_file_bytes = 1234;
    });
    let token = signed_in(db.pool(), "media_config").await;

    let answer = send(&state, get("/_matrix/client/v1/media/config", Some(&token))).await;
    let anonymous = send(&state, get("/_matrix/client/v1/media/config", None)).await;

    assert_eq!(answer.status, StatusCode::OK, "status");
    assert_eq!(answer.json()["m.upload.size"], 1234, "the configured limit");
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED, "needs a token");
}

/// The authenticated download refuses a request without a token.
#[tokio::test]
async fn the_authenticated_download_needs_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "media_authed").await;
    let (server, id) = upload_ok(&state, &token, "", Some("image/png"), PNG_BYTES).await;

    let answer = send(
        &state,
        get(
            &format!("/_matrix/client/v1/media/download/{server}/{id}"),
            None,
        ),
    )
    .await;

    assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "status");
    assert_eq!(answer.json()["errcode"], "M_MISSING_TOKEN", "errcode");
}

/// The legacy download serves local media without authentication, with the same headers.
#[tokio::test]
async fn the_legacy_download_needs_no_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "media_legacy").await;
    let (server, id) = upload_ok(&state, &token, "", Some("image/png"), PNG_BYTES).await;

    let plain = send(
        &state,
        get(&format!("/_matrix/media/v3/download/{server}/{id}"), None),
    )
    .await;
    let named = send(
        &state,
        get(
            &format!("/_matrix/media/v3/download/{server}/{id}/me.png"),
            None,
        ),
    )
    .await;

    assert_eq!(plain.status, StatusCode::OK, "status");
    assert_eq!(plain.body.as_ref(), PNG_BYTES, "bytes");
    assert_eq!(
        plain.header(CONTENT_DISPOSITION.as_str()),
        "inline",
        "no name known"
    );
    assert_eq!(named.status, StatusCode::OK, "named status");
    assert_eq!(
        named.header(CONTENT_DISPOSITION.as_str()),
        "inline; filename=\"me.png\"",
        "the requested name"
    );
}

/// The headers differ by type: safe media is inline, everything else an opaque attachment.
#[tokio::test]
async fn download_headers_depend_on_the_type() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "media_types").await;

    for (content_type, served, disposition) in [
        ("image/png", "image/png", "inline"),
        ("video/mp4", "video/mp4", "inline"),
        ("audio/ogg", "audio/ogg", "inline"),
        ("text/html", "application/octet-stream", "attachment"),
        ("image/svg+xml", "application/octet-stream", "attachment"),
        ("application/json", "application/json", "attachment"),
        ("text/plain", "text/plain", "attachment"),
        ("img/png", "img/png", "attachment"),
    ] {
        let (server, id) = upload_ok(
            &state,
            &token,
            "?filename=f.bin",
            Some(content_type),
            b"<html>x</html>",
        )
        .await;
        let uri = format!("/_matrix/client/v1/media/download/{server}/{id}");

        let answer = send(&state, get(&uri, Some(&token))).await;

        assert_eq!(answer.status, StatusCode::OK, "{content_type}: status");
        assert_eq!(
            answer.header("content-type"),
            served,
            "{content_type}: type"
        );
        assert_eq!(
            answer.header("content-disposition"),
            format!("{disposition}; filename=\"f.bin\""),
            "{content_type}: disposition"
        );
        assert!(
            answer
                .header("content-security-policy")
                .starts_with("sandbox; default-src 'none';"),
            "{content_type}: sandboxed"
        );
        assert_eq!(
            answer.header("cross-origin-resource-policy"),
            "cross-origin",
            "{content_type}: cross-origin policy"
        );
    }
}

/// Another server's id, an unknown id and a bad name are all 404 `M_NOT_FOUND`.
#[tokio::test]
async fn remote_and_unknown_media_are_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "media_remote").await;
    let (_server, id) = upload_ok(&state, &token, "", Some("image/png"), PNG_BYTES).await;

    for (uri, auth) in [
        (
            format!("/_matrix/client/v1/media/download/remote.example/{id}"),
            Some(&token),
        ),
        (
            format!("/_matrix/media/v3/download/remote.example/{id}"),
            None,
        ),
        (
            "/_matrix/client/v1/media/download/test.example/nope".to_owned(),
            Some(&token),
        ),
        (
            "/_matrix/media/v3/download/test.example/nope".to_owned(),
            None,
        ),
    ] {
        let answer = send(&state, get(&uri, auth.map(String::as_str))).await;

        assert_eq!(answer.status, StatusCode::NOT_FOUND, "{uri}: status");
        assert_eq!(answer.json()["errcode"], "M_NOT_FOUND", "{uri}: errcode");
    }
}

/// The uploader's `Content-Type` comes back as it went in, with or without a file name.
#[tokio::test]
async fn the_declared_type_is_served_back() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "media_declared").await;

    for (content_type, query) in [
        ("img/png", ""),
        ("text/plain", ""),
        ("text/plain", "?filename=a.txt"),
    ] {
        let (server, id) = upload_ok(&state, &token, query, Some(content_type), b"hello").await;

        for uri in [
            format!("/_matrix/client/v1/media/download/{server}/{id}"),
            format!("/_matrix/media/v3/download/{server}/{id}"),
        ] {
            let answer = send(&state, get(&uri, Some(&token))).await;

            assert_eq!(answer.status, StatusCode::OK, "{uri}: status");
            assert_eq!(answer.header("content-type"), content_type, "{uri}: type");
            assert_eq!(answer.body.as_ref(), b"hello", "{uri}: bytes");
        }
    }
}
