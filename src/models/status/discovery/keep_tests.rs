//! Every local action on a discovery-only post keeps it for good; a remote one
//! through the model does not.

use sqlx::PgPool;
use uuid::Uuid;

use super::super::test_support::{BASE, mirrored, quote, remote_user, reply, user};
use super::mark_discovery_only;
use crate::{
    models::{
        bookmark,
        emoji_reaction::{self, NewReaction},
        favourite,
        filter::{self, NewFilter},
        follow,
        notification::{self, NewNotification, TYPE_MENTION},
        poll::{self, PollParams},
        report::{self, Category, NewReport},
        status::{NewStatus, Status, Visibility, create_reblog, insert},
        user::{Flag, NewUser, User, insert as insert_user},
    },
    test_db::test_db,
    test_fixtures::remote_new,
    util::id::new_id,
};

/// The emoji the reaction cases use.
const HEART: &str = "❤️";

/// A remote public post of `author`, marked discovery-only.
async fn discovery_post_by(pool: &PgPool, author: &User) -> Status {
    let uri = format!("https://remote.example/objects/{}", new_id());
    let row = insert(pool, BASE, &mirrored(author, &uri))
        .await
        .expect("a mirrored post inserts");
    let marked = mark_discovery_only(pool, row.id)
        .await
        .expect("the mark runs");
    assert!(marked, "an untouched remote post is a discovery");
    row
}

/// A discovery-only post of the remote account `bob`.
async fn discovery_post(pool: &PgPool) -> Status {
    let bob = remote_user(pool, "bob").await;
    discovery_post_by(pool, &bob).await
}

/// The stored discovery-only flag of status `id`.
async fn flag(pool: &PgPool, id: Uuid) -> bool {
    sqlx::query_scalar("SELECT discovery_only FROM statuses WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .expect("the flag reads")
}

/// The reaction of `who` to the status `status_id`.
fn heart(who: &User, status_id: Uuid) -> NewReaction<'static> {
    NewReaction {
        user_id: who.id,
        status_id,
        emoji: HEART,
        url: None,
    }
}

/// A local favourite keeps the post.
#[tokio::test]
async fn a_local_favourite_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let row = discovery_post(&pool).await;

    let _liked = favourite::favourite(&pool, BASE, alice.id, row.id)
        .await
        .expect("the favourite writes");

    assert!(!flag(&pool, row.id).await, "kept");
}

/// A local emoji reaction keeps the post.
#[tokio::test]
async fn a_local_reaction_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let row = discovery_post(&pool).await;

    let _reaction = emoji_reaction::react(&pool, BASE, &heart(&alice, row.id))
        .await
        .expect("the reaction writes");

    assert!(!flag(&pool, row.id).await, "kept");
}

/// A bookmark keeps the post.
#[tokio::test]
async fn a_bookmark_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let row = discovery_post(&pool).await;

    let _filed = bookmark::add(&pool, alice.id, row.id, None)
        .await
        .expect("the bookmark writes");

    assert!(!flag(&pool, row.id).await, "kept");
}

/// A local report citing the post keeps it.
#[tokio::test]
async fn a_report_keeps_the_cited_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let bob = remote_user(&pool, "bob").await;
    let row = discovery_post_by(&pool, &bob).await;
    let filing = NewReport {
        comment: String::new(),
        category: Category::Spam,
        forwarded: false,
        rule_ids: Vec::new(),
        status_ids: vec![row.id],
    };

    let _report = report::create(&pool, BASE, &alice, &bob, &filing)
        .await
        .expect("the report files");

    assert!(!flag(&pool, row.id).await, "kept");
}

/// Adding the post to a local filter keeps it.
#[tokio::test]
async fn a_filter_entry_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let row = discovery_post(&pool).await;
    let new = NewFilter {
        title: "hidden".to_owned(),
        context: vec!["home".to_owned()],
        ..NewFilter::default()
    };
    let mine = filter::create(&pool, alice.id, &new, &[])
        .await
        .expect("the filter writes");

    let entry = filter::status::insert(&pool, mine.id, row.id)
        .await
        .expect("the entry writes");

    assert!(entry.is_some(), "the entry is new");
    assert!(!flag(&pool, row.id).await, "kept");
}

/// A local vote on the post's poll keeps the post.
#[tokio::test]
async fn a_poll_vote_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let row = discovery_post(&pool).await;
    let params = PollParams {
        options: vec!["yes".to_owned(), "no".to_owned()],
        ..PollParams::default()
    };
    let mut conn = pool.acquire().await.expect("slot connection");
    let question = poll::create(&mut conn, row.id, &params)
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
    assert!(!flag(&pool, row.id).await, "kept");
}

/// A local reply keeps the post it answers.
#[tokio::test]
async fn a_local_reply_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let row = discovery_post(&pool).await;

    let _answer = reply(&pool, &alice, &row, "an answer").await;

    assert!(!flag(&pool, row.id).await, "kept");
}

/// A local reblog keeps the original.
#[tokio::test]
async fn a_local_reblog_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let row = discovery_post(&pool).await;

    let (_boost, created) = create_reblog(&pool, BASE, &alice, &row, Visibility::Public)
        .await
        .expect("the reblog writes");

    assert!(created, "the reblog is new");
    assert!(!flag(&pool, row.id).await, "kept");
}

/// A local quote keeps the quoted post.
#[tokio::test]
async fn a_local_quote_keeps_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let row = discovery_post(&pool).await;

    let _quoting = quote(&pool, &alice, row.id, "look at this").await;

    assert!(!flag(&pool, row.id).await, "kept");
}

/// A local follow of the author keeps every post of theirs.
#[tokio::test]
async fn following_the_author_keeps_all_their_posts() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let bob = remote_user(&pool, "bob").await;
    let first = discovery_post_by(&pool, &bob).await;
    let second = discovery_post_by(&pool, &bob).await;

    let _relation = follow::follow(&pool, BASE, &alice, &bob)
        .await
        .expect("the follow writes");

    assert!(!flag(&pool, first.id).await, "the first is kept");
    assert!(!flag(&pool, second.id).await, "the second is kept");
}

/// A follow still waiting for the author's answer keeps their posts too.
#[tokio::test]
async fn a_follow_request_keeps_them_too() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let erin = insert_user(
        &pool,
        &NewUser {
            locked: Flag::new(true),
            ..remote_new("erin")
        },
    )
    .await
    .expect("the locked remote fixture inserts");
    let row = discovery_post_by(&pool, &erin).await;

    let relation = follow::follow(&pool, BASE, &alice, &erin)
        .await
        .expect("the request writes");

    assert_eq!(relation.state, follow::FollowState::Pending, "waiting");
    assert!(!flag(&pool, row.id).await, "kept");
}

/// A notification naming the post keeps it.
#[tokio::test]
async fn a_notification_naming_the_post_keeps_it() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let row = discovery_post(&pool).await;

    let told = notification::create(
        &pool,
        &NewNotification {
            user_id: alice.id,
            from_account_id: row.user_id,
            notification_type: TYPE_MENTION,
            status_id: Some(row.id),
            emoji: None,
            emoji_url: None,
            report_id: None,
            chat_message_id: None,
        },
    )
    .await
    .expect("the notification inserts");

    assert_eq!(told.status_id, Some(row.id), "it names the post");
    assert!(!flag(&pool, row.id).await, "kept");
}

/// A remote account's like leaves the flag alone.
#[tokio::test]
async fn a_remote_like_does_not_keep_the_post() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let erin = remote_user(&pool, "erin").await;
    let row = discovery_post(&pool).await;

    let liked = favourite::favourite_like(
        &pool,
        erin.id,
        row.id,
        "https://remote.example/activities/like",
    )
    .await
    .expect("the like writes");

    assert!(liked.is_some(), "the like is stored");
    assert!(flag(&pool, row.id).await, "still a discovery");
}

/// A remote reply written through the model leaves the flag alone.
#[tokio::test]
async fn a_remote_reply_through_the_model_does_not_keep_it() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let erin = remote_user(&pool, "erin").await;
    let row = discovery_post(&pool).await;

    let answer = insert(
        &pool,
        BASE,
        &NewStatus {
            in_reply_to_id: Some(row.id),
            ..mirrored(&erin, "https://remote.example/objects/answer")
        },
    )
    .await
    .expect("a mirrored reply inserts");

    assert_eq!(answer.in_reply_to_id, Some(row.id), "it answers the post");
    assert!(flag(&pool, row.id).await, "still a discovery");
}

/// A remote account following the author leaves the flag alone.
#[tokio::test]
async fn a_remote_follow_does_not_keep_it() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let bob = remote_user(&pool, "bob").await;
    let erin = remote_user(&pool, "erin").await;
    let row = discovery_post_by(&pool, &bob).await;

    let _relation = follow::follow(&pool, BASE, &erin, &bob)
        .await
        .expect("the follow writes");

    assert!(flag(&pool, row.id).await, "still a discovery");
}

/// Withdrawing what cleared the flag does not bring it back.
#[tokio::test]
async fn the_flag_never_returns() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = user(&pool, "alice").await;
    let row = discovery_post(&pool).await;
    let _liked = favourite::favourite(&pool, BASE, alice.id, row.id)
        .await
        .expect("the favourite writes");
    let _reaction = emoji_reaction::react(&pool, BASE, &heart(&alice, row.id))
        .await
        .expect("the reaction writes");

    let unliked = favourite::unfavourite(&pool, alice.id, row.id)
        .await
        .expect("the unfavourite runs");
    let unreacted = emoji_reaction::unreact(&pool, alice.id, row.id, HEART)
        .await
        .expect("the unreact runs");

    assert!(unliked.is_some(), "the favourite went");
    assert!(unreacted.is_some(), "the reaction went");
    assert!(!flag(&pool, row.id).await, "still kept");
}
