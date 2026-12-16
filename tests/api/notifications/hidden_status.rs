//! A notification whose status the recipient cannot see is never listed:
//! the flat and grouped listings, the single read and the unread count
//! drop it before the page's limit, while a notification without a status
//! is untouched.

use axum::http::StatusCode;
use sqlx::PgPool;
use wired_be::models::{
    block,
    notification::Notification,
    status::{Status, Visibility},
    user::User,
};

use super::support::{
    BASE, NOT_FOUND, READ, V1, assert_listed, fixture, list, listed_ids, listed_keys, ungrouped,
    unread,
};
use crate::common;

/// A public post by `author`, who blocked `viewer` first, so the viewer's
/// status read answers 404, and a `mention` of `viewer` by `author` naming it.
///
/// The post carries no `status_mentions` link and replies to nothing, so rule
/// 2's addressed-to exception does not apply to it.
async fn blocked_mention(pool: &PgPool, viewer: &User, author: &User) -> (Status, Notification) {
    let _blocked = block::block(pool, BASE, author, viewer)
        .await
        .expect("the author blocks the viewer");
    let post = common::create_status(pool, author, "a silent mention", Visibility::Public).await;
    let note = common::create_notification(pool, viewer, author, "mention", Some(&post)).await;
    (post, note)
}

/// The status the notification names refuses its recipient, so the
/// notification is in no listing and its single read is the shared 404 —
/// the same answer the status itself gives.
#[tokio::test]
async fn a_notification_of_a_status_the_recipient_cannot_see_is_hidden() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (alice, token) = fixture(&pool, "alice", "read:notifications read:statuses").await;
    let xena = common::create_remote_user(&pool, "xena", "wired2.test").await;
    let (post, hidden) = blocked_mention(&pool, &alice, &xena).await;
    let app = common::test_app(pool);

    let status = common::TestRequest::get(&format!("/api/v1/statuses/{}", post.id))
        .bearer(&token)
        .send(&app)
        .await;
    common::assert_answer(&status, StatusCode::NOT_FOUND, "the status read");
    let flat = list(&app, &token, "").await;
    common::assert_answer(&flat, StatusCode::OK, "the flat listing");
    assert!(
        listed_ids(&flat).is_empty(),
        "the flat listing drops the notification"
    );
    assert!(
        !listed_keys(&app, &token)
            .await
            .contains(&ungrouped(&hidden)),
        "the grouped listing drops it too"
    );
    assert_eq!(unread(&app, &token).await, 0, "and it is not counted");
    let shown = common::TestRequest::get(&format!("{V1}/{}", hidden.id))
        .bearer(&token)
        .send(&app)
        .await;
    common::assert_answer(&shown, StatusCode::NOT_FOUND, "the single read");
    assert_eq!(
        shown.json_value()["error"],
        NOT_FOUND,
        "with the shared 404 body"
    );
}

/// The hidden rows are dropped before the limit: a page of two answers the
/// two newest *visible* notifications although hidden ones are newer, and
/// the cursor walk reaches the rest.
#[tokio::test]
async fn a_page_is_full_of_visible_notifications_when_more_exist() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (alice, token) = fixture(&pool, "alice", READ).await;
    let xena = common::create_remote_user(&pool, "xena", "wired2.test").await;
    let bob = common::create_local_user(&pool, "bob").await;
    let first = common::create_notification(&pool, &alice, &bob, "follow", None).await;
    let second = common::create_notification(&pool, &alice, &bob, "follow", None).await;
    let third = common::create_notification(&pool, &alice, &bob, "follow", None).await;
    let (_post, _newer_hidden) = blocked_mention(&pool, &alice, &xena).await;
    let (_other, _newest_hidden) = blocked_mention(&pool, &alice, &xena).await;
    let app = common::test_app(pool);

    let page = list(&app, &token, "?limit=2").await;
    common::assert_answer(&page, StatusCode::OK, "the first page");
    assert_listed(
        &page,
        &[&third, &second],
        "two visible rows, not a short page",
    );
    let rest = list(&app, &token, &format!("?limit=2&max_id={}", second.id)).await;
    assert_listed(&rest, &[&first], "the walk ends on the last visible row");
}

/// A notification whose status was deleted is absent, even if its row
/// outlived the delete.
#[tokio::test]
async fn a_notification_of_a_deleted_status_is_absent() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (alice, token) = fixture(&pool, "alice", READ).await;
    let bob = common::create_local_user(&pool, "bob").await;
    let post = common::create_status(&pool, &alice, "going away", Visibility::Public).await;
    let doomed = common::create_notification(&pool, &alice, &bob, "favourite", Some(&post)).await;
    let _tombstoned = sqlx::query("UPDATE statuses SET deleted_at = now() WHERE id = $1")
        .bind(post.id)
        .execute(&pool)
        .await
        .expect("the status is tombstoned");
    let app = common::test_app(pool);

    let flat = list(&app, &token, "").await;
    assert!(listed_ids(&flat).is_empty(), "the listing is empty");
    let shown = common::TestRequest::get(&format!("{V1}/{}", doomed.id))
        .bearer(&token)
        .send(&app)
        .await;
    common::assert_answer(&shown, StatusCode::NOT_FOUND, "the single read");
}

/// A notification with no status (a follow) is not subject to the check,
/// and a visible mention beside a hidden one still lists.
#[tokio::test]
async fn statusless_and_visible_notifications_still_list() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let (alice, token) = fixture(&pool, "alice", READ).await;
    let xena = common::create_remote_user(&pool, "xena", "wired2.test").await;
    let bob = common::create_local_user(&pool, "bob").await;
    let (_post, _hidden) = blocked_mention(&pool, &alice, &xena).await;
    let follow = common::create_notification(&pool, &alice, &xena, "follow", None).await;
    let post = common::create_status(&pool, &bob, "hello @alice", Visibility::Public).await;
    let mention = common::create_notification(&pool, &alice, &bob, "mention", Some(&post)).await;
    let app = common::test_app(pool);

    let flat = list(&app, &token, "").await;
    assert_listed(
        &flat,
        &[&mention, &follow],
        "the visible mention and the follow, newest first",
    );
}
