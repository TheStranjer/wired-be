//! Which reads keep a discovery-only post: a signed-in lookup of the post
//! does, an anonymous one and the ranked listings do not.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use sqlx::PgPool;
use wired_be::{
    config::TEST_BASE_URL,
    jobs::connected_discovery_prune::prune_discovery,
    models::{
        post_rank,
        status::{self, NewStatus, Status},
    },
};

use crate::common;

/// The object id of the discovered post.
const URI: &str = "https://keep.example/objects/discovered";

/// A database holding one discovery-only post, its app and a viewer's token.
#[derive(Debug)]
struct World {
    /// Keeps the database slot leased.
    _db: wired_be::test_db::TestDb,
    /// The pool of that slot.
    pool: PgPool,
    /// The app over the pool.
    app: Router,
    /// The viewer's token.
    token: String,
    /// The discovered post.
    post: Status,
}

/// A remote public post nothing local touches, marked and trending.
async fn discovery_post(pool: &PgPool) -> Status {
    let bob = common::create_remote_user(pool, "bob", "keep.example").await;
    let new = NewStatus {
        uri: Some(URI.to_owned()),
        local: false,
        ..NewStatus::local(&bob, "discovered")
    };
    let row = status::insert(pool, TEST_BASE_URL, &new)
        .await
        .expect("the remote status inserts");
    let marked = status::mark_discovery_only(pool, row.id)
        .await
        .expect("the mark runs");
    assert!(marked, "an untouched remote post is a discovery");
    post_rank::refresh(pool, row.id)
        .await
        .expect("the rank row computes");
    let boosted = sqlx::query("UPDATE post_rank_base SET peer_boost = 0.8 WHERE status_id = $1")
        .bind(row.id)
        .execute(pool)
        .await
        .expect("the boost writes")
        .rows_affected();
    assert_eq!(boosted, 1, "one rank row is boosted");
    row
}

/// A fresh [`World`].
async fn world() -> World {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let post = discovery_post(&pool).await;
    let app = common::test_app(pool.clone());
    World {
        _db: db,
        pool,
        app,
        token,
        post,
    }
}

/// The stored discovery-only flag of the world's post.
async fn flagged(world: &World) -> bool {
    sqlx::query_scalar("SELECT discovery_only FROM statuses WHERE id = $1")
        .bind(world.post.id)
        .fetch_one(&world.pool)
        .await
        .expect("the flag reads")
}

/// The single-post refresh jobs waiting on the Connected queue.
async fn queued_refreshes(world: &World) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM jobs WHERE queue = 'connected' AND kind = 'connected.refresh_one'",
    )
    .fetch_one(&world.pool)
    .await
    .expect("the jobs count")
}

/// `GET` of `path` as the viewer, which must answer 200.
async fn read(world: &World, path: &str) -> common::TestResponse {
    let response = common::TestRequest::get(path)
        .bearer(&world.token)
        .send(&world.app)
        .await;
    common::assert_answer(&response, StatusCode::OK, path);
    response
}

/// `GET` of `path` without a token, which must answer 200.
async fn read_anonymously(world: &World, path: &str) -> common::TestResponse {
    let response = common::TestRequest::get(path).send(&world.app).await;
    common::assert_answer(&response, StatusCode::OK, path);
    response
}

/// [`URI`] spelled as one path segment or query value.
fn encoded_uri() -> String {
    URI.replace(':', "%3A").replace('/', "%2F")
}

/// A search that resolves the post's URI keeps it.
#[tokio::test]
async fn search_resolve_keeps_the_post() {
    let world = world().await;
    let query = encoded_uri();

    let response = read(
        &world,
        &format!("/api/v2/search?q={query}&resolve=true&type=statuses"),
    )
    .await;

    assert_eq!(
        common::ids_of(&response.json_value()["statuses"]),
        vec![world.post.id.to_string()],
        "the post is found"
    );
    assert!(!flagged(&world).await, "kept");
    assert_eq!(queued_refreshes(&world).await, 1, "a re-read is queued");
}

/// Showing the post by id while signed in keeps it.
#[tokio::test]
async fn show_by_id_keeps_the_post() {
    let world = world().await;

    let _shown = read(&world, &format!("/api/v1/statuses/{}", world.post.id)).await;

    assert!(!flagged(&world).await, "kept");
    assert_eq!(queued_refreshes(&world).await, 1, "a re-read is queued");
}

/// Showing the post by its object URI keeps it.
#[tokio::test]
async fn show_by_uri_keeps_the_post() {
    let world = world().await;
    let segment = encoded_uri();

    let shown = read(&world, &format!("/api/v1/statuses/{segment}?resolve=true")).await;

    assert_eq!(
        shown.json_value()["id"],
        world.post.id.to_string(),
        "the post is shown"
    );
    assert!(!flagged(&world).await, "kept");
}

/// Opening the thread while signed in keeps the post.
#[tokio::test]
async fn opening_the_thread_keeps_the_post() {
    let world = world().await;

    let _thread = read(
        &world,
        &format!("/api/v1/statuses/{}/context", world.post.id),
    )
    .await;

    assert!(!flagged(&world).await, "kept");
    assert_eq!(queued_refreshes(&world).await, 1, "a re-read is queued");
}

/// Nobody signed in looked, so neither read keeps the post.
#[tokio::test]
async fn an_anonymous_show_does_not_keep_it() {
    let world = world().await;
    let path = format!("/api/v1/statuses/{}", world.post.id);

    let _shown = read_anonymously(&world, &path).await;
    let _thread = read_anonymously(&world, &format!("{path}/context")).await;

    assert!(flagged(&world).await, "still flagged");
    assert_eq!(queued_refreshes(&world).await, 0, "no re-read is queued");
}

/// Seeing the post in the Connected feed is no touch.
#[tokio::test]
async fn reading_the_connected_feed_does_not_keep_it() {
    let world = world().await;

    let page = read(&world, "/api/v1/wired/timelines/connected").await;

    assert_eq!(
        common::ids_of(&page.json_value()),
        vec![world.post.id.to_string()],
        "the post is on the page"
    );
    assert!(flagged(&world).await, "still flagged");
}

/// Seeing the post in the trends is no touch.
#[tokio::test]
async fn reading_trends_does_not_keep_it() {
    let world = world().await;

    let page = read(&world, "/api/v1/trends/statuses").await;

    assert_eq!(
        common::ids_of(&page.json_value()),
        vec![world.post.id.to_string()],
        "the post trends"
    );
    assert!(flagged(&world).await, "still flagged");
}

/// Back-dates the post's discovery past the rank window, then prunes.
async fn prune_after_the_window(world: &World) {
    let aged = sqlx::query(
        "UPDATE statuses SET discovered_at = now() - interval '49 hours' WHERE id = $1",
    )
    .bind(world.post.id)
    .execute(&world.pool)
    .await
    .expect("the discovery back-dates")
    .rows_affected();
    assert_eq!(aged, 1, "one post is back-dated");
    let crawling = sqlx::query(
        "INSERT INTO config_entries (group_name, key, value)
         VALUES (':wired', ':connected', '{\"mode\":\"crawl\"}')",
    )
    .execute(&world.pool)
    .await
    .expect("the mode writes")
    .rows_affected();
    assert_eq!(crawling, 1, "the instance crawls, so it prunes");
    let state = common::test_app_state(world.pool.clone(), common::test_config());
    let _pruned = prune_discovery(&state).await.expect("the prune runs");
}

/// Whether the world's post is still stored.
async fn stored(world: &World) -> bool {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM statuses WHERE id = $1)")
        .bind(world.post.id)
        .fetch_one(&world.pool)
        .await
        .expect("the status check reads")
}

/// A post a signed-in user was shown outlives the discovery prune.
#[tokio::test]
async fn a_shown_post_survives_the_discovery_prune() {
    let world = world().await;
    let _shown = read(&world, &format!("/api/v1/statuses/{}", world.post.id)).await;

    prune_after_the_window(&world).await;

    assert!(stored(&world).await, "the post stays");
}

/// A post a signed-in user searched up outlives the discovery prune.
#[tokio::test]
async fn a_searched_post_survives_the_discovery_prune() {
    let world = world().await;
    let query = encoded_uri();
    let _found = read(
        &world,
        &format!("/api/v2/search?q={query}&resolve=true&type=statuses"),
    )
    .await;

    prune_after_the_window(&world).await;

    assert!(stored(&world).await, "the post stays");
}
