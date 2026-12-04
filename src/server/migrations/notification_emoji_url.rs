//! The data move of `20261204140650_notification_emoji_url.sql`: reaction
//! notifications take the image of the reaction behind them.

use sqlx::AssertSqlSafe;

use crate::{
    config::TEST_BASE_URL,
    models::{
        emoji_reaction::{self, NewReaction},
        notification::{self, NewNotification, TYPE_EMOJI_REACTION, TYPE_FAVOURITE},
        status::{self, NewStatus},
    },
    test_fixtures::local_user,
};

/// The migration's own SQL, from its data move on: the column it adds is
/// already in the slot.
const MIGRATION_SQL: &str =
    include_str!("../../../migrations/20261204140650_notification_emoji_url.sql");

/// The image of the fixture's `:cat:`.
const CAT_URL: &str = "https://remote.example/emoji/cat.png";

/// One notification's `(emoji, emoji_url)`.
type EmojiColumns = (Option<String>, Option<String>);

/// Only a reaction notification with a pictured reaction behind it is filled.
#[tokio::test]
async fn reaction_notifications_take_their_reactions_image() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = local_user(&pool, "bob").await;
    let posted = status::insert(&pool, TEST_BASE_URL, &NewStatus::local(&alice, "a post"))
        .await
        .expect("the status fixture inserts");
    for (emoji, url) in [(":cat:", Some(CAT_URL)), ("👍", None)] {
        let _reaction = emoji_reaction::react(
            &pool,
            TEST_BASE_URL,
            &NewReaction {
                user_id: bob.id,
                status_id: posted.id,
                emoji,
                url,
            },
        )
        .await
        .expect("the reaction stores");
    }
    for (kind, emoji) in [
        (TYPE_EMOJI_REACTION, Some(":cat:")),
        (TYPE_EMOJI_REACTION, Some("👍")),
        (TYPE_FAVOURITE, None),
    ] {
        let _row = notification::create(
            &pool,
            &NewNotification {
                user_id: alice.id,
                from_account_id: bob.id,
                notification_type: kind,
                status_id: Some(posted.id),
                emoji,
                emoji_url: None,
                report_id: None,
                chat_message_id: None,
            },
        )
        .await
        .expect("the old notification stores");
    }

    let (_schema, data) = MIGRATION_SQL
        .split_once("UPDATE notifications")
        .expect("the migration moves data");
    // The SQL is the migration file's own text, a compile-time constant.
    let _migrated = sqlx::raw_sql(AssertSqlSafe(format!("UPDATE notifications{data}")))
        .execute(&pool)
        .await
        .expect("the data move runs");

    let filled: Vec<EmojiColumns> =
        sqlx::query_as("SELECT emoji, emoji_url FROM notifications ORDER BY id")
            .fetch_all(&pool)
            .await
            .expect("the notifications read");
    assert_eq!(
        filled,
        vec![
            (Some(":cat:".to_owned()), Some(CAT_URL.to_owned())),
            (Some("👍".to_owned()), None),
            (None, None),
        ],
        "the custom reaction is filled, the unicode one and the favourite are not"
    );
}
