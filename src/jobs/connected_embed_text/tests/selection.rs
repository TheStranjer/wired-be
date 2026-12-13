//! Tests of which posts a run picks.

use super::*;
use crate::{
    models::{
        favourite::favourite,
        media_attachment::{self, NewMediaAttachment},
        status::Visibility,
    },
    test_fixtures::remote_user,
};

/// A post by the local account `author` with no text at all.
fn wordless(author: &User) -> NewStatus {
    NewStatus {
        user_id: author.id,
        local: true,
        ..NewStatus::default()
    }
}

/// A public post by the remote account `author`, numbered `number`.
async fn remote_post(pool: &PgPool, author: &User, number: u8) -> Status {
    let new_status = NewStatus {
        uri: Some(format!("https://remote.example/objects/{number}")),
        user_id: author.id,
        content: "<p>hello world</p>".to_owned(),
        visibility: Visibility::Public,
        ..NewStatus::default()
    };
    stored(pool, &new_status).await
}

/// `author` favourites the status `id`.
async fn like(pool: &PgPool, author: &User, id: Uuid) {
    let liked = favourite(pool, TEST_BASE_URL, author.id, id)
        .await
        .expect("the favourite stores");
    assert!(liked.is_some(), "the favourite is new");
}

/// Empties the rank table.
async fn unrank(pool: &PgPool) {
    sqlx::query("DELETE FROM post_rank_base")
        .execute(pool)
        .await
        .map(drop)
        .expect("the rank rows go");
}

/// The targets of a model nothing has a vector by.
async fn picked(pool: &PgPool) -> Vec<Uuid> {
    targets(pool, "model").await.expect("the targets read")
}

/// A post outside the rank table is embedded when a local user favourited it.
#[tokio::test]
async fn posts_local_users_liked_get_vectors() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let carol = remote_user(&pool, "carol").await;
    let liked = remote_post(&pool, &carol, 1).await;
    let liked_elsewhere = remote_post(&pool, &carol, 2).await;
    like(&pool, &alice, liked.id).await;
    like(&pool, &carol, liked_elsewhere.id).await;
    unrank(&pool).await;
    enable(&pool).await;
    let dir = model_dir();

    run(&state_with(&pool, Some(dir.path()))).await;

    let embedded: Vec<Uuid> = vectors(&pool).await.into_iter().map(|row| row.0).collect();
    assert_eq!(embedded, [liked.id], "only what a local user liked");
}

/// Boosts and replies of local users count, for thirty days.
#[tokio::test]
async fn posts_local_users_boosted_or_replied_to_are_targeted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let carol = remote_user(&pool, "carol").await;
    let boosted = remote_post(&pool, &carol, 1).await;
    let answered = remote_post(&pool, &carol, 2).await;
    let boosted_long_ago = remote_post(&pool, &carol, 3).await;
    for original in [&boosted_long_ago, &boosted] {
        let (_reblog, created) =
            status::create_reblog(&pool, TEST_BASE_URL, &alice, original, Visibility::Public)
                .await
                .expect("the reblog stores");
        assert!(created, "a new reblog");
    }
    sqlx::query(
        "UPDATE statuses SET inserted_at = now() - interval '31 days'
          WHERE reblog_of_id = $1",
    )
    .bind(boosted_long_ago.id)
    .execute(&pool)
    .await
    .map(drop)
    .expect("the reblog back-dates");
    let reply = NewStatus {
        in_reply_to_id: Some(answered.id),
        ..NewStatus::local(&alice, "birds")
    };
    let _reply: Status = stored(&pool, &reply).await;
    unrank(&pool).await;

    assert_eq!(
        sorted(picked(&pool).await),
        sorted(vec![boosted.id, answered.id]),
        "the fresh boost and the reply"
    );
}

/// Deleted posts and posts with nothing to say never take a place in a run.
#[tokio::test]
async fn posts_with_nothing_to_embed_are_not_targeted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let gone = post(&pool, &alice, "hello").await;
    like(&pool, &alice, gone.id).await;
    let deleted = status::soft_delete(&pool, gone.id)
        .await
        .expect("the delete runs");
    assert!(deleted.is_some(), "the post was live");
    let silent = stored(&pool, &wordless(&alice)).await;
    let described = stored(&pool, &wordless(&alice)).await;
    for (status_id, description) in [(silent.id, None), (described.id, Some("cats"))] {
        let image = NewMediaAttachment {
            status_id: Some(status_id),
            url: format!("{TEST_BASE_URL}/media/{status_id}.png"),
            content_type: "image/png".to_owned(),
            description: description.map(str::to_owned),
            ..NewMediaAttachment::default()
        };
        let row = media_attachment::insert(&pool, &image)
            .await
            .expect("the fixture image inserts");
        assert_eq!(row.status_id, Some(status_id), "attached to the post");
    }
    let warned = NewStatus {
        spoiler_text: "birds".to_owned(),
        ..wordless(&alice)
    };
    let warned = stored(&pool, &warned).await;

    let mut newest_first = sorted(vec![described.id, warned.id]);
    newest_first.reverse();
    assert_eq!(
        picked(&pool).await,
        newest_first,
        "the warning and the alt text only"
    );
}

/// A poll or a link card alone is something to say.
#[tokio::test]
async fn polls_and_cards_make_a_post_a_target() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let asked = stored(&pool, &wordless(&alice)).await;
    let linked = stored(&pool, &wordless(&alice)).await;
    sqlx::query("INSERT INTO polls (id, status_id, inserted_at) VALUES ($1, $2, now())")
        .bind(Uuid::now_v7())
        .bind(asked.id)
        .execute(&pool)
        .await
        .map(drop)
        .expect("the poll inserts");
    sqlx::query("INSERT INTO link_cards (url, status) VALUES ('https://remote.example/', 'ok')")
        .execute(&pool)
        .await
        .map(drop)
        .expect("the card inserts");
    sqlx::query("INSERT INTO status_cards (status_id, url) VALUES ($1, 'https://remote.example/')")
        .bind(linked.id)
        .execute(&pool)
        .await
        .map(drop)
        .expect("the card links");

    assert_eq!(
        sorted(picked(&pool).await),
        sorted(vec![asked.id, linked.id]),
        "both posts"
    );
}
