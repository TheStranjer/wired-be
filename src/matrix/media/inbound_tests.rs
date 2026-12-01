//! Tests of the federation media endpoints, which other servers fetch this server's media through.
//!
//! The requests are signed by a remote server whose key the key ring holds,
//! and go through the whole Matrix router.

use axum::{
    body::Body,
    http::{Request, StatusCode, header::AUTHORIZATION},
};
use tempfile::TempDir;

use super::{
    multipart::{self, Part},
    test_rig::{key_of, png, trust, with_matrix},
    tests::{Answer, send, signed_in, state_with, upload_ok},
};
use crate::{
    config::Config,
    matrix::{federation::auth::sign_request, signing_key::ServerSigningKey},
    state::AppState,
    test_db::{TestDb, test_db},
};

/// The server that fetches.
const REMOTE: &str = "remote.test";

/// A state with a local user's upload to fetch, and the remote server's key.
struct Rig {
    /// The state under test, federating.
    state: AppState,
    /// The key the remote server signs with.
    remote: ServerSigningKey,
    /// The access token of a local user.
    token: String,
    /// The database slot, held for the test.
    _db: TestDb,
    /// The uploads directory, held for the test.
    _dir: TempDir,
}

/// A rig for the user `nickname`, after `tweak` adjusted the config.
async fn rig_with<F>(nickname: &str, tweak: F) -> Rig
where
    F: FnOnce(&mut Config),
{
    let db = test_db().await.expect("test database slot");
    let (state, dir) = state_with(db.pool(), |config| {
        config.matrix.federation = true.into();
        tweak(config);
    });
    let state = with_matrix(state, db.pool());
    let remote = key_of(REMOTE, 3);
    trust(db.pool(), &remote).await;
    let token = signed_in(db.pool(), nickname).await;
    Rig {
        state,
        remote,
        token,
        _db: db,
        _dir: dir,
    }
}

/// A rig with the stock config.
async fn rig(nickname: &str) -> Rig {
    rig_with(nickname, |_| ()).await
}

/// A `GET` of `uri` with `authorization`, if any.
async fn fetch(state: &AppState, uri: &str, authorization: Option<String>) -> Answer {
    let mut builder = Request::get(uri);
    if let Some(value) = authorization {
        builder = builder.header(AUTHORIZATION, value);
    }
    send(state, builder.body(Body::empty()).expect("request")).await
}

/// A `GET` of `uri` signed by the remote server.
async fn signed_get(rig: &Rig, uri: &str) -> Answer {
    let own = &rig.state.config.matrix.server_name;
    let authorization =
        sign_request(&rig.remote, "GET", uri, own, None).expect("the request signs");
    fetch(&rig.state, uri, Some(authorization)).await
}

/// The parts of a multipart answer.
fn parts_of(answer: &Answer) -> Vec<Part<'_>> {
    assert!(
        answer
            .header("content-type")
            .starts_with("multipart/mixed; boundary="),
        "a multipart answer: {}",
        answer.header("content-type")
    );
    multipart::parse(answer.header("content-type"), &answer.body).expect("a well-formed body")
}

/// The `(width, height)` of the image in `bytes`.
fn dimensions(bytes: &[u8]) -> (u32, u32) {
    let decoded = image::load_from_memory(bytes).expect("the body is an image");
    (decoded.width(), decoded.height())
}

/// An error answer: its status and `errcode`.
fn failure(answer: &Answer) -> (StatusCode, String) {
    (
        answer.status,
        answer.json()["errcode"]
            .as_str()
            .unwrap_or_default()
            .to_owned(),
    )
}

/// A download answers `multipart/mixed`: `{}`, then the bytes with their type.
#[tokio::test]
async fn a_download_is_multipart_with_metadata_and_bytes() {
    let rig = rig("fed_download").await;
    let picture = png(40, 30);
    let (_server, id) = upload_ok(
        &rig.state,
        &rig.token,
        "?filename=cat.png",
        Some("image/png"),
        &picture,
    )
    .await;

    let answer = signed_get(&rig, &format!("/_matrix/federation/v1/media/download/{id}")).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    let parts = parts_of(&answer);
    assert_eq!(parts.len(), 2, "metadata and file");
    assert_eq!(
        parts[0].header("content-type"),
        Some("application/json"),
        "metadata type"
    );
    assert_eq!(parts[0].body, b"{}", "empty metadata");
    assert_eq!(
        parts[1].header("content-type"),
        Some("image/png"),
        "file type"
    );
    assert_eq!(parts[1].body, picture.as_slice(), "the stored bytes");
    assert_eq!(
        parts[1].header("content-disposition"),
        Some("inline; filename=\"cat.png\""),
        "the name"
    );
}

/// A file of any type is sent as it was stored, with its own type, never as octet-stream.
#[tokio::test]
async fn the_file_part_carries_the_stored_type() {
    let rig = rig("fed_type").await;
    let (_server, id) = upload_ok(&rig.state, &rig.token, "", Some("text/plain"), b"hello").await;

    let answer = signed_get(&rig, &format!("/_matrix/federation/v1/media/download/{id}")).await;

    let parts = parts_of(&answer);
    assert_eq!(parts.len(), 2, "two parts");
    assert_eq!(parts[1].header("content-type"), Some("text/plain"), "type");
    assert_eq!(
        parts[1].header("content-disposition"),
        None,
        "no name, no header"
    );
    assert_eq!(parts[1].body, b"hello", "bytes");
}

/// A thumbnail is multipart too, made at the size asked for.
#[tokio::test]
async fn a_thumbnail_is_multipart_at_the_requested_size() {
    let rig = rig("fed_thumb").await;
    let (_server, id) = upload_ok(
        &rig.state,
        &rig.token,
        "?filename=pic.png",
        Some("image/png"),
        &png(100, 100),
    )
    .await;
    let base = format!("/_matrix/federation/v1/media/thumbnail/{id}");

    let cropped = signed_get(&rig, &format!("{base}?width=32&height=32&method=crop")).await;
    let larger = signed_get(&rig, &format!("{base}?width=300&height=300")).await;

    assert_eq!(cropped.status, StatusCode::OK, "{}", cropped.json());
    let cropped_parts = parts_of(&cropped);
    assert_eq!(cropped_parts.len(), 2, "two parts");
    assert_eq!(cropped_parts[0].body, b"{}", "empty metadata");
    assert!(
        cropped_parts[1]
            .header("content-type")
            .is_some_and(|media_type| media_type.starts_with("image/")),
        "an image type"
    );
    assert_eq!(dimensions(cropped_parts[1].body), (32, 32), "a 32x32 crop");
    let larger_parts = parts_of(&larger);
    assert_eq!(larger_parts.len(), 2, "two parts");
    assert_eq!(
        larger_parts[1].body,
        png(100, 100).as_slice(),
        "the original when the request is larger"
    );
}

/// An unknown id, a thumbnail of a non-image and a missing size are errors in Matrix's shape.
#[tokio::test]
async fn unknown_files_and_bad_queries_are_refused() {
    let rig = rig("fed_errors").await;
    let (_text_server, text) =
        upload_ok(&rig.state, &rig.token, "", Some("text/plain"), b"hello").await;
    let (_image_server, image) =
        upload_ok(&rig.state, &rig.token, "", Some("image/png"), &png(8, 8)).await;
    let base = "/_matrix/federation/v1/media";

    let unknown = signed_get(&rig, &format!("{base}/download/nope")).await;
    let unknown_thumb =
        signed_get(&rig, &format!("{base}/thumbnail/nope?width=32&height=32")).await;
    let not_an_image =
        signed_get(&rig, &format!("{base}/thumbnail/{text}?width=32&height=32")).await;
    let no_size = signed_get(&rig, &format!("{base}/thumbnail/{image}")).await;
    let bad_method = signed_get(
        &rig,
        &format!("{base}/thumbnail/{image}?width=32&height=32&method=zoom"),
    )
    .await;

    let not_found = (StatusCode::NOT_FOUND, "M_NOT_FOUND".to_owned());
    assert_eq!(failure(&unknown), not_found, "unknown download");
    assert_eq!(failure(&unknown_thumb), not_found, "unknown thumbnail");
    assert_eq!(failure(&not_an_image), not_found, "thumbnail of text");
    assert_eq!(
        failure(&no_size),
        (StatusCode::BAD_REQUEST, "M_MISSING_PARAM".to_owned()),
        "no width or height"
    );
    assert_eq!(
        failure(&bad_method),
        (StatusCode::BAD_REQUEST, "M_INVALID_PARAM".to_owned()),
        "a method that is neither crop nor scale"
    );
}

/// Without a valid `X-Matrix` signature nothing is served.
#[tokio::test]
async fn unsigned_and_untrusted_requests_are_refused() {
    let rig = rig("fed_auth").await;
    let (_server, id) = upload_ok(&rig.state, &rig.token, "", Some("text/plain"), b"hello").await;
    let uri = format!("/_matrix/federation/v1/media/download/{id}");
    let own = rig.state.config.matrix.server_name.clone();
    let stranger = key_of("stranger.test", 4);
    let stranger_auth = sign_request(&stranger, "GET", &uri, &own, None).expect("signs");

    let unsigned = fetch(&rig.state, &uri, None).await;
    let unknown_key = fetch(&rig.state, &uri, Some(stranger_auth)).await;
    let client_token = fetch(&rig.state, &uri, Some(format!("Bearer {}", rig.token))).await;

    let unauthorized = (StatusCode::UNAUTHORIZED, "M_UNAUTHORIZED".to_owned());
    assert_eq!(failure(&unsigned), unauthorized, "no header");
    assert_eq!(
        failure(&unknown_key),
        unauthorized,
        "a key nobody vouches for"
    );
    assert_eq!(
        failure(&client_token),
        unauthorized,
        "a client token is no signature"
    );
}

/// With federation off the endpoints are 403 `M_FORBIDDEN`.
#[tokio::test]
async fn disabled_federation_serves_nothing() {
    let rig = rig_with("fed_off", |config| {
        config.matrix.federation = false.into();
    })
    .await;
    let (_server, id) = upload_ok(&rig.state, &rig.token, "", Some("text/plain"), b"hello").await;

    let answer = signed_get(&rig, &format!("/_matrix/federation/v1/media/download/{id}")).await;

    assert_eq!(
        failure(&answer),
        (StatusCode::FORBIDDEN, "M_FORBIDDEN".to_owned()),
        "forbidden"
    );
}

/// An image already inside the box is sent as it was uploaded, and a PNG thumbnail stays a PNG.
#[tokio::test]
async fn a_small_image_is_sent_as_it_is_and_a_png_thumbnail_is_a_png() {
    let rig = rig("fed_thumb_png").await;
    let small = png(16, 16);
    let (_small_server, small_id) = upload_ok(
        &rig.state,
        &rig.token,
        "?filename=small.png",
        Some("image/png"),
        &small,
    )
    .await;
    let (_big_server, big_id) = upload_ok(
        &rig.state,
        &rig.token,
        "?filename=big.png",
        Some("image/png"),
        &png(100, 100),
    )
    .await;

    let kept = signed_get(
        &rig,
        &format!(
            "/_matrix/federation/v1/media/thumbnail/{small_id}?width=32&height=32&method=scale"
        ),
    )
    .await;
    let made = signed_get(
        &rig,
        &format!("/_matrix/federation/v1/media/thumbnail/{big_id}?width=32&height=32&method=scale"),
    )
    .await;

    assert_eq!(kept.status, StatusCode::OK, "{}", kept.json());
    let kept_parts = parts_of(&kept);
    assert_eq!(kept_parts.len(), 2, "two parts");
    assert_eq!(
        kept_parts[1].header("content-type"),
        Some("image/png"),
        "type"
    );
    assert_eq!(kept_parts[1].body, small.as_slice(), "the original bytes");
    assert_eq!(made.status, StatusCode::OK, "{}", made.json());
    let made_parts = parts_of(&made);
    assert_eq!(made_parts.len(), 2, "two parts");
    assert_eq!(
        made_parts[1].header("content-type"),
        Some("image/png"),
        "type"
    );
    assert_eq!(dimensions(made_parts[1].body), (32, 32), "scaled to fit");
}
