//! WBE-1158: a quote post's fallback link never makes a link card.

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use axum::{Router, extract::State, http::header, response::IntoResponse, routing::get};
use serde_json::json;
use sqlx::{AssertSqlSafe, PgPool};
use tokio::net::TcpListener;
use uuid::Uuid;

use super::*;
use crate::{
    config::{Config, TEST_BASE_URL},
    http_client::HttpClient,
    models::{status::NewStatus, user::User},
    test_fixtures::{local_user, remote_user},
};

/// The migration's own SQL, a compile-time constant.
const MIGRATION_SQL: &str =
    include_str!("../../../migrations/20261206145351_drop_quote_fallback_cards.sql");

/// The handler's attempt info: the first of however many the job gets.
const FIRST_ATTEMPT: AttemptInfo = AttemptInfo {
    attempts: 1,
    max_attempts: 5,
};

/// The minimal Open Graph page the mock server serves.
const PAGE: &str = r#"<html><head><meta property="og:title" content="Mock"></head></html>"#;

/// Serves [`PAGE`], counting every hit.
async fn counted_page(State(hits): State<Arc<AtomicUsize>>) -> impl IntoResponse {
    let _before = hits.fetch_add(1, Ordering::SeqCst);
    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], PAGE)
}

/// A mock page server: its URL and hit counter.
async fn mock_page() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route("/page", get(counted_page))
        .with_state(Arc::clone(&hits));
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("free loopback port");
    let url = format!(
        "http://{}/page",
        listener.local_addr().expect("bound address")
    );
    let _serving = tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, app).await {
            tracing::debug!("mock card server stopped: {err}");
        }
    });
    (url, hits)
}

/// Test state over `pool` with the loopback-tolerant client.
fn state(pool: &PgPool) -> AppState {
    AppState {
        http_client: HttpClient::new_for_tests("Wired (https://test.example)"),
        ..AppState::for_tests(pool.clone(), Config::for_tests())
    }
}

/// A mirrored post by `author` whose `uri` is `uri` and `url` is `url`.
async fn original(pool: &PgPool, author: &User, uri: &str, url: &str) -> Status {
    let new = NewStatus {
        uri: Some(uri.to_owned()),
        url: Some(url.to_owned()),
        user_id: author.id,
        content: "<p>original</p>".to_owned(),
        raw_text: "original".to_owned(),
        ..NewStatus::default()
    };
    status::insert(pool, TEST_BASE_URL, &new)
        .await
        .expect("the original inserts")
}

/// A local post by `author` quoting `quoted` with the HTML `content`.
async fn quoting(pool: &PgPool, author: &User, quoted: Uuid, content: &str) -> Status {
    let new = NewStatus {
        content: content.to_owned(),
        quote_of_id: Some(quoted),
        ..NewStatus::local(author, "quote")
    };
    status::insert(pool, TEST_BASE_URL, &new)
        .await
        .expect("the quote inserts")
}

/// The card URLs linked to `status_id`.
async fn linked(pool: &PgPool, status_id: Uuid) -> Vec<String> {
    sqlx::query_scalar::<_, String>("SELECT url FROM status_cards WHERE status_id = $1")
        .bind(status_id)
        .fetch_all(pool)
        .await
        .expect("the link table reads")
}

#[test]
fn a_quote_inline_paragraph_alone_has_no_link() {
    let html = r#"<p>words</p><p class="quote-inline">RE: <a href="https://q.test/objects/1" rel="ugc">q.test/objects/1</a></p>"#;
    assert_eq!(first_link(html), None, "the fallback is not a page link");
}

#[test]
fn a_normal_link_before_or_after_the_fallback_wins() {
    let fallback = r#"<p class="quote-inline">RE: <a href="https://q.test/o/1">q</a></p>"#;
    let before = format!(r#"<p><a href="https://real.test/a">a</a></p>{fallback}"#);
    let after = format!(r#"{fallback}<p><a href="https://real.test/b">b</a></p>"#);
    assert_eq!(first_link(&before).as_deref(), Some("https://real.test/a"));
    assert_eq!(first_link(&after).as_deref(), Some("https://real.test/b"));
}

#[test]
fn pleroma_spans_and_mixed_class_lists_are_skipped_too() {
    let span = r#"<span class="quote-inline">RE: <a href="https://q.test/o/1">q</a></span>"#;
    let mixed = r#"<p class="foo quote-inline">RE: <a href="https://q.test/o/1">q</a></p>"#;
    assert_eq!(first_link(span), None, "a Pleroma span");
    assert_eq!(first_link(mixed), None, "a class list with other tokens");
}

#[test]
fn a_deeply_nested_fallback_anchor_is_skipped() {
    let html = r#"<p class="quote-inline"><span><a href="https://q.test/o/1">q</a></span></p>"#;
    assert_eq!(first_link(html), None, "an ancestor, not only the parent");
}

#[test]
fn a_similar_class_name_is_not_the_fallback() {
    let html = r#"<p class="quote-inline-x"><a href="https://real.test/a">a</a></p>"#;
    assert_eq!(
        first_link(html).as_deref(),
        Some("https://real.test/a"),
        "the class token must match exactly"
    );
}

#[tokio::test]
async fn a_quote_whose_only_link_is_the_quoted_url_gets_no_card() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = remote_user(&pool, "bob").await;
    let (page, hits) = mock_page().await;
    let orig = original(&pool, &bob, "https://remote.example/ap/1", &page).await;
    let html = format!(r#"<p>RE: <a href="{page}">{page}</a></p>"#);
    let quote = quoting(&pool, &alice, orig.id, &html).await;

    let outcome = handle_fetch(state(&pool), FIRST_ATTEMPT, job_args(quote.id)).await;

    assert_eq!(outcome, Ok(()), "nothing to fetch completes the job");
    assert_eq!(linked(&pool, quote.id).await, Vec::<String>::new());
    assert_eq!(
        hits.load(Ordering::SeqCst),
        0,
        "the quoted page is not fetched"
    );
}

#[tokio::test]
async fn a_quote_linking_the_quoted_uri_gets_no_card_either() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = remote_user(&pool, "bob").await;
    let (page, hits) = mock_page().await;
    let orig = original(&pool, &bob, &page, "https://remote.example/@bob/1").await;
    let html = format!(r#"<p>RE: <a href="{page}">{page}</a></p>"#);
    let quote = quoting(&pool, &alice, orig.id, &html).await;

    let outcome = handle_fetch(state(&pool), FIRST_ATTEMPT, job_args(quote.id)).await;

    assert_eq!(outcome, Ok(()), "the uri is skipped like the url");
    assert_eq!(linked(&pool, quote.id).await, Vec::<String>::new());
    assert_eq!(hits.load(Ordering::SeqCst), 0, "nothing was fetched");
}

#[tokio::test]
async fn a_quote_with_another_link_gets_a_card_for_that_link() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = remote_user(&pool, "bob").await;
    let (other, other_hits) = mock_page().await;
    let (quoted_page, quoted_hits) = mock_page().await;
    let orig = original(&pool, &bob, "https://remote.example/ap/1", &quoted_page).await;
    let html = format!(
        r#"<p>RE: <a href="{quoted_page}">q</a></p><p>see <a href="{other}">other</a></p>"#
    );
    let quote = quoting(&pool, &alice, orig.id, &html).await;

    let outcome = handle_fetch(state(&pool), FIRST_ATTEMPT, job_args(quote.id)).await;

    assert_eq!(outcome, Ok(()), "the pass completes");
    assert_eq!(linked(&pool, quote.id).await, vec![other], "the other link");
    assert_eq!(other_hits.load(Ordering::SeqCst), 1, "fetched once");
    assert_eq!(
        quoted_hits.load(Ordering::SeqCst),
        0,
        "the quoted page never"
    );
}

#[tokio::test]
async fn a_quote_whose_original_is_gone_still_gets_a_card_for_its_link() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = remote_user(&pool, "bob").await;
    let (page, _hits) = mock_page().await;
    let orig = original(
        &pool,
        &bob,
        "https://remote.example/ap/1",
        "https://x.test/1",
    )
    .await;
    let html = format!(r#"<p><a href="{page}">page</a></p>"#);
    let quote = quoting(&pool, &alice, orig.id, &html).await;
    let _deleted = sqlx::query("DELETE FROM statuses WHERE id = $1")
        .bind(orig.id)
        .execute(&pool)
        .await
        .expect("the original is removed");

    let outcome = handle_fetch(state(&pool), FIRST_ATTEMPT, job_args(quote.id)).await;

    assert_eq!(outcome, Ok(()), "no quoted row means no extra skip");
    assert_eq!(linked(&pool, quote.id).await, vec![page]);
}

#[tokio::test]
async fn the_migration_drops_only_cards_of_the_quoted_posts_own_urls() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let alice = local_user(&pool, "alice").await;
    let bob = remote_user(&pool, "bob").await;
    let uri = "https://remote.example/ap/1";
    let url = "https://remote.example/@bob/1";
    let unrelated = "https://real.test/page";
    let orig = original(&pool, &bob, uri, url).await;
    let quoting_uri = quoting(&pool, &alice, orig.id, "<p>a</p>").await;
    let quoting_page = quoting(&pool, &alice, orig.id, "<p>b</p>").await;
    let other = quoting(&pool, &alice, orig.id, "<p>c</p>").await;
    let plain = NewStatus::local(&alice, "not a quote");
    let plain = status::insert(&pool, TEST_BASE_URL, &plain)
        .await
        .expect("the plain post inserts");
    for (row, card) in [
        (&quoting_uri, uri),
        (&quoting_page, url),
        (&other, unrelated),
        (&plain, uri),
    ] {
        link_card::store(&pool, card, STATUS_OK, Some(&json!({"title": "t"})))
            .await
            .expect("the cache seeds");
        link_card::link_status(&pool, row.id, card)
            .await
            .expect("the link seeds");
    }

    let _migrated = sqlx::raw_sql(AssertSqlSafe(MIGRATION_SQL.to_owned()))
        .execute(&pool)
        .await
        .expect("the migration runs");

    assert_eq!(linked(&pool, quoting_uri.id).await, Vec::<String>::new());
    assert_eq!(linked(&pool, quoting_page.id).await, Vec::<String>::new());
    assert_eq!(linked(&pool, other.id).await, vec![unrelated.to_owned()]);
    assert_eq!(
        linked(&pool, plain.id).await,
        vec![uri.to_owned()],
        "a status that quotes nothing keeps its card"
    );
}
