//! Tests for the candidate pool: what gets in, and the signals it carries.

use std::collections::BTreeSet;

use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::{
    config::TEST_BASE_URL,
    models::{
        affinity, block, bookmark,
        connected_preferences::{self, ConnectedPreferences},
        connected_show_less, domain_block,
        emoji_reaction::{NewReaction, react},
        favourite::favourite,
        follow::follow,
        hashtag, hashtag_follow,
        interest_profile::{self, InterestProfile},
        mute::{self, MuteOptions},
        poll::{self, PollParams},
        status::{NewStatus, Status, insert},
        status_embedding::{self, EmbeddingKind},
    },
    test_fixtures::{local_user, remote_user},
    util::id::new_id,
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

/// A public post by the remote account `author`.
async fn remote_post(pool: &PgPool, author: &User) -> Status {
    let new = NewStatus {
        user_id: author.id,
        uri: Some(format!("https://remote.example/posts/{}", new_id())),
        ..NewStatus::default()
    };
    store(pool, &new).await
}

/// Makes `follower` follow the local account `target`.
async fn follows(pool: &PgPool, follower: &User, target: &User) {
    follow(pool, TEST_BASE_URL, follower, target)
        .await
        .map(drop)
        .expect("the follow stores");
}

/// Favourites `status` as the local account `who`.
async fn like(pool: &PgPool, who: &User, status: &Status) {
    favourite(pool, TEST_BASE_URL, who.id, status.id)
        .await
        .map(drop)
        .expect("the favourite stores");
}

/// Reacts to `status` as the local account `who`.
async fn react_to(pool: &PgPool, who: &User, status: &Status) {
    let new = NewReaction {
        user_id: who.id,
        status_id: status.id,
        emoji: "👍",
        url: None,
    };
    react(pool, TEST_BASE_URL, &new)
        .await
        .map(drop)
        .expect("the reaction stores");
}

/// Reblogs `status` as the local account `who`.
async fn reblog(pool: &PgPool, who: &User, status: &Status) {
    let new = NewStatus {
        reblog_of_id: Some(status.id),
        ..NewStatus::local(who, "")
    };
    let _reblog = store(pool, &new).await;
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

/// `viewer`'s candidates.
async fn loaded(pool: &PgPool, viewer: &User) -> Vec<Candidate> {
    load(pool, viewer).await.expect("the candidates load")
}

/// The posts among `viewer`'s candidates.
async fn pooled(pool: &PgPool, viewer: &User) -> BTreeSet<Uuid> {
    loaded(pool, viewer)
        .await
        .iter()
        .map(|candidate| candidate.status_id)
        .collect()
}

/// The ids of `statuses`, as [`pooled`] returns them.
fn ids(statuses: &[&Status]) -> BTreeSet<Uuid> {
    statuses.iter().map(|status| status.id).collect()
}

/// The candidate for `status`, which must be in the pool.
fn find<'a>(candidates: &'a [Candidate], status: &Status) -> &'a Candidate {
    candidates
        .iter()
        .find(|candidate| candidate.status_id == status.id)
        .expect("the post is a candidate")
}

/// Asserts `actual` is the float `expected`.
fn assert_close(actual: f64, expected: f64) {
    assert!(
        (actual - expected).abs() < 1e-9,
        "expected {expected}, got {actual}"
    );
}

/// The affinity window constant and the literals must not drift apart.
#[test]
fn the_statements_use_the_affinity_window() {
    let window = format!("current_date - {}", affinity::AFFINITY_WINDOW_DAYS);
    assert!(AFFINITY_SQL.contains(&window), "the author window");
    assert!(TAGS_SQL.contains(&window), "the tag window");
}

/// Posts of followed accounts and of strangers enter with their counts.
#[tokio::test]
async fn hot_posts_and_followed_posts_are_candidates() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    follows(&pool, &alice, &bob).await;
    let from_bob = post(&pool, &bob, "followed").await;
    let from_carol = post(&pool, &carol, "stranger").await;
    like(&pool, &carol, &from_bob).await;
    react_to(&pool, &carol, &from_bob).await;
    reblog(&pool, &carol, &from_bob).await;
    let reply = NewStatus {
        in_reply_to_id: Some(from_bob.id),
        ..NewStatus::local(&carol, "an answer")
    };
    let _reply = store(&pool, &reply).await;
    touch(
        &pool,
        "UPDATE post_rank_base SET peer_boost = 0.5, peer_domain = 'peer.example'
          WHERE status_id = $1",
        from_bob.id,
    )
    .await;

    let candidates = loaded(&pool, &alice).await;

    assert_eq!(candidates.len(), 2, "both originals and nothing else");
    let followed = find(&candidates, &from_bob);
    assert_eq!(
        (followed.author_id, followed.posted_at),
        (bob.id, from_bob.inserted_at),
        "the author and the post time"
    );
    assert_eq!(
        (
            followed.likes,
            followed.reactions,
            followed.boosts,
            followed.talk
        ),
        (1, 1, 1, 1),
        "the counts"
    );
    assert_close(followed.peer_boost, 0.5);
    assert_eq!(
        followed.peer_domain.as_deref(),
        Some("peer.example"),
        "the peer"
    );
    assert_eq!(
        find(&candidates, &from_carol).author_id,
        carol.id,
        "the stranger's post"
    );
}

/// The loaded candidates carry their likeness to the viewer's profiles.
#[tokio::test]
async fn candidates_carry_their_text_and_image_similarity() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let from_bob = post(&pool, &bob, "embedded").await;
    for kind in [EmbeddingKind::Text, EmbeddingKind::Image] {
        let written = status_embedding::upsert(&pool, kind, "m", &[(from_bob.id, vec![1.0])])
            .await
            .expect("the vector stores");
        assert_eq!(written, 1, "one vector");
        let profile = InterestProfile {
            user_id: alice.id,
            kind,
            model: "m",
            vector: &[1.0],
            samples: 5,
        };
        interest_profile::upsert(&pool, &profile)
            .await
            .expect("the profile stores");
    }

    let candidates = loaded(&pool, &alice).await;

    let found = find(&candidates, &from_bob);
    assert_close(found.text_similarity.expect("both have text vectors"), 1.0);
    assert_close(
        found.image_similarity.expect("both have image vectors"),
        1.0,
    );
}

/// The followed half of the pool brings posts the hot half leaves out.
#[tokio::test]
async fn the_followed_half_adds_followed_posts() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    follows(&pool, &alice, &bob).await;
    let from_bob = post(&pool, &bob, "followed").await;
    let _from_carol = post(&pool, &carol, "stranger").await;

    let rows = pool_rows(&pool, alice.id, 0, FOLLOWED_POOL, None)
        .await
        .expect("the pool reads");

    let found: Vec<Uuid> = rows.iter().map(|row| row.status_id).collect();
    assert_eq!(found, vec![from_bob.id], "only the followed account's post");
}

/// The viewer's own posts stay out.
#[tokio::test]
async fn own_posts_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let _own = post(&pool, &alice, "mine").await;
    let from_bob = post(&pool, &bob, "theirs").await;

    assert_eq!(
        pooled(&pool, &alice).await,
        ids(&[&from_bob]),
        "only bob's post"
    );
}

/// A block in either direction keeps the author out.
#[tokio::test]
async fn blocked_either_way_is_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    let dave = local_user(&pool, "dave").await;
    let _from_bob = post(&pool, &bob, "blocked").await;
    let _from_carol = post(&pool, &carol, "blocking").await;
    let from_dave = post(&pool, &dave, "neither").await;
    block::block(&pool, TEST_BASE_URL, &alice, &bob)
        .await
        .map(drop)
        .expect("alice blocks bob");
    block::block(&pool, TEST_BASE_URL, &carol, &alice)
        .await
        .map(drop)
        .expect("carol blocks alice");

    assert_eq!(
        pooled(&pool, &alice).await,
        ids(&[&from_dave]),
        "only the unblocked author"
    );
}

/// A running mute keeps the author out.
#[tokio::test]
async fn muted_authors_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    let _from_bob = post(&pool, &bob, "muted").await;
    let from_carol = post(&pool, &carol, "heard").await;
    mute::mute(&pool, &alice, &bob, MuteOptions::default())
        .await
        .map(drop)
        .expect("alice mutes bob");

    assert_eq!(
        pooled(&pool, &alice).await,
        ids(&[&from_carol]),
        "only the unmuted author"
    );
}

/// A mute past its expiry no longer counts.
#[tokio::test]
async fn an_expired_mute_does_not_exclude() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let from_bob = post(&pool, &bob, "once muted").await;
    let options = MuteOptions {
        expires_in: Some(3600),
        ..MuteOptions::default()
    };
    mute::mute(&pool, &alice, &bob, options)
        .await
        .map(drop)
        .expect("alice mutes bob");
    touch(
        &pool,
        "UPDATE mutes SET expires_at = now() - interval '1 minute' WHERE muter_id = $1",
        alice.id,
    )
    .await;

    assert_eq!(
        pooled(&pool, &alice).await,
        ids(&[&from_bob]),
        "bob is heard again"
    );
}

/// A domain the viewer blocked keeps its authors out.
#[tokio::test]
async fn domain_blocked_authors_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let mallory = remote_user(&pool, "mallory").await;
    let _from_mallory = remote_post(&pool, &mallory).await;
    let from_bob = post(&pool, &bob, "local").await;
    domain_block::block_domain(&pool, alice.id, "remote.example")
        .await
        .expect("alice blocks the domain");

    assert_eq!(
        pooled(&pool, &alice).await,
        ids(&[&from_bob]),
        "only the local post"
    );
}

/// An instance the server rejects keeps its authors out.
#[tokio::test]
async fn rejected_instances_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let mallory = remote_user(&pool, "mallory").await;
    let _from_mallory = remote_post(&pool, &mallory).await;
    let from_bob = post(&pool, &bob, "local").await;
    sqlx::query(
        "INSERT INTO instance_policy_domains (domain, action) VALUES ('remote.example', 'reject')",
    )
    .execute(&pool)
    .await
    .map(drop)
    .expect("the policy stores");

    assert_eq!(
        pooled(&pool, &alice).await,
        ids(&[&from_bob]),
        "only the local post"
    );
}

/// A post the viewer asked to see less of stays out.
#[tokio::test]
async fn shown_less_posts_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let dismissed = post(&pool, &bob, "no more").await;
    let kept = post(&pool, &bob, "still").await;
    connected_show_less::record(&pool, alice.id, &dismissed)
        .await
        .expect("the show-less records");

    assert_eq!(
        pooled(&pool, &alice).await,
        ids(&[&kept]),
        "only the other post"
    );
}

/// Alice, then bob's post to act on and bob's post to leave alone.
async fn two_posts(pool: &PgPool) -> (User, Status, Status) {
    let alice = local_user(pool, "alice").await;
    let bob = local_user(pool, "bob").await;
    let target = post(pool, &bob, "acted on").await;
    let kept = post(pool, &bob, "untouched").await;
    (alice, target, kept)
}

/// Asserts `kept` is all that is left in `viewer`'s pool.
async fn assert_only(pool: &PgPool, viewer: &User, kept: &Status) {
    assert_eq!(pooled(pool, viewer).await, ids(&[kept]), "only this");
}

/// A post the viewer favourited stays out.
#[tokio::test]
async fn favourited_posts_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let (alice, target, kept) = two_posts(pool).await;
    like(pool, &alice, &target).await;

    assert_only(pool, &alice, &kept).await;
}

/// A post the viewer reacted to stays out.
#[tokio::test]
async fn reacted_posts_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let (alice, target, kept) = two_posts(pool).await;
    react_to(pool, &alice, &target).await;

    assert_only(pool, &alice, &kept).await;
}

/// A post the viewer bookmarked stays out.
#[tokio::test]
async fn bookmarked_posts_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let (alice, target, kept) = two_posts(pool).await;
    bookmark::add(pool, alice.id, target.id, None)
        .await
        .map(drop)
        .expect("the bookmark stores");

    assert_only(pool, &alice, &kept).await;
}

/// A post the viewer boosted stays out.
#[tokio::test]
async fn boosted_posts_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let (alice, target, kept) = two_posts(pool).await;
    reblog(pool, &alice, &target).await;

    assert_only(pool, &alice, &kept).await;
}

/// A post the viewer replied to stays out.
#[tokio::test]
async fn replied_posts_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let (alice, target, kept) = two_posts(pool).await;
    let reply = NewStatus {
        in_reply_to_id: Some(target.id),
        ..NewStatus::local(&alice, "an answer")
    };
    let _reply = store(pool, &reply).await;

    assert_only(pool, &alice, &kept).await;
}

/// A post the viewer quoted stays out.
#[tokio::test]
async fn quoted_posts_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let (alice, target, kept) = two_posts(pool).await;
    let quote = NewStatus {
        quote_of_id: Some(target.id),
        ..NewStatus::local(&alice, "look")
    };
    let _quote = store(pool, &quote).await;

    assert_only(pool, &alice, &kept).await;
}

/// A poll the viewer voted in stays out.
#[tokio::test]
async fn voted_polls_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let (alice, target, kept) = two_posts(pool).await;
    let mut conn = pool.acquire().await.expect("a connection");
    let params = PollParams {
        options: vec!["tea".to_owned(), "coffee".to_owned()],
        ..PollParams::default()
    };
    let asked = poll::create(&mut conn, target.id, &params)
        .await
        .expect("the poll stores");
    let choices = poll::options(pool, asked.id).await.expect("options read");
    let first: Vec<Uuid> = choices.iter().take(1).map(|choice| choice.id).collect();
    let voted = poll::cast_vote(pool, asked.id, alice.id, &first)
        .await
        .expect("the vote stores");
    assert!(voted, "the ballot is recorded");

    assert_only(pool, &alice, &kept).await;
}

/// A deleted boost, reply or quote no longer counts.
#[tokio::test]
async fn deleted_answers_do_not_exclude() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let (alice, target, kept) = two_posts(pool).await;
    let blank = || NewStatus::local(&alice, "gone");
    for new in [
        NewStatus {
            reblog_of_id: Some(target.id),
            ..blank()
        },
        NewStatus {
            in_reply_to_id: Some(target.id),
            ..blank()
        },
        NewStatus {
            quote_of_id: Some(target.id),
            ..blank()
        },
    ] {
        let made = store(pool, &new).await;
        let sql = "UPDATE statuses SET deleted_at = now() WHERE id = $1";
        touch(pool, sql, made.id).await;
    }

    assert_eq!(pooled(pool, &alice).await, ids(&[&target, &kept]), "both");
}

/// What another account did to a post says nothing about the viewer.
#[tokio::test]
async fn another_viewers_actions_do_not_exclude() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool();
    let (alice, target, kept) = two_posts(pool).await;
    let carol = local_user(pool, "carol").await;
    like(pool, &carol, &target).await;

    assert_eq!(pooled(pool, &alice).await, ids(&[&target, &kept]), "both");
}

/// A deactivated account's posts stay out.
#[tokio::test]
async fn deactivated_authors_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    let _from_bob = post(&pool, &bob, "gone").await;
    let from_carol = post(&pool, &carol, "here").await;
    touch(
        &pool,
        "UPDATE users SET is_active = false WHERE id = $1",
        bob.id,
    )
    .await;

    assert_eq!(
        pooled(&pool, &alice).await,
        ids(&[&from_carol]),
        "only the active author"
    );
}

/// Neither half of the pool reaches past 48 hours.
#[tokio::test]
async fn posts_older_than_48_hours_are_excluded() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    follows(&pool, &alice, &bob).await;
    let stale = post(&pool, &bob, "old").await;
    let fresh = post(&pool, &bob, "new").await;
    touch(
        &pool,
        "UPDATE post_rank_base SET posted_at = now() - interval '49 hours' WHERE status_id = $1",
        stale.id,
    )
    .await;

    assert_eq!(
        pooled(&pool, &alice).await,
        ids(&[&fresh]),
        "only the fresh post"
    );
}

/// Author points add up over the window and no further.
#[tokio::test]
async fn affinity_sums_the_last_90_days() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    let from_bob = post(&pool, &bob, "known").await;
    let from_carol = post(&pool, &carol, "unknown").await;
    let mut conn = pool.acquire().await.expect("a connection");
    for (points, back_date) in [
        (
            8.0,
            Some(
                "UPDATE viewer_author_affinity SET day = current_date - 91
                   WHERE viewer_id = $1 AND day = current_date",
            ),
        ),
        (
            2.0,
            Some(
                "UPDATE viewer_author_affinity SET day = current_date - 89
                   WHERE viewer_id = $1 AND day = current_date",
            ),
        ),
        (3.0, None),
    ] {
        affinity::add_author_points(&mut conn, alice.id, bob.id, points)
            .await
            .expect("the points store");
        if let Some(sql) = back_date {
            touch(&pool, sql, alice.id).await;
        }
    }

    let candidates = loaded(&pool, &alice).await;

    assert_close(find(&candidates, &from_bob).author_affinity, 5.0);
    assert_close(find(&candidates, &from_carol).author_affinity, 0.0);
}

/// Each followed account counts once, however it engaged; others not at all.
#[tokio::test]
async fn social_proof_counts_followed_engagers_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    let dave = local_user(&pool, "dave").await;
    let erin = local_user(&pool, "erin").await;
    follows(&pool, &alice, &bob).await;
    follows(&pool, &alice, &erin).await;
    let engaged = post(&pool, &carol, "popular").await;
    let ignored = post(&pool, &carol, "quiet").await;
    like(&pool, &bob, &engaged).await;
    react_to(&pool, &bob, &engaged).await;
    like(&pool, &dave, &engaged).await;
    like(&pool, &dave, &ignored).await;

    let before = loaded(&pool, &alice).await;
    reblog(&pool, &erin, &engaged).await;
    let after = loaded(&pool, &alice).await;

    assert_eq!(find(&before, &engaged).social_proof, 1, "bob, once");
    assert_eq!(
        find(&before, &ignored).social_proof,
        0,
        "dave is a stranger"
    );
    assert_eq!(find(&after, &engaged).social_proof, 2, "erin's reblog too");
}

/// Tag points add up, a followed tag adds five, and the strongest is named.
#[tokio::test]
async fn followed_tags_add_five_points_and_name_the_best_tag() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let frieren = hashtag::find_or_create(&pool, "frieren")
        .await
        .expect("the tag stores")
        .expect("the name is a tag");
    hashtag_follow::follow(&pool, alice.id, frieren.id)
        .await
        .map(drop)
        .expect("alice follows the tag");
    let both = post(&pool, &bob, "#frieren #lain").await;
    let engaged = post(&pool, &bob, "#lain").await;
    let tied = post(&pool, &bob, "#banana #apple").await;
    let disliked = post(&pool, &bob, "#spam").await;
    let plain = post(&pool, &bob, "no tags").await;
    let mut conn = pool.acquire().await.expect("a connection");
    for (status, points) in [(&engaged, 3.0), (&tied, 2.0), (&disliked, -2.0)] {
        affinity::add_tag_points(&mut conn, alice.id, status.id, points)
            .await
            .expect("the points store");
    }

    let candidates = loaded(&pool, &alice).await;

    for (status, points, best) in [
        (&both, 8.0, Some("frieren")),
        (&engaged, 3.0, Some("lain")),
        (&tied, 4.0, Some("apple")),
        (&disliked, -2.0, None),
        (&plain, 0.0, None),
    ] {
        let candidate = find(&candidates, status);
        assert_close(candidate.tag_affinity, points);
        assert_eq!(candidate.best_tag.as_deref(), best, "the best tag");
    }
}

/// A follow wins over a follow of a follow, and strangers are outside.
#[tokio::test]
async fn reach_is_followed_two_hop_or_outside() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    let dave = local_user(&pool, "dave").await;
    let erin = local_user(&pool, "erin").await;
    follows(&pool, &alice, &bob).await;
    follows(&pool, &alice, &erin).await;
    follows(&pool, &bob, &carol).await;
    follows(&pool, &bob, &erin).await;
    let from_bob = post(&pool, &bob, "followed").await;
    let from_carol = post(&pool, &carol, "two hops").await;
    let from_dave = post(&pool, &dave, "outside").await;
    let from_erin = post(&pool, &erin, "both").await;

    let candidates = loaded(&pool, &alice).await;

    for (status, reach) in [
        (&from_bob, Reach::Followed),
        (&from_carol, Reach::TwoHop),
        (&from_dave, Reach::Outside),
        (&from_erin, Reach::Followed),
    ] {
        assert_eq!(find(&candidates, status).reach, reach, "the reach");
    }
}

/// One post in each of `en`, `en-GB`, `ja` and no language, and a viewer who posts in `en`.
struct Polyglot {
    /// The viewer.
    viewer: User,
    /// The post in `en`.
    english: Status,
    /// The post in `en-GB`.
    british: Status,
    /// The post in `ja`.
    japanese: Status,
    /// The post with no language.
    unmarked: Status,
}

/// Stores the [`Polyglot`] fixture.
async fn polyglot(pool: &PgPool) -> Polyglot {
    let mut viewer = local_user(pool, "alice").await;
    viewer.language = Some("en".to_owned());
    let bob = local_user(pool, "bob").await;
    let in_language = |language: &str| NewStatus {
        language: Some(language.to_owned()),
        ..NewStatus::local(&bob, language)
    };
    Polyglot {
        english: store(pool, &in_language("en")).await,
        british: store(pool, &in_language("en-GB")).await,
        japanese: store(pool, &in_language("ja")).await,
        unmarked: post(pool, &bob, "no language").await,
        viewer,
    }
}

/// Without a preferences row the posting language is kept, by primary subtag.
#[tokio::test]
async fn the_language_filter_keeps_the_readers_languages() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let world = polyglot(&pool).await;

    assert_eq!(
        pooled(&pool, &world.viewer).await,
        ids(&[&world.english, &world.british, &world.unmarked]),
        "everything but the Japanese post"
    );
}

/// A stored list is kept instead of the posting language.
#[tokio::test]
async fn a_chosen_list_replaces_the_posting_language() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let world = polyglot(&pool).await;
    let prefs = ConnectedPreferences {
        languages: vec!["ja".to_owned()],
        ..ConnectedPreferences::DEFAULT
    };
    connected_preferences::put(&pool, world.viewer.id, &prefs)
        .await
        .expect("the preferences store");

    assert_eq!(
        pooled(&pool, &world.viewer).await,
        ids(&[&world.japanese, &world.unmarked]),
        "the Japanese post and the unmarked one"
    );
}

/// With the filter off every language is a candidate.
#[tokio::test]
async fn the_filter_can_be_switched_off() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let world = polyglot(&pool).await;
    let prefs = ConnectedPreferences {
        language_filter: false,
        ..ConnectedPreferences::DEFAULT
    };
    connected_preferences::put(&pool, world.viewer.id, &prefs)
        .await
        .expect("the preferences store");

    assert_eq!(
        pooled(&pool, &world.viewer).await,
        ids(&[
            &world.english,
            &world.british,
            &world.japanese,
            &world.unmarked
        ]),
        "all four posts"
    );
}

/// The home server's follower count decides when there is one.
#[tokio::test]
async fn small_accounts_are_new_authors() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    let mallory = remote_user(&pool, "mallory").await;
    let from_bob = post(&pool, &bob, "small").await;
    let from_carol = post(&pool, &carol, "grown").await;
    let from_mallory = remote_post(&pool, &mallory).await;
    touch(
        &pool,
        "UPDATE users SET followers_count = 24 WHERE id = $1",
        bob.id,
    )
    .await;
    touch(
        &pool,
        "UPDATE users SET followers_count = 25 WHERE id = $1",
        carol.id,
    )
    .await;
    touch(
        &pool,
        "UPDATE users SET remote_followers_count = 1000, followers_count = 0 WHERE id = $1",
        mallory.id,
    )
    .await;

    let candidates = loaded(&pool, &alice).await;

    assert!(find(&candidates, &from_bob).is_new_author, "24 is new");
    assert!(!find(&candidates, &from_carol).is_new_author, "25 is not");
    assert!(
        !find(&candidates, &from_mallory).is_new_author,
        "the remote count wins"
    );
}

/// Logs `status` as served to `reader` `hours` ago, looked at for `dwell_ms`.
async fn serve(pool: &PgPool, reader: &User, status: &Status, hours: i32, dwell_ms: Option<i32>) {
    let added = sqlx::query(
        "INSERT INTO connected_served
             (user_id, status_id, served_at, dwell_ms, schema_version, features, score,
              exploration)
         VALUES ($1, $2, now() - make_interval(hours => $3), $4, 1, '{}', 0, false)",
    )
    .bind(reader.id)
    .bind(status.id)
    .bind(hours)
    .bind(dwell_ms)
    .execute(pool)
    .await
    .expect("the served row stores")
    .rows_affected();
    assert_eq!(added, 1, "one row");
}

/// A post served within the window is seen; an older serving is forgotten.
#[tokio::test]
async fn posts_served_within_a_day_are_seen() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let recent = post(&pool, &bob, "just shown").await;
    let skimmed = post(&pool, &bob, "scrolled past").await;
    let stale = post(&pool, &bob, "shown yesterday").await;
    let unserved = post(&pool, &bob, "never shown").await;
    serve(&pool, &alice, &recent, 1, None).await;
    serve(&pool, &alice, &skimmed, 1, Some(READ_DWELL_MS - 1)).await;
    serve(&pool, &alice, &stale, 25, Some(READ_DWELL_MS)).await;

    let candidates = loaded(&pool, &alice).await;

    assert!(find(&candidates, &recent).is_seen, "served an hour ago");
    assert!(find(&candidates, &skimmed).is_seen, "too short to be read");
    assert!(!find(&candidates, &stale).is_seen, "served 25 hours ago");
    assert!(!find(&candidates, &unserved).is_seen, "never served");
}

/// A served post the viewer dwelt on or opened anything of is left out.
#[tokio::test]
async fn read_posts_are_left_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let dwelt = post(&pool, &bob, "read").await;
    serve(&pool, &alice, &dwelt, 1, Some(READ_DWELL_MS)).await;
    for sql in [
        "UPDATE connected_served SET opened_thread = true WHERE status_id = $1",
        "UPDATE connected_served SET opened_media = true WHERE status_id = $1",
        "UPDATE connected_served SET opened_profile = true WHERE status_id = $1",
        "UPDATE connected_served SET opened_link = true WHERE status_id = $1",
    ] {
        let opened = post(&pool, &bob, "opened").await;
        serve(&pool, &alice, &opened, 1, None).await;
        touch(&pool, sql, opened.id).await;
    }
    let fresh = post(&pool, &bob, "new").await;

    assert_eq!(
        pooled(&pool, &alice).await,
        ids(&[&fresh]),
        "only the unread post"
    );
}

/// What another reader was served says nothing about the viewer.
#[tokio::test]
async fn another_readers_served_rows_do_not_count() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let carol = local_user(&pool, "carol").await;
    let skimmed = post(&pool, &bob, "shown to carol").await;
    let read = post(&pool, &bob, "read by carol").await;
    serve(&pool, &carol, &skimmed, 1, None).await;
    serve(&pool, &carol, &read, 1, Some(READ_DWELL_MS)).await;

    let candidates = loaded(&pool, &alice).await;

    assert!(!find(&candidates, &skimmed).is_seen, "not seen by alice");
    assert!(!find(&candidates, &read).is_seen, "nor read by her");
}
