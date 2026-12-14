//! Follows that started from Connected: the follow routes record them in
//! `connected_discoveries`.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wired_be::models::{status::Visibility, user::User};

use crate::common;

/// The feed whose pages make the rankings.
const FEED: &str = "/api/v1/wired/timelines/connected";

/// A database, its app and alice with a token that reads and follows.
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
    let token = common::create_app_and_token(&pool, &alice, "read write follow").await;
    let app = common::test_app(pool.clone());
    World {
        _db: db,
        pool,
        app,
        alice,
        token,
    }
}

/// A local user with one public post.
async fn author(pool: &PgPool, nickname: &str) -> User {
    let user = common::create_local_user(pool, nickname).await;
    let _post = common::create_status(pool, &user, "a post", Visibility::Public).await;
    user
}

/// Reads the Connected feed as alice, expecting `count` posts.
async fn read_feed(world: &World, count: usize) {
    let response = common::TestRequest::get(FEED)
        .bearer(&world.token)
        .send(&world.app)
        .await;
    common::assert_answer(&response, StatusCode::OK, "the feed");
    let shown = response.json_value().as_array().map(Vec::len);
    assert_eq!(shown, Some(count), "the ranked posts");
}

/// Follows `target` by id as alice, answering the relationship.
async fn follow(world: &World, target: &User) -> Value {
    let response = common::TestRequest::post(&format!("/api/v1/accounts/{}/follow", target.id))
        .bearer(&world.token)
        .send(&world.app)
        .await;
    common::assert_answer(&response, StatusCode::OK, "the follow");
    response.json_value()
}

/// The followees recorded for alice.
async fn discovered(world: &World) -> Vec<Uuid> {
    sqlx::query_scalar("SELECT followee_id FROM connected_discoveries WHERE follower_id = $1")
        .bind(world.alice.id)
        .fetch_all(&world.pool)
        .await
        .expect("the discoveries read")
}

/// Following an author on a fetched page records it; one not on it does not.
#[tokio::test]
async fn following_an_author_from_the_page_records_a_discovery() {
    let world = world().await;
    let bob = author(&world.pool, "bob").await;
    let carol = common::create_local_user(&world.pool, "carol").await;
    read_feed(&world, 1).await;

    let _unshown = follow(&world, &carol).await;
    assert!(discovered(&world).await.is_empty(), "carol was not shown");

    let _shown = follow(&world, &bob).await;
    assert_eq!(discovered(&world).await, [bob.id], "bob was shown");
}

/// A follow request to a locked author counts too.
#[tokio::test]
async fn a_pending_follow_records_a_discovery() {
    let world = world().await;
    let bob = author(&world.pool, "bob").await;
    let locked = sqlx::query("UPDATE users SET locked = true WHERE id = $1")
        .bind(bob.id)
        .execute(&world.pool)
        .await
        .expect("bob locks")
        .rows_affected();
    assert_eq!(locked, 1, "bob is locked");
    read_feed(&world, 1).await;

    let relationship = follow(&world, &bob).await;

    assert_eq!(relationship.get("requested"), Some(&json!(true)), "pending");
    assert_eq!(discovered(&world).await, [bob.id]);
}

/// The legacy follow by handle records a discovery as well.
#[tokio::test]
async fn following_by_uri_records_a_discovery() {
    let world = world().await;
    let bob = author(&world.pool, "bob").await;
    read_feed(&world, 1).await;

    let response = common::TestRequest::post("/api/v1/follows?uri=bob%40test.example")
        .bearer(&world.token)
        .send(&world.app)
        .await;

    common::assert_answer(&response, StatusCode::OK, "the follow by uri");
    assert_eq!(discovered(&world).await, [bob.id]);
}

/// Following again an account already followed records nothing.
#[tokio::test]
async fn a_repeat_follow_is_not_a_discovery() {
    let world = world().await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let _followed = follow(&world, &bob).await;
    let _post = common::create_status(&world.pool, &bob, "a post", Visibility::Public).await;
    read_feed(&world, 1).await;

    let _again = follow(&world, &bob).await;

    assert!(discovered(&world).await.is_empty(), "followed before");
}
