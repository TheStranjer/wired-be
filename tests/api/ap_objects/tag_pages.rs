//! The page asks on `/tags/{name}`: the target of every hashtag link in
//! post HTML and of the featured `Hashtag` hrefs. A page ask gets the 302 to
//! `{FRONTEND_BASE_URL}/tags/{name}` with no database read; any other
//! `Accept` is the plain 404.

use axum::{Router, http::StatusCode};

use crate::common;

/// The frontend origin of [`common::test_config`] (it defaults to `BASE_URL`).
const FRONTEND: &str = "https://test.example";

/// `GET`s `path` with `accept` as its `Accept`, or with no `Accept` at all
/// when `accept` is `None`.
async fn get_with(app: &Router, path: &str, accept: Option<&str>) -> common::TestResponse {
    let request = common::TestRequest::get(path);
    match accept {
        Some(value) => request.header("accept", value).send(app).await,
        None => request.send(app).await,
    }
}

/// Asserts `response` is the 302 to `location` that varies on `Accept`.
fn assert_redirect(response: &common::TestResponse, location: &str, what: &str) {
    assert_eq!(response.status, StatusCode::FOUND, "{what}: a 302");
    assert_eq!(
        response.header("location"),
        Some(location),
        "{what}: to the frontend tag page"
    );
    assert_eq!(
        response.header("vary"),
        Some("Accept"),
        "{what}: the redirect varies on Accept"
    );
}

/// Every page ask on a tag is sent to the frontend's tag page, whether or
/// not the tag exists anywhere.
#[tokio::test]
async fn page_asks_on_a_tag_are_sent_to_the_frontend_tag_page() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());
    let expected = format!("{FRONTEND}/tags/fedlab");

    let accepts = [
        Some("text/html"),
        Some("*/*"),
        Some("text/*"),
        Some("text/html,application/xhtml+xml,*/*;q=0.8"),
        Some(""),
        None,
    ];
    for accept in accepts {
        let response = get_with(&app, "/tags/fedlab", accept).await;
        assert_redirect(&response, &expected, &format!("Accept {accept:?}"));
    }
}

/// A `HEAD` probe with `Accept: */*` gets the same 302 as a `GET`.
#[tokio::test]
async fn a_head_probe_on_a_tag_is_redirected() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());

    let response = common::TestRequest::head("/tags/fedlab")
        .header("accept", "*/*")
        .send(&app)
        .await;
    assert_redirect(
        &response,
        &format!("{FRONTEND}/tags/fedlab"),
        "a wildcard HEAD of a tag",
    );
}

/// A non-ASCII tag keeps its percent-encoding in the `Location`.
#[tokio::test]
async fn non_ascii_tags_are_percent_encoded_in_the_location() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());

    let response = get_with(&app, "/tags/%C3%A9t%C3%A9", Some("text/html")).await;
    assert_redirect(
        &response,
        &format!("{FRONTEND}/tags/%C3%A9t%C3%A9"),
        "a non-ASCII tag",
    );
}

/// An `Accept` that is not a page ask is the plain 404, with no `Location`.
#[tokio::test]
async fn other_accepts_on_a_tag_are_the_plain_404() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());

    for accept in [
        "application/json",
        "application/activity+json",
        "text/plain",
    ] {
        let response = get_with(&app, "/tags/fedlab", Some(accept)).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "Accept {accept}");
        assert_eq!(
            response.text(),
            r#"{"error":"Not found"}"#,
            "Accept {accept}: the plain 404 body"
        );
        assert_eq!(
            response.header("location"),
            None,
            "Accept {accept}: no redirect"
        );
    }
}
