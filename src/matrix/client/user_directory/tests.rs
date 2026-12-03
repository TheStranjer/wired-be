//! Tests of the user directory search, through the area's own router.

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use axum::{
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::{USER_DIRECTORY_BUCKET, router};
use crate::{
    config::{Config, Toggle},
    models::{
        matrix_account, matrix_device, matrix_profile,
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
        user,
    },
    rate_limit::{RateLimit, RateLimiter},
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state_with,
};

/// A Matrix-capable account with an access token.
struct Signed {
    /// The account's row ID.
    id: Uuid,
    /// The Matrix user ID of the account.
    user_id: String,
    /// The `Authorization` header value of its token.
    bearer: String,
}

/// Test state with the rate limiter off, searching every local user.
///
/// The tests here are about matching and ordering; who is visible through
/// rooms is tested with the model and over the whole router.
fn quiet_state(pool: &PgPool) -> AppState {
    app_state_with(pool, |config: &mut Config| {
        config.rate_limit.enabled = Toggle::new(false);
        config.matrix.user_directory_search_all_users = Toggle::new(true);
    })
}

/// Sends one search to the router, reporting status and JSON body.
async fn search(state: &AppState, bearer: Option<&str>, body: &Value) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method("POST")
        .uri("/v3/user_directory/search")
        .header(CONTENT_TYPE, "application/json");
    if let Some(value) = bearer {
        builder = builder.header(AUTHORIZATION, value);
    }
    let response = router(state)
        .with_state(state.clone())
        .oneshot(
            builder
                .body(Body::from(body.to_string()))
                .expect("a request"),
        )
        .await
        .expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body reads")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// A successful search as `Signed`'s user.
async fn search_ok(state: &AppState, who: &Signed, body: &Value) -> Value {
    let (status, answer) = search(state, Some(&who.bearer), body).await;
    assert_eq!(status, StatusCode::OK, "search answers: {answer}");
    answer
}

/// The user IDs of a search answer, in order.
fn ids(answer: &Value) -> Vec<&str> {
    answer["results"]
        .as_array()
        .expect("results is an array")
        .iter()
        .map(|found| found["user_id"].as_str().expect("a user_id"))
        .collect()
}

/// An access token of `user_id`, as its string and row id.
async fn issue_token(pool: &PgPool, user_id: Uuid) -> (String, Uuid) {
    let app = create_app(
        pool,
        &NewOauthApp {
            client_name: "matrix-client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("app");
    let token = create_token(
        pool,
        &NewToken {
            user_id: Some(user_id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    (token.token, token.id)
}

/// A user named `nickname` with a Matrix identity, a device and a token.
///
/// `display_name`, when given, becomes the account's display name.
async fn signed(
    pool: &PgPool,
    state: &AppState,
    nickname: &str,
    display_name: Option<&str>,
) -> Signed {
    let account = local_user(pool, nickname).await;
    if let Some(name) = display_name {
        let renamed = user::update_display_name(pool, &account, name)
            .await
            .expect("rename");
        assert!(renamed.is_some(), "the account was renamed");
    }
    let (token, token_id) = issue_token(pool, account.id).await;
    let wrote = matrix_account::insert_new(pool, account.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, account.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, account.id, "DEVICE1", token_id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        id: account.id,
        user_id: format!("@{nickname}:{}", state.config.matrix.server_name),
        bearer: format!("Bearer {token}"),
    }
}

/// Stores a membership row of `user_id` in `room_id`.
async fn membership(
    pool: &PgPool,
    room_id: &str,
    user_id: &str,
    state: &str,
    profile: (Option<&str>, Option<&str>),
) {
    sqlx::query(
        "INSERT INTO matrix_memberships
             (room_id, user_id, membership, event_id, stream_ordering, sender,
              display_name, avatar_url)
         VALUES ($1, $2, $3, $4, 1, $2, $5, $6)",
    )
    .bind(room_id)
    .bind(user_id)
    .bind(state)
    .bind(format!("${room_id}{user_id}"))
    .bind(profile.0)
    .bind(profile.1)
    .execute(pool)
    .await
    .map(drop)
    .expect("membership inserts");
}

#[tokio::test]
async fn local_users_are_found_by_localpart_display_name_and_full_id() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let seeker = signed(db.pool(), &state, "dir_seeker", None).await;
    let alice = signed(db.pool(), &state, "dir_alice", Some("Alice Wonder")).await;
    let bobby = signed(db.pool(), &state, "dir_bobby", Some("Robert Builder")).await;
    matrix_profile::set_avatar_mxc(db.pool(), alice.id, "mxc://test.example/alice")
        .await
        .expect("avatar");

    let by_localpart = search_ok(&state, &seeker, &json!({"search_term": "dir_ali"})).await;
    assert_eq!(ids(&by_localpart), [alice.user_id.as_str()], "localpart");
    assert_eq!(
        by_localpart["results"][0],
        json!({
            "user_id": alice.user_id,
            "display_name": "Alice Wonder",
            "avatar_url": "mxc://test.example/alice",
        }),
        "the result carries the name and the avatar"
    );
    assert_eq!(by_localpart["limited"], false, "nothing was cut off");

    let by_name = search_ok(&state, &seeker, &json!({"search_term": "WONDER"})).await;
    assert_eq!(ids(&by_name), [alice.user_id.as_str()], "word of the name");
    let by_both_words = search_ok(&state, &seeker, &json!({"search_term": "alice won"})).await;
    assert_eq!(ids(&by_both_words), [alice.user_id.as_str()], "two words");
    let not_both = search_ok(&state, &seeker, &json!({"search_term": "alice builder"})).await;
    assert!(ids(&not_both).is_empty(), "every word has to match");
    let inside_word = search_ok(&state, &seeker, &json!({"search_term": "onder"})).await;
    assert!(ids(&inside_word).is_empty(), "names match on word prefixes");

    let by_id = search_ok(&state, &seeker, &json!({"search_term": bobby.user_id})).await;
    assert_eq!(ids(&by_id), [bobby.user_id.as_str()], "full user id");
    assert_eq!(
        by_id["results"][0],
        json!({"user_id": bobby.user_id, "display_name": "Robert Builder"}),
        "no avatar, no avatar_url"
    );
    let server_part = format!(":{}", state.config.matrix.server_name);
    let by_server = search_ok(&state, &seeker, &json!({"search_term": server_part})).await;
    assert_eq!(ids(&by_server).len(), 3, "the id matches as a substring");
}

#[tokio::test]
async fn remote_users_are_found_only_when_they_share_a_room() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let seeker = signed(db.pool(), &state, "dir_remote_seeker", None).await;
    let pool = db.pool();
    let carol = "@carol_dir:remote.example";
    membership(pool, "!one:test", &seeker.user_id, "join", (None, None)).await;
    membership(pool, "!two:test", &seeker.user_id, "join", (None, None)).await;
    membership(
        pool,
        "!one:test",
        carol,
        "join",
        (Some("Carol Remote"), Some("mxc://remote.example/c")),
    )
    .await;
    membership(
        pool,
        "!two:test",
        carol,
        "join",
        (Some("Carol Remote"), Some("mxc://remote.example/c")),
    )
    .await;
    membership(
        pool,
        "!far:test",
        "@dave_dir:remote.example",
        "join",
        (None, None),
    )
    .await;
    membership(
        pool,
        "!one:test",
        "@erin_dir:remote.example",
        "leave",
        (None, None),
    )
    .await;
    membership(pool, "!far:test", &seeker.user_id, "leave", (None, None)).await;

    let found = search_ok(&state, &seeker, &json!({"search_term": "carol"})).await;
    assert_eq!(ids(&found), [carol], "found once despite two shared rooms");
    assert_eq!(
        found["results"][0],
        json!({
            "user_id": carol,
            "display_name": "Carol Remote",
            "avatar_url": "mxc://remote.example/c",
        }),
        "the membership's profile is served"
    );
    let by_server = search_ok(&state, &seeker, &json!({"search_term": "remote.example"})).await;
    assert_eq!(ids(&by_server), [carol], "only users in a shared room");
    let stranger = search_ok(&state, &seeker, &json!({"search_term": "dave_dir"})).await;
    assert!(ids(&stranger).is_empty(), "no shared room, no result");
    let gone = search_ok(&state, &seeker, &json!({"search_term": "erin_dir"})).await;
    assert!(ids(&gone).is_empty(), "a member who left is not listed");

    let outsider = signed(db.pool(), &state, "dir_outsider", None).await;
    let hidden = search_ok(&state, &outsider, &json!({"search_term": "carol"})).await;
    assert!(ids(&hidden).is_empty(), "another searcher shares no room");
}

#[tokio::test]
async fn deactivated_and_suspended_users_are_left_out() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let seeker = signed(db.pool(), &state, "dir_gone_seeker", None).await;
    let live = signed(db.pool(), &state, "dir_gone_live", None).await;
    let deactivated = signed(db.pool(), &state, "dir_gone_off", None).await;
    let suspended = signed(db.pool(), &state, "dir_gone_susp", None).await;
    sqlx::query("UPDATE matrix_accounts SET deactivated_at = now() WHERE user_id = $1")
        .bind(deactivated.id)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("deactivate");
    sqlx::query("UPDATE users SET local_deactivated = true, suspended_at = now() WHERE id = $1")
        .bind(suspended.id)
        .execute(db.pool())
        .await
        .map(drop)
        .expect("suspend");

    let found = search_ok(&state, &seeker, &json!({"search_term": "dir_gone"})).await;
    let mut expected = [live.user_id.as_str(), seeker.user_id.as_str()];
    expected.sort_unstable();
    assert_eq!(ids(&found), expected, "only the live accounts remain");
}

#[tokio::test]
async fn limited_says_more_matched_and_limit_is_clamped() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let seeker = signed(db.pool(), &state, "dir_lim_seeker", None).await;
    for name in ["Cc", "Aa", "Bb"] {
        let localpart = format!("dir_lim_{}", name.to_lowercase());
        let _user = signed(db.pool(), &state, &localpart, Some(name)).await;
    }

    let two = search_ok(
        &state,
        &seeker,
        &json!({"search_term": "dir_lim_", "limit": 2}),
    )
    .await;
    assert_eq!(two["limited"], true, "a third match was cut off");
    let names: Vec<&str> = two["results"]
        .as_array()
        .expect("results")
        .iter()
        .map(|found| found["display_name"].as_str().expect("a name"))
        .collect();
    assert_eq!(names, ["Aa", "Bb"], "ordered by display name");

    let exact = search_ok(
        &state,
        &seeker,
        &json!({"search_term": "dir_lim_c", "limit": 1}),
    )
    .await;
    assert_eq!(exact["limited"], false, "exactly one matched");
    let all = search_ok(
        &state,
        &seeker,
        &json!({"search_term": "dir_lim_", "limit": 4}),
    )
    .await;
    assert_eq!(all["limited"], false, "all four fit");
    assert_eq!(ids(&all).len(), 4, "the seeker and three more");
    let none = search_ok(
        &state,
        &seeker,
        &json!({"search_term": "dir_lim_", "limit": 0}),
    )
    .await;
    assert_eq!(none["limited"], true, "a zero limit cuts everything");
    assert!(ids(&none).is_empty(), "and returns nothing");
    let huge = search_ok(
        &state,
        &seeker,
        &json!({"search_term": "dir_lim_", "limit": 1000}),
    )
    .await;
    assert_eq!(ids(&huge).len(), 4, "a huge limit is clamped, not refused");
}

#[tokio::test]
async fn local_users_come_before_remote_ones() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let seeker = signed(db.pool(), &state, "dir_ord_seeker", None).await;
    let zed = signed(db.pool(), &state, "dir_ord_zed", Some("Zed Ordered")).await;
    membership(
        db.pool(),
        "!ord:test",
        &seeker.user_id,
        "join",
        (None, None),
    )
    .await;
    let aaron = "@dir_ord_aaron:remote.example";
    membership(
        db.pool(),
        "!ord:test",
        aaron,
        "join",
        (Some("Aaron Ordered"), None),
    )
    .await;

    let found = search_ok(&state, &seeker, &json!({"search_term": "ordered"})).await;
    assert_eq!(ids(&found), [zed.user_id.as_str(), aaron], "local first");
}

#[tokio::test]
async fn percent_and_underscore_in_the_term_are_literal() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let seeker = signed(db.pool(), &state, "dir_wild_seeker", None).await;
    let half = signed(db.pool(), &state, "dir_wild_half", Some("50% off")).await;
    let _other = signed(db.pool(), &state, "dir_wild_other", Some("500 off")).await;
    let under = signed(db.pool(), &state, "dir_wild_under", Some("under_score")).await;
    let _plain = signed(db.pool(), &state, "dir_wild_plain", Some("underXscore")).await;

    let percent = search_ok(&state, &seeker, &json!({"search_term": "50%"})).await;
    assert_eq!(
        ids(&percent),
        [half.user_id.as_str()],
        "% is not a wildcard"
    );
    let lone = search_ok(&state, &seeker, &json!({"search_term": "%"})).await;
    assert!(
        ids(&lone).is_empty(),
        "a lone % matches no one, not everyone"
    );
    let underscore = search_ok(&state, &seeker, &json!({"search_term": "under_s"})).await;
    assert_eq!(ids(&underscore), [under.user_id.as_str()], "_ is literal");
    let slash = search_ok(&state, &seeker, &json!({"search_term": "\\"})).await;
    assert!(ids(&slash).is_empty(), "a backslash is literal too");
}

#[tokio::test]
async fn bad_requests_are_refused_and_an_empty_term_finds_nobody() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let seeker = signed(db.pool(), &state, "dir_bad_seeker", None).await;

    let anonymous = search(&state, None, &json!({"search_term": "dir"})).await;
    assert_eq!(anonymous.0, StatusCode::UNAUTHORIZED, "no token");
    assert_eq!(anonymous.1["errcode"], "M_MISSING_TOKEN", "errcode");
    let no_term = search(&state, Some(&seeker.bearer), &json!({"limit": 3})).await;
    assert_eq!(no_term.0, StatusCode::BAD_REQUEST, "no search_term");
    assert_eq!(no_term.1["errcode"], "M_BAD_JSON", "errcode");

    let empty = search_ok(&state, &seeker, &json!({"search_term": ""})).await;
    assert!(ids(&empty).is_empty(), "an empty term finds nobody");
    assert_eq!(empty["limited"], false, "and nothing was cut off");
    let blank = search_ok(&state, &seeker, &json!({"search_term": "   "})).await;
    assert!(ids(&blank).is_empty(), "so does a blank one");
}

#[tokio::test]
async fn searches_are_rate_limited_per_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let mut config = Config::for_tests();
    config.rate_limit.enabled = Toggle::new(true);
    config.rate_limit.limits = BTreeMap::from([(
        USER_DIRECTORY_BUCKET.to_owned(),
        RateLimit {
            max: 1,
            window: Duration::from_secs(60),
        },
    )]);
    let state = AppState {
        rate_limiter: Arc::new(RateLimiter::from_config(&config)),
        ..AppState::for_tests(db.pool().clone(), config)
    };
    let alice = signed(db.pool(), &state, "dir_rate_alice", None).await;
    let bob = signed(db.pool(), &state, "dir_rate_bob", None).await;
    let body = json!({"search_term": "dir_rate"});

    let first = search(&state, Some(&alice.bearer), &body).await;
    assert_eq!(
        first.0,
        StatusCode::OK,
        "the first search fits: {}",
        first.1
    );
    let second = search(&state, Some(&alice.bearer), &body).await;
    assert_eq!(
        second.0,
        StatusCode::TOO_MANY_REQUESTS,
        "the second is over"
    );
    assert_eq!(second.1["errcode"], "M_LIMIT_EXCEEDED", "errcode");
    assert!(
        second.1["retry_after_ms"].as_u64().is_some(),
        "a retry hint"
    );
    let other = search(&state, Some(&bob.bearer), &body).await;
    assert_eq!(other.0, StatusCode::OK, "another user has their own window");
}

/// A name only a room's member event carries never indexes a local user; the global name does.
#[tokio::test]
async fn a_room_specific_name_does_not_index_a_local_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let eve = signed(db.pool(), &state, "dir_room_eve", None).await;
    let alice = signed(db.pool(), &state, "dir_room_alice", Some("Alice Cooper")).await;
    let bob = signed(db.pool(), &state, "dir_room_bob", None).await;
    for who in [&alice, &bob] {
        membership(
            db.pool(),
            "!private:test.example",
            &who.user_id,
            "join",
            (
                Some(if who.id == alice.id { "Freddy" } else { "Bob" }),
                None,
            ),
        )
        .await;
    }

    let private_name = search_ok(&state, &eve, &json!({"search_term": "Freddy"})).await;
    assert!(
        ids(&private_name).is_empty(),
        "the room-specific name finds nobody"
    );
    let as_member = search_ok(&state, &bob, &json!({"search_term": "Freddy"})).await;
    assert!(ids(&as_member).is_empty(), "not even for a room mate");

    let public_name = search_ok(&state, &eve, &json!({"search_term": "Alice Cooper"})).await;
    assert_eq!(
        ids(&public_name),
        [alice.user_id.as_str()],
        "the global name"
    );
    assert_eq!(
        public_name["results"][0]["display_name"], "Alice Cooper",
        "and it is the name shown"
    );
}

#[tokio::test]
async fn the_server_notices_account_is_not_in_the_directory() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state_with(db.pool(), |config: &mut Config| {
        config.rate_limit.enabled = Toggle::new(false);
        config.matrix.user_directory_search_all_users = Toggle::new(true);
        config.matrix.server_notices = Some(crate::config::ServerNoticesConfig {
            localpart: "dir_notices".to_owned(),
            display_name: "Dir Notices Desk".to_owned(),
            room_name: "Server Notices".to_owned(),
        });
    });
    let seeker = signed(db.pool(), &state, "dir_notices_seeker", None).await;
    let account =
        crate::matrix::server_notices::ensure_server_notices_account(db.pool(), &state.config)
            .await
            .expect("the account is made")
            .expect("notices are on");
    let identity = matrix_account::get(db.pool(), account.id)
        .await
        .expect("read")
        .expect("the account has a Matrix identity");
    assert_eq!(identity.localpart, "dir_notices");

    for term in ["dir_notices", "Dir Notices Desk", "desk"] {
        let found = search_ok(&state, &seeker, &json!({"search_term": term})).await;
        let listed = ids(&found);
        assert!(
            !listed.iter().any(|id| id.starts_with("@dir_notices:")),
            "{term:?} found the notices account: {listed:?}"
        );
    }
    let seekers = search_ok(
        &state,
        &seeker,
        &json!({"search_term": "dir_notices_seeker"}),
    )
    .await;
    assert_eq!(
        ids(&seekers),
        [seeker.user_id.as_str()],
        "others are still found"
    );
}
