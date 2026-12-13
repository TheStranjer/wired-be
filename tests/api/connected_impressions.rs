//! `POST /api/v1/wired/timelines/connected/impressions`: what a report adds to
//! the served rows, the refusals and the off mode.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wired_be::models::{status::Visibility, user::User};

use crate::common;

/// The path under test.
const ROUTE: &str = "/api/v1/wired/timelines/connected/impressions";

/// The refusal of a reader outside the learning tier.
const NOT_LEARNING: &str = "impressions are only collected for readers who opted in to learning";

/// The refusal of an empty or oversized report.
const BAD_COUNT: &str = "impressions must hold 1 to 200 items";

/// The refusal of a dwell time out of range.
const BAD_DWELL: &str = "dwell_ms must be between 0 and 3600000";

/// A row's dwell time and its thread, media, profile and link opens.
type Seen = (Option<i32>, bool, bool, bool, bool);

/// A database, its app and a learning reader with a write token.
#[derive(Debug)]
struct World {
    /// Keeps the database slot leased.
    _db: wired_be::test_db::TestDb,
    /// The pool of that slot.
    pool: PgPool,
    /// The app over the pool.
    app: Router,
    /// The reader.
    alice: User,
    /// The reader's token.
    token: String,
}

/// A fresh [`World`] in which alice chose `consent`, if any.
async fn world(consent: Option<&str>) -> World {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let token = common::create_app_and_token(&pool, &alice, "read write").await;
    let app = common::test_app(pool.clone());
    if let Some(consent) = consent {
        sqlx::query("INSERT INTO connected_preferences (user_id, consent) VALUES ($1, $2)")
            .bind(alice.id)
            .bind(consent)
            .execute(&pool)
            .await
            .map(drop)
            .expect("the choice stores");
    }
    World {
        _db: db,
        pool,
        app,
        alice,
        token,
    }
}

/// A post served to alice `hours_ago`, answering its id.
async fn served(world: &World, hours_ago: i32) -> Uuid {
    let status =
        common::create_status(&world.pool, &world.alice, "hello", Visibility::Public).await;
    sqlx::query(
        "INSERT INTO connected_served
           (user_id, status_id, served_at, schema_version, features, score, exploration)
         VALUES ($1, $2, now() - make_interval(hours => $3), 1, '{0}', 1, false)",
    )
    .bind(world.alice.id)
    .bind(status.id)
    .bind(hours_ago)
    .execute(&world.pool)
    .await
    .map(drop)
    .expect("the served row stores");
    status.id
}

/// What alice's row of `status_id` holds.
async fn seen(world: &World, status_id: Uuid) -> Seen {
    sqlx::query_as(
        "SELECT dwell_ms, opened_thread, opened_media, opened_profile, opened_link
           FROM connected_served WHERE user_id = $1 AND status_id = $2",
    )
    .bind(world.alice.id)
    .bind(status_id)
    .fetch_one(&world.pool)
    .await
    .expect("the row reads")
}

/// `POST` of `items` as `token`.
async fn post_items(app: &Router, token: &str, items: &[Value]) -> common::TestResponse {
    common::TestRequest::post(ROUTE)
        .bearer(token)
        .json(&json!({"impressions": items}))
        .send(app)
        .await
}

/// An item of `dwell_ms` on `status_id` that opened nothing.
fn item(status_id: Uuid, dwell_ms: i64) -> Value {
    json!({"status_id": status_id, "dwell_ms": dwell_ms})
}

/// Asserts `response` accepted `count` items.
fn assert_accepted(response: &common::TestResponse, count: u64) {
    common::assert_answer(response, StatusCode::OK, "a report");
    assert_eq!(response.json_value(), json!({"accepted": count}));
}

/// Asserts `response` is `status` with `message` as its error.
fn assert_refused(response: &common::TestResponse, status: StatusCode, message: &str) {
    common::assert_answer(response, status, message);
    assert_eq!(response.json_value(), json!({"error": message}));
}

/// impressions fill dwell and opens
#[tokio::test]
async fn impressions_fill_dwell_and_opens() {
    let world = world(Some("learning")).await;
    let first = served(&world, 0).await;
    let second = served(&world, 47).await;
    let items = [
        json!({"status_id": first, "dwell_ms": 5400, "opened_thread": true,
               "opened_media": false, "opened_profile": true, "opened_link": false}),
        json!({"status_id": second, "dwell_ms": 0, "opened_media": true,
               "opened_link": true}),
    ];

    let response = post_items(&world.app, &world.token, &items).await;

    assert_accepted(&response, 2);
    assert_eq!(
        seen(&world, first).await,
        (Some(5400), true, false, true, false)
    );
    assert_eq!(
        seen(&world, second).await,
        (Some(0), false, true, false, true)
    );
}

/// reports accumulate
#[tokio::test]
async fn reports_accumulate() {
    let world = world(Some("learning")).await;
    let post = served(&world, 0).await;
    let opened = json!({"status_id": post, "dwell_ms": 4000, "opened_thread": true});
    let closed = json!({"status_id": post, "dwell_ms": 4000, "opened_thread": false});

    let first = post_items(&world.app, &world.token, &[opened]).await;
    let second = post_items(&world.app, &world.token, &[closed]).await;

    assert_accepted(&first, 1);
    assert_accepted(&second, 1);
    assert_eq!(
        seen(&world, post).await,
        (Some(8000), true, false, false, false)
    );
}

/// dwell is capped
#[tokio::test]
async fn dwell_is_capped() {
    let world = world(Some("learning")).await;
    let post = served(&world, 0).await;
    let items = [item(post, 3_000_000), item(post, 3_000_000)];

    let response = post_items(&world.app, &world.token, &items).await;

    assert_accepted(&response, 2);
    assert_eq!(seen(&world, post).await.0, Some(3_600_000));
}

/// unserved or stale posts are not accepted
#[tokio::test]
async fn unserved_or_stale_posts_are_not_accepted() {
    let world = world(Some("learning")).await;
    let fresh = served(&world, 0).await;
    let stale = served(&world, 49).await;
    let items = [item(fresh, 10), item(stale, 10), item(Uuid::now_v7(), 10)];

    let response = post_items(&world.app, &world.token, &items).await;

    assert_accepted(&response, 1);
    assert_eq!(
        seen(&world, stale).await,
        (None, false, false, false, false)
    );
}

/// another reader's served row is out of reach
#[tokio::test]
async fn another_readers_row_is_not_accepted() {
    let world = world(Some("learning")).await;
    let post = served(&world, 0).await;
    let bob = common::create_local_user(&world.pool, "bob").await;
    let bobs_token = common::create_app_and_token(&world.pool, &bob, "write").await;
    sqlx::query("INSERT INTO connected_preferences (user_id, consent) VALUES ($1, 'learning')")
        .bind(bob.id)
        .execute(&world.pool)
        .await
        .map(drop)
        .expect("bob's choice stores");

    let response = post_items(&world.app, &bobs_token, &[item(post, 10)]).await;

    assert_accepted(&response, 0);
    assert_eq!(seen(&world, post).await.0, None);
}

/// only learning readers may report
#[tokio::test]
async fn only_learning_readers_may_report() {
    for consent in [Some("connected"), Some("device"), Some("off"), None] {
        let world = world(consent).await;
        let post = served(&world, 0).await;

        let response = post_items(&world.app, &world.token, &[item(post, 10)]).await;

        assert_refused(&response, StatusCode::FORBIDDEN, NOT_LEARNING);
        assert_eq!(seen(&world, post).await.0, None, "{consent:?}");
    }
}

/// the report holds 1 to 200 items
#[tokio::test]
async fn the_item_count_is_bounded() {
    let world = world(Some("learning")).await;
    let too_many = vec![item(Uuid::now_v7(), 1); 201];

    let none = post_items(&world.app, &world.token, &[]).await;
    let over = post_items(&world.app, &world.token, &too_many).await;
    let most = post_items(&world.app, &world.token, &too_many[..200]).await;

    assert_refused(&none, StatusCode::UNPROCESSABLE_ENTITY, BAD_COUNT);
    assert_refused(&over, StatusCode::UNPROCESSABLE_ENTITY, BAD_COUNT);
    assert_accepted(&most, 0);
}

/// dwell out of range refuses the whole report
#[tokio::test]
async fn a_dwell_out_of_range_is_422() {
    let world = world(Some("learning")).await;
    let post = served(&world, 0).await;

    for dwell_ms in [-1, 3_600_001, i64::MAX] {
        let items = [item(post, 10), item(post, dwell_ms)];

        let response = post_items(&world.app, &world.token, &items).await;

        assert_refused(&response, StatusCode::UNPROCESSABLE_ENTITY, BAD_DWELL);
    }
    assert_eq!(seen(&world, post).await.0, None, "nothing was applied");
}

/// a malformed status id is 422
#[tokio::test]
async fn a_malformed_status_id_is_422() {
    let world = world(Some("learning")).await;
    let items = [json!({"status_id": "nonsense", "dwell_ms": 1})];

    let response = post_items(&world.app, &world.token, &items).await;

    common::assert_answer(
        &response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "a word for an id",
    );
}

/// the route needs a token that writes accounts
#[tokio::test]
async fn the_route_needs_write_accounts() {
    let world = world(Some("learning")).await;
    let reader = common::create_app_and_token(&world.pool, &world.alice, "read").await;
    let items = [item(Uuid::now_v7(), 1)];

    let anonymous = common::TestRequest::post(ROUTE)
        .json(&json!({"impressions": items}))
        .send(&world.app)
        .await;
    let read_only = post_items(&world.app, &reader, &items).await;

    common::assert_answer(&anonymous, StatusCode::UNAUTHORIZED, "no token");
    common::assert_answer(&read_only, StatusCode::FORBIDDEN, "a read token writing");
}

/// off mode accepts nothing
#[tokio::test]
async fn off_mode_accepts_nothing() {
    let world = world(Some("learning")).await;
    let post = served(&world, 0).await;
    sqlx::query(
        "INSERT INTO config_entries (group_name, key, value)
         VALUES (':wired', ':connected', '{\"mode\":\"off\"}')",
    )
    .execute(&world.pool)
    .await
    .map(drop)
    .expect("the mode stores");

    let response = post_items(&world.app, &world.token, &[item(post, 10)]).await;

    assert_accepted(&response, 0);
    assert_eq!(seen(&world, post).await.0, None);
}
