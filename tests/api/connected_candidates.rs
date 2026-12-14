//! `GET /api/v1/wired/timelines/connected/candidates`: the batch a device
//! reader ranks, its gate and its refusals.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wired_be::{
    config::TEST_BASE_URL,
    models::{
        favourite::favourite,
        follow::follow,
        status::{Status, Visibility},
        user::User,
    },
};

use crate::common;

/// The path under test.
const ROUTE: &str = "/api/v1/wired/timelines/connected/candidates";
/// The timeline whose order the batch follows.
const TIMELINE: &str = "/api/v1/wired/timelines/connected";
/// The refusal of a reader who does not rank on their device.
const NOT_DEVICE: &str = "candidates are only served to readers who rank on their device";
/// The refusal of a `limit` out of range.
const BAD_LIMIT: &str = "limit must be between 1 and 1000";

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

/// A fresh [`World`] whose viewer has made no choice.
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

/// A fresh [`World`] whose viewer ranks on their device.
async fn device_world() -> World {
    let world = world().await;
    choose(&world.pool, world.alice.id, "device").await;
    world
}

/// Stores `consent` as the choice of `user_id`.
async fn choose(pool: &PgPool, user_id: Uuid, consent: &str) {
    sqlx::query(
        "INSERT INTO connected_preferences (user_id, consent) VALUES ($1, $2)
         ON CONFLICT (user_id) DO UPDATE SET consent = EXCLUDED.consent",
    )
    .bind(user_id)
    .bind(consent)
    .execute(pool)
    .await
    .map(drop)
    .expect("the choice stores");
}

/// Three public posts: two by strangers and one, favourited, by a followed account.
///
/// Answers the followed account's post.
async fn three_posts(world: &World) -> Status {
    let bob = common::create_local_user(&world.pool, "bob").await;
    let carol = common::create_local_user(&world.pool, "carol").await;
    let dave = common::create_local_user(&world.pool, "dave").await;
    follow(&world.pool, TEST_BASE_URL, &world.alice, &bob)
        .await
        .map(drop)
        .expect("alice follows bob");
    // The strangers post around bob, so ranked order differs from id order.
    let _first = common::create_status(&world.pool, &carol, "from carol", Visibility::Public).await;
    let followed = common::create_status(&world.pool, &bob, "from bob", Visibility::Public).await;
    let _last = common::create_status(&world.pool, &dave, "from dave", Visibility::Public).await;
    favourite(&world.pool, TEST_BASE_URL, carol.id, followed.id)
        .await
        .map(drop)
        .expect("carol favourites");
    followed
}

/// `GET` of `path` as `token`.
async fn fetch(app: &Router, path: &str, token: &str) -> common::TestResponse {
    common::TestRequest::get(path).bearer(token).send(app).await
}

/// The `candidates` of an answer that must be 200.
fn candidates(response: &common::TestResponse) -> Vec<Value> {
    common::assert_answer(response, StatusCode::OK, "a batch of candidates");
    response
        .json_value()
        .get("candidates")
        .and_then(Value::as_array)
        .expect("an array of candidates")
        .clone()
}

/// The ids of `items`, in their order.
fn ids(items: &[Value]) -> Vec<String> {
    items
        .iter()
        .filter_map(|item| item.get("id").and_then(Value::as_str))
        .map(ToOwned::to_owned)
        .collect()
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

/// The batch is the timeline's ranking, with features in the contract's layout.
#[tokio::test]
async fn a_device_reader_gets_ranked_candidates_with_features() {
    let world = device_world().await;
    let followed = three_posts(&world).await;

    let response = fetch(&world.app, ROUTE, &world.token).await;
    let batch = candidates(&response);
    let timeline = fetch(&world.app, TIMELINE, &world.token).await;

    common::assert_answer(&timeline, StatusCode::OK, "the timeline");
    let ranked = timeline.json_value();
    let expected = ids(ranked.as_array().expect("an array of statuses"));
    assert_eq!(expected.len(), 3, "three ranked posts");
    assert_eq!(ids(&batch), expected, "the timeline's order");
    let body = response.json_value();
    assert_eq!(body.get("schema"), Some(&json!(1)), "the schema");
    assert_eq!(
        body.get("feature_names"),
        Some(&json!([
            "affinity",
            "social_proof",
            "velocity",
            "tag_affinity",
            "text_similarity",
            "image_similarity",
            "followed",
            "two_hop",
            "new_author",
            "age"
        ])),
        "the names of the contract"
    );
    for candidate in &batch {
        let features = candidate
            .get("features")
            .and_then(Value::as_array)
            .expect("features");
        assert_eq!(features.len(), 10, "ten features: {candidate}");
        assert!(
            features.iter().all(Value::is_number),
            "numbers: {candidate}"
        );
        assert!(
            candidate.get("server_score").is_some_and(Value::is_number),
            "a score: {candidate}"
        );
        assert!(
            candidate.get("exploration").is_some_and(Value::is_boolean),
            "a flag: {candidate}"
        );
        assert!(
            candidate.get("reasons").is_some_and(Value::is_array),
            "reasons: {candidate}"
        );
    }
    let top = batch.first().expect("a first candidate");
    assert_eq!(
        top.get("id"),
        Some(&json!(followed.id.to_string())),
        "the followed author leads"
    );
    assert_eq!(
        top.pointer("/reasons/0"),
        Some(&json!({"kind": "followed"})),
        "and says why"
    );
    assert_eq!(
        top.pointer("/features/6").and_then(Value::as_f64),
        Some(1.0),
        "the followed feature"
    );
}

/// `limit` caps the batch, up to the largest allowed.
#[tokio::test]
async fn limit_caps_the_batch() {
    let world = device_world().await;
    let _followed = three_posts(&world).await;

    for (limit, returned) in [(1, 1), (2, 2), (1000, 3)] {
        let path = format!("{ROUTE}?limit={limit}");
        let response = fetch(&world.app, &path, &world.token).await;

        assert_eq!(candidates(&response).len(), returned, "{path}");
    }
}

/// Every other consent, and none, is refused.
#[tokio::test]
async fn only_device_readers_get_candidates() {
    let world = world().await;
    let _followed = three_posts(&world).await;

    let undecided = fetch(&world.app, ROUTE, &world.token).await;
    assert_refused(&undecided, StatusCode::FORBIDDEN, NOT_DEVICE);

    for consent in ["connected", "learning", "off"] {
        choose(&world.pool, world.alice.id, consent).await;
        let response = fetch(&world.app, ROUTE, &world.token).await;

        assert_refused(&response, StatusCode::FORBIDDEN, NOT_DEVICE);
    }
}

/// Serving a batch stores no snapshot and logs nothing as served.
#[tokio::test]
async fn nothing_is_logged() {
    let world = device_world().await;
    let _followed = three_posts(&world).await;

    let response = fetch(&world.app, ROUTE, &world.token).await;

    assert_eq!(candidates(&response).len(), 3, "a full batch");
    let logged: (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM connected_snapshots WHERE user_id = $1),
                (SELECT count(*) FROM connected_served WHERE user_id = $1)",
    )
    .bind(world.alice.id)
    .fetch_one(&world.pool)
    .await
    .expect("the logs read");
    assert_eq!(logged, (0, 0), "no snapshot and no served row");
}

/// While the Connected mode is off the batch is empty.
#[tokio::test]
async fn off_mode_answers_no_candidates() {
    let world = device_world().await;
    let _followed = three_posts(&world).await;
    sqlx::query(
        "INSERT INTO config_entries (group_name, key, value)
         VALUES (':wired', ':connected', '{\"mode\":\"off\"}')",
    )
    .execute(&world.pool)
    .await
    .map(drop)
    .expect("the mode stores");

    let response = fetch(&world.app, ROUTE, &world.token).await;

    assert!(candidates(&response).is_empty(), "an empty batch");
    assert_eq!(
        response.json_value().get("schema"),
        Some(&json!(1)),
        "still with its schema"
    );
}

/// A `limit` outside 1 to 1000, or no number, is refused.
#[tokio::test]
async fn a_limit_out_of_range_is_422() {
    let world = device_world().await;

    for limit in ["0", "1001", "-1"] {
        let path = format!("{ROUTE}?limit={limit}");
        let response = fetch(&world.app, &path, &world.token).await;

        assert_refused(&response, StatusCode::UNPROCESSABLE_ENTITY, BAD_LIMIT);
    }

    let words = fetch(&world.app, &format!("{ROUTE}?limit=ten"), &world.token).await;
    common::assert_answer(&words, StatusCode::UNPROCESSABLE_ENTITY, "no number");
}

/// The batch needs a token.
#[tokio::test]
async fn no_token_is_401() {
    let world = world().await;

    let response = common::TestRequest::get(ROUTE).send(&world.app).await;

    common::assert_answer(&response, StatusCode::UNAUTHORIZED, "no token");
}

/// The token needs `read:statuses`.
#[tokio::test]
async fn a_token_without_read_statuses_is_403() {
    let world = device_world().await;
    let token = common::create_app_and_token(&world.pool, &world.alice, "read:accounts").await;

    let response = fetch(&world.app, ROUTE, &token).await;

    common::assert_answer(&response, StatusCode::FORBIDDEN, "the wrong scope");
}
