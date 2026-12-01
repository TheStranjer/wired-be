//! Tests of the thumbnails, driven through the whole Matrix router and the job handler.

use std::io::Cursor;

use axum::http::StatusCode;
use image::{DynamicImage, Frame, ImageFormat, Rgba, RgbaImage, codecs::gif::GifEncoder};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{KIND_GENERATE, PRESETS, handle_generate, is_thumbnailable, parse_query, schedule};
use crate::{
    jobs::{AttemptInfo, JobError, QUEUE_MATRIX_BACKGROUND},
    matrix::media::tests::{Answer, get, send, signed_in, state_with, upload_ok},
    models::matrix_media_thumbnail::{self, MatrixMediaThumbnail},
    services::media_processing::{ResizeMethod, ResizeRequest},
    state::AppState,
};

/// A PNG of `width` x `height`, opaque, every pixel one color.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    DynamicImage::ImageRgba8(RgbaImage::from_pixel(
        width,
        height,
        Rgba([20, 120, 220, 255]),
    ))
    .write_to(Cursor::new(&mut out), ImageFormat::Png)
    .expect("the fixture encodes");
    out
}

/// A two-frame GIF of `width` x `height`.
fn gif(width: u32, height: u32) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut encoder = GifEncoder::new(&mut out);
        for shade in [30, 200] {
            let frame = RgbaImage::from_pixel(width, height, Rgba([shade, 90, 10, 255]));
            encoder
                .encode_frame(Frame::new(frame))
                .expect("the frame encodes");
        }
    }
    out
}

/// The `(width, height)` of the image in `bytes`.
fn dimensions(bytes: &[u8]) -> (u32, u32) {
    let decoded = image::load_from_memory(bytes).expect("the body is an image");
    (decoded.width(), decoded.height())
}

/// The thumbnail endpoint's URI for a file, with `query`.
fn thumbnail_uri(server: &str, id: &str, query: &str) -> String {
    format!("/_matrix/client/v1/media/thumbnail/{server}/{id}?{query}")
}

/// Runs the thumbnail job of a file, as the worker would.
async fn run_job(state: &AppState, server: &str, id: &str) -> Result<(), JobError> {
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 5,
    };
    handle_generate(
        state.clone(),
        attempt,
        json!({ "server_name": server, "media_id": id }),
    )
    .await
}

/// The stored thumbnails of a file as `(width, height, method)`, smallest first.
async fn stored_sizes(state: &AppState, server: &str, id: &str) -> Vec<(i32, i32, String)> {
    stored(state, server, id)
        .await
        .into_iter()
        .map(|row| (row.width, row.height, row.method))
        .collect()
}

/// The stored thumbnails of a file.
async fn stored(state: &AppState, server: &str, id: &str) -> Vec<MatrixMediaThumbnail> {
    matrix_media_thumbnail::list(&state.db, server, id)
        .await
        .expect("list")
}

/// Sets the recorded size of a file, to steer the choice between a GIF and its thumbnails.
async fn set_size(pool: &PgPool, id: &str, size: i64) {
    let changed = sqlx::query("UPDATE matrix_media SET size = $1 WHERE media_id = $2")
        .bind(size)
        .bind(id)
        .execute(pool)
        .await
        .expect("update")
        .rows_affected();
    assert_eq!(changed, 1, "the file is recorded");
}

/// Uploads `bytes` as `content_type` and returns where it is.
async fn upload(
    state: &AppState,
    token: &str,
    content_type: &str,
    bytes: &[u8],
) -> (String, String) {
    upload_ok(state, token, "?filename=pic", Some(content_type), bytes).await
}

/// A `GET` of `uri` by the holder of `token`.
async fn fetch(state: &AppState, token: &str, uri: &str) -> Answer {
    send(state, get(uri, Some(token))).await
}

/// A thumbnail request, answered 200 with the image's size and type.
async fn fetched(
    state: &AppState,
    token: &str,
    (server, id): &(String, String),
    query: &str,
) -> ((u32, u32), String) {
    let answer = fetch(state, token, &thumbnail_uri(server, id, query)).await;
    assert_eq!(answer.status, StatusCode::OK, "{query}: {}", answer.json());
    (
        dimensions(&answer.body),
        answer.header("content-type").to_owned(),
    )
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

/// The jobs on the queue as `(queue, kind, args)`.
async fn queued(pool: &PgPool) -> Vec<(String, String, Value)> {
    sqlx::query_as("SELECT queue, kind, args FROM jobs ORDER BY inserted_at")
        .fetch_all(pool)
        .await
        .expect("jobs")
}

/// An image upload queues one thumbnail job on `matrix_background`, other files none.
#[tokio::test]
async fn an_image_upload_queues_the_thumbnail_job() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_queue").await;

    let (server, id) = upload(&state, &token, "image/png", &png(40, 40)).await;
    let _text = upload(&state, &token, "text/plain", b"hello").await;
    let _svg = upload(&state, &token, "image/svg+xml", b"<svg/>").await;

    let jobs = queued(db.pool()).await;
    assert_eq!(
        jobs,
        [(
            QUEUE_MATRIX_BACKGROUND.to_owned(),
            KIND_GENERATE.to_owned(),
            json!({ "server_name": server, "media_id": id })
        )],
        "one job, for the image"
    );
}

/// Queueing a file twice leaves one job.
#[tokio::test]
async fn a_file_is_queued_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_dedupe").await;
    let (server, id) = upload(&state, &token, "image/png", &png(40, 40)).await;

    schedule(&state, &server, &id).await;

    assert_eq!(
        queued(db.pool()).await.len(),
        1,
        "the key holds the second out"
    );
}

/// The job makes the five spec sizes of an image larger than all of them.
#[tokio::test]
async fn the_job_makes_every_pregenerated_size() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_sizes").await;
    let (server, id) = upload(&state, &token, "image/png", &png(1000, 800)).await;

    run_job(&state, &server, &id).await.expect("the job runs");

    assert_eq!(
        stored_sizes(&state, &server, &id).await,
        [
            (32, 32, "crop".to_owned()),
            (96, 96, "crop".to_owned()),
            (300, 240, "scale".to_owned()),
            (600, 480, "scale".to_owned()),
            (750, 600, "scale".to_owned()),
        ],
        "32x32 and 96x96 crops, 320x240, 640x480 and 800x600 scales"
    );
    for row in stored(&state, &server, &id).await {
        let bytes = state
            .uploader
            .read(&row.storage_key)
            .await
            .expect("stored bytes");
        assert_eq!(
            dimensions(&bytes),
            (
                u32::try_from(row.width).expect("positive"),
                u32::try_from(row.height).expect("positive")
            ),
            "{}: the bytes have the recorded size",
            row.storage_key
        );
        assert_eq!(
            i64::try_from(bytes.len()).expect("small"),
            row.size,
            "{}: the recorded size",
            row.storage_key
        );
    }
}

/// The presets are the spec's five.
#[test]
fn the_presets_are_the_spec_sizes() {
    let sizes: Vec<(u32, u32, ResizeMethod)> = PRESETS
        .iter()
        .map(|request| (request.width, request.height, request.method))
        .collect();

    assert_eq!(
        sizes,
        [
            (32, 32, ResizeMethod::Crop),
            (96, 96, ResizeMethod::Crop),
            (320, 240, ResizeMethod::Scale),
            (640, 480, ResizeMethod::Scale),
            (800, 600, ResizeMethod::Scale),
        ],
        "the spec's list"
    );
}

/// An image smaller than a size gets no thumbnail of it, and a rerun adds nothing.
#[tokio::test]
async fn the_job_never_upscales_and_is_repeatable() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_small").await;
    let (server, id) = upload(&state, &token, "image/png", &png(700, 500)).await;

    run_job(&state, &server, &id).await.expect("the job runs");
    run_job(&state, &server, &id)
        .await
        .expect("a rerun is fine");

    assert_eq!(
        stored_sizes(&state, &server, &id).await,
        [
            (32, 32, "crop".to_owned()),
            (96, 96, "crop".to_owned()),
            (320, 229, "scale".to_owned()),
            (640, 457, "scale".to_owned()),
        ],
        "no 800x600: the image is smaller"
    );
}

/// A file the job cannot use is discarded or skipped, never retried for nothing.
#[tokio::test]
async fn the_job_discards_what_it_cannot_thumbnail() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_discard").await;
    let (server, broken) = upload(&state, &token, "image/png", b"not really a png").await;
    let (_server, text) = upload(&state, &token, "text/plain", b"hello").await;

    let missing = run_job(&state, &server, "nope").await;
    let undecodable = run_job(&state, &server, &broken).await;
    let not_an_image = run_job(&state, &server, &text).await;
    let bad_args = handle_generate(
        state.clone(),
        AttemptInfo {
            attempts: 1,
            max_attempts: 5,
        },
        json!({ "server_name": 3 }),
    )
    .await;

    assert!(matches!(missing, Err(JobError::Discard(_))), "{missing:?}");
    assert!(
        matches!(undecodable, Err(JobError::Discard(_))),
        "{undecodable:?}"
    );
    assert!(
        not_an_image.is_ok(),
        "a text file is skipped: {not_an_image:?}"
    );
    assert!(
        matches!(bad_args, Err(JobError::Discard(_))),
        "{bad_args:?}"
    );
    assert!(
        stored_sizes(&state, &server, &text).await.is_empty(),
        "no thumbnails of the text file"
    );
}

/// Crop answers with the smallest crop big enough, scale with the smallest scale.
#[tokio::test]
async fn crop_and_scale_pick_their_own_thumbnails() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_select").await;
    let file = upload(&state, &token, "image/png", &png(1000, 800)).await;
    run_job(&state, &file.0, &file.1)
        .await
        .expect("the job runs");

    for (query, expected) in [
        ("width=20&height=20&method=crop", (32, 32)),
        ("width=32&height=32&method=crop", (32, 32)),
        ("width=50&height=50&method=crop", (96, 96)),
        ("width=100&height=100&method=scale", (300, 240)),
        ("width=100&height=100", (300, 240)),
        ("width=330&height=250&method=scale", (600, 480)),
        ("width=640&height=480&method=scale", (600, 480)),
        ("width=700&height=500&method=scale", (750, 600)),
    ] {
        let (size, content_type) = fetched(&state, &token, &file, query).await;

        assert_eq!(size, expected, "{query}: the thumbnail's size");
        assert_eq!(content_type, "image/png", "{query}: the thumbnail's type");
    }
    assert_eq!(
        stored(&state, &file.0, &file.1).await.len(),
        PRESETS.len(),
        "everything was answered from the stored thumbnails"
    );
}

/// A thumbnail is served with a download's safety headers.
#[tokio::test]
async fn a_thumbnail_carries_the_download_headers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_headers").await;
    let (server, id) = upload(&state, &token, "image/png", &png(400, 400)).await;

    let uri = thumbnail_uri(&server, &id, "width=64&height=64&method=crop");
    let answer = fetch(&state, &token, &uri).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    assert_eq!(answer.header("content-type"), "image/png", "type");
    assert_eq!(answer.header("content-disposition"), "inline", "inline");
    assert!(
        answer
            .header("content-security-policy")
            .starts_with("sandbox; default-src 'none';"),
        "sandboxed"
    );
    assert_eq!(
        answer.header("cross-origin-resource-policy"),
        "cross-origin",
        "cross-origin policy"
    );
    assert_eq!(
        answer.header("x-content-type-options"),
        "nosniff",
        "nosniff"
    );
}

/// With no thumbnail yet, the size asked for is made once and kept.
#[tokio::test]
async fn a_missing_thumbnail_is_made_on_demand_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_demand").await;
    let file = upload(&state, &token, "image/png", &png(500, 300)).await;
    assert!(
        stored(&state, &file.0, &file.1).await.is_empty(),
        "none yet"
    );

    let (first, _) = fetched(&state, &token, &file, "width=64&height=64&method=crop").await;
    let after_first = stored(&state, &file.0, &file.1).await;
    let (second, _) = fetched(&state, &token, &file, "width=64&height=64&method=crop").await;
    let after_second = stored(&state, &file.0, &file.1).await;

    assert_eq!(first, (64, 64), "made to the size asked");
    assert_eq!(second, (64, 64), "served again");
    assert_eq!(after_first.len(), 1, "one thumbnail was stored");
    assert_eq!(after_first, after_second, "the second request made nothing");
}

/// A size no stored thumbnail reaches is made on demand, too.
#[tokio::test]
async fn a_larger_size_than_stored_is_made_on_demand() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_larger").await;
    let file = upload(&state, &token, "image/png", &png(1000, 800)).await;
    run_job(&state, &file.0, &file.1)
        .await
        .expect("the job runs");

    let (size, _type) = fetched(&state, &token, &file, "width=900&height=700&method=scale").await;

    assert_eq!(
        size,
        (875, 700),
        "fitted to the box, not one of the presets"
    );
    assert_eq!(
        stored(&state, &file.0, &file.1).await.len(),
        PRESETS.len() + 1,
        "and kept"
    );
}

/// An image smaller than the request is served as it is, and nothing is stored.
#[tokio::test]
async fn an_image_smaller_than_the_request_is_served_as_it_is() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_original").await;
    let original = png(20, 10);
    let file = upload(&state, &token, "image/png", &original).await;

    for query in ["width=32&height=32&method=crop", "width=320&height=240"] {
        let answer = fetch(&state, &token, &thumbnail_uri(&file.0, &file.1, query)).await;

        assert_eq!(answer.status, StatusCode::OK, "{query}: status");
        assert_eq!(
            answer.body.as_ref(),
            original.as_slice(),
            "{query}: the original"
        );
        assert_eq!(answer.header("content-type"), "image/png", "{query}: type");
    }
    assert!(
        stored(&state, &file.0, &file.1).await.is_empty(),
        "no thumbnail was made"
    );
}

/// Files that are not images, or are not here, are 404 `M_NOT_FOUND`.
#[tokio::test]
async fn a_non_image_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_refused").await;
    let text = upload(&state, &token, "text/plain", b"hello").await;
    let svg = upload(&state, &token, "image/svg+xml", b"<svg/>").await;
    let video = upload(&state, &token, "video/mp4", b"\0\0\0\x18ftypmp42").await;
    let image = upload(&state, &token, "image/png", &png(100, 100)).await;

    let mut uris: Vec<String> = [&text, &svg, &video]
        .into_iter()
        .map(|(server, id)| thumbnail_uri(server, id, "width=32&height=32"))
        .collect();
    uris.push(thumbnail_uri(&image.0, "nope", "width=32&height=32"));
    uris.push(thumbnail_uri(
        "remote.example",
        &image.1,
        "width=32&height=32",
    ));
    for uri in uris {
        let answer = fetch(&state, &token, &uri).await;

        assert_eq!(
            failure(&answer),
            (StatusCode::NOT_FOUND, "M_NOT_FOUND".to_owned()),
            "{uri}"
        );
    }
    assert!(
        stored(&state, &text.0, &text.1).await.is_empty(),
        "nothing was made of the text file"
    );
}

/// Bytes no decoder reads and images over the pixel limit are refused on demand.
#[tokio::test]
async fn images_that_cannot_be_thumbnailed_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |config| config.max_image_pixels = 10_000);
    let token = signed_in(db.pool(), "thumb_unreadable").await;
    let broken = upload(&state, &token, "image/png", b"not really a png").await;
    let huge = upload(&state, &token, "image/png", &png(200, 200)).await;

    let broken_uri = thumbnail_uri(&broken.0, &broken.1, "width=32&height=32");
    let huge_uri = thumbnail_uri(&huge.0, &huge.1, "width=32&height=32");
    let broken_answer = fetch(&state, &token, &broken_uri).await;
    let huge_answer = fetch(&state, &token, &huge_uri).await;

    assert_eq!(
        failure(&broken_answer),
        (StatusCode::NOT_FOUND, "M_NOT_FOUND".to_owned()),
        "unreadable"
    );
    assert_eq!(
        failure(&huge_answer),
        (StatusCode::PAYLOAD_TOO_LARGE, "M_TOO_LARGE".to_owned()),
        "over the pixel limit"
    );
}

/// `animated=true` on a GIF smaller than its largest thumbnail serves the GIF.
#[tokio::test]
async fn animated_serves_a_small_gif_as_it_is() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_gif").await;
    let animation = gif(400, 300);
    let file = upload(&state, &token, "image/gif", &animation).await;
    run_job(&state, &file.0, &file.1)
        .await
        .expect("the job runs");
    let uri = |query: &str| thumbnail_uri(&file.0, &file.1, query);

    set_size(db.pool(), &file.1, 1).await;
    let animated = fetch(&state, &token, &uri("width=100&height=100&animated=true")).await;
    let still = fetch(&state, &token, &uri("width=100&height=100&animated=false")).await;
    let default = fetch(&state, &token, &uri("width=100&height=100")).await;
    set_size(db.pool(), &file.1, 1_000_000_000).await;
    let big = fetch(&state, &token, &uri("width=100&height=100&animated=true")).await;

    assert_eq!(
        animated.status,
        StatusCode::OK,
        "animated: {}",
        animated.json()
    );
    assert_eq!(
        animated.body.as_ref(),
        animation.as_slice(),
        "the GIF itself"
    );
    assert_eq!(animated.header("content-type"), "image/gif", "GIF type");
    for (name, answer) in [
        ("animated=false", &still),
        ("default", &default),
        ("big", &big),
    ] {
        assert_eq!(answer.status, StatusCode::OK, "{name}: status");
        assert_eq!(
            answer.header("content-type"),
            "image/jpeg",
            "{name}: a still"
        );
        assert_eq!(
            dimensions(&answer.body),
            (320, 240),
            "{name}: the 320x240 scale"
        );
    }
}

/// `animated=true` only prefers the original for a GIF.
#[tokio::test]
async fn animated_does_not_serve_other_images_as_they_are() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_not_gif").await;
    let file = upload(&state, &token, "image/png", &png(400, 300)).await;
    run_job(&state, &file.0, &file.1)
        .await
        .expect("the job runs");
    set_size(db.pool(), &file.1, 1).await;

    let (size, content_type) =
        fetched(&state, &token, &file, "width=100&height=100&animated=true").await;

    assert_eq!(size, (320, 240), "a thumbnail");
    assert_eq!(
        content_type, "image/png",
        "a PNG thumbnail, not the original"
    );
}

/// A bad query is a 400, a missing token a 401.
#[tokio::test]
async fn a_bad_request_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "thumb_query").await;
    let (server, id) = upload(&state, &token, "image/png", &png(100, 100)).await;

    for (query, errcode) in [
        ("height=32", "M_MISSING_PARAM"),
        ("width=32", "M_MISSING_PARAM"),
        ("width=0&height=32", "M_INVALID_PARAM"),
        ("width=wide&height=32", "M_INVALID_PARAM"),
        ("width=-3&height=32", "M_INVALID_PARAM"),
        ("width=32&height=32&method=stretch", "M_INVALID_PARAM"),
        ("width=32&height=32&animated=maybe", "M_INVALID_PARAM"),
    ] {
        let answer = fetch(&state, &token, &thumbnail_uri(&server, &id, query)).await;

        assert_eq!(
            failure(&answer),
            (StatusCode::BAD_REQUEST, errcode.to_owned()),
            "{query}"
        );
    }
    let anonymous = send(
        &state,
        get(&thumbnail_uri(&server, &id, "width=32&height=32"), None),
    )
    .await;
    assert_eq!(
        failure(&anonymous),
        (StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN".to_owned()),
        "no token"
    );
}

/// The query's defaults and values.
#[test]
fn the_query_reads_its_parameters() {
    let plain = parse_query(Some("width=96&height=64")).expect("valid");
    let full = parse_query(Some(
        "height=5&width=7&method=crop&animated=true&timeout_ms=10",
    ))
    .expect("valid");

    assert_eq!(
        plain.request,
        ResizeRequest {
            width: 96,
            height: 64,
            method: ResizeMethod::Scale
        },
        "scale by default"
    );
    assert!(!plain.animated, "still by default");
    assert_eq!(
        full.request,
        ResizeRequest {
            width: 7,
            height: 5,
            method: ResizeMethod::Crop
        },
        "values and unknown parameters"
    );
    assert!(full.animated, "animated asked for");
    assert!(parse_query(None).is_err(), "no query has no size");
}

/// What can be thumbnailed.
#[test]
fn only_decodable_image_types_are_thumbnailable() {
    for yes in [
        "image/png",
        "IMAGE/JPEG",
        "image/gif; q=1",
        "image/webp",
        "image/jpg",
    ] {
        assert!(is_thumbnailable(yes), "{yes}");
    }
    for no in [
        "image/svg+xml",
        "text/plain",
        "video/mp4",
        "application/octet-stream",
        "",
    ] {
        assert!(!is_thumbnailable(no), "{no}");
    }
}
