//! The one text per post the text model reads.
//!
//! Short posts carry little text, so the content warning, image
//! descriptions, the link card and the poll options join the body.

use std::collections::HashMap;

use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    error::AppResult,
    models::{
        link_card::{self, LinkCard},
        media_attachment::{self, MediaAttachment},
        poll::{self, PollOption},
        status::{self, Status},
    },
    util::sanitize::strip_html,
};

/// The most characters of composed text kept per post.
const MAX_CHARS: usize = 2000;

/// The `content_type` under which `raw_text` may be markup rather than prose.
const HTML_CONTENT_TYPE: &str = "text/html";

/// One text per status to embed, gathered from everything the post says.
///
/// Statuses that are gone, or that say nothing, are left out. The answer
/// keeps the order of `ids`.
///
/// # Errors
///
/// Any database failure (connection, decoding) arrives as
/// [`AppError::Database`](crate::error::AppError).
pub async fn compose_texts(pool: &PgPool, ids: &[Uuid]) -> AppResult<Vec<(Uuid, String)>> {
    let statuses: HashMap<Uuid, Status> = status::get_many(pool, ids)
        .await?
        .into_iter()
        .map(|row| (row.id, row))
        .collect();
    let media = media_attachment::for_statuses(pool, ids).await?;
    let cards = link_card::for_statuses(pool, ids).await?;
    let options = poll::options_for_statuses(pool, ids).await?;
    Ok(ids
        .iter()
        .filter_map(|id| {
            let text = compose(
                statuses.get(id)?,
                media.get(id).map_or_default(Vec::as_slice),
                cards.get(id),
                options.get(id).map_or_default(Vec::as_slice),
            )?;
            Some((*id, text))
        })
        .collect())
}

/// The composed text of one post, `None` when it says nothing.
fn compose(
    status: &Status,
    media: &[MediaAttachment],
    card: Option<&LinkCard>,
    options: &[PollOption],
) -> Option<String> {
    let body = body_text(status);
    let text = [status.spoiler_text.as_str(), body.as_str()]
        .into_iter()
        .chain(media.iter().filter_map(|item| item.description.as_deref()))
        .chain(card_field(card, "title"))
        .chain(card_field(card, "description"))
        .chain(options.iter().map(|option| option.title.as_str()))
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    (!text.is_empty()).then(|| text.chars().take(MAX_CHARS).collect())
}

/// The body as plain text: the stored source text, else the stripped content.
///
/// A source written as HTML is not plain text, so it is stripped too.
fn body_text(status: &Status) -> String {
    if status.raw_text.is_empty() || status.content_type == HTML_CONTENT_TYPE {
        strip_html(&status.content)
    } else {
        status.raw_text.clone()
    }
}

/// The string under `key` of the post's link card, if it has one.
fn card_field<'card>(card: Option<&'card LinkCard>, key: &str) -> Option<&'card str> {
    card?.card.as_ref()?.get(key).and_then(Value::as_str)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{
        config::TEST_BASE_URL,
        models::{
            media_attachment::NewMediaAttachment,
            poll::PollParams,
            status::{NewStatus, insert, soft_delete},
            user::User,
        },
        test_fixtures::local_user,
    };

    /// A post by `author` holding only the HTML `content`.
    fn html_post(author: &User, content: &str) -> NewStatus {
        NewStatus {
            user_id: author.id,
            content: content.to_owned(),
            local: true,
            ..NewStatus::default()
        }
    }

    /// Stores `new_status` and answers its id.
    async fn stored(pool: &PgPool, new_status: &NewStatus) -> Uuid {
        insert(pool, TEST_BASE_URL, new_status)
            .await
            .expect("the fixture status inserts")
            .id
    }

    /// Attaches an image described as `description` at `position`.
    async fn attach_image(pool: &PgPool, status_id: Uuid, position: i32, description: &str) {
        let image = NewMediaAttachment {
            status_id: Some(status_id),
            position,
            url: format!("{TEST_BASE_URL}/media/{position}.png"),
            content_type: "image/png".to_owned(),
            description: Some(description.to_owned()),
            ..NewMediaAttachment::default()
        };
        let row = media_attachment::insert(pool, &image)
            .await
            .expect("the fixture image inserts");
        assert_eq!(row.status_id, Some(status_id), "attached to the post");
    }

    /// The composed texts of `ids`.
    async fn composed(pool: &PgPool, ids: &[Uuid]) -> Vec<(Uuid, String)> {
        compose_texts(pool, ids).await.expect("the texts compose")
    }

    /// A post with only a body is that body stripped of markup.
    #[tokio::test]
    async fn a_plain_post_becomes_its_text() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = stored(&pool, &html_post(&alice, "<p>Hello <b>world</b></p>")).await;

        assert_eq!(
            composed(&pool, &[id]).await,
            vec![(id, "Hello world".to_owned())],
            "the markup is stripped"
        );
    }

    /// The source text wins over the content, unless the source is HTML.
    #[tokio::test]
    async fn the_source_text_is_preferred_unless_it_is_html() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let markdown = NewStatus {
            raw_text: "**bold** words".to_owned(),
            content_type: "text/markdown".to_owned(),
            ..html_post(&alice, "<p><strong>bold</strong> words</p>")
        };
        let html = NewStatus {
            raw_text: "<p>typed <i>markup</i></p>".to_owned(),
            content_type: HTML_CONTENT_TYPE.to_owned(),
            ..html_post(&alice, "<p>typed <i>markup</i></p>")
        };
        let first = stored(&pool, &markdown).await;
        let second = stored(&pool, &html).await;

        assert_eq!(
            composed(&pool, &[first, second]).await,
            vec![
                (first, "**bold** words".to_owned()),
                (second, "typed markup".to_owned()),
            ],
            "markdown keeps its source, HTML is stripped"
        );
    }

    /// Every part is joined in order, and the answer follows the asked ids.
    #[tokio::test]
    async fn everything_a_post_says_is_gathered_in_order() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let full = NewStatus {
            spoiler_text: "Spoilers".to_owned(),
            ..html_post(&alice, "<p>The body</p>")
        };
        let id = stored(&pool, &full).await;
        attach_image(&pool, id, 1, "Second image").await;
        attach_image(&pool, id, 0, "First image").await;
        let url = "https://example.test/article";
        let card = json!({"title": "Card title", "description": "Card description"});
        link_card::store(&pool, url, "ok", Some(&card))
            .await
            .expect("the card stores");
        link_card::link_status(&pool, id, url)
            .await
            .expect("the card links");
        let params = PollParams {
            options: vec!["Yes".to_owned(), "No".to_owned()],
            ..PollParams::default()
        };
        let mut conn = pool.acquire().await.expect("slot connection");
        let asked = poll::create(&mut conn, id, &params)
            .await
            .expect("the poll creates");
        drop(conn);
        let other = stored(&pool, &html_post(&alice, "<p>Another</p>")).await;

        assert_eq!(asked.status_id, id, "the poll is the post's");
        assert_eq!(
            composed(&pool, &[other, Uuid::now_v7(), id]).await,
            vec![
                (other, "Another".to_owned()),
                (
                    id,
                    "Spoilers\nThe body\nFirst image\nSecond image\nCard title\n\
                     Card description\nYes\nNo"
                        .to_owned()
                ),
            ],
            "asked order, unknown ids skipped, parts in order"
        );
    }

    /// Alt text alone is enough to embed.
    #[tokio::test]
    async fn an_image_only_post_with_alt_text_still_gets_a_text() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = stored(&pool, &html_post(&alice, "")).await;
        attach_image(&pool, id, 0, "A cat on a chair").await;

        assert_eq!(
            composed(&pool, &[id]).await,
            vec![(id, "A cat on a chair".to_owned())],
            "the description is the text"
        );
    }

    /// Blank parts and a failed link card leave nothing to embed.
    #[tokio::test]
    async fn a_post_with_nothing_to_say_is_left_out() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = stored(&pool, &html_post(&alice, "<p> </p>")).await;
        attach_image(&pool, id, 0, "  ").await;
        let url = "https://dead.test";
        link_card::store(&pool, url, "failed", None)
            .await
            .expect("the failure stores");
        link_card::link_status(&pool, id, url)
            .await
            .expect("the card links");

        assert!(composed(&pool, &[id]).await.is_empty(), "nothing to say");
        assert!(composed(&pool, &[]).await.is_empty(), "no ids, no texts");
    }

    /// The cap counts characters, not bytes.
    #[tokio::test]
    async fn long_texts_are_capped_by_characters() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = stored(&pool, &html_post(&alice, &"é".repeat(2500))).await;

        assert_eq!(
            composed(&pool, &[id]).await,
            vec![(id, "é".repeat(MAX_CHARS))],
            "two thousand characters are kept"
        );
    }

    /// A tombstone is not embedded, even with media still attached.
    #[tokio::test]
    async fn deleted_posts_are_left_out() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let pool = db.pool().clone();
        let alice = local_user(&pool, "alice").await;
        let id = stored(&pool, &html_post(&alice, "<p>Gone soon</p>")).await;
        attach_image(&pool, id, 0, "Still described").await;

        let tombstone = soft_delete(&pool, id).await.expect("the delete runs");

        assert!(tombstone.is_some(), "the post was live");
        assert!(composed(&pool, &[id]).await.is_empty(), "it is skipped");
    }
}
