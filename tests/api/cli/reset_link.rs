//! The `reset-link` function (`wired_be::cli::reset_link`): it mints a
//! live reset token for a local account, found by nickname or id, and
//! returns the frontend link. Unknown and remote accounts get no token.

use wired_be::{
    cli,
    config::{
        BASE_URL_VAR, Config, DATABASE_URL_VAR, FRONTEND_BASE_URL_VAR, TEST_BASE_URL,
        TEST_DATABASE_URL,
    },
    models::password_reset::get_valid,
    state::AppState,
};

use crate::common;

/// The token part of a link, the segment after its last slash.
fn token_of(link: &str) -> &str {
    link.rsplit_once('/')
        .map(|(_, token)| token)
        .expect("a link has a slash")
}

/// How many reset tokens are stored.
async fn token_rows(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar::<_, i64>("SELECT count(*) FROM password_reset_tokens")
        .fetch_one(pool)
        .await
        .expect("the token count runs")
}

/// Asserts `link` holds a valid token of `user_id` and returns nothing.
async fn assert_valid_for(state: &AppState, link: &str, user_id: uuid::Uuid) {
    let row = get_valid(&state.db, token_of(link), state.config.password_reset_ttl())
        .await
        .expect("the token lookup runs")
        .expect("the token is valid");
    assert_eq!(row.user_id, user_id, "the token belongs to the account");
}

/// A nickname yields a link on the base URL with a valid token.
#[tokio::test]
async fn reset_link_by_nickname() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let state = common::test_app_state(pool.clone(), common::test_config());
    let alice = common::create_local_user(&pool, "alice").await;
    let link = cli::reset_link(&state, "alice")
        .await
        .expect("the reset link is issued");
    assert!(
        link.starts_with(&format!("{TEST_BASE_URL}/password_reset/")),
        "the link hangs off the frontend base URL: {link}"
    );
    assert_valid_for(&state, &link, alice.id).await;
    assert_eq!(token_rows(&pool).await, 1, "one token row exists");
}

/// An account id works like the nickname.
#[tokio::test]
async fn reset_link_by_id() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let state = common::test_app_state(pool.clone(), common::test_config());
    let alice = common::create_local_user(&pool, "alice").await;
    let link = cli::reset_link(&state, &alice.id.to_string())
        .await
        .expect("the reset link is issued");
    assert_valid_for(&state, &link, alice.id).await;
    assert_eq!(token_rows(&pool).await, 1, "one token row exists");
}

/// `FRONTEND_BASE_URL` decides the link's origin.
#[tokio::test]
async fn reset_link_uses_the_frontend_base_url() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let config = Config::from_lookup(|key| match key {
        DATABASE_URL_VAR => Some(TEST_DATABASE_URL.to_owned()),
        BASE_URL_VAR => Some(TEST_BASE_URL.to_owned()),
        FRONTEND_BASE_URL_VAR => Some("https://fe.example".to_owned()),
        _ => None,
    })
    .expect("the fixed frontend config is valid");
    let state = common::test_app_state(pool.clone(), config);
    let _alice = common::create_local_user(&pool, "alice").await;
    let link = cli::reset_link(&state, "alice")
        .await
        .expect("the reset link is issued");
    assert!(
        link.starts_with("https://fe.example/password_reset/"),
        "the link uses the frontend origin: {link}"
    );
}

/// Two calls mint two distinct, valid tokens.
#[tokio::test]
async fn reset_link_twice_mints_two_tokens() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let state = common::test_app_state(pool.clone(), common::test_config());
    let alice = common::create_local_user(&pool, "alice").await;
    let first = cli::reset_link(&state, "alice")
        .await
        .expect("the first link is issued");
    let second = cli::reset_link(&state, "alice")
        .await
        .expect("the second link is issued");
    assert_ne!(first, second, "each call mints its own token");
    assert_valid_for(&state, &first, alice.id).await;
    assert_valid_for(&state, &second, alice.id).await;
    assert_eq!(token_rows(&pool).await, 2, "two token rows exist");
}

/// An unknown name is refused, named in the error, and mints nothing.
#[tokio::test]
async fn reset_link_refuses_an_unknown_name() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let state = common::test_app_state(pool.clone(), common::test_config());
    let Err(err) = cli::reset_link(&state, "nobody").await else {
        panic!("an unknown account must be refused");
    };
    assert!(
        err.to_string().contains("nobody"),
        "the error names the target: {err}"
    );
    assert_eq!(token_rows(&pool).await, 0, "no token was minted");
}

/// A remote account is refused by nickname and by id, and mints nothing.
#[tokio::test]
async fn reset_link_refuses_a_remote_account() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let state = common::test_app_state(pool.clone(), common::test_config());
    let bob = common::create_remote_user(&pool, "bob", "remote.example").await;
    let by_nickname = cli::reset_link(&state, "bob@remote.example")
        .await
        .expect_err("a remote nickname is refused");
    assert!(
        by_nickname.to_string().contains("bob@remote.example"),
        "the error names the target: {by_nickname}"
    );
    let by_id = cli::reset_link(&state, &bob.id.to_string())
        .await
        .expect_err("a remote id is refused");
    assert!(
        by_id.to_string().contains(&bob.id.to_string()),
        "the error names the target: {by_id}"
    );
    assert_eq!(token_rows(&pool).await, 0, "no token was minted");
}
