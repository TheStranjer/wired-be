//! Tests of the Matrix rate-limit layer: the 429 shape, the keying and the
//! unchanged Mastodon refusal.

use std::{collections::BTreeMap, net::SocketAddr, sync::Arc, time::Duration};

use axum::{
    Router,
    body::Body,
    extract::ConnectInfo,
    http::{Request, StatusCode, header::AUTHORIZATION},
    response::Response,
    routing::post,
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::{PgPool, postgres::PgPoolOptions};
use tower::ServiceExt as _;

use super::*;
use crate::{
    config::{Config, Toggle},
    models::{
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
        user::{NewUser, insert},
    },
    rate_limit::{Clock, ManualClock, RateLimit, RateLimiter, rate_limit},
};

/// The guarded handler: a plain 200.
async fn ok() -> StatusCode {
    StatusCode::OK
}

/// A bucket table of `(name, max, window seconds)` entries.
fn table(entries: &[(&str, u64, u64)]) -> BTreeMap<String, RateLimit> {
    entries
        .iter()
        .map(|(name, max, secs)| {
            (
                (*name).to_owned(),
                RateLimit {
                    max: *max,
                    window: Duration::from_secs(*secs),
                },
            )
        })
        .collect()
}

/// A pool that never connects, for tests whose requests carry no token.
fn lazy_pool() -> PgPool {
    PgPoolOptions::new()
        .connect_lazy("postgres://localhost/unused")
        .expect("a lazy pool needs no database")
}

/// The application state: `limits` over `clock`, the limiter on or off, `db` behind it.
fn make_state(
    limits: &BTreeMap<String, RateLimit>,
    clock: &Arc<ManualClock>,
    enabled: bool,
    db: PgPool,
) -> AppState {
    let mut config = Config::for_tests();
    config.rate_limit.limits = limits.clone();
    config.rate_limit.enabled = Toggle::new(enabled);
    let owned = Arc::clone(clock);
    let time: Arc<dyn Clock> = owned;
    AppState {
        rate_limiter: Arc::new(RateLimiter::with_clock(limits, time)),
        ..AppState::for_tests(db, config)
    }
}

/// One Matrix route per bucket kind plus a Mastodon route in `authentication`.
fn make_app(state: &AppState) -> Router {
    Router::new()
        .route(
            "/message",
            post(ok).layer(matrix_rate_limit(state, MATRIX_MESSAGE)),
        )
        .route(
            "/login",
            post(ok).layer(matrix_rate_limit(state, MATRIX_LOGIN)),
        )
        .route(
            "/mastodon",
            post(ok).layer(rate_limit(state, "authentication")),
        )
        .with_state(state.clone())
}

/// A `POST path` from socket peer `peer`, presenting `token` when given.
fn post_from(path: &str, peer: &str, token: Option<&str>) -> Request<Body> {
    let mut builder = Request::post(path).extension(ConnectInfo(
        peer.parse::<SocketAddr>().expect("the test peer parses"),
    ));
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    builder.body(Body::empty()).expect("the request is valid")
}

/// The JSON body of `response`.
async fn json_of(response: Response) -> Value {
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body collects")
        .to_bytes();
    serde_json::from_slice(&bytes).expect("the body is JSON")
}

/// A live user token for `nickname`, minted through the models.
async fn login(pool: &PgPool, nickname: &str) -> String {
    let user = insert(
        pool,
        &NewUser::local(nickname, &format!("https://test.example/users/{nickname}")),
    )
    .await
    .expect("user fixture inserts");
    let client = create_app(
        pool,
        &NewOauthApp {
            client_name: format!("{nickname} client"),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: Some(user.id),
        },
    )
    .await
    .expect("app fixture inserts");
    create_token(
        pool,
        &NewToken {
            user_id: Some(user.id),
            app_id: client.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token fixture inserts")
    .token
}

/// The spec's constants, and the buckets keying: registration and login by
/// address, everything else by user.
#[test]
fn bucket_names_and_keying() {
    assert_eq!(MATRIX_MESSAGE, "matrix_message", "message bucket");
    assert_eq!(MATRIX_JOIN, "matrix_join", "join bucket");
    assert_eq!(MATRIX_REGISTRATION, "matrix_registration", "registration");
    assert_eq!(MATRIX_LOGIN, "matrix_login", "login bucket");
    assert_eq!(MATRIX_MEDIA_UPLOAD, "matrix_media_upload", "upload bucket");
    assert_eq!(MATRIX_REPORT, "matrix_report", "report bucket");
    assert_eq!(MATRIX_PREVIEW_URL, "matrix_preview_url", "preview bucket");
    for per_ip in [MATRIX_REGISTRATION, MATRIX_LOGIN] {
        assert_eq!(keying_of(per_ip), Keying::Client, "{per_ip} is per IP");
    }
    for per_user in [
        MATRIX_MESSAGE,
        MATRIX_JOIN,
        MATRIX_MEDIA_UPLOAD,
        MATRIX_REPORT,
        MATRIX_PREVIEW_URL,
    ] {
        assert_eq!(
            keying_of(per_user),
            Keying::Subject,
            "{per_user} is per user"
        );
    }
}

/// Over the limit the answer is a Matrix 429 with `retry_after_ms` and a
/// `Retry-After` in seconds, shrinking as the window ages.
#[tokio::test]
async fn refusal_is_a_matrix_429_with_retry_after() {
    let clock = Arc::new(ManualClock::new());
    let state = make_state(
        &table(&[(MATRIX_MESSAGE, 1, 10)]),
        &clock,
        true,
        lazy_pool(),
    );
    let app = make_app(&state);
    let first = app
        .clone()
        .oneshot(post_from("/message", "203.0.113.1:1", None))
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK, "the first request fits");
    assert!(
        first.headers().get("retry-after").is_none(),
        "an allowed answer has no Retry-After"
    );
    let refused = app
        .clone()
        .oneshot(post_from("/message", "203.0.113.1:1", None))
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "over limit"
    );
    assert_eq!(refused.headers()["retry-after"], "10", "whole seconds");
    assert_eq!(
        json_of(refused).await,
        json!({
            "errcode": "M_LIMIT_EXCEEDED",
            "error": "Too Many Requests",
            "retry_after_ms": 10_000
        }),
        "the spec's body"
    );
    clock.advance(Duration::from_secs(4));
    let later = app
        .clone()
        .oneshot(post_from("/message", "203.0.113.1:1", None))
        .await
        .unwrap();
    assert_eq!(later.headers()["retry-after"], "6", "the window has aged");
    assert_eq!(json_of(later).await["retry_after_ms"], 6_000, "in ms too");
    clock.advance(Duration::from_secs(6));
    let reopened = app
        .oneshot(post_from("/message", "203.0.113.1:1", None))
        .await
        .unwrap();
    assert_eq!(reopened.status(), StatusCode::OK, "the next window opens");
}

/// A per-IP bucket counts the address even when requests present tokens,
/// and keeps other addresses apart.
#[tokio::test]
async fn per_ip_bucket_ignores_tokens_and_separates_addresses() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let clock = Arc::new(ManualClock::new());
    let state = make_state(&table(&[(MATRIX_LOGIN, 1, 10)]), &clock, true, pool.clone());
    let app = make_app(&state);
    let first = login(&pool, "matrixlimit-ip-first").await;
    let second = login(&pool, "matrixlimit-ip-second").await;
    let opener = app
        .clone()
        .oneshot(post_from("/login", "203.0.113.1:1", Some(&first)))
        .await
        .unwrap();
    assert_eq!(opener.status(), StatusCode::OK, "the address's first try");
    let other_user = app
        .clone()
        .oneshot(post_from("/login", "203.0.113.1:2", Some(&second)))
        .await
        .unwrap();
    assert_eq!(
        other_user.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "another user on the same address shares its window"
    );
    let other_address = app
        .oneshot(post_from("/login", "203.0.113.2:1", Some(&first)))
        .await
        .unwrap();
    assert_eq!(
        other_address.status(),
        StatusCode::OK,
        "the same user on another address has a fresh window"
    );
}

/// A per-user bucket counts the user across addresses and keeps other
/// users and anonymous callers apart.
#[tokio::test]
async fn per_user_bucket_follows_the_user_across_addresses() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let pool = db.pool().clone();
    let clock = Arc::new(ManualClock::new());
    let state = make_state(
        &table(&[(MATRIX_MESSAGE, 1, 10)]),
        &clock,
        true,
        pool.clone(),
    );
    let app = make_app(&state);
    let first = login(&pool, "matrixlimit-user-first").await;
    let second = login(&pool, "matrixlimit-user-second").await;
    let opener = app
        .clone()
        .oneshot(post_from("/message", "203.0.113.1:1", Some(&first)))
        .await
        .unwrap();
    assert_eq!(opener.status(), StatusCode::OK, "the user's first send");
    let elsewhere = app
        .clone()
        .oneshot(post_from("/message", "203.0.113.2:2", Some(&first)))
        .await
        .unwrap();
    assert_eq!(
        elsewhere.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "the user's window is spent whatever the address"
    );
    let twin = app
        .clone()
        .oneshot(post_from("/message", "203.0.113.1:1", Some(&second)))
        .await
        .unwrap();
    assert_eq!(
        twin.status(),
        StatusCode::OK,
        "another user, another window"
    );
    let anonymous = app
        .oneshot(post_from("/message", "203.0.113.1:1", None))
        .await
        .unwrap();
    assert_eq!(
        anonymous.status(),
        StatusCode::OK,
        "an anonymous caller counts by address"
    );
}

/// A Mastodon route on the same limiter keeps its `{"error":"Throttled"}` refusal.
#[tokio::test]
async fn mastodon_routes_keep_their_refusal_shape() {
    let clock = Arc::new(ManualClock::new());
    let limits = table(&[("authentication", 1, 10), (MATRIX_MESSAGE, 1, 10)]);
    let app = make_app(&make_state(&limits, &clock, true, lazy_pool()));
    let opener = app
        .clone()
        .oneshot(post_from("/mastodon", "203.0.113.1:1", None))
        .await
        .unwrap();
    assert_eq!(opener.status(), StatusCode::OK, "the first request fits");
    let refused = app
        .clone()
        .oneshot(post_from("/mastodon", "203.0.113.1:1", None))
        .await
        .unwrap();
    assert_eq!(
        refused.status(),
        StatusCode::TOO_MANY_REQUESTS,
        "over limit"
    );
    assert_eq!(refused.headers()["retry-after"], "10", "Retry-After");
    assert_eq!(
        refused.headers()["x-ratelimit-limit"],
        "1",
        "the limit header stays"
    );
    assert_eq!(
        json_of(refused).await,
        json!({"error": "Throttled"}),
        "the Mastodon body, not a Matrix one"
    );
    let matrix = app
        .oneshot(post_from("/message", "203.0.113.1:1", None))
        .await
        .unwrap();
    assert_eq!(
        matrix.status(),
        StatusCode::OK,
        "the buckets count apart: the Matrix route still has its budget"
    );
}

/// A disabled limiter and an unlisted bucket let every request through.
#[tokio::test]
async fn disabled_or_unlisted_buckets_pass_through() {
    let clock = Arc::new(ManualClock::new());
    for (limits, enabled) in [
        (table(&[(MATRIX_MESSAGE, 1, 10)]), false),
        (BTreeMap::new(), true),
    ] {
        let app = make_app(&make_state(&limits, &clock, enabled, lazy_pool()));
        for _ in 0..3 {
            let answer = app
                .clone()
                .oneshot(post_from("/message", "203.0.113.1:1", None))
                .await
                .unwrap();
            assert_eq!(answer.status(), StatusCode::OK, "nothing limits");
        }
    }
}
