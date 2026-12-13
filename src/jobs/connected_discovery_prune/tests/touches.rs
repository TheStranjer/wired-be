//! One survival case per way something local touches a discovery post.

use super::*;
use crate::{
    models::{
        bookmark,
        emoji_reaction::{self, NewReaction},
        follow,
        notification::{self, NewNotification, TYPE_MENTION},
        poll::{self, PollParams},
        status::Visibility,
    },
    services::ingest::{IngestOutcome, ingest_note},
};

/// A local favourite keeps the post.
#[tokio::test]
async fn a_favourited_post_survives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let post = discovery_post(&pool, 49).await;
    let _liked = favourite(&pool, TEST_BASE_URL, alice.id, post.id)
        .await
        .expect("the favourite writes");

    assert_survives(&pool, post.id).await;
}

/// A local emoji reaction keeps the post.
#[tokio::test]
async fn a_reacted_post_survives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let post = discovery_post(&pool, 49).await;
    let reaction = NewReaction {
        user_id: alice.id,
        status_id: post.id,
        emoji: "❤️",
        url: None,
    };
    let _reacted = emoji_reaction::react(&pool, TEST_BASE_URL, &reaction)
        .await
        .expect("the reaction writes");

    assert_survives(&pool, post.id).await;
}

/// A bookmark keeps the post.
#[tokio::test]
async fn a_bookmarked_post_survives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let post = discovery_post(&pool, 49).await;
    let _filed = bookmark::add(&pool, alice.id, post.id, None)
        .await
        .expect("the bookmark writes");

    assert_survives(&pool, post.id).await;
}

/// A local vote keeps the post that asked.
#[tokio::test]
async fn a_voted_poll_survives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let post = discovery_post(&pool, 49).await;
    let params = PollParams {
        options: vec!["yes".to_owned(), "no".to_owned()],
        ..PollParams::default()
    };
    let mut conn = pool.acquire().await.expect("slot connection");
    let question = poll::create(&mut conn, post.id, &params)
        .await
        .expect("the poll writes");
    drop(conn);
    let choices = poll::options(&pool, question.id)
        .await
        .expect("the options read");
    let choice = choices.first().expect("the poll has options").id;
    let cast = poll::cast_vote(&pool, question.id, alice.id, &[choice])
        .await
        .expect("the vote writes");
    assert!(cast, "the ballot is recorded");

    assert_survives(&pool, post.id).await;
}

/// A local reply keeps the post it answers, and stays itself.
#[tokio::test]
async fn a_replied_to_post_survives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let post = discovery_post(&pool, 49).await;
    let reply = status::insert(
        &pool,
        TEST_BASE_URL,
        &NewStatus {
            in_reply_to_id: Some(post.id),
            ..NewStatus::local(&alice, "an answer")
        },
    )
    .await
    .expect("the reply inserts");

    assert_survives(&pool, post.id).await;
    assert!(status_exists(&pool, reply.id).await, "the reply stays");
}

/// A local reblog keeps the original.
#[tokio::test]
async fn a_reblogged_post_survives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let post = discovery_post(&pool, 49).await;
    let (boost, _created) =
        status::create_reblog(&pool, TEST_BASE_URL, &alice, &post, Visibility::Public)
            .await
            .expect("the reblog writes");

    assert_survives(&pool, post.id).await;
    assert!(status_exists(&pool, boost.id).await, "the reblog stays");
}

/// A local quote keeps the quoted post.
#[tokio::test]
async fn a_quoted_post_survives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let post = discovery_post(&pool, 49).await;
    let _quoting = status::insert(
        &pool,
        TEST_BASE_URL,
        &NewStatus {
            quote_of_id: Some(post.id),
            ..NewStatus::local(&alice, "look at this")
        },
    )
    .await
    .expect("the quote inserts");

    assert_survives(&pool, post.id).await;
}

/// A local follow of the author keeps the post.
#[tokio::test]
async fn a_post_whose_author_is_followed_survives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let post = discovery_post(&pool, 49).await;
    let author = account(&pool, post.user_id).await;
    let _relation = follow::follow(&pool, TEST_BASE_URL, &alice, &author)
        .await
        .expect("the follow writes");

    assert_survives(&pool, post.id).await;
}

/// A notification naming the post keeps it.
#[tokio::test]
async fn a_post_named_by_a_notification_survives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let alice = local_user(&pool, "alice").await;
    let post = discovery_post(&pool, 49).await;
    let _told = notification::create(
        &pool,
        &NewNotification {
            user_id: alice.id,
            from_account_id: post.user_id,
            notification_type: TYPE_MENTION,
            status_id: Some(post.id),
            emoji: None,
            emoji_url: None,
            report_id: None,
            chat_message_id: None,
        },
    )
    .await
    .expect("the notification inserts");

    assert_survives(&pool, post.id).await;
}

/// A redelivered `Create` of the post keeps it.
#[tokio::test]
async fn a_delivered_post_survives() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = crawling_pool(&db).await;
    let post = discovery_post(&pool, 49).await;
    let author = account(&pool, post.user_id).await;
    let object = json!({
        "id": post.uri,
        "type": "Note",
        "attributedTo": author.ap_id,
        "to": ["https://www.w3.org/ns/activitystreams#Public"],
        "content": "<p>delivered</p>",
        "published": "2024-02-01T10:00:00.000Z",
    });
    let outcome = ingest_note(&app_state(&pool), &author, &object)
        .await
        .expect("the delivery folds");
    assert!(
        matches!(outcome, IngestOutcome::Existing(_)),
        "the stored row is restated: {outcome:?}"
    );

    assert_survives(&pool, post.id).await;
}
