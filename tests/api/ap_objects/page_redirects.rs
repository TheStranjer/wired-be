//! The page asks on the post routes: `*/*`, `text/*` and a missing
//! `Accept` — what link-preview fetchers, link checkers and `HEAD` probes
//! send — get the same 302 to `{FRONTEND_BASE_URL}/notice/{uuid}` a
//! browser's `text/html` gets, on `/notice/{id}`, `/objects/{uuid}` and
//! `/users/{nickname}/statuses/{uuid}`, as Pleroma's `:accepts_html_json`
//! pipeline serves them its HTML page.

use axum::{Router, http::StatusCode};
use uuid::Uuid;
use wired_be::{config::Toggle, models::status::Visibility};

use super::{assert_notice_redirect, object_path};
use crate::common;

/// `GET`s `path` with `accept` as its `Accept`, or with no `Accept` at all
/// when `accept` is `None`.
async fn get_with(app: &Router, path: &str, accept: Option<&str>) -> common::TestResponse {
    let request = common::TestRequest::get(path);
    match accept {
        Some(value) => request.header("accept", value).send(app).await,
        None => request.send(app).await,
    }
}

/// A wildcard and an absent `Accept` are page asks on every post route: a
/// public local status, through its object id, its nickname-scoped path and
/// its notice URL, and an unknown uuid on `/notice`, each answer the 302 to
/// the post's frontend page.
#[tokio::test]
async fn wildcard_and_absent_accepts_get_the_post_page() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let note = common::create_status(&pool, &alice, "a shared link", Visibility::Public).await;
    let app = common::test_app(pool);
    let unknown = Uuid::now_v7();

    let routes = [
        (object_path(&note), note.id, "the object id"),
        (
            format!("/users/alice/statuses/{}", note.id),
            note.id,
            "the scoped path",
        ),
        (format!("/notice/{}", note.id), note.id, "the notice URL"),
        (format!("/notice/{unknown}"), unknown, "an unknown notice"),
    ];
    for (path, id, what) in &routes {
        for accept in [Some("*/*"), Some("image/webp,*/*"), Some("text/*"), None] {
            let response = get_with(&app, path, accept).await;
            assert_notice_redirect(&response, *id, &format!("{what} with Accept {accept:?}"));
        }
    }
}

/// The production regression: a `HEAD` probe of a post's notice URL (and
/// of its object id) with `Accept: */*` or none gets the same 302 as a
/// `GET`, not the 404.
#[tokio::test]
async fn a_head_probe_gets_the_post_page() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let note = common::create_status(&pool, &alice, "a probed link", Visibility::Public).await;
    let app = common::test_app(pool);

    let notice = common::TestRequest::head(&format!("/notice/{}", note.id))
        .header("accept", "*/*")
        .send(&app)
        .await;
    assert_notice_redirect(&notice, note.id, "a wildcard HEAD of the notice URL");

    let bare = common::TestRequest::head(&format!("/notice/{}", note.id))
        .send(&app)
        .await;
    assert_notice_redirect(&bare, note.id, "an Accept-less HEAD of the notice URL");

    let object = common::TestRequest::head(&object_path(&note))
        .header("accept", "*/*")
        .send(&app)
        .await;
    assert_notice_redirect(&object, note.id, "a wildcard HEAD of the object id");
}

/// With `AUTHORIZED_FETCH` on, an unsigned wildcard or Accept-less ask
/// still gets the 302 and no 401: the negotiation answers before the gate,
/// as it does for a browser's `text/html`.
#[tokio::test]
async fn wildcard_asks_skip_the_authorized_fetch_gate() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let mut config = common::test_config();
    config.fetch.authorized_fetch = Toggle::new(true);
    let alice = common::create_local_user(&pool, "alice").await;
    let note = common::create_status(&pool, &alice, "gated link", Visibility::Public).await;
    let app = common::test_app_with_config(pool, config);

    for path in [format!("/notice/{}", note.id), object_path(&note)] {
        for accept in [Some("*/*"), None] {
            let response = get_with(&app, &path, accept).await;
            assert_ne!(
                response.status,
                StatusCode::UNAUTHORIZED,
                "{path} with {accept:?}: no signature is demanded"
            );
            assert_notice_redirect(
                &response,
                note.id,
                &format!("{path} with {accept:?}, unsigned"),
            );
        }
    }
}
