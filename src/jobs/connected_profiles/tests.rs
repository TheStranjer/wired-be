//! Tests of the interest profile job over hand-written vectors.

use std::time::Duration;

use serde_json::json;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    jobs::{JobError, QUEUE_CONNECTED, QUEUE_DEFAULT, scheduler::periodic_jobs},
    models::{
        connected_preferences::{self, ConnectedPreferences, Consent},
        favourite::favourite,
        job::{NewJob, enqueue_batch},
        status::{self, NewStatus, Status, Visibility},
        status_embedding,
        user::User,
    },
    test_fixtures::{local_user, remote_user},
    test_support::{app_state, broken_state},
};

/// The model the fixture vectors claim to come from.
const MODEL: &str = "model";

/// Stores `mode` as the Connected mode.
async fn set_mode(pool: &PgPool, mode: &str) {
    sqlx::query(
        "INSERT INTO config_entries (group_name, key, value)
         VALUES (':wired', ':connected', $1)",
    )
    .bind(json!({ "mode": mode }))
    .execute(pool)
    .await
    .map(drop)
    .expect("the settings store");
}

/// Stores `new_status`.
async fn stored(pool: &PgPool, new_status: &NewStatus) -> Status {
    status::insert(pool, TEST_BASE_URL, new_status)
        .await
        .expect("the fixture status inserts")
}

/// Gives the post `id` the `kind` vector `vector` by [`MODEL`].
async fn embed(pool: &PgPool, kind: EmbeddingKind, id: Uuid, vector: [f32; 2]) {
    let written = status_embedding::upsert(pool, kind, MODEL, &[(id, vector.to_vec())])
        .await
        .expect("the vector stores");
    assert_eq!(written, 1, "one vector");
}

/// A post of `text` by `author` with the text vector `vector`.
async fn post(pool: &PgPool, author: &User, text: &str, vector: [f32; 2]) -> Status {
    let status = stored(pool, &NewStatus::local(author, text)).await;
    embed(pool, EmbeddingKind::Text, status.id, vector).await;
    status
}

/// `reader` favourites the post `id`.
async fn like(pool: &PgPool, reader: &User, id: Uuid) {
    let liked = favourite(pool, TEST_BASE_URL, reader.id, id)
        .await
        .expect("the favourite stores");
    assert!(liked.is_some(), "the favourite is new");
}

/// `reader` favourites `count` new posts of `author` with the vector `vector`.
async fn like_posts(pool: &PgPool, reader: &User, author: &User, count: usize, vector: [f32; 2]) {
    for _ in 0..count {
        let status = post(pool, author, "liked", vector).await;
        like(pool, reader, status.id).await;
    }
}

/// `reader` boosts the post `original`.
async fn boost(pool: &PgPool, reader: &User, original: &Status) {
    let (_reblog, created) =
        status::create_reblog(pool, TEST_BASE_URL, reader, original, Visibility::Public)
            .await
            .expect("the reblog stores");
    assert!(created, "a new reblog");
}

/// Runs the job's work once.
async fn run(pool: &PgPool) {
    build_profiles(&app_state(pool))
        .await
        .expect("the job runs");
}

/// The reader's text profile by [`MODEL`].
async fn profile(pool: &PgPool, reader: &User) -> Option<Vec<f32>> {
    interest_profile::get(pool, reader.id, EmbeddingKind::Text, MODEL)
        .await
        .expect("the profile reads")
}

/// Every stored profile as (reader, kind, model, samples).
async fn rows(pool: &PgPool) -> Vec<(Uuid, String, String, i32)> {
    sqlx::query_as(
        "SELECT user_id, kind, model, samples FROM viewer_interest_profiles
          ORDER BY user_id, kind",
    )
    .fetch_all(pool)
    .await
    .expect("the profiles read")
}

/// The row [`rows`] answers for a text profile by [`MODEL`].
fn text_row(reader: &User, samples: i32) -> (Uuid, String, String, i32) {
    (reader.id, "text".to_owned(), MODEL.to_owned(), samples)
}

/// Stores a profile of `reader` made by `model`.
async fn old_profile(pool: &PgPool, reader: &User, model: &str) {
    let profile = InterestProfile {
        user_id: reader.id,
        kind: EmbeddingKind::Text,
        model,
        vector: &[1.0, 0.0],
        samples: 9,
    };
    interest_profile::upsert(pool, &profile)
        .await
        .expect("the profile stores");
}

/// Opts `reader` out of Connected.
async fn opt_out(pool: &PgPool, reader: &User) {
    let prefs = ConnectedPreferences {
        consent: Some(Consent::Off),
        ..ConnectedPreferences::DEFAULT
    };
    connected_preferences::put(pool, reader.id, &prefs)
        .await
        .expect("the choice stores");
}

/// Replies weigh three times a favourite, and the profile has unit length.
#[tokio::test]
async fn a_readers_profile_leans_to_what_they_replied_to() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    set_mode(&pool, "passive").await;
    like_posts(&pool, &alice, &bob, 5, [1.0, 0.0]).await;
    for _ in 0..5 {
        let answered = post(&pool, &bob, "answered", [0.0, 1.0]).await;
        let reply = NewStatus {
            in_reply_to_id: Some(answered.id),
            ..NewStatus::local(&alice, "yes")
        };
        let _reply: Status = stored(&pool, &reply).await;
    }

    run(&pool).await;

    let vector = profile(&pool, &alice).await.expect("a profile");
    let first = vector.first().copied().expect("two components");
    let second = vector.last().copied().expect("two components");
    assert!(second > first, "the replies win: {vector:?}");
    let norm = first.hypot(second);
    assert!((norm - 1.0).abs() < 1.0e-5, "unit length: {norm}");
    assert_eq!(rows(&pool).await, [text_row(&alice, 10)], "only the reader");
}

/// A post engaged with twice counts once, at its highest weight.
#[tokio::test]
async fn a_twice_engaged_post_counts_once_at_its_highest_weight() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    set_mode(&pool, "passive").await;
    let both = post(&pool, &bob, "both", [0.0, 1.0]).await;
    like(&pool, &alice, both.id).await;
    boost(&pool, &alice, &both).await;
    like_posts(&pool, &alice, &bob, 4, [1.0, 0.0]).await;

    run(&pool).await;

    assert_eq!(rows(&pool).await, [text_row(&alice, 5)], "five posts");
    let vector = profile(&pool, &alice).await.expect("a profile");
    let first = vector.first().copied().expect("two components");
    let second = vector.last().copied().expect("two components");
    assert!(
        2.0_f32.mul_add(-second, first).abs() < 1.0e-5,
        "four likes against one boost: {vector:?}"
    );
}

/// Under five posts there is no profile, and an earlier one goes.
#[tokio::test]
async fn too_little_history_leaves_no_profile() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    set_mode(&pool, "passive").await;
    old_profile(&pool, &alice, MODEL).await;
    like_posts(&pool, &alice, &bob, 3, [1.0, 0.0]).await;

    run(&pool).await;

    assert!(rows(&pool).await.is_empty(), "no row");
}

/// Engagement older than the window does not count.
#[tokio::test]
async fn old_engagement_does_not_count() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    set_mode(&pool, "passive").await;
    like_posts(&pool, &alice, &bob, 5, [1.0, 0.0]).await;
    sqlx::query("UPDATE favourites SET inserted_at = now() - interval '31 days'")
        .execute(&pool)
        .await
        .map(drop)
        .expect("the favourites back-date");

    run(&pool).await;

    assert!(rows(&pool).await.is_empty(), "no row");
}

/// A thin history is topped up from posts under followed hashtags.
///
/// A post already engaged with, and one the public may not see, seed nothing.
#[tokio::test]
async fn followed_hashtags_seed_a_new_readers_profile() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    set_mode(&pool, "passive").await;
    let tagged = post(&pool, &bob, "#lain liked", [1.0, 0.0]).await;
    like(&pool, &alice, tagged.id).await;
    like_posts(&pool, &alice, &bob, 1, [1.0, 0.0]).await;
    for _ in 0..4 {
        let _seed: Status = post(&pool, &bob, "#lain seed", [0.0, 1.0]).await;
    }
    let secret = NewStatus {
        visibility: Visibility::Direct,
        ..NewStatus::local(&bob, "#lain secret")
    };
    let secret = stored(&pool, &secret).await;
    embed(&pool, EmbeddingKind::Text, secret.id, [0.0, 1.0]).await;
    let followed = sqlx::query(
        "INSERT INTO hashtag_follows (user_id, hashtag_id)
         SELECT $1, id FROM hashtags WHERE name = 'lain'",
    )
    .bind(alice.id)
    .execute(&pool)
    .await
    .expect("the follow stores")
    .rows_affected();
    assert_eq!(followed, 1, "one tag followed");

    run(&pool).await;

    assert_eq!(rows(&pool).await, [text_row(&alice, 6)], "two and four");
}

/// An opted-out reader gets no profile and loses an old one.
#[tokio::test]
async fn opted_out_readers_get_no_profile_and_lose_an_old_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    set_mode(&pool, "passive").await;
    like_posts(&pool, &alice, &bob, 5, [1.0, 0.0]).await;
    old_profile(&pool, &alice, MODEL).await;
    opt_out(&pool, &alice).await;

    run(&pool).await;

    assert!(rows(&pool).await.is_empty(), "no row");
}

/// A remote account's favourites build nothing.
#[tokio::test]
async fn remote_users_get_no_profile() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let bob = local_user(&pool, "bob").await;
    let carol = remote_user(&pool, "carol").await;
    set_mode(&pool, "passive").await;
    like_posts(&pool, &carol, &bob, 5, [1.0, 0.0]).await;

    run(&pool).await;

    assert!(rows(&pool).await.is_empty(), "no row");
}

/// A profile by an older model is rebuilt, or dropped when nobody rebuilds it.
#[tokio::test]
async fn a_profile_from_an_older_model_is_replaced() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let gone = local_user(&pool, "gone").await;
    set_mode(&pool, "passive").await;
    old_profile(&pool, &alice, "old").await;
    old_profile(&pool, &gone, "old").await;
    sqlx::query("UPDATE users SET is_active = false WHERE id = $1")
        .bind(gone.id)
        .execute(&pool)
        .await
        .map(drop)
        .expect("the account deactivates");
    like_posts(&pool, &alice, &bob, 5, [1.0, 0.0]).await;

    run(&pool).await;

    assert_eq!(rows(&pool).await, [text_row(&alice, 5)], "the new model's");
}

/// Image vectors make image profiles.
#[tokio::test]
async fn image_vectors_make_image_profiles() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    set_mode(&pool, "passive").await;
    for _ in 0..5 {
        let status = stored(&pool, &NewStatus::local(&bob, "picture")).await;
        embed(&pool, EmbeddingKind::Image, status.id, [1.0, 0.0]).await;
        like(&pool, &alice, status.id).await;
    }

    run(&pool).await;

    let image = (alice.id, "image".to_owned(), MODEL.to_owned(), 5);
    assert_eq!(rows(&pool).await, [image], "no text vectors, no text row");
}

/// With the mode off no profile is built or dropped.
#[tokio::test]
async fn nothing_runs_while_the_mode_is_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    set_mode(&pool, "off").await;
    like_posts(&pool, &alice, &bob, 5, [1.0, 0.0]).await;
    old_profile(&pool, &bob, "old").await;

    run(&pool).await;

    let kept = (bob.id, "text".to_owned(), "old".to_owned(), 9);
    assert_eq!(rows(&pool).await, [kept], "as it was");
}

/// A busy server builds nothing, but still forgets the opted-out.
#[tokio::test]
async fn a_busy_server_builds_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    set_mode(&pool, "passive").await;
    like_posts(&pool, &alice, &bob, 5, [1.0, 0.0]).await;
    old_profile(&pool, &bob, MODEL).await;
    opt_out(&pool, &bob).await;
    let jobs: Vec<NewJob<'_>> = std::iter::repeat_with(|| NewJob {
        queue: QUEUE_DEFAULT,
        kind: "test",
        args: json!({}),
        run_at: None,
        max_attempts: None,
        unique_key: None,
    })
    .take(100)
    .collect();
    let queued = enqueue_batch(&pool, &jobs).await.expect("the jobs insert");
    assert_eq!(queued, 100, "every job inserts");

    run(&pool).await;

    assert!(rows(&pool).await.is_empty(), "nothing built, nothing kept");
}

/// The handler succeeds, and a database failure is retried.
#[tokio::test]
async fn the_handler_retries_a_database_failure() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    set_mode(&pool, "passive").await;
    let attempt = AttemptInfo {
        attempts: 1,
        max_attempts: 3,
    };

    let ran = handle_profiles(app_state(&pool), attempt, json!({})).await;
    assert_eq!(ran, Ok(()), "nothing to do is a success");

    let failed = handle_profiles(broken_state().await, attempt, json!({})).await;
    assert!(matches!(failed, Err(JobError::Retry(_))), "{failed:?}");
}

/// The job is registered and scheduled hourly on the Connected queue.
#[test]
fn the_job_is_registered_and_scheduled() {
    let job = periodic_jobs()
        .into_iter()
        .find(|job| job.kind == KIND_PROFILES)
        .expect("the job is periodic");

    assert_eq!(job.queue, QUEUE_CONNECTED, "the low-priority lane");
    assert_eq!(job.every, Duration::from_secs(3_600), "every hour");
    assert!(
        crate::job_registry(&crate::config::Config::for_tests())
            .get(KIND_PROFILES)
            .is_some(),
        "a handler is registered"
    );
}
