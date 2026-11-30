//! Tests of fetching and caching other servers' media, against a mock homeserver.
//!
//! Requests go through the whole Matrix router; the mock speaks plain HTTP on
//! loopback and its server name is `127.0.0.1:<port>`.

use std::sync::Arc;

use axum::http::StatusCode;
use tempfile::TempDir;

use crate::{
    config::Config,
    http_client::HttpClient,
    matrix::media::{
        test_rig::{FAKE_PNG, Mock, closed_server_name, ids, png, spawn_mock, with_matrix},
        tests::{Answer, get, send, signed_in, state_with},
    },
    models::matrix_remote_media,
    state::AppState,
    test_db::{TestDb, test_db},
};

/// A test state with a client, a mock homeserver and what holds them up.
struct Rig {
    /// The state under test, federating with the mock.
    state: AppState,
    /// The mock remote homeserver.
    mock: Arc<Mock>,
    /// The access token of a local user.
    token: String,
    /// The database slot, held for the test.
    db: TestDb,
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
    let token = signed_in(db.pool(), nickname).await;
    Rig {
        state,
        mock: spawn_mock().await,
        token,
        db,
        _dir: dir,
    }
}

/// A rig with the stock config.
async fn rig(nickname: &str) -> Rig {
    rig_with(nickname, |_| ()).await
}

/// The authenticated download of `mxc://{server}/{id}` by the rig's user.
async fn download(rig: &Rig, server: &str, id: &str) -> Answer {
    let uri = format!("/_matrix/client/v1/media/download/{server}/{id}");
    send(&rig.state, get(&uri, Some(&rig.token))).await
}

/// The thumbnail of `mxc://{server}/{id}` by the rig's user, with `query`.
async fn thumbnail(rig: &Rig, server: &str, id: &str, query: &str) -> Answer {
    let uri = format!("/_matrix/client/v1/media/thumbnail/{server}/{id}?{query}");
    send(&rig.state, get(&uri, Some(&rig.token))).await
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

/// The `(width, height)` of the image in `bytes`.
fn dimensions(bytes: &[u8]) -> (u32, u32) {
    let decoded = image::load_from_memory(bytes).expect("the body is an image");
    (decoded.width(), decoded.height())
}

/// A file of another server is fetched signed, cached, recorded and served with the safety headers.
#[tokio::test]
async fn a_remote_file_is_fetched_cached_and_served() {
    let rig = rig("remote_fetch").await;
    let server = rig.mock.name.clone();

    let first = download(&rig, &server, ids::PNG).await;

    assert_eq!(first.status, StatusCode::OK, "{}", first.json());
    assert_eq!(first.body.as_ref(), FAKE_PNG, "the remote bytes");
    assert_eq!(first.header("content-type"), "image/png", "type");
    assert_eq!(
        first.header("content-disposition"),
        "inline; filename=\"cat.png\"",
        "the name the remote server gave"
    );
    assert!(
        first
            .header("content-security-policy")
            .starts_with("sandbox"),
        "the sandbox policy"
    );
    assert_eq!(
        first.header("cross-origin-resource-policy"),
        "cross-origin",
        "embeddable"
    );
    let authorization = rig.mock.last_authorization().unwrap_or_default();
    let origin = format!(
        "X-Matrix origin=\"{}\"",
        rig.state.config.matrix.server_name
    );
    assert!(
        authorization.starts_with(&origin),
        "the request was signed: {authorization}"
    );
    let row = matrix_remote_media::get(db_pool(&rig), &server, ids::PNG)
        .await
        .expect("lookup")
        .expect("the copy is recorded");
    assert_eq!(row.content_type, "image/png", "recorded type");
    assert_eq!(row.filename.as_deref(), Some("cat.png"), "recorded name");
    assert_eq!(
        row.size,
        i64::try_from(FAKE_PNG.len()).expect("small"),
        "recorded size"
    );
    assert!(
        row.storage_key.starts_with("matrix-remote/"),
        "stored under the remote namespace: {}",
        row.storage_key
    );
    assert_eq!(
        rig.state
            .uploader
            .read(&row.storage_key)
            .await
            .expect("the cached bytes")
            .as_ref(),
        FAKE_PNG,
        "the bytes are in the uploader"
    );

    let second = download(&rig, &server, ids::PNG).await;
    let renamed_uri = format!(
        "/_matrix/client/v1/media/download/{server}/{}/mine.png",
        ids::PNG
    );
    let renamed = send(&rig.state, get(&renamed_uri, Some(&rig.token))).await;

    assert_eq!(second.body.as_ref(), FAKE_PNG, "served from the cache");
    assert_eq!(
        renamed.header("content-disposition"),
        "inline; filename=\"mine.png\"",
        "the name in the path wins"
    );
    assert_eq!(rig.mock.hit_count(), 1, "one federation request in all");
}

/// The pool of the rig's database slot.
fn db_pool(rig: &Rig) -> &sqlx::PgPool {
    rig.db.pool()
}

/// A hand-written `multipart/mixed` answer is read; an unsafe type is served as an attachment.
#[tokio::test]
async fn a_hand_written_multipart_answer_is_read() {
    let rig = rig("remote_raw").await;
    let server = rig.mock.name.clone();

    let answer = download(&rig, &server, ids::RAW).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    assert_eq!(answer.body.as_ref(), b"raw bytes", "the second part");
    assert_eq!(
        answer.header("content-type"),
        "application/octet-stream",
        "text/plain is not served as itself"
    );
    assert_eq!(
        answer.header("content-disposition"),
        "attachment; filename=\"raw.txt\"",
        "an attachment, named"
    );
    let row = matrix_remote_media::get(db_pool(&rig), &server, ids::RAW)
        .await
        .expect("lookup")
        .expect("recorded");
    assert_eq!(row.content_type, "text/plain", "cached as it was sent");
}

/// A `Location` part is followed with the plain HTTP client, and what it serves is cached.
#[tokio::test]
async fn a_location_part_is_followed() {
    let rig = rig("remote_redirect").await;
    let server = rig.mock.name.clone();

    let answer = download(&rig, &server, ids::REDIRECT).await;
    let again = download(&rig, &server, ids::REDIRECT).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    assert_eq!(
        answer.body.as_ref(),
        png(100, 100),
        "the bytes of the target"
    );
    assert_eq!(answer.header("content-type"), "image/png", "its type");
    assert_eq!(
        answer.header("content-disposition"),
        "inline; filename=\"cdn.png\"",
        "its name"
    );
    assert_eq!(again.body, answer.body, "served from the cache");
    assert_eq!(rig.mock.hit_count(), 1, "one federation request");
    assert_eq!(rig.mock.cdn_hit_count(), 1, "one request to the target");
}

/// A `Location` on a private address is refused by the SSRF guard and nothing is cached.
#[tokio::test]
async fn a_location_part_is_held_to_the_ssrf_rules() {
    let rig = rig("remote_ssrf").await;
    let server = rig.mock.name.clone();
    let guarded = AppState {
        http_client: HttpClient::new("Wired (https://wired.test)"),
        ..rig.state.clone()
    };

    let uri = format!(
        "/_matrix/client/v1/media/download/{server}/{}",
        ids::REDIRECT
    );
    let answer = send(&guarded, get(&uri, Some(&rig.token))).await;

    assert_eq!(
        failure(&answer),
        (StatusCode::BAD_GATEWAY, "M_UNKNOWN".to_owned()),
        "a bad gateway"
    );
    assert_eq!(rig.mock.cdn_hit_count(), 0, "the target was never asked");
    let row = matrix_remote_media::get(db_pool(&rig), &server, ids::REDIRECT)
        .await
        .expect("lookup");
    assert_eq!(row, None, "nothing was cached");
}

/// Requests for one file made together cost one federation request.
#[tokio::test]
async fn concurrent_requests_share_one_fetch() {
    let rig = rig("remote_flight").await;
    let server = rig.mock.name.clone();

    let (a, b, c, d) = tokio::join!(
        download(&rig, &server, ids::PIC),
        download(&rig, &server, ids::PIC),
        download(&rig, &server, ids::PIC),
        download(&rig, &server, ids::PIC),
    );

    for answer in [&a, &b, &c, &d] {
        assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
        assert_eq!(answer.body.as_ref(), png(100, 100), "the file");
    }
    assert_eq!(rig.mock.hit_count(), 1, "one fetch for all four");
}

/// A file over the upload limit is 502 `M_TOO_LARGE` and is not cached; one at the limit is.
#[tokio::test]
async fn a_file_over_the_limit_is_too_large() {
    let rig = rig_with("remote_big", |config| {
        config.upload_limits.max_file_bytes = 8;
    })
    .await;
    let server = rig.mock.name.clone();

    let over = download(&rig, &server, ids::NINE).await;
    let way_over = download(&rig, &server, ids::HUGE).await;
    let within = download(&rig, &server, ids::TEXT).await;

    let refused = (StatusCode::BAD_GATEWAY, "M_TOO_LARGE".to_owned());
    assert_eq!(failure(&over), refused, "9 bytes over a limit of 8");
    assert_eq!(failure(&way_over), refused, "past the transfer cap too");
    assert_eq!(within.status, StatusCode::OK, "5 bytes fit");
    let kept = matrix_remote_media::get(db_pool(&rig), &server, ids::NINE)
        .await
        .expect("lookup");
    assert_eq!(kept, None, "the big file was not cached");
}

/// A server that cannot be reached is 504 `M_UNKNOWN`.
#[tokio::test]
async fn an_unreachable_server_is_a_gateway_timeout() {
    let rig = rig("remote_down").await;
    let closed = closed_server_name().await;

    let answer = download(&rig, &closed, ids::PNG).await;

    assert_eq!(
        failure(&answer),
        (StatusCode::GATEWAY_TIMEOUT, "M_UNKNOWN".to_owned()),
        "504"
    );
    assert_eq!(rig.mock.hit_count(), 0, "the mock was not involved");
}

/// What the remote server answers decides what the client is told.
#[tokio::test]
async fn remote_answers_are_mapped_to_client_errors() {
    let rig = rig("remote_errors").await;
    let server = rig.mock.name.clone();

    let missing = download(&rig, &server, ids::MISSING).await;
    let boom = download(&rig, &server, ids::BOOM).await;
    let junk = download(&rig, &server, ids::JUNK).await;
    let one_part = download(&rig, &server, ids::ONE_PART).await;

    assert_eq!(
        failure(&missing),
        (StatusCode::NOT_FOUND, "M_NOT_FOUND".to_owned()),
        "the remote 404"
    );
    let unusable = (StatusCode::BAD_GATEWAY, "M_UNKNOWN".to_owned());
    assert_eq!(failure(&boom), unusable, "the remote 500");
    assert_eq!(failure(&junk), unusable, "not multipart");
    assert_eq!(failure(&one_part), unusable, "one part only");
}

/// An id that is not plain is 404 and never sent.
#[tokio::test]
async fn odd_ids_are_not_fetched() {
    let rig = rig("remote_odd").await;
    let server = rig.mock.name.clone();

    let dotted = download(&rig, &server, "not.plain").await;
    let long = download(&rig, &server, &"a".repeat(300)).await;

    let not_found = (StatusCode::NOT_FOUND, "M_NOT_FOUND".to_owned());
    assert_eq!(failure(&dotted), not_found, "an id with a dot");
    assert_eq!(failure(&long), not_found, "an id of 300 characters");
    assert_eq!(rig.mock.hit_count(), 0, "nothing sent");
}

/// With federation off another server's media is 404 and nothing is sent.
#[tokio::test]
async fn disabled_federation_does_not_fetch() {
    let rig = rig_with("remote_off", |config| {
        config.matrix.federation = false.into();
    })
    .await;
    let server = rig.mock.name.clone();

    let answer = download(&rig, &server, ids::PNG).await;

    assert_eq!(
        failure(&answer),
        (StatusCode::NOT_FOUND, "M_NOT_FOUND".to_owned()),
        "not found"
    );
    assert_eq!(rig.mock.hit_count(), 0, "nothing sent");
}

/// The legacy unauthenticated path never serves another server's media, cached or not.
#[tokio::test]
async fn the_legacy_path_refuses_remote_media() {
    let rig = rig("remote_legacy").await;
    let server = rig.mock.name.clone();
    let legacy = format!("/_matrix/media/v3/download/{server}/{}", ids::PNG);

    let before = send(&rig.state, get(&legacy, None)).await;
    let authed = download(&rig, &server, ids::PNG).await;
    let after = send(&rig.state, get(&legacy, None)).await;

    let not_found = (StatusCode::NOT_FOUND, "M_NOT_FOUND".to_owned());
    assert_eq!(failure(&before), not_found, "before it is cached");
    assert_eq!(
        authed.status,
        StatusCode::OK,
        "the authenticated path serves it"
    );
    assert_eq!(failure(&after), not_found, "after it is cached");
    assert_eq!(
        rig.mock.hit_count(),
        1,
        "only the authenticated request fetched"
    );
}

/// A client without a token gets 401 and causes no fetch.
#[tokio::test]
async fn remote_downloads_need_a_token() {
    let rig = rig("remote_auth").await;
    let uri = format!(
        "/_matrix/client/v1/media/download/{}/{}",
        rig.mock.name,
        ids::PNG
    );

    let answer = send(&rig.state, get(&uri, None)).await;

    assert_eq!(answer.status, StatusCode::UNAUTHORIZED, "401");
    assert_eq!(rig.mock.hit_count(), 0, "no fetch");
}

/// Thumbnails of remote images are made locally from the cached original.
#[tokio::test]
async fn remote_thumbnails_are_made_locally() {
    let rig = rig("remote_thumbs").await;
    let server = rig.mock.name.clone();

    let cropped = thumbnail(&rig, &server, ids::PIC, "width=32&height=32&method=crop").await;
    let scaled = thumbnail(&rig, &server, ids::PIC, "width=16&height=16&method=scale").await;
    let as_is = thumbnail(&rig, &server, ids::PIC, "width=300&height=300&method=scale").await;

    assert_eq!(cropped.status, StatusCode::OK, "{}", cropped.json());
    assert_eq!(dimensions(&cropped.body), (32, 32), "a 32x32 crop");
    assert_eq!(dimensions(&scaled.body), (16, 16), "a 16x16 scale");
    assert_eq!(
        as_is.body.as_ref(),
        png(100, 100),
        "the original when the request is larger"
    );
    assert!(
        cropped
            .header("content-security-policy")
            .starts_with("sandbox"),
        "the safety headers"
    );
    assert_eq!(rig.mock.hit_count(), 1, "the original was fetched once");
}

/// A remote file that is not an image, or not readable as one, has no thumbnail.
#[tokio::test]
async fn remote_files_that_are_not_images_have_no_thumbnail() {
    let rig = rig("remote_nothumb").await;
    let server = rig.mock.name.clone();

    let text = thumbnail(&rig, &server, ids::TEXT, "width=32&height=32").await;
    let broken = thumbnail(&rig, &server, ids::PNG, "width=32&height=32").await;
    let no_size = thumbnail(&rig, &server, ids::PIC, "").await;

    let not_found = (StatusCode::NOT_FOUND, "M_NOT_FOUND".to_owned());
    assert_eq!(failure(&text), not_found, "text");
    assert_eq!(failure(&broken), not_found, "an image no decoder reads");
    assert_eq!(
        failure(&no_size),
        (StatusCode::BAD_REQUEST, "M_MISSING_PARAM".to_owned()),
        "no width"
    );
    assert_eq!(rig.mock.hit_count(), 2, "the bad query fetched nothing");
}
