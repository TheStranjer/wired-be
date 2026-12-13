//! Tests for the `post_rank_base` rows: eligibility, and every count that
//! moves one.

use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    models::{
        connected_mode::store_mode,
        emoji_reaction::{NewReaction, react_in_domain, unreact},
        favourite::{favourite, favourite_like},
        status::{NewStatus, Status, Visibility, insert, soft_delete},
        user::User,
    },
    test_fixtures::{local_user, remote_user},
    util::id::new_id,
};

/// The emoji the reaction test reacts with.
const EMOJI: &str = "👍";

/// Stores `new` on the test instance.
async fn store(pool: &PgPool, new: &NewStatus) -> Status {
    insert(pool, TEST_BASE_URL, new)
        .await
        .expect("the fixture status inserts")
}

/// A public original post by the local account `author`.
async fn post(pool: &PgPool, author: &User) -> Status {
    store(pool, &NewStatus::local(author, "rank me")).await
}

/// The row of status `id`, if any.
async fn row(pool: &PgPool, id: Uuid) -> Option<PostRankBase> {
    get(pool, id).await.expect("the row reads")
}

/// The row of status `id`, which must exist.
async fn ranked(pool: &PgPool, id: Uuid) -> PostRankBase {
    row(pool, id).await.expect("the status is ranked")
}

/// Runs `sql` with `id` as `$1`, asserting it changed one row.
async fn touch(pool: &PgPool, sql: &'static str, id: Uuid) {
    let changed = sqlx::query(sql)
        .bind(id)
        .execute(pool)
        .await
        .expect("the fixture write runs")
        .rows_affected();
    assert_eq!(changed, 1, "the fixture write changes one row");
}

/// Asserts `actual` is the float `expected`.
fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

/// The window constant and the literal in the recompute must not drift apart.
#[test]
fn the_statement_uses_the_rank_window() {
    assert!(
        UPSERT_SQL.contains(&format!("interval '{RANK_WINDOW_HOURS} hours'")),
        "the SQL window is RANK_WINDOW_HOURS"
    );
}

/// A fresh public post enters the table with nothing counted.
#[tokio::test]
async fn a_new_public_post_gets_a_zero_row() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;

    let status = post(&pool, &alice).await;

    let stored = ranked(&pool, status.id).await;
    assert_eq!(
        (stored.status_id, stored.author_id, stored.posted_at),
        (status.id, alice.id, status.inserted_at),
        "the status, its author and its post time"
    );
    assert!(stored.local, "a local post");
    assert_eq!(stored.domain, None, "a local author has no domain");
    assert_eq!(
        (stored.likes, stored.reactions, stored.boosts, stored.talk),
        (0, 0, 0, 0),
        "nothing counted yet"
    );
    assert_close(stored.base, 0.0);
    assert_close(stored.peer_boost, 0.0);
    assert_eq!(stored.peer_domain, None, "no peer yet");
}

/// Only public posts are ranked.
#[tokio::test]
async fn unlisted_private_and_direct_posts_get_no_row() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;

    for visibility in [
        Visibility::Unlisted,
        Visibility::Private,
        Visibility::Direct,
        Visibility::Local,
    ] {
        let status = store(
            &pool,
            &NewStatus {
                visibility,
                ..NewStatus::local(&alice, "not for ranking")
            },
        )
        .await;

        assert_eq!(row(&pool, status.id).await, None, "no row for this scope");
    }
}

/// A reply counts on its parent and is not ranked itself.
#[tokio::test]
async fn a_reply_steps_talk_on_its_parent_and_gets_no_row_itself() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let parent = post(&pool, &alice).await;

    let reply = store(
        &pool,
        &NewStatus {
            in_reply_to_id: Some(parent.id),
            ..NewStatus::local(&alice, "an answer")
        },
    )
    .await;

    let stored = ranked(&pool, parent.id).await;
    assert_eq!(stored.talk, 1, "the reply is talk");
    assert_close(stored.base, 2.0);
    assert_eq!(row(&pool, reply.id).await, None, "a reply is not ranked");
}

/// Quotes are talk and reblogs are boosts, each worth two.
#[tokio::test]
async fn a_quote_steps_talk_and_a_reblog_steps_boosts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let original = post(&pool, &alice).await;

    let _quote = store(
        &pool,
        &NewStatus {
            quote_of_id: Some(original.id),
            ..NewStatus::local(&bob, "quoting")
        },
    )
    .await;
    let reblog = store(
        &pool,
        &NewStatus {
            reblog_of_id: Some(original.id),
            ..NewStatus::local(&bob, "")
        },
    )
    .await;

    let stored = ranked(&pool, original.id).await;
    assert_eq!((stored.talk, stored.boosts), (1, 1), "one of each");
    assert_close(stored.base, 4.0);
    assert_eq!(row(&pool, reblog.id).await, None, "a reblog is not ranked");
}

/// A favourite counts as a like.
#[tokio::test]
async fn a_favourite_steps_likes() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let status = post(&pool, &alice).await;

    let created = favourite_like(
        &pool,
        alice.id,
        status.id,
        "https://test.example/activities/like-1",
    )
    .await
    .expect("the favourite stores");

    assert!(created.is_some(), "the favourite is new");
    let stored = ranked(&pool, status.id).await;
    assert_eq!(stored.likes, 1, "one like");
    assert_close(stored.base, 1.0);
}

/// A reaction counts while it stands.
#[tokio::test]
async fn a_reaction_and_its_removal_move_reactions() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let status = post(&pool, &alice).await;

    let _reaction = react_in_domain(
        &pool,
        &NewReaction {
            user_id: alice.id,
            status_id: status.id,
            emoji: EMOJI,
            url: None,
        },
        "https://test.example/activities/react-1",
        None,
    )
    .await
    .expect("the reaction stores");
    let reacted = ranked(&pool, status.id).await;
    assert_eq!(reacted.reactions, 1, "one reaction");
    assert_close(reacted.base, 1.0);

    let removed = unreact(&pool, alice.id, status.id, EMOJI)
        .await
        .expect("the withdrawal runs");

    assert!(removed.is_some(), "the reaction was there");
    let withdrawn = ranked(&pool, status.id).await;
    assert_eq!(withdrawn.reactions, 0, "none left");
    assert_close(withdrawn.base, 0.0);
}

/// A tombstone leaves the table.
#[tokio::test]
async fn a_soft_deleted_post_loses_its_row() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let status = post(&pool, &alice).await;
    assert!(row(&pool, status.id).await.is_some(), "ranked while live");

    let tombstone = soft_delete(&pool, status.id)
        .await
        .expect("the delete runs");

    assert!(tombstone.is_some(), "the post was live");
    assert_eq!(row(&pool, status.id).await, None, "the row is gone");
}

/// The window is closed to posts older than it.
#[tokio::test]
async fn a_post_older_than_48_hours_is_not_inserted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let status = post(&pool, &alice).await;
    touch(
        &pool,
        "UPDATE statuses SET inserted_at = now() - interval '49 hours' WHERE id = $1",
        status.id,
    )
    .await;
    touch(
        &pool,
        "DELETE FROM post_rank_base WHERE status_id = $1",
        status.id,
    )
    .await;

    refresh(&pool, status.id).await.expect("the recompute runs");

    assert_eq!(row(&pool, status.id).await, None, "too old to rank");
}

/// An id that names no status leaves no row behind.
#[tokio::test]
async fn refreshing_an_unknown_status_stores_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let unknown = new_id();

    refresh(&pool, unknown).await.expect("the recompute runs");

    assert_eq!(row(&pool, unknown).await, None, "nothing to rank");
}

/// What the home server reports beats a smaller local count.
#[tokio::test]
async fn remote_counts_win_when_larger() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let mallory = remote_user(&pool, "mallory").await;
    let status = store(
        &pool,
        &NewStatus {
            user_id: mallory.id,
            uri: Some("https://remote.example/posts/ranked".to_owned()),
            ..NewStatus::default()
        },
    )
    .await;
    touch(
        &pool,
        "UPDATE statuses
            SET favourites_count = 1, remote_favourites_count = 12,
                remote_reblogs_count = 3, remote_replies_count = 5
          WHERE id = $1",
        status.id,
    )
    .await;

    refresh(&pool, status.id).await.expect("the recompute runs");

    let stored = ranked(&pool, status.id).await;
    assert!(!stored.local, "a remote post");
    assert_eq!(
        stored.domain.as_deref(),
        Some("remote.example"),
        "the author's instance"
    );
    assert_eq!(
        (stored.likes, stored.boosts, stored.talk),
        (12, 3, 5),
        "the reported counts"
    );
    assert_close(stored.base, 28.0);
}

/// A recompute restates the counts and leaves the peer columns alone.
#[tokio::test]
async fn refresh_keeps_the_peer_boost() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let status = post(&pool, &alice).await;
    touch(
        &pool,
        "UPDATE post_rank_base
            SET peer_boost = 0.5, peer_domain = 'peer.example'
          WHERE status_id = $1",
        status.id,
    )
    .await;

    refresh(&pool, status.id).await.expect("the recompute runs");

    let stored = ranked(&pool, status.id).await;
    assert_close(stored.peer_boost, 0.5);
    assert_eq!(
        stored.peer_domain.as_deref(),
        Some("peer.example"),
        "the peer is kept"
    );
}

/// A weaker peer boost changes nothing; a stronger one takes the value and the name.
#[tokio::test]
async fn set_peer_boost_keeps_the_strongest() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let status = post(&pool, &alice).await;

    set_peer_boost(&pool, status.id, 0.5, "a.example")
        .await
        .expect("the first boost is written");
    set_peer_boost(&pool, status.id, 0.3, "b.example")
        .await
        .expect("the weaker boost is written");

    let kept = ranked(&pool, status.id).await;
    assert_close(kept.peer_boost, 0.5);
    assert_eq!(
        kept.peer_domain.as_deref(),
        Some("a.example"),
        "the stronger peer keeps the name"
    );

    set_peer_boost(&pool, status.id, 0.9, "b.example")
        .await
        .expect("the stronger boost is written");

    let raised = ranked(&pool, status.id).await;
    assert_close(raised.peer_boost, 0.9);
    assert_eq!(
        raised.peer_domain.as_deref(),
        Some("b.example"),
        "the stronger peer takes the name"
    );
}

/// Off mode ranks nothing; with no mode stored the same recompute does.
#[tokio::test]
async fn refresh_stores_no_row_in_off_mode() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    store_mode(&pool, "off").await;
    let status = post(&pool, &alice).await;

    refresh(&pool, status.id).await.expect("the recompute runs");
    assert_eq!(row(&pool, status.id).await, None, "off ranks nothing");

    let cleared = sqlx::query("DELETE FROM config_entries WHERE key = ':connected'")
        .execute(&pool)
        .await
        .expect("the mode clears")
        .rows_affected();
    assert_eq!(cleared, 1, "one stored mode");
    refresh(&pool, status.id).await.expect("the recompute runs");

    assert!(row(&pool, status.id).await.is_some(), "ranked by default");
}

/// A peer boost leaves an existing row alone in off mode.
#[tokio::test]
async fn set_peer_boost_changes_nothing_in_off_mode() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let status = post(&pool, &alice).await;
    let before = ranked(&pool, status.id).await;
    store_mode(&pool, "off").await;

    set_peer_boost(&pool, status.id, 0.9, "a.example")
        .await
        .expect("the no-op runs");

    assert_eq!(ranked(&pool, status.id).await, before, "untouched");
}

/// The favourite endpoint's write neither ranks a post nor earns affinity in off mode.
#[tokio::test]
async fn a_favourite_in_off_mode_writes_no_rank_or_affinity() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    store_mode(&pool, "off").await;
    let status = store(&pool, &NewStatus::local(&bob, "watching #frieren")).await;

    let created = favourite(&pool, TEST_BASE_URL, alice.id, status.id)
        .await
        .expect("the favourite stores");

    assert!(created.is_some(), "the favourite itself is stored");
    assert_eq!(row(&pool, status.id).await, None, "no rank row");
    let affinity: i64 = sqlx::query_scalar(
        "SELECT (SELECT count(*) FROM viewer_author_affinity)
              + (SELECT count(*) FROM viewer_tag_affinity)",
    )
    .fetch_one(&pool)
    .await
    .expect("the affinity rows count");
    assert_eq!(affinity, 0, "no affinity");
}
