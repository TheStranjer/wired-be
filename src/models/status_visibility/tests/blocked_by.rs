//! Rule 2 and its exception: a blocker's status stays visible when it is
//! addressed to the viewer.

use sqlx::PgPool;

use super::{BASE, clause_ids, direct, filter_visible, local, post, private_mentioning, reblog};
use crate::models::{
    block,
    status::{NewStatus, Status, Visibility, insert as insert_status},
    status_visibility::can_view,
    user::User,
};

/// Inserts `author`'s reply of `visibility` to `parent`, with no mention row.
async fn reply_to(pool: &PgPool, author: &User, parent: &Status, visibility: Visibility) -> Status {
    insert_status(
        pool,
        BASE,
        &NewStatus {
            visibility,
            in_reply_to_id: Some(parent.id),
            in_reply_to_account_id: Some(parent.user_id),
            ..NewStatus::local(author, "a reply")
        },
    )
    .await
    .expect("a reply inserts")
}

/// Inserts `author`'s public post mentioning `mentioned`.
async fn public_mentioning(pool: &PgPool, author: &User, mentioned: &User) -> Status {
    insert_status(
        pool,
        BASE,
        &NewStatus {
            visibility: Visibility::Public,
            mentioned_user_ids: vec![mentioned.id],
            ..NewStatus::local(author, "a public mention")
        },
    )
    .await
    .expect("a public post with a mention inserts")
}

/// Stores `blocker`'s block of `viewer`.
async fn blocks(pool: &PgPool, blocker: &User, viewer: &User) {
    block::block(pool, BASE, blocker, viewer)
        .await
        .map(drop)
        .expect("the block stores");
}

/// Asserts that all three readers answer `visible` for `viewer` on `status`.
async fn assert_readers(pool: &PgPool, status: &Status, viewer: &User, visible: bool) {
    assert_eq!(
        can_view(pool, status, Some(viewer)).await.unwrap(),
        visible,
        "can_view"
    );
    let kept = filter_visible(pool, vec![status.clone()], Some(viewer))
        .await
        .expect("the batch filter runs");
    assert_eq!(!kept.is_empty(), visible, "filter_visible");
    assert_eq!(
        clause_ids(pool, Some(viewer)).await.contains(&status.id),
        visible,
        "the clause"
    );
}

/// Rule 2 still holds for a post that does not address the viewer.
#[tokio::test]
async fn a_blockers_public_post_that_does_not_address_the_viewer_stays_hidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local(&pool, "alice").await;
    let bob = local(&pool, "bob").await;
    let status = post(&pool, &alice, Visibility::Public, "not for bob").await;
    blocks(&pool, &alice, &bob).await;

    assert_readers(&pool, &status, &bob, false).await;
}

/// A reply to the viewer's post, with no mention row, stays visible.
#[tokio::test]
async fn a_blockers_public_reply_to_the_viewers_post_is_visible() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local(&pool, "alice").await;
    let bob = local(&pool, "bob").await;
    let parent = post(&pool, &bob, Visibility::Public, "bob's post").await;
    let reply = reply_to(&pool, &alice, &parent, Visibility::Public).await;
    blocks(&pool, &alice, &bob).await;

    assert_readers(&pool, &reply, &bob, true).await;
}

/// A public post mentioning the viewer stays visible.
#[tokio::test]
async fn a_blockers_public_post_mentioning_the_viewer_is_visible() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local(&pool, "alice").await;
    let bob = local(&pool, "bob").await;
    let status = public_mentioning(&pool, &alice, &bob).await;
    blocks(&pool, &alice, &bob).await;

    assert_readers(&pool, &status, &bob, true).await;
}

/// A direct message to the viewer stays visible.
#[tokio::test]
async fn a_blockers_direct_message_to_the_viewer_is_visible() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local(&pool, "alice").await;
    let bob = local(&pool, "bob").await;
    let dm = direct(&pool, &alice, &[&bob]).await;
    blocks(&pool, &alice, &bob).await;

    assert_readers(&pool, &dm, &bob, true).await;
}

/// The exception lifts rule 2 only: rule 5 still hides an unmentioned
/// non-follower's private reply.
#[tokio::test]
async fn a_blockers_private_reply_without_a_mention_stays_hidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local(&pool, "alice").await;
    let bob = local(&pool, "bob").await;
    let parent = post(&pool, &bob, Visibility::Public, "bob's post").await;
    let reply = reply_to(&pool, &alice, &parent, Visibility::Private).await;
    blocks(&pool, &alice, &bob).await;

    assert_readers(&pool, &reply, &bob, false).await;
}

/// A private post that mentions the viewer is visible past the block.
#[tokio::test]
async fn a_blockers_private_mention_of_the_viewer_is_visible() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local(&pool, "alice").await;
    let bob = local(&pool, "bob").await;
    let status = private_mentioning(&pool, &alice, &[&bob]).await;
    blocks(&pool, &alice, &bob).await;

    assert_readers(&pool, &status, &bob, true).await;
}

/// A reply to a third account's post does not address the viewer.
#[tokio::test]
async fn a_blockers_reply_to_someone_else_stays_hidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local(&pool, "alice").await;
    let bob = local(&pool, "bob").await;
    let carol = local(&pool, "carol").await;
    let parent = post(&pool, &carol, Visibility::Public, "carol's post").await;
    let reply = reply_to(&pool, &alice, &parent, Visibility::Public).await;
    blocks(&pool, &alice, &bob).await;

    assert_readers(&pool, &reply, &bob, false).await;
}

/// Rule 7 applies the exception to the original: a reblog of a blocker's
/// mention of the viewer is visible to them.
#[tokio::test]
async fn a_reblog_of_a_blockers_mention_of_the_viewer_is_visible() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local(&pool, "alice").await;
    let bob = local(&pool, "bob").await;
    let carol = local(&pool, "carol").await;
    let original = public_mentioning(&pool, &alice, &bob).await;
    let boosted = reblog(&pool, &carol, &original).await;
    blocks(&pool, &alice, &bob).await;

    assert_readers(&pool, &boosted, &bob, true).await;
}
