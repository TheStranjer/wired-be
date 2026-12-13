//! `GET /api/v1/wired/timelines/connected`: the ranked page, its reasons, the
//! snapshot paging and the refusals.

#![cfg(test)]

use std::collections::BTreeSet;

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wired_be::{
    config::TEST_BASE_URL,
    models::{
        connected_show_less,
        favourite::favourite,
        follow::follow,
        status::{Status, Visibility},
        user::User,
    },
};

use crate::common;

/// The path under test.
const ROUTE: &str = "/api/v1/wired/timelines/connected";

/// A database, its app and alice with a token that reads.
#[derive(Debug)]
struct World {
    /// Keeps the database slot leased.
    _db: wired_be::test_db::TestDb,
    /// The pool of that slot.
    pool: PgPool,
    /// The app over the pool.
    app: Router,
    /// The viewer.
    alice: User,
    /// The viewer's token.
    token: String,
}

/// A fresh [`World`].
async fn world() -> World {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool.clone());
    World {
        _db: db,
        pool,
        app,
        alice,
        token,
    }
}

/// `count` public posts by `author`.
async fn posts(pool: &PgPool, author: &User, count: usize) -> Vec<Status> {
    let mut made = Vec::new();
    for number in 0..count {
        let text = format!("post {number}");
        made.push(common::create_status(pool, author, &text, Visibility::Public).await);
    }
    made
}

/// `GET` of `path` as `token`.
async fn fetch(app: &Router, path: &str, token: &str) -> common::TestResponse {
    common::TestRequest::get(path).bearer(token).send(app).await
}

/// The statuses of a page that answered 200.
fn statuses(response: &common::TestResponse) -> Vec<Value> {
    common::assert_answer(response, StatusCode::OK, "a page of the feed");
    response
        .json_value()
        .as_array()
        .expect("an array of statuses")
        .clone()
}

/// The ids of `page`, in its order.
fn ids(page: &[Value]) -> Vec<String> {
    page.iter()
        .filter_map(|status| status.get("id").and_then(Value::as_str))
        .map(ToOwned::to_owned)
        .collect()
}

/// The path and query of the `next` link, if the page has one.
fn next_path(response: &common::TestResponse) -> Option<String> {
    response.header("link").map(link_path)
}

/// The path and query inside `link`, which must be one `next` link.
fn link_path(link: &str) -> String {
    assert!(!link.contains("rel=\"prev\""), "never a prev: {link}");
    link.strip_prefix(&format!("<{TEST_BASE_URL}"))
        .and_then(|rest| rest.strip_suffix(">; rel=\"next\""))
        .expect("one next link on this instance")
        .to_owned()
}

/// Asserts `response` is `status` with `message` as its error.
fn assert_refused(response: &common::TestResponse, status: StatusCode, message: &str) {
    common::assert_answer(response, status, message);
    assert_eq!(
        response.json_value(),
        json!({"error": message}),
        "the error body"
    );
}

/// Stores the Connected mode `off`.
async fn turn_connected_off(pool: &PgPool) {
    let stored = sqlx::query(
        "INSERT INTO config_entries (group_name, key, value)
         VALUES (':wired', ':connected', '{\"mode\":\"off\"}')",
    )
    .execute(pool)
    .await
    .expect("the mode stores")
    .rows_affected();
    assert_eq!(stored, 1, "one entry");
}

/// Off mode empties the feed, a stored snapshot's pages included, with no link.
#[tokio::test]
async fn connected_timeline_answers_an_empty_list_in_off_mode() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let _made = posts(&world.pool, &bob, 3).await;
    let first_page = format!("{ROUTE}?limit=1");
    let ranked = fetch(&world.app, &first_page, &world.token).await;
    let second_page = next_path(&ranked).expect("the posts are ranked");

    turn_connected_off(&world.pool).await;

    for path in [ROUTE, &first_page, &second_page] {
        let response = fetch(&world.app, path, &world.token).await;
        assert!(statuses(&response).is_empty(), "{path}");
        assert_eq!(response.header("link"), None, "{path} has no link");
    }
}

/// Off mode does not open the feed to anonymous readers.
#[tokio::test]
async fn connected_timeline_still_needs_a_token_in_off_mode() {
    let world = world().await;
    turn_connected_off(&world.pool).await;

    let response = common::TestRequest::get(ROUTE).send(&world.app).await;

    common::assert_answer(&response, StatusCode::UNAUTHORIZED, "no token");
}

/// Opting out empties that user's feed only, and their likes still rank the post.
#[tokio::test]
async fn an_opted_out_user_gets_an_empty_feed_and_still_counts() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let carol = common::create_local_user(&world.pool, "carol").await;
    let carols_token = common::create_app_and_token(&world.pool, &carol, "read").await;
    let made = common::create_status(&world.pool, &bob, "from bob", Visibility::Public).await;
    sqlx::query("INSERT INTO connected_preferences (user_id, consent) VALUES ($1, 'off')")
        .bind(world.alice.id)
        .execute(&world.pool)
        .await
        .map(drop)
        .expect("alice opts out");

    let favourited = common::TestRequest::post(&format!("/api/v1/statuses/{}/favourite", made.id))
        .bearer(&world.token)
        .send(&world.app)
        .await;
    let own = fetch(&world.app, ROUTE, &world.token).await;
    let others = fetch(&world.app, ROUTE, &carols_token).await;

    common::assert_answer(&favourited, StatusCode::OK, "the favourite");
    assert!(statuses(&own).is_empty(), "nothing for alice");
    assert_eq!(own.header("link"), None, "and no link");
    assert_eq!(
        ids(&statuses(&others)),
        vec![made.id.to_string()],
        "carol's feed is still ranked"
    );
    let likes: i32 = sqlx::query_scalar("SELECT likes FROM post_rank_base WHERE status_id = $1")
        .bind(made.id)
        .fetch_one(&world.pool)
        .await
        .expect("the rank row reads");
    assert_eq!(likes, 1, "alice's like counts for everyone");
}

/// Stores `consent` as the choice of `user_id`.
async fn choose(pool: &PgPool, user_id: Uuid, consent: &str) {
    sqlx::query("INSERT INTO connected_preferences (user_id, consent) VALUES ($1, $2)")
        .bind(user_id)
        .bind(consent)
        .execute(pool)
        .await
        .map(drop)
        .expect("the choice stores");
}

/// A served row: the post, its feature count and its schema version.
type ServedRow = (Uuid, i32, i16);

/// Everything logged as served, by post id.
async fn served(pool: &PgPool) -> Vec<ServedRow> {
    sqlx::query_as(
        "SELECT status_id, cardinality(features), schema_version FROM connected_served
          ORDER BY status_id",
    )
    .fetch_all(pool)
    .await
    .expect("the served rows read")
}

/// A learning reader's page is logged once per post, however often it is read.
#[tokio::test]
async fn a_learning_readers_page_is_logged_once() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let _made = posts(&world.pool, &bob, 3).await;
    choose(&world.pool, world.alice.id, "learning").await;

    let first = fetch(&world.app, &format!("{ROUTE}?limit=2"), &world.token).await;
    let mut shown = ids(&statuses(&first));
    shown.sort();
    let logged = served(&world.pool).await;
    let again = fetch(&world.app, &format!("{ROUTE}?limit=2"), &world.token).await;

    let logged_ids: Vec<String> = logged.iter().map(|row| row.0.to_string()).collect();
    assert_eq!(shown.len(), 2, "one page of two");
    assert_eq!(logged_ids, shown, "the posts of that page only");
    assert!(
        logged.iter().all(|row| (row.1, row.2) == (10, 1)),
        "ten features of schema version 1: {logged:?}"
    );
    assert_eq!(statuses(&again).len(), 2, "the same page again");
    assert_eq!(served(&world.pool).await, logged, "adds nothing");
}

/// A post the learning reader can no longer see is not logged as served.
#[tokio::test]
async fn an_unrendered_post_is_not_logged() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let _made = posts(&world.pool, &bob, 2).await;
    let first = fetch(&world.app, &format!("{ROUTE}?limit=1"), &world.token).await;
    let path = next_path(&first).expect("a second page");
    choose(&world.pool, world.alice.id, "learning").await;
    sqlx::query("UPDATE statuses SET visibility = 'private'")
        .execute(&world.pool)
        .await
        .map(drop)
        .expect("the posts turn private");

    let second = fetch(&world.app, &path, &world.token).await;

    assert!(statuses(&second).is_empty(), "nothing is served");
    assert!(served(&world.pool).await.is_empty(), "and nothing logged");
}

/// Readers outside the learning tier are never logged.
#[tokio::test]
async fn other_readers_are_not_logged() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let _made = posts(&world.pool, &bob, 2).await;
    let carol = common::create_local_user(&world.pool, "carol").await;
    let carols_token = common::create_app_and_token(&world.pool, &carol, "read").await;
    choose(&world.pool, carol.id, "connected").await;

    let undecided = fetch(&world.app, ROUTE, &world.token).await;
    let connected = fetch(&world.app, ROUTE, &carols_token).await;

    assert_eq!(statuses(&undecided).len(), 2, "a reader without a row");
    assert_eq!(statuses(&connected).len(), 2, "a connected reader");
    assert!(served(&world.pool).await.is_empty(), "nothing is logged");
}

/// The followed author's engaged post leads and says it is followed.
#[tokio::test]
async fn the_first_page_is_ranked_and_carries_reasons() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let carol = common::create_local_user(&world.pool, "carol").await;
    follow(&world.pool, TEST_BASE_URL, &world.alice, &bob)
        .await
        .map(drop)
        .expect("alice follows bob");
    // Carol posts first, so ranked order differs from id order.
    let stranger =
        common::create_status(&world.pool, &carol, "from carol", Visibility::Public).await;
    let followed = common::create_status(&world.pool, &bob, "from bob", Visibility::Public).await;
    favourite(&world.pool, TEST_BASE_URL, carol.id, followed.id)
        .await
        .map(drop)
        .expect("carol favourites");

    let response = fetch(&world.app, ROUTE, &world.token).await;
    let page = statuses(&response);

    assert_eq!(
        ids(&page),
        vec![followed.id.to_string(), stranger.id.to_string()],
        "ranked order, not id order"
    );
    assert_eq!(
        page.first()
            .and_then(|status| status.pointer("/wired/connected/reasons/0")),
        Some(&json!({"kind": "followed"})),
        "the strongest reason first"
    );
    for status in &page {
        let reasons = status
            .pointer("/wired/connected/reasons")
            .and_then(Value::as_array)
            .expect("every status carries reasons");
        assert!(reasons.len() <= 3, "at most three reasons");
    }
    assert_eq!(next_path(&response), None, "nothing remains");
}

/// Following the links walks every post once.
#[tokio::test]
async fn pages_walk_the_snapshot_without_repeats() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let made = posts(&world.pool, &bob, 25).await;

    let first = fetch(&world.app, &format!("{ROUTE}?limit=10"), &world.token).await;
    let second_path = next_path(&first).expect("a second page");
    assert!(
        second_path.contains("&offset=10&limit=10"),
        "the next offset: {second_path}"
    );
    let second = fetch(&world.app, &second_path, &world.token).await;
    let third_path = next_path(&second).expect("a third page");
    let third = fetch(&world.app, &third_path, &world.token).await;

    assert_eq!(next_path(&third), None, "the third page is the last");
    let walked: Vec<String> = [&first, &second, &third]
        .into_iter()
        .flat_map(|response| ids(&statuses(response)))
        .collect();
    assert_eq!(walked.len(), 25, "every post once");
    let distinct: BTreeSet<String> = walked.into_iter().collect();
    let expected: BTreeSet<String> = made.iter().map(|status| status.id.to_string()).collect();
    assert_eq!(distinct, expected, "no repeats and no gaps");

    let past = third_path.replace("&offset=20&", "&offset=99&");
    let empty = fetch(&world.app, &past, &world.token).await;
    assert!(statuses(&empty).is_empty(), "an offset past the end");
    assert_eq!(next_path(&empty), None, "and no link");
}

/// `limit` is held between 1 and 40.
#[tokio::test]
async fn limit_is_clamped() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let _made = posts(&world.pool, &bob, 41).await;

    let large = fetch(&world.app, &format!("{ROUTE}?limit=100"), &world.token).await;
    assert_eq!(statuses(&large).len(), 40, "at most 40");
    let large_next = next_path(&large).expect("one post remains");
    assert!(large_next.ends_with("&limit=40"), "{large_next}");

    let small = fetch(&world.app, &format!("{ROUTE}?limit=0"), &world.token).await;
    assert_eq!(statuses(&small).len(), 1, "at least 1");

    let plain = fetch(&world.app, ROUTE, &world.token).await;
    assert_eq!(statuses(&plain).len(), 20, "20 by default");
}

/// Text that is no whole number is refused.
#[tokio::test]
async fn a_non_numeric_limit_is_422() {
    let world = world().await;

    let limit = fetch(&world.app, &format!("{ROUTE}?limit=ten"), &world.token).await;
    assert_refused(
        &limit,
        StatusCode::UNPROCESSABLE_ENTITY,
        "limit must be a whole number",
    );
    let offset = fetch(&world.app, &format!("{ROUTE}?offset=1.5"), &world.token).await;
    assert_refused(
        &offset,
        StatusCode::UNPROCESSABLE_ENTITY,
        "offset must be a whole number",
    );
}

/// A `page` that is no token is refused.
#[tokio::test]
async fn a_malformed_page_is_422() {
    let world = world().await;

    let response = fetch(&world.app, &format!("{ROUTE}?page=nope"), &world.token).await;

    assert_refused(
        &response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "page must be a snapshot token",
    );
}

/// A snapshot older than 15 minutes is gone.
#[tokio::test]
async fn an_expired_snapshot_is_410() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let _made = posts(&world.pool, &bob, 2).await;
    let first = fetch(&world.app, &format!("{ROUTE}?limit=1"), &world.token).await;
    let path = next_path(&first).expect("a second page");
    sqlx::query("UPDATE connected_snapshots SET created_at = now() - interval '16 minutes'")
        .execute(&world.pool)
        .await
        .map(drop)
        .expect("the snapshot back-dates");

    let response = fetch(&world.app, &path, &world.token).await;

    assert_refused(&response, StatusCode::GONE, "snapshot expired");
}

/// A token names only its owner's snapshot.
#[tokio::test]
async fn another_users_token_is_410() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let _made = posts(&world.pool, &bob, 2).await;
    let bobs_token = common::create_app_and_token(&world.pool, &bob, "read").await;
    let first = fetch(&world.app, &format!("{ROUTE}?limit=1"), &world.token).await;
    let path = next_path(&first).expect("a second page");

    let response = fetch(&world.app, &path, &bobs_token).await;

    assert_refused(&response, StatusCode::GONE, "snapshot expired");
}

/// A token nothing was stored under is gone too.
#[tokio::test]
async fn an_unknown_token_is_410() {
    let world = world().await;

    let path = format!("{ROUTE}?page={}", Uuid::now_v7());
    let response = fetch(&world.app, &path, &world.token).await;

    assert_refused(&response, StatusCode::GONE, "snapshot expired");
}

/// The feed needs a token.
#[tokio::test]
async fn no_token_is_401() {
    let world = world().await;

    let response = common::TestRequest::get(ROUTE).send(&world.app).await;

    common::assert_answer(&response, StatusCode::UNAUTHORIZED, "no token");
}

/// The token needs `read:statuses`.
#[tokio::test]
async fn a_token_without_read_statuses_is_403() {
    let world = world().await;
    let token = common::create_app_and_token(&world.pool, &world.alice, "read:accounts").await;

    let response = fetch(&world.app, ROUTE, &token).await;

    common::assert_answer(&response, StatusCode::FORBIDDEN, "the wrong scope");
}

/// A post the viewer asked to see less of stays out.
#[tokio::test]
async fn shown_less_posts_are_not_in_the_feed() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let kept = common::create_status(&world.pool, &bob, "keep", Visibility::Public).await;
    let hidden = common::create_status(&world.pool, &bob, "hide", Visibility::Public).await;
    connected_show_less::record(&world.pool, world.alice.id, &hidden)
        .await
        .expect("the show-less stores");

    let response = fetch(&world.app, ROUTE, &world.token).await;

    assert_eq!(
        ids(&statuses(&response)),
        vec![kept.id.to_string()],
        "only the other post"
    );
}

/// Visibility is checked when a page is rendered, not only when ranked.
#[tokio::test]
async fn posts_the_viewer_cannot_see_are_not_rendered() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let made = posts(&world.pool, &bob, 2).await;
    let first = fetch(&world.app, &format!("{ROUTE}?limit=1"), &world.token).await;
    let path = next_path(&first).expect("a second page");
    let shown = ids(&statuses(&first));
    let unread = made
        .iter()
        .find(|status| !shown.contains(&status.id.to_string()))
        .expect("the post of the second page");
    sqlx::query("UPDATE statuses SET visibility = 'private' WHERE id = $1")
        .bind(unread.id)
        .execute(&world.pool)
        .await
        .map(drop)
        .expect("the post turns private");

    let second = fetch(&world.app, &path, &world.token).await;

    assert!(statuses(&second).is_empty(), "the private post is skipped");
}

/// No other timeline carries the `wired` key.
#[tokio::test]
async fn other_timelines_render_no_wired_key() {
    let world = world().await;
    let _made = posts(&world.pool, &world.alice, 1).await;

    let response = fetch(&world.app, "/api/v1/timelines/home", &world.token).await;
    let page = statuses(&response);

    assert_eq!(page.len(), 1, "alice's own post");
    assert!(
        page.iter().all(|status| status.get("wired").is_none()),
        "no wired key outside Wired surfaces"
    );
}
