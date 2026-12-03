//! Pleroma's explicit addressing: the accounts a create body's `to` list
//! names, which replace the mentions the post would otherwise link.

use uuid::Uuid;

use crate::{error::AppResult, models::user, state::AppState};

/// The most `to` entries one body is read for.
///
/// The rest are ignored, so a body cannot make one lookup arbitrarily large.
pub(super) const MAX_ADDRESSED: usize = 100;

/// The accounts `to` addresses, in its order and each once.
///
/// Its first [`MAX_ADDRESSED`] entries are read, a leading `@` dropped, and
/// looked up by nickname; unknown names are skipped and the `poster` is left
/// out.
///
/// # Errors
///
/// Any database failure behind the lookup, as [`crate::error::AppError::Database`].
pub(super) async fn addressed_ids(
    state: &AppState,
    poster: Uuid,
    to: &[String],
) -> AppResult<Vec<Uuid>> {
    let names: Vec<String> = to
        .iter()
        .take(MAX_ADDRESSED)
        .map(|name| name.trim_start_matches('@').to_owned())
        .collect();
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let ids = user::ids_by_nicknames(&state.db, &names).await?;
    Ok(ids.into_iter().filter(|id| *id != poster).collect())
}

#[cfg(test)]
mod tests {
    use sqlx::PgPool;

    use super::*;
    use crate::{
        models::user::User,
        services::create_status::{
            CreateStatusParams,
            test_support::{created, mention_ids, posted, replying, state, stored, user},
        },
    };

    /// The cast of these tests and the post `bob` made for `alice` to answer.
    struct Scene {
        /// The service state over the test pool.
        app_state: AppState,
        /// The replier.
        alice: User,
        /// The parent's author.
        bob: User,
        /// The first account the parent names.
        carol: User,
        /// The second account the parent names.
        dave: User,
        /// The id of `bob`'s post.
        parent: Uuid,
    }

    /// `alice`, `bob`, `carol`, `dave` and `erin`, plus `bob`'s post naming
    /// `carol` and `dave`.
    async fn scene(pool: &PgPool) -> Scene {
        let app_state = state(pool);
        let alice = user(pool, "alice").await;
        let bob = user(pool, "bob").await;
        let carol = user(pool, "carol").await;
        let dave = user(pool, "dave").await;
        let _erin = user(pool, "erin").await;
        let posted_parent = created(&app_state, &bob, posted("hi @carol @dave")).await;
        let parent = stored(pool, &posted_parent).await.id;
        Scene {
            app_state,
            alice,
            bob,
            carol,
            dave,
            parent,
        }
    }

    /// `body` with `names` as its `to` list.
    fn to(body: CreateStatusParams, names: &[&str]) -> CreateStatusParams {
        CreateStatusParams {
            to: Some(names.iter().map(|name| (*name).to_owned()).collect()),
            ..body
        }
    }

    /// The mention links of the post `alice` creates from `body`.
    async fn linked(pool: &PgPool, scene: &Scene, body: CreateStatusParams) -> Vec<Uuid> {
        let answer = created(&scene.app_state, &scene.alice, body).await;
        let row = stored(pool, &answer).await;
        mention_ids(pool, row.id).await
    }

    #[tokio::test]
    async fn to_replaces_the_texts_and_the_parents_mentions() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let scene = scene(pool).await;
        let body = to(replying("@erin thanks", scene.parent), &["carol"]);

        let answer = created(&scene.app_state, &scene.alice, body).await;
        let row = stored(pool, &answer).await;

        assert_eq!(
            mention_ids(pool, row.id).await,
            vec![scene.carol.id],
            "only the listed account is linked"
        );
        assert_eq!(row.in_reply_to_id, Some(scene.parent), "still threaded");
        assert_eq!(
            row.in_reply_to_account_id,
            Some(scene.bob.id),
            "and still answering the parent's author"
        );
    }

    #[tokio::test]
    async fn to_drops_the_poster_unknown_names_and_repeats_and_tolerates_an_at() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let scene = scene(pool).await;
        let body = to(
            replying("sure", scene.parent),
            &["@dave", "Carol", "ghost", "dave", "alice"],
        );

        assert_eq!(
            linked(pool, &scene, body).await,
            vec![scene.dave.id, scene.carol.id],
            "list order, each account once, never the poster"
        );
    }

    #[tokio::test]
    async fn to_reaches_a_remote_mirror_by_its_full_nickname() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let scene = scene(pool).await;
        let dora = crate::test_fixtures::remote_user(pool, "dora").await;
        let body = to(replying("hello", scene.parent), &["dora@remote.example"]);

        assert_eq!(
            linked(pool, &scene, body).await,
            vec![dora.id],
            "the mirror is named by `nick@host`"
        );
    }

    #[tokio::test]
    async fn an_empty_to_addresses_nobody() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let scene = scene(pool).await;
        let body = to(replying("@erin quietly", scene.parent), &[]);

        let answer = created(&scene.app_state, &scene.alice, body).await;
        let row = stored(pool, &answer).await;

        assert!(
            mention_ids(pool, row.id).await.is_empty(),
            "an empty list links no one"
        );
        assert_eq!(row.in_reply_to_id, Some(scene.parent), "still threaded");
    }

    #[tokio::test]
    async fn to_past_the_cap_is_not_read() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let scene = scene(pool).await;
        let mut names: Vec<String> = (0..MAX_ADDRESSED)
            .map(|index| format!("ghost{index:03}"))
            .collect();
        names.push("carol".to_owned());
        let body = CreateStatusParams {
            to: Some(names),
            ..replying("crowded", scene.parent)
        };

        assert!(
            linked(pool, &scene, body).await.is_empty(),
            "the entry past the cap is ignored"
        );
    }

    #[tokio::test]
    async fn to_on_a_root_post_replaces_its_text_mentions() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let scene = scene(pool).await;
        let body = to(posted("@carol hello"), &["dave"]);

        assert_eq!(
            linked(pool, &scene, body).await,
            vec![scene.dave.id],
            "the list wins over the text"
        );
    }

    #[tokio::test]
    async fn a_conversation_replys_participants_still_join_after_to() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let scene = scene(pool).await;
        let opener = CreateStatusParams {
            visibility: Some("direct".to_owned()),
            ..posted("@alice @carol psst")
        };
        let _opened = created(&scene.app_state, &scene.bob, opener).await;
        let side = sqlx::query_scalar::<_, Uuid>(
            "SELECT id FROM conversation_participations WHERE user_id = $1",
        )
        .bind(scene.alice.id)
        .fetch_one(pool)
        .await
        .expect("alice has her side of the thread");
        let body = CreateStatusParams {
            in_reply_to_conversation_id: Some(side.to_string()),
            ..to(posted("answering"), &["dave"])
        };

        let ids = linked(pool, &scene, body).await;

        assert_eq!(ids.first(), Some(&scene.dave.id), "the list leads");
        assert!(
            ids.contains(&scene.bob.id) && ids.contains(&scene.carol.id),
            "and the participants join behind it"
        );
    }

    #[tokio::test]
    async fn without_to_a_reply_keeps_its_auto_mentions() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool();
        let scene = scene(pool).await;
        let body = replying("default", scene.parent);

        assert_eq!(
            linked(pool, &scene, body).await,
            vec![scene.bob.id, scene.carol.id, scene.dave.id],
            "the parent's author and mentions, as before"
        );
    }
}
