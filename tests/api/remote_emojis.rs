//! Integration tests for `GET /api/v1/wired/remote_emojis`: the gate, which
//! rows are listed, the `domain` and `q` filters and the keyset paging.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::Value;
use sqlx::PgPool;
use wired_be::models::custom_emoji::{self, NewCustomEmoji};

use crate::common;

/// The route under test.
const PATH: &str = "/api/v1/wired/remote_emojis";

/// Every JSON key one listed emoji must carry, sorted.
const EXPECTED_KEYS: [&str; 7] = [
    "category",
    "domain",
    "shortcode",
    "static_url",
    "tags",
    "url",
    "visible_in_picker",
];

/// The app over `pool` and a `read` token of a fresh local user.
async fn app_and_token(pool: &PgPool) -> (Router, String) {
    let user = common::create_local_user(pool, "reader").await;
    let token = common::create_app_and_token(pool, &user, "read").await;
    (common::test_app(pool.clone()), token)
}

/// Records the remote emoji `shortcode` of `domain`, as ingest does.
async fn seed_remote(pool: &PgPool, shortcode: &str, domain: &str) {
    custom_emoji::upsert_remote(
        pool,
        shortcode,
        Some(domain),
        &format!("https://{domain}/emoji/{shortcode}.png"),
    )
    .await
    .expect("remote fixture emoji upserts");
}

/// The stored id of the emoji `shortcode` of `domain`.
async fn id_of_emoji(pool: &PgPool, shortcode: &str, domain: &str) -> uuid::Uuid {
    custom_emoji::get_by_shortcodes(pool, &[shortcode.to_owned()], Some(domain))
        .await
        .expect("the emoji lookup runs")
        .first()
        .expect("the fixture emoji exists")
        .id
}

/// The `200` body of `GET` [`PATH`] followed by `query`.
async fn list(app: &Router, token: &str, query: &str) -> Value {
    let response = common::api_get(app, Some(token), &format!("{PATH}{query}")).await;
    assert_eq!(response.status, StatusCode::OK, "the list answers {query}");
    response.json_value()
}

/// The `shortcode` of every element of `body`, in order.
fn shortcodes(body: &Value) -> Vec<&str> {
    body.as_array()
        .expect("the endpoint answers with a JSON array")
        .iter()
        .map(|emoji| {
            emoji["shortcode"]
                .as_str()
                .expect("every emoji carries its shortcode")
        })
        .collect()
}

/// An anonymous request is refused.
#[tokio::test]
async fn requires_a_token() {
    let db = common::test_db().await;
    let app = common::test_app(db.pool().clone());
    let response = common::api_get(&app, None, PATH).await;
    common::assert_answer(&response, StatusCode::UNAUTHORIZED, "an anonymous read");
}

/// A token without `read` is refused.
#[tokio::test]
async fn requires_the_read_scope() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let user = common::create_local_user(&pool, "writer").await;
    let token = common::create_app_and_token(&pool, &user, "write").await;
    let app = common::test_app(pool);
    let response = common::api_get(&app, Some(&token), PATH).await;
    common::assert_answer(&response, StatusCode::FORBIDDEN, "a write-only token");
}

/// Rows come back newest first, each with its domain and the entity keys.
#[tokio::test]
async fn lists_remote_emoji_newest_first_with_domain() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    seed_remote(&pool, "older", "one.example").await;
    seed_remote(&pool, "newer", "two.example").await;
    let (app, token) = app_and_token(&pool).await;

    let body = list(&app, &token, "").await;
    assert_eq!(shortcodes(&body), ["newer", "older"], "newest first");
    assert_eq!(body[0]["domain"], "two.example", "the origin host");
    assert_eq!(body[1]["domain"], "one.example", "the origin host");
    assert_eq!(
        body[0]["url"], "https://two.example/emoji/newer.png",
        "the image url"
    );
    assert_eq!(
        common::sorted_keys(&body[0]),
        EXPECTED_KEYS,
        "exact key set"
    );
}

/// Local, disabled and picker-hidden rows are not listed.
#[tokio::test]
async fn leaves_out_local_disabled_and_hidden_emoji() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let _local: custom_emoji::CustomEmoji = custom_emoji::upsert(
        &pool,
        &NewCustomEmoji::local("local", "https://test.example/emoji/local.png"),
    )
    .await
    .expect("local fixture emoji upserts");
    for (shortcode, disabled, visible_in_picker) in [
        ("listed", false, true),
        ("disabled", true, true),
        ("hidden", false, false),
    ] {
        let _stored: custom_emoji::CustomEmoji = custom_emoji::upsert(
            &pool,
            &NewCustomEmoji {
                domain: Some("remote.example".to_owned()),
                disabled,
                visible_in_picker,
                ..NewCustomEmoji::local(shortcode, "https://remote.example/emoji/a.png")
            },
        )
        .await
        .expect("remote fixture emoji upserts");
    }
    let (app, token) = app_and_token(&pool).await;

    let body = list(&app, &token, "").await;
    assert_eq!(shortcodes(&body), ["listed"], "only the usable remote one");
}

/// A rejected instance's emoji are hidden; a silenced one's are not.
#[tokio::test]
async fn leaves_out_rejected_instances() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    seed_remote(&pool, "kept", "fine.example").await;
    seed_remote(&pool, "muted", "quiet.example").await;
    seed_remote(&pool, "blocked", "evil.example").await;
    for (domain, action) in [("quiet.example", "silence"), ("evil.example", "reject")] {
        let inserted = sqlx::query(
            "INSERT INTO instance_policy_domains (domain, action, reason) VALUES ($1, $2, '')",
        )
        .bind(domain)
        .bind(action)
        .execute(&pool)
        .await
        .expect("the policy row inserts");
        assert_eq!(inserted.rows_affected(), 1, "the row is there");
    }
    let (app, token) = app_and_token(&pool).await;

    let body = list(&app, &token, "").await;
    assert_eq!(
        shortcodes(&body),
        ["muted", "kept"],
        "only a reject hides an instance's emoji"
    );
}

/// `domain` matches one host exactly, and blank filters are ignored.
#[tokio::test]
async fn filters_by_domain() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    seed_remote(&pool, "wanted", "one.example").await;
    seed_remote(&pool, "other", "two.example").await;
    let (app, token) = app_and_token(&pool).await;

    let body = list(&app, &token, "?domain=ONE.example").await;
    assert_eq!(shortcodes(&body), ["wanted"], "compared lowercased");
    let partial = list(&app, &token, "?domain=example").await;
    assert_eq!(shortcodes(&partial).len(), 0, "the match is exact");
    let blank = list(&app, &token, "?domain=&q=%20").await;
    assert_eq!(
        shortcodes(&blank),
        ["other", "wanted"],
        "blank filters count as absent"
    );
}

/// `q` is a literal, case-insensitive substring of the shortcode.
#[tokio::test]
async fn searches_shortcodes() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    seed_remote(&pool, "blobcat", "one.example").await;
    seed_remote(&pool, "fox", "one.example").await;
    seed_remote(&pool, "100%", "one.example").await;
    let (app, token) = app_and_token(&pool).await;

    let cats = list(&app, &token, "?q=Cat").await;
    assert_eq!(shortcodes(&cats), ["blobcat"], "a case-blind substring");
    let percent = list(&app, &token, "?q=%25").await;
    assert_eq!(shortcodes(&percent), ["100%"], "`%` matches only itself");
    let underscore = list(&app, &token, "?q=_").await;
    assert_eq!(shortcodes(&underscore).len(), 0, "`_` matches only itself");
}

/// One row a page, with cursor links that keep the filters.
#[tokio::test]
async fn pages_with_a_link_header() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    seed_remote(&pool, "catone", "one.example").await;
    seed_remote(&pool, "cattwo", "one.example").await;
    let newest = id_of_emoji(&pool, "cattwo", "one.example").await;
    let (app, token) = app_and_token(&pool).await;

    let response = common::api_get(
        &app,
        Some(&token),
        &format!("{PATH}?domain=one.example&q=cat&limit=1"),
    )
    .await;
    assert_eq!(response.status, StatusCode::OK, "the first page");
    assert_eq!(shortcodes(&response.json_value()), ["cattwo"], "one row");
    let expected =
        common::expected_link(PATH, &newest, &newest).replace('?', "?domain=one.example&q=cat&");
    assert_eq!(
        response.header("link"),
        Some(expected.as_str()),
        "both links keep the filters"
    );

    let next = list(
        &app,
        &token,
        &format!("?domain=one.example&q=cat&limit=1&max_id={newest}"),
    )
    .await;
    assert_eq!(shortcodes(&next), ["catone"], "the next page");
}

/// A page holds 80 rows by default and never more than 200.
#[tokio::test]
async fn caps_the_limit() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let inserted = sqlx::query(
        "INSERT INTO custom_emojis (id, shortcode, domain, image_url)
         SELECT gen_random_uuid(), 'emoji' || n, 'one.example',
                'https://one.example/emoji.png'
           FROM generate_series(1, 201) AS n",
    )
    .execute(&pool)
    .await
    .expect("the fixture rows insert");
    assert_eq!(inserted.rows_affected(), 201, "one more than the cap");
    let (app, token) = app_and_token(&pool).await;

    let capped = list(&app, &token, "?limit=500").await;
    assert_eq!(shortcodes(&capped).len(), 200, "capped at 200");
    let defaulted = list(&app, &token, "").await;
    assert_eq!(shortcodes(&defaulted).len(), 80, "80 by default");
}
