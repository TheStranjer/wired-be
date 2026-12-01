//! Tests of the URL preview endpoints, through the whole Matrix router.
//!
//! The pages come from a mini HTTP server on loopback; the test config
//! lets the fetch client reach it (see [`Config::for_tests`]).

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{
    Router,
    extract::State,
    http::{HeaderName, StatusCode, header},
    routing::get as route_get,
};
use serde_json::json;
use sqlx::PgPool;
use tokio::net::TcpListener;
use url::form_urlencoded;

use crate::{
    matrix::media::{
        test_rig::png,
        tests::{Answer, get, send, signed_in, state_with},
    },
    models::matrix_media,
    state::AppState,
};

/// An Open Graph page whose image is the relative `/img.png`.
const OG_PAGE: &str = r#"<html><head><title>Ignored Title</title>
    <meta property="og:title" content="Test Title">
    <meta property="og:description" content="Test Description">
    <meta property="og:image" content="/img.png">
    <meta property="og:site_name" content="Test Site">
    </head><body></body></html>"#;
/// A page with a `<title>` and a description meta tag and no Open Graph tags.
const PLAIN_PAGE: &str = r#"<html><head><title>Plain Title</title>
    <meta name="description" content="Plain Description">
    </head><body></body></html>"#;
/// A page whose image answers 404.
const BROKEN_IMAGE_PAGE: &str = r#"<html><head>
    <meta property="og:title" content="No Image">
    <meta property="og:image" content="/missing.png">
    </head><body></body></html>"#;
/// The width of the served image.
const WIDTH: u32 = 8;
/// The height of the served image.
const HEIGHT: u32 = 6;
/// The type of response header tuple the handlers answer with.
type Typed<B> = ([(HeaderName, &'static str); 1], B);

/// How often the mini server was asked for the page and the image.
#[derive(Debug, Default)]
struct Hits {
    /// Requests for `/page`.
    page: AtomicUsize,
    /// Requests for `/img.png`.
    image: AtomicUsize,
}

/// A running mini server.
struct Site {
    /// `http://127.0.0.1:port`.
    base: String,
    /// What it was asked for.
    hits: Arc<Hits>,
}

impl Site {
    /// The absolute URL of `path` on the server.
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    /// How many times `/page` was fetched.
    fn page_hits(&self) -> usize {
        self.hits.page.load(Ordering::SeqCst)
    }

    /// How many times `/img.png` was fetched.
    fn image_hits(&self) -> usize {
        self.hits.image.load(Ordering::SeqCst)
    }
}

/// Answers [`OG_PAGE`] as HTML and counts the request.
async fn page(State(hits): State<Arc<Hits>>) -> Typed<&'static str> {
    let _before = hits.page.fetch_add(1, Ordering::SeqCst);
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        OG_PAGE,
    )
}

/// Answers [`PLAIN_PAGE`] as HTML.
async fn plain() -> Typed<&'static str> {
    ([(header::CONTENT_TYPE, "text/html")], PLAIN_PAGE)
}

/// Answers [`BROKEN_IMAGE_PAGE`] as HTML.
async fn broken_image() -> Typed<&'static str> {
    ([(header::CONTENT_TYPE, "text/html")], BROKEN_IMAGE_PAGE)
}

/// Answers JSON, which is not a page to preview.
async fn json_page() -> Typed<&'static str> {
    ([(header::CONTENT_TYPE, "application/json")], r#"{"a":1}"#)
}

/// Answers a PNG of [`WIDTH`] by [`HEIGHT`] and counts the request.
async fn image(State(hits): State<Arc<Hits>>) -> Typed<Vec<u8>> {
    let _before = hits.image.fetch_add(1, Ordering::SeqCst);
    ([(header::CONTENT_TYPE, "image/png")], png(WIDTH, HEIGHT))
}

/// Answers 404.
async fn missing() -> StatusCode {
    StatusCode::NOT_FOUND
}

/// Starts the mini server on a free loopback port.
async fn spawn_site() -> Site {
    let hits = Arc::new(Hits::default());
    let app = Router::new()
        .route("/page", route_get(page))
        .route("/plain", route_get(plain))
        .route("/broken", route_get(broken_image))
        .route("/json", route_get(json_page))
        .route("/img.png", route_get(image))
        .route("/missing.png", route_get(missing))
        .with_state(Arc::clone(&hits));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("free loopback port");
    let base = format!("http://{}", listener.local_addr().expect("bound address"));
    let _server = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("test server stopped: {err}");
        }
    });
    Site { base, hits }
}

/// The preview request of `url` at `path`, with the extra query pairs.
fn preview_uri(path: &str, url: &str, extra: &[(&str, &str)]) -> String {
    let mut query = form_urlencoded::Serializer::new(String::new());
    let _url: &mut _ = query.append_pair("url", url);
    for (key, value) in extra {
        let _pair: &mut _ = query.append_pair(key, value);
    }
    format!("{path}?{}", query.finish())
}

/// The authenticated route.
const CLIENT_PATH: &str = "/_matrix/client/v1/media/preview_url";
/// The deprecated route.
const LEGACY_PATH: &str = "/_matrix/media/v3/preview_url";

/// Asserts `answer` has `status` and the Matrix `errcode`.
fn assert_error(answer: &Answer, status: StatusCode, errcode: &str) {
    assert_eq!(answer.status, status, "status: {}", answer.json());
    assert_eq!(answer.json()["errcode"], errcode, "errcode");
}

/// Asks for the preview of `url` on the authenticated route as `token`.
async fn preview(state: &AppState, token: &str, url: &str) -> Answer {
    send(state, get(&preview_uri(CLIENT_PATH, url, &[]), Some(token))).await
}

/// A page's Open Graph data comes back, with its image stored as media.
#[tokio::test]
async fn a_page_is_previewed_with_its_image_stored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "preview_basic").await;
    let site = spawn_site().await;

    let answer = preview(&state, &token, &site.url("/page")).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    let body = answer.json();
    assert_eq!(body["og:title"], "Test Title", "title");
    assert_eq!(body["og:description"], "Test Description", "description");
    assert_eq!(
        body["og:site_name"], "Test Site",
        "other og tags ride along"
    );
    assert_eq!(body["og:image:type"], "image/png", "image type");
    assert_eq!(body["og:image:width"], json!(WIDTH), "image width");
    assert_eq!(body["og:image:height"], json!(HEIGHT), "image height");
    let uri = body["og:image"].as_str().expect("og:image");
    let rest = uri.strip_prefix("mxc://").expect("an mxc URI");
    let (server, id) = rest.split_once('/').expect("server/id");
    assert_eq!(
        server, state.config.matrix.server_name,
        "this server's name"
    );
    let row = matrix_media::get(db.pool(), server, id)
        .await
        .expect("query")
        .expect("the image is in the content repository");
    assert_eq!(row.content_type, "image/png", "stored type");
    assert_eq!(
        body["matrix:image:size"],
        json!(row.size),
        "the size is the stored file's"
    );
    assert_eq!(site.image_hits(), 1, "the image was fetched once");
}

/// The deprecated route answers what the authenticated one does.
#[tokio::test]
async fn the_legacy_route_answers_too() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "preview_legacy").await;
    let site = spawn_site().await;

    let answer = send(
        &state,
        get(
            &preview_uri(LEGACY_PATH, &site.url("/page"), &[]),
            Some(&token),
        ),
    )
    .await;
    let unauthenticated = send(
        &state,
        get(&preview_uri(LEGACY_PATH, &site.url("/page"), &[]), None),
    )
    .await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    assert_eq!(answer.json()["og:title"], "Test Title", "title");
    assert!(
        answer.json()["og:image"]
            .as_str()
            .is_some_and(|uri| uri.starts_with("mxc://")),
        "the image is an mxc URI"
    );
    assert_error(
        &unauthenticated,
        StatusCode::UNAUTHORIZED,
        "M_MISSING_TOKEN",
    );
}

/// A page without Open Graph tags falls back to `<title>` and the description meta tag.
#[tokio::test]
async fn the_title_and_description_are_the_fallback() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "preview_plain").await;
    let site = spawn_site().await;

    let answer = preview(&state, &token, &site.url("/plain")).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    assert_eq!(
        answer.json(),
        json!({"og:title": "Plain Title", "og:description": "Plain Description"}),
        "no image keys without an image"
    );
}

/// A page that is not HTML answers an empty preview.
#[tokio::test]
async fn a_page_that_is_not_html_has_an_empty_preview() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "preview_json").await;
    let site = spawn_site().await;

    let answer = preview(&state, &token, &site.url("/json")).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    assert_eq!(answer.json(), json!({}), "an empty object");
}

/// An image that cannot be downloaded is left out; the rest of the preview stays.
#[tokio::test]
async fn a_broken_image_is_left_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "preview_broken").await;
    let site = spawn_site().await;

    let answer = preview(&state, &token, &site.url("/broken")).await;

    assert_eq!(answer.status, StatusCode::OK, "{}", answer.json());
    assert_eq!(answer.json(), json!({"og:title": "No Image"}), "no image");
}

/// A private address is refused while the SSRF guard is on.
#[tokio::test]
async fn a_private_address_is_refused_unless_allowed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (guarded, _guarded_dir) = state_with(db.pool(), |config| {
        config.fetch.http_allow_private_hosts = false;
    });
    let (open, _open_dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "preview_private").await;
    let site = spawn_site().await;

    let refused = preview(&guarded, &token, &site.url("/page")).await;
    let allowed = preview(&open, &token, &site.url("/page")).await;

    assert_error(&refused, StatusCode::BAD_GATEWAY, "M_UNKNOWN");
    assert_eq!(site.page_hits(), 1, "only the allowed request reached it");
    assert_eq!(allowed.status, StatusCode::OK, "{}", allowed.json());
}

/// With previews switched off the endpoint is 403 and the capability says so.
#[tokio::test]
async fn the_switch_turns_previews_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |config| {
        config.matrix.url_previews = false.into();
    });
    let token = signed_in(db.pool(), "preview_off").await;
    let site = spawn_site().await;

    let client = preview(&state, &token, &site.url("/page")).await;
    let legacy = send(
        &state,
        get(
            &preview_uri(LEGACY_PATH, &site.url("/page"), &[]),
            Some(&token),
        ),
    )
    .await;
    let capabilities = send(&state, get("/_matrix/client/v3/capabilities", Some(&token))).await;

    assert_error(&client, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_error(&legacy, StatusCode::FORBIDDEN, "M_FORBIDDEN");
    assert_eq!(site.page_hits(), 0, "nothing was fetched");
    assert_eq!(
        capabilities.json()["capabilities"]["m.preview_url"],
        json!({"enabled": false}),
        "the capability is off"
    );
}

/// A second request in the hour is answered from the cache, without fetching.
#[tokio::test]
async fn a_cached_preview_is_not_fetched_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "preview_cache").await;
    let site = spawn_site().await;
    let url = site.url("/page");

    let first = preview(&state, &token, &url).await;
    let second = preview(&state, &token, &url).await;
    let other_user = signed_in(db.pool(), "preview_cache_two").await;
    let third = preview(&state, &other_user, &url).await;

    assert_eq!(first.status, StatusCode::OK, "{}", first.json());
    assert_eq!(second.json(), first.json(), "the same answer");
    assert_eq!(third.json(), first.json(), "for another user too");
    assert_eq!(site.page_hits(), 1, "the page was fetched once");
    assert_eq!(site.image_hits(), 1, "the image was fetched once");
}

/// An old cache row is refetched, and `ts` picks the hour's cache.
#[tokio::test]
async fn a_stale_preview_or_another_hour_is_fetched_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "preview_stale").await;
    let site = spawn_site().await;
    let url = site.url("/page");
    let at = |ts: &str| preview_uri(CLIENT_PATH, &url, &[("ts", ts)]);

    let first = send(&state, get(&at("18000010"), Some(&token))).await;
    let same_hour = send(&state, get(&at("18000999"), Some(&token))).await;
    let hits_in_one_hour = site.page_hits();
    let later_hour = send(&state, get(&at("25200000"), Some(&token))).await;
    let hits_in_two_hours = site.page_hits();
    back_date(db.pool()).await;
    let after_expiry = send(&state, get(&at("18000010"), Some(&token))).await;

    assert_eq!(first.status, StatusCode::OK, "{}", first.json());
    assert_eq!(same_hour.status, StatusCode::OK, "{}", same_hour.json());
    assert_eq!(later_hour.status, StatusCode::OK, "{}", later_hour.json());
    assert_eq!(
        after_expiry.status,
        StatusCode::OK,
        "{}",
        after_expiry.json()
    );
    assert_eq!(hits_in_one_hour, 1, "one hour bucket is one fetch");
    assert_eq!(hits_in_two_hours, 2, "another bucket fetches again");
    assert_eq!(
        site.page_hits(),
        3,
        "a row over an hour old is fetched again"
    );
}

/// Makes every cached preview two hours old.
async fn back_date(pool: &PgPool) {
    sqlx::query("UPDATE matrix_url_preview SET fetched_at = now() - interval '2 hours'")
        .execute(pool)
        .await
        .map(drop)
        .expect("the previews are back-dated");
}

/// A bad request is 400: no `url`, a `url` that is not http(s), a `ts` that is not a number.
#[tokio::test]
async fn a_bad_request_is_a_400() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});
    let token = signed_in(db.pool(), "preview_bad").await;
    let site = spawn_site().await;

    let missing = send(&state, get(CLIENT_PATH, Some(&token))).await;
    let ftp = preview(&state, &token, "ftp://example.org/file").await;
    let bad_ts = send(
        &state,
        get(
            &preview_uri(CLIENT_PATH, &site.url("/page"), &[("ts", "soon")]),
            Some(&token),
        ),
    )
    .await;

    assert_error(&missing, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    assert_error(&ftp, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_error(&bad_ts, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    assert_eq!(site.page_hits(), 0, "nothing was fetched");
}

/// Without a token the endpoint is 401.
#[tokio::test]
async fn previews_need_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, _dir) = state_with(db.pool(), |_| {});

    let answer = send(
        &state,
        get(&preview_uri(CLIENT_PATH, "https://example.org/", &[]), None),
    )
    .await;

    assert_error(&answer, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}

/// The query reader takes the first `url` and `ts`, and buckets by the hour.
#[test]
fn the_query_is_read_into_a_bucket() {
    let now = chrono::DateTime::from_timestamp_millis(7_200_000 + 5).expect("a timestamp");

    let with_ts = super::PreviewQuery::parse(Some("url=https%3A%2F%2Fa.example%2F&ts=-1"), now)
        .expect("parses");
    let without_ts =
        super::PreviewQuery::parse(Some("url=https://a.example/"), now).expect("parses");

    assert_eq!(with_ts.url, "https://a.example/", "the url is decoded");
    assert_eq!(with_ts.ts_bucket, -1, "a negative ts rounds down");
    assert_eq!(without_ts.ts_bucket, 2, "now is the default ts");
}
