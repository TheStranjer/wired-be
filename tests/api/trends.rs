//! The ranked trends over HTTP: `GET /api/v1/trends/statuses`,
//! `/api/v1/trends/tags` and its `/api/v1/trends` alias (WBE-1180).
//!
//! The ranking reads `post_rank_base`, so the fixtures set a post's counts and
//! recompute its row, and age or boost rows with SQL.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;
use wired_be::{
    config::TEST_BASE_URL,
    models::{
        hashtag, hashtag_follow, post_rank,
        status::{self, NewStatus, Status, Visibility},
        user::User,
    },
};

use crate::common;

/// The trending statuses.
const STATUSES: &str = "/api/v1/trends/statuses";
/// The trending tags.
const TAGS: &str = "/api/v1/trends/tags";
/// Mastodon's older spelling of [`TAGS`].
const ALIAS: &str = "/api/v1/trends";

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

/// Gives `post` `likes` favourites and recomputes its rank row.
async fn like(pool: &PgPool, post: &Status, likes: i32) {
    let changed = sqlx::query("UPDATE statuses SET favourites_count = $2 WHERE id = $1")
        .bind(post.id)
        .bind(likes)
        .execute(pool)
        .await
        .expect("the fixture count is written")
        .rows_affected();
    assert_eq!(changed, 1, "the fixture status is counted");
    post_rank::refresh(pool, post.id)
        .await
        .expect("the rank row recomputes");
}

/// A public post by `author` with `likes` favourites.
async fn liked_post(pool: &PgPool, author: &User, text: &str, likes: i32) -> Status {
    let post = common::create_status(pool, author, text, Visibility::Public).await;
    like(pool, &post, likes).await;
    post
}

/// Anonymous `GET` of `path`, which must answer 200.
async fn read(app: &Router, path: &str) -> common::TestResponse {
    let response = common::TestRequest::get(path).send(app).await;
    common::assert_answer(&response, StatusCode::OK, path);
    response
}

/// `GET` of `path` as `bearer`.
async fn read_as(app: &Router, bearer: &str, path: &str) -> common::TestResponse {
    common::TestRequest::get(path)
        .bearer(bearer)
        .send(app)
        .await
}

/// The status ids `path` answers anonymously, in order.
async fn ids(app: &Router, path: &str) -> Vec<String> {
    common::ids_of(&read(app, path).await.json_value())
}

/// The ids of `posts`, as entities spell them.
fn ids_as_text(posts: &[&Status]) -> Vec<String> {
    posts.iter().map(|post| post.id.to_string()).collect()
}

/// The tag names `path` answers anonymously, in order.
async fn names(app: &Router, path: &str) -> Vec<String> {
    read(app, path)
        .await
        .json::<Vec<Value>>()
        .iter()
        .map(|tag| {
            tag["name"]
                .as_str()
                .expect("every tag carries its name")
                .to_owned()
        })
        .collect()
}

/// The `Link` value of one trends page.
fn link(path: &str, offset: u32, limit: u32, rel: &str) -> String {
    format!("<{TEST_BASE_URL}{path}?offset={offset}&limit={limit}>; rel=\"{rel}\"")
}

/// Stores the Connected mode `off`.
async fn turn_connected_off(pool: &PgPool) {
    let stored = sqlx::query(
        "INSERT INTO config_entries (group_name, key, value)
         VALUES (':wired', ':connected', '{\"mode\":\"off\"}')",
    )
    .execute(pool)
    .await
    .expect("the mode stores")
    .rows_affected();
    assert_eq!(stored, 1, "one entry");
}

/// Asserts `path` lists something, then nothing and no link once the mode is off.
async fn assert_off_mode_empties(path: &str) {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let _first = liked_post(&pool, &alice, "#one", 2).await;
    let _second = liked_post(&pool, &alice, "#two", 1).await;
    let app = common::test_app(pool.clone());
    let page = format!("{path}?limit=1");
    let ranked = read(&app, &page).await;
    assert_eq!(ranked.json::<Vec<Value>>().len(), 1, "{path} is ranked");
    assert!(ranked.header("link").is_some(), "{path} links onward");

    turn_connected_off(&pool).await;

    let off = read(&app, &page).await;
    assert!(off.json::<Vec<Value>>().is_empty(), "{path} is empty");
    assert_eq!(off.header("link"), None, "{path} has no link");
}

/// Off mode empties the trending statuses.
#[tokio::test]
async fn trending_statuses_answer_an_empty_list_in_off_mode() {
    assert_off_mode_empties(STATUSES).await;
}

/// Off mode empties the trending tags.
#[tokio::test]
async fn trending_tags_answer_an_empty_list_in_off_mode() {
    assert_off_mode_empties(TAGS).await;
}

/// Off mode empties the older spelling of the tag listing too.
#[tokio::test]
async fn the_trends_alias_answers_an_empty_list_in_off_mode() {
    assert_off_mode_empties(ALIAS).await;
}

/// Engagement orders the posts, and a post without any does not trend.
#[tokio::test]
async fn trending_statuses_order_by_decayed_engagement() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let _quiet = liked_post(&pool, &alice, "quiet", 0).await;
    let two = liked_post(&pool, &alice, "two", 2).await;
    let five = liked_post(&pool, &alice, "five", 5).await;
    let app = common::test_app(pool);

    assert_eq!(
        ids(&app, STATUSES).await,
        ids_as_text(&[&five, &two]),
        "most engaged first, the unengaged post absent"
    );
}

/// A peer's boost alone puts a post in the listing.
#[tokio::test]
async fn a_peer_boost_trends_a_post_without_local_engagement() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let post = liked_post(&pool, &alice, "boosted elsewhere", 0).await;
    touch(
        &pool,
        "UPDATE post_rank_base SET peer_boost = 0.8 WHERE status_id = $1",
        post.id,
    )
    .await;
    let app = common::test_app(pool);

    assert_eq!(ids(&app, STATUSES).await, ids_as_text(&[&post]), "boosted");
}

/// Neither listing reads a post older than the window.
#[tokio::test]
async fn posts_older_than_48_hours_do_not_trend() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let post = liked_post(&pool, &alice, "#stale", 5).await;
    touch(
        &pool,
        "UPDATE post_rank_base SET posted_at = now() - interval '49 hours' WHERE status_id = $1",
        post.id,
    )
    .await;
    let app = common::test_app(pool);

    assert!(ids(&app, STATUSES).await.is_empty(), "the post aged out");
    assert!(names(&app, TAGS).await.is_empty(), "and so did its tag");
}

/// Only public posts are ranked, however much the others are favourited.
#[tokio::test]
async fn private_and_unlisted_posts_do_not_trend() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    for visibility in [Visibility::Unlisted, Visibility::Private] {
        let hidden = common::create_status(&pool, &alice, "#hidden", visibility).await;
        like(&pool, &hidden, 9).await;
    }
    let shown = liked_post(&pool, &alice, "shown", 1).await;
    let app = common::test_app(pool);

    assert_eq!(ids(&app, STATUSES).await, ids_as_text(&[&shown]), "public");
    assert!(names(&app, TAGS).await.is_empty(), "no hidden tag either");
}

/// A post of a rejected instance stays out; a silenced instance's does not.
#[tokio::test]
async fn rejected_instances_do_not_trend() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let mut posts = Vec::new();
    for host in ["bad.example", "quiet.example"] {
        let author = common::create_remote_user(&pool, "remote", host).await;
        let new = NewStatus {
            uri: Some(format!("https://{host}/notes/1")),
            local: false,
            ..NewStatus::local(&author, "from afar")
        };
        let post = status::insert(&pool, TEST_BASE_URL, &new)
            .await
            .expect("the remote status inserts");
        like(&pool, &post, 3).await;
        posts.push(post);
    }
    let inserted = sqlx::query(
        "INSERT INTO instance_policy_domains (domain, action)
         VALUES ('bad.example', 'reject'), ('quiet.example', 'silence')",
    )
    .execute(&pool)
    .await
    .expect("the policies insert")
    .rows_affected();
    assert_eq!(inserted, 2, "both policies are stored");
    let app = common::test_app(pool);

    let silenced = posts.get(1).expect("two posts were made");
    assert_eq!(
        ids(&app, STATUSES).await,
        ids_as_text(&[silenced]),
        "only the rejected instance is left out"
    );
}

/// Tombstones and deactivated authors are left out even while their rows remain.
#[tokio::test]
async fn deleted_posts_and_deactivated_authors_do_not_trend() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let bob = common::create_local_user(&pool, "bob").await;
    let gone = liked_post(&pool, &alice, "gone", 4).await;
    let _suspended = liked_post(&pool, &bob, "suspended", 4).await;
    touch(
        &pool,
        "UPDATE statuses SET deleted_at = now() WHERE id = $1",
        gone.id,
    )
    .await;
    touch(
        &pool,
        "UPDATE users SET is_active = false WHERE id = $1",
        bob.id,
    )
    .await;
    let app = common::test_app(pool);

    assert!(ids(&app, STATUSES).await.is_empty(), "neither trends");
}

/// The status listing pages by offset, linking both ways.
#[tokio::test]
async fn statuses_page_by_offset_with_links() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let mut ranked = Vec::new();
    for likes in 1..=25 {
        ranked.push(
            liked_post(&pool, &alice, "ranked", likes)
                .await
                .id
                .to_string(),
        );
    }
    ranked.reverse();
    assert_eq!(ranked.len(), 25, "the fixture ranking");
    let app = common::test_app(pool);

    let first = read(&app, &format!("{STATUSES}?limit=10")).await;
    assert_eq!(
        common::ids_of(&first.json_value()),
        ranked[..10],
        "the ten most engaged"
    );
    assert_eq!(
        first.header("link"),
        Some(link(STATUSES, 10, 10, "next").as_str()),
        "a full first page links onward only"
    );

    let second = read(&app, &format!("{STATUSES}?limit=10&offset=10")).await;
    assert_eq!(
        common::ids_of(&second.json_value()),
        ranked[10..20],
        "the next ten"
    );
    let both = format!(
        "{}, {}",
        link(STATUSES, 20, 10, "next"),
        link(STATUSES, 0, 10, "prev")
    );
    assert_eq!(second.header("link"), Some(both.as_str()), "both ways");

    let last = read(&app, &format!("{STATUSES}?limit=10&offset=20")).await;
    assert_eq!(
        common::ids_of(&last.json_value()),
        ranked[20..],
        "the last five"
    );
    assert_eq!(
        last.header("link"),
        Some(link(STATUSES, 10, 10, "prev").as_str()),
        "a short page links back only"
    );

    assert_eq!(ids(&app, STATUSES).await.len(), 20, "the default page");
    let all = read(&app, &format!("{STATUSES}?limit=100")).await;
    assert_eq!(all.json::<Vec<Value>>().len(), 25, "under the cap of 40");
    assert_eq!(all.header("link"), None, "a short first page has no links");
    assert_eq!(
        ids(&app, &format!("{STATUSES}?limit=0")).await.len(),
        1,
        "the limit is clamped up to one"
    );
}

/// The tag listing defaults to ten, caps at twenty, and links by offset.
#[tokio::test]
async fn trending_tags_page_by_offset_with_links() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let text: Vec<String> = (0..25).map(|index| format!("#tag{index}")).collect();
    let _post = liked_post(&pool, &alice, &text.join(" "), 0).await;
    let app = common::test_app(pool);

    let default = read(&app, TAGS).await;
    assert_eq!(default.json::<Vec<Value>>().len(), 10, "the default page");
    assert_eq!(
        default.header("link"),
        Some(link(TAGS, 10, 10, "next").as_str()),
        "a full page links onward"
    );
    assert_eq!(
        names(&app, &format!("{TAGS}?limit=100")).await.len(),
        20,
        "the cap"
    );
    let tail = read(&app, &format!("{ALIAS}?offset=20")).await;
    assert_eq!(tail.json::<Vec<Value>>().len(), 5, "the rest");
    assert_eq!(
        tail.header("link"),
        Some(link(ALIAS, 10, 10, "prev").as_str()),
        "the link keeps the requested path"
    );
}

/// Reach across authors beats volume from one.
#[tokio::test]
async fn trending_tags_count_distinct_authors() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    for nickname in ["alice", "bob", "carol"] {
        let author = common::create_local_user(&pool, nickname).await;
        let _post = liked_post(&pool, &author, "#wide", 0).await;
    }
    let dave = common::create_local_user(&pool, "dave").await;
    for _ in 0..5 {
        let _post = liked_post(&pool, &dave, "#loud", 7).await;
    }
    let app = common::test_app(pool);

    assert_eq!(
        names(&app, TAGS).await,
        ["wide", "loud"],
        "three authors outrank one"
    );
}

/// Each tag carries its week of usage as strings.
#[tokio::test]
async fn trending_tags_carry_a_seven_day_history() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let _post = liked_post(&pool, &alice, "#week", 0).await;
    let app = common::test_app(pool);

    let tags = read(&app, TAGS).await.json_value();
    let history = tags[0]["history"].as_array().expect("history is an array");
    assert_eq!(history.len(), 7, "seven days");
    let mut uses = Vec::new();
    for entry in history {
        for key in ["day", "uses", "accounts"] {
            assert!(entry[key].is_string(), "`{key}` is a string");
        }
        uses.push(entry["uses"].as_str().expect("uses is a string"));
    }
    assert_eq!(
        uses.iter().filter(|count| **count == "1").count(),
        1,
        "the one use is counted on one day"
    );
}

/// `/api/v1/trends` answers what `/api/v1/trends/tags` does.
#[tokio::test]
async fn trends_is_an_alias_of_trends_tags() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let _post = liked_post(&pool, &alice, "#alias", 0).await;
    let app = common::test_app(pool);

    let alias = read(&app, ALIAS).await.json_value();
    assert_eq!(alias, read(&app, TAGS).await.json_value(), "the same body");
    assert_eq!(alias[0]["name"], "alias", "and it is not empty");
}

/// No token is needed, and an anonymous tag has no `following` key.
#[tokio::test]
async fn anonymous_reads_work() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let post = liked_post(&pool, &alice, "#open", 1).await;
    let app = common::test_app(pool);

    assert_eq!(
        ids(&app, STATUSES).await,
        ids_as_text(&[&post]),
        "the post trends"
    );
    for path in [TAGS, ALIAS] {
        let tags = read(&app, path).await.json_value();
        assert_eq!(tags[0]["name"], "open", "{path}");
        assert_eq!(tags[0].get("following"), None, "{path} has no viewer");
    }
}

/// An instance restricting anonymous status reads keeps them out of the trends.
#[tokio::test]
async fn restricted_activities_are_hidden_from_anonymous_readers() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let post = liked_post(&pool, &alice, "members only", 1).await;
    let token = common::create_app_and_token(&pool, &alice, "read").await;
    let app = common::test_app_with_restricted_areas(pool, &["activities_local"]);

    assert!(ids(&app, STATUSES).await.is_empty(), "closed to strangers");
    let authed = read_as(&app, &token, STATUSES).await;
    common::assert_answer(&authed, StatusCode::OK, "a user token");
    assert_eq!(
        common::ids_of(&authed.json_value()),
        ids_as_text(&[&post]),
        "open to a user"
    );
}

/// A presented user token needs `read:statuses` for posts and `read` for tags.
#[tokio::test]
async fn a_user_token_without_read_is_403() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let writer = common::create_app_and_token(&pool, &alice, "write").await;
    let narrow = common::create_app_and_token(&pool, &alice, "read:statuses").await;
    let app = common::test_app(pool);

    let statuses = read_as(&app, &writer, STATUSES).await;
    common::assert_answer(&statuses, StatusCode::FORBIDDEN, "statuses");
    common::assert_error(
        &statuses,
        "Insufficient permissions: read:statuses.",
        "statuses",
    );
    let granted = read_as(&app, &narrow, STATUSES).await;
    common::assert_answer(&granted, StatusCode::OK, "read:statuses reads posts");
    for token in [&writer, &narrow] {
        for path in [TAGS, ALIAS] {
            let refused = read_as(&app, token, path).await;
            common::assert_answer(&refused, StatusCode::FORBIDDEN, path);
            common::assert_error(&refused, "Insufficient permissions: read.", path);
        }
    }
}

/// A `limit` or `offset` that is not a whole number is refused by name.
#[tokio::test]
async fn a_non_numeric_limit_is_422() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());

    for path in [STATUSES, TAGS] {
        for (query, name) in [
            ("limit=ten", "limit"),
            ("limit=-1", "limit"),
            ("offset=1.5", "offset"),
        ] {
            let target = format!("{path}?{query}");
            let refused = common::TestRequest::get(&target).send(&app).await;
            common::assert_answer(&refused, StatusCode::UNPROCESSABLE_ENTITY, &target);
            common::assert_error(&refused, &format!("{name} must be a whole number"), &target);
        }
    }
}

/// A user sees which trending tags they follow.
#[tokio::test]
async fn following_reflects_the_viewer() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let alice = common::create_local_user(&pool, "alice").await;
    let _post = liked_post(&pool, &alice, "#followed #other", 0).await;
    let followed = hashtag::get_by_name(&pool, "followed")
        .await
        .expect("the tag reads")
        .expect("the post made the tag");
    let new = hashtag_follow::follow(&pool, alice.id, followed.id)
        .await
        .expect("the follow is stored");
    assert_eq!(new, 1, "a first follow");
    let token = common::create_app_and_token(&pool, &alice, "read").await;
    let app = common::test_app(pool);

    let response = read_as(&app, &token, TAGS).await;
    common::assert_answer(&response, StatusCode::OK, "the viewer's tags");
    let tags = response.json::<Vec<Value>>();
    assert_eq!(tags.len(), 2, "both tags trend");
    for tag in tags {
        assert_eq!(
            tag["following"],
            tag["name"] == "followed",
            "following is the viewer's own"
        );
    }
}
