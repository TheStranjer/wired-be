//! Tests for the affinity rows: who earns points, how many, and for what.

use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    models::{
        connected_mode::store_mode,
        emoji_reaction::{NewReaction, react},
        favourite::{favourite, favourite_like, unfavourite},
        status::{NewStatus, Status, insert, soft_delete},
        user::User,
    },
    test_fixtures::{local_user, remote_user},
};

/// Stores `new` on the test instance.
async fn store(pool: &PgPool, new: &NewStatus) -> Status {
    insert(pool, TEST_BASE_URL, new)
        .await
        .expect("the fixture status inserts")
}

/// A public post of `text` by the local account `author`.
async fn post(pool: &PgPool, author: &User, text: &str) -> Status {
    store(pool, &NewStatus::local(author, text)).await
}

/// Favourites `status_id` as the local account `who`, which must be new.
async fn like(pool: &PgPool, who: &User, status_id: Uuid) {
    let created = favourite(pool, TEST_BASE_URL, who.id, status_id)
        .await
        .expect("the favourite stores");
    assert!(created.is_some(), "the favourite is new");
}

/// Every author row as `(viewer, author, is today, points)`.
async fn authors(pool: &PgPool) -> Vec<(Uuid, Uuid, bool, f64)> {
    sqlx::query_as(
        "SELECT viewer_id, author_id, day = current_date, points
           FROM viewer_author_affinity ORDER BY viewer_id, author_id",
    )
    .fetch_all(pool)
    .await
    .expect("the author rows read")
}

/// Every tag row as `(viewer, tag name, is today, points)`.
async fn tags(pool: &PgPool) -> Vec<(Uuid, String, bool, f64)> {
    sqlx::query_as(
        "SELECT a.viewer_id, h.name, a.day = current_date, a.points
           FROM viewer_tag_affinity a
           JOIN hashtags h ON h.id = a.hashtag_id
          ORDER BY a.viewer_id, h.name",
    )
    .fetch_all(pool)
    .await
    .expect("the tag rows read")
}

/// The points of the one author row, which is `viewer`'s for `author`, today.
async fn author_points(pool: &PgPool, viewer: &User, author: &User) -> f64 {
    let rows = authors(pool).await;
    let [(viewer_id, author_id, today, points)] = rows.as_slice() else {
        panic!("expected one author row, got {}", rows.len());
    };
    assert_eq!(
        (*viewer_id, *author_id, *today),
        (viewer.id, author.id, true),
        "the viewer, the author and today"
    );
    *points
}

/// The points of the one tag row, which is `viewer`'s for `tag`, today.
async fn tag_points(pool: &PgPool, viewer: &User, tag: &str) -> f64 {
    let rows: Vec<_> = tags(pool)
        .await
        .into_iter()
        .filter(|(viewer_id, ..)| *viewer_id == viewer.id)
        .collect();
    let [(_, name, today, points)] = rows.as_slice() else {
        panic!("expected one tag row, got {}", rows.len());
    };
    assert_eq!((name.as_str(), *today), (tag, true), "the tag and today");
    *points
}

/// Asserts `actual` is the float `expected`.
fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

/// Each kind is worth what the feed weighs it at.
#[test]
fn points_by_kind() {
    for (kind, points) in [
        (Engagement::Favourite, 1.0),
        (Engagement::Reaction, 1.0),
        (Engagement::Reblog, 2.0),
        (Engagement::Reply, 3.0),
        (Engagement::Quote, 3.0),
    ] {
        assert_close(kind.points(), points);
    }
}

/// A favourite counts for the post's author and its hashtag.
#[tokio::test]
async fn a_local_favourite_earns_author_and_tag_points() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let status = post(&pool, &bob, "watching #frieren").await;

    like(&pool, &alice, status.id).await;

    assert_close(author_points(&pool, &alice, &bob).await, 1.0);
    assert_close(tag_points(&pool, &alice, "frieren").await, 1.0);
}

/// Remote accounts never read this instance's feed.
#[tokio::test]
async fn a_remote_favourite_earns_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let mallory = remote_user(&pool, "mallory").await;
    let bob = local_user(&pool, "bob").await;
    let status = post(&pool, &bob, "watching #frieren").await;

    let created = favourite_like(
        &pool,
        mallory.id,
        status.id,
        "https://remote.example/activities/like-1",
    )
    .await
    .expect("the favourite stores");
    let mut conn = pool.acquire().await.expect("a connection");
    add_author_points(&mut conn, mallory.id, bob.id, 1.0)
        .await
        .expect("the no-op runs");

    assert!(created.is_some(), "the favourite itself is stored");
    assert_eq!(authors(&pool).await, vec![], "no author row");
    assert_eq!(
        tags(&pool).await,
        vec![(bob.id, "frieren".to_owned(), true, 1.0)],
        "only the author's own tag row"
    );
}

/// Replies and quotes are worth three, reblogs two, and undoing them takes nothing back.
#[tokio::test]
async fn a_reply_reblog_and_quote_earn_three_two_three() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let original = post(&pool, &bob, "discuss").await;

    let reply = store(
        &pool,
        &NewStatus {
            in_reply_to_id: Some(original.id),
            ..NewStatus::local(&alice, "an answer")
        },
    )
    .await;
    assert_close(author_points(&pool, &alice, &bob).await, 3.0);
    let _reblog = store(
        &pool,
        &NewStatus {
            reblog_of_id: Some(original.id),
            ..NewStatus::local(&alice, "")
        },
    )
    .await;
    assert_close(author_points(&pool, &alice, &bob).await, 5.0);
    let _quote = store(
        &pool,
        &NewStatus {
            quote_of_id: Some(original.id),
            ..NewStatus::local(&alice, "quoting")
        },
    )
    .await;
    assert_close(author_points(&pool, &alice, &bob).await, 8.0);

    let tombstone = soft_delete(&pool, reply.id).await.expect("the delete runs");

    assert!(tombstone.is_some(), "the reply was live");
    assert_close(author_points(&pool, &alice, &bob).await, 8.0);
}

/// A reblog counts the original's tags once, not again as the viewer's own.
#[tokio::test]
async fn a_reblog_earns_the_original_tag_points_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let original = post(&pool, &bob, "watching #frieren").await;

    let _reblog = store(
        &pool,
        &NewStatus {
            reblog_of_id: Some(original.id),
            ..NewStatus::local(&alice, "")
        },
    )
    .await;

    assert_close(tag_points(&pool, &alice, "frieren").await, 1.0);
}

/// A reaction is worth one.
#[tokio::test]
async fn a_reaction_earns_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let status = post(&pool, &bob, "watching #frieren").await;

    let _reaction = react(
        &pool,
        TEST_BASE_URL,
        &NewReaction {
            user_id: alice.id,
            status_id: status.id,
            emoji: "👍",
            url: None,
        },
    )
    .await
    .expect("the reaction stores");

    assert_close(author_points(&pool, &alice, &bob).await, 1.0);
    assert_close(tag_points(&pool, &alice, "frieren").await, 1.0);
}

/// A viewer's own hashtags count for them; they are not their own favourite author.
#[tokio::test]
async fn own_posts_earn_tag_points_but_no_author_points() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;

    let status = post(&pool, &alice, "rewatching #lain").await;

    assert_close(tag_points(&pool, &alice, "lain").await, 1.0);
    assert_eq!(authors(&pool).await, vec![], "posting earns no author row");

    like(&pool, &alice, status.id).await;
    let mut conn = pool.acquire().await.expect("a connection");
    add_author_points(&mut conn, alice.id, alice.id, 1.0)
        .await
        .expect("the no-op runs");

    assert_eq!(
        authors(&pool).await,
        vec![],
        "nor does engaging with oneself"
    );
}

/// One row per viewer, target and day, which undoing leaves alone.
#[tokio::test]
async fn the_same_day_accumulates() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let first = post(&pool, &bob, "one #frieren").await;
    let second = post(&pool, &bob, "two #frieren").await;

    like(&pool, &alice, first.id).await;
    like(&pool, &alice, second.id).await;
    let removed = unfavourite(&pool, alice.id, second.id)
        .await
        .expect("the withdrawal runs");

    assert!(removed.is_some(), "the favourite was there");
    assert_close(author_points(&pool, &alice, &bob).await, 2.0);
    assert_close(tag_points(&pool, &alice, "frieren").await, 2.0);
}

/// Points can be taken away, below zero included.
#[tokio::test]
async fn negative_points_are_allowed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let status = post(&pool, &bob, "watching #frieren").await;
    like(&pool, &alice, status.id).await;

    let mut conn = pool.acquire().await.expect("a connection");
    add_author_points(&mut conn, alice.id, bob.id, -3.0)
        .await
        .expect("the author points move");
    add_tag_points(&mut conn, alice.id, status.id, -3.0)
        .await
        .expect("the tag points move");

    assert_close(author_points(&pool, &alice, &bob).await, -2.0);
    assert_close(tag_points(&pool, &alice, "frieren").await, -2.0);
}

/// Records a favourite engagement with `status_id` by `who`, past the favourite write.
async fn engage(pool: &PgPool, who: &User, status_id: Uuid) {
    let mut conn = pool.acquire().await.expect("a connection");
    record_engagement(&mut conn, who.id, status_id, Engagement::Favourite)
        .await
        .expect("the engagement records");
}

/// A recorded engagement writes neither kind of row in off mode.
#[tokio::test]
async fn an_engagement_in_off_mode_writes_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    store_mode(&pool, "off").await;
    let status = post(&pool, &bob, "watching #frieren").await;

    engage(&pool, &alice, status.id).await;

    assert_eq!(authors(&pool).await, vec![], "no author row");
    assert_eq!(
        tags(&pool).await,
        vec![],
        "no tag row, the author's included"
    );
}

/// A recorded engagement writes both kinds of row in passive mode.
#[tokio::test]
async fn an_engagement_in_passive_mode_writes_both() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    store_mode(&pool, "passive").await;
    let status = post(&pool, &bob, "watching #frieren").await;

    engage(&pool, &alice, status.id).await;

    assert_close(author_points(&pool, &alice, &bob).await, 1.0);
    assert_close(tag_points(&pool, &alice, "frieren").await, 1.0);
}

/// Stores `consent` as `user`'s Connected choice.
async fn choose(pool: &PgPool, user: &User, consent: &str) {
    sqlx::query("INSERT INTO connected_preferences (user_id, consent) VALUES ($1, $2)")
        .bind(user.id)
        .bind(consent)
        .execute(pool)
        .await
        .map(drop)
        .expect("the choice stores");
}

/// Opting out stops the viewer's own rows, not another viewer's.
#[tokio::test]
async fn an_opted_out_viewer_earns_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    choose(&pool, &alice, "off").await;
    let status = post(&pool, &bob, "watching #frieren").await;

    engage(&pool, &alice, status.id).await;
    let mut conn = pool.acquire().await.expect("a connection");
    add_author_points(&mut conn, alice.id, bob.id, 1.0)
        .await
        .expect("the author no-op runs");
    add_tag_points(&mut conn, alice.id, status.id, 1.0)
        .await
        .expect("the tag no-op runs");
    engage(&pool, &carol, status.id).await;

    assert_close(author_points(&pool, &carol, &bob).await, 1.0);
    assert_close(tag_points(&pool, &carol, "frieren").await, 1.0);
    let mut tagged: Vec<Uuid> = tags(&pool).await.into_iter().map(|row| row.0).collect();
    tagged.sort_unstable();
    let mut expected = vec![bob.id, carol.id];
    expected.sort_unstable();
    assert_eq!(tagged, expected, "no tag row for alice");
}

/// Any choice but off, and no choice at all, still records.
#[tokio::test]
async fn learning_and_undecided_viewers_still_earn() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    choose(&pool, &alice, "learning").await;
    let status = post(&pool, &bob, "watching #frieren").await;

    engage(&pool, &alice, status.id).await;
    engage(&pool, &carol, status.id).await;

    let mut earned: Vec<Uuid> = authors(&pool).await.into_iter().map(|row| row.0).collect();
    earned.sort_unstable();
    let mut expected = vec![alice.id, carol.id];
    expected.sort_unstable();
    assert_eq!(earned, expected, "an author row each");
    assert_close(tag_points(&pool, &alice, "frieren").await, 1.0);
    assert_close(tag_points(&pool, &carol, "frieren").await, 1.0);
}

/// The direct writes are guarded too.
#[tokio::test]
async fn direct_points_in_off_mode_write_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    store_mode(&pool, "off").await;
    let status = post(&pool, &bob, "watching #frieren").await;

    let mut conn = pool.acquire().await.expect("a connection");
    add_author_points(&mut conn, alice.id, bob.id, 1.0)
        .await
        .expect("the author no-op runs");
    add_tag_points(&mut conn, alice.id, status.id, 1.0)
        .await
        .expect("the tag no-op runs");

    assert_eq!(authors(&pool).await, vec![], "no author row");
    assert_eq!(tags(&pool).await, vec![], "no tag row");
}
