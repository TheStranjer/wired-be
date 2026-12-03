//! Tests of the user directory query: escaping, and who is visible to whom.

use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use super::*;
use crate::{models::matrix_account, test_db::test_db, test_fixtures::local_user};

/// This server's name in these tests.
const SERVER: &str = "test.example";

/// The searcher: joined only to the rooms a test puts them in.
const SEEKER: &str = "@seek_me:test.example";

/// Gives a new account a Matrix identity with the localpart `localpart`.
async fn account(pool: &PgPool, localpart: &str) -> Uuid {
    let user = local_user(pool, localpart).await;
    let wrote = matrix_account::insert_new(pool, user.id, localpart)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    user.id
}

/// Stores a joined membership of `user_id` in `room_id`.
async fn join(pool: &PgPool, room_id: &str, user_id: &str) {
    sqlx::query(
        "INSERT INTO matrix_memberships
             (room_id, user_id, membership, event_id, stream_ordering, sender)
         VALUES ($1, $2, 'join', $3, 1, $2)",
    )
    .bind(room_id)
    .bind(user_id)
    .bind(format!("${room_id}{user_id}"))
    .execute(pool)
    .await
    .map(drop)
    .expect("membership inserts");
}

/// Stores `room_id` with one current state event of `kind` holding `content`.
async fn room_with_state(pool: &PgPool, room_id: &str, kind: &str, content: &Value) {
    let event_id = format!("${room_id}{kind}");
    sqlx::query(
        "INSERT INTO matrix_rooms (room_id, room_version, creator)
         VALUES ($1, '11', $2)",
    )
    .bind(room_id)
    .bind(SEEKER)
    .execute(pool)
    .await
    .map(drop)
    .expect("room inserts");
    sqlx::query(
        "INSERT INTO matrix_events
             (event_id, room_id, \"type\", state_key, sender, origin_server_ts, depth,
              topological_ordering, json)
         VALUES ($1, $2, $3, '', $4, 1, 1, 1, $5)",
    )
    .bind(&event_id)
    .bind(room_id)
    .bind(kind)
    .bind(SEEKER)
    .bind(json!({"content": content}))
    .execute(pool)
    .await
    .map(drop)
    .expect("event inserts");
    sqlx::query(
        "INSERT INTO matrix_current_state (room_id, \"type\", state_key, event_id)
         VALUES ($1, $2, '', $3)",
    )
    .bind(room_id)
    .bind(kind)
    .bind(&event_id)
    .execute(pool)
    .await
    .map(drop)
    .expect("state inserts");
}

/// A room whose join rule is `rule`.
async fn room_with_join_rule(pool: &PgPool, room_id: &str, rule: &str) {
    let content = json!({"join_rule": rule});
    room_with_state(pool, room_id, "m.room.join_rules", &content).await;
}

/// A room whose history visibility is `visibility`.
async fn room_with_history(pool: &PgPool, room_id: &str, visibility: &str) {
    let content = json!({"history_visibility": visibility});
    room_with_state(pool, room_id, "m.room.history_visibility", &content).await;
}

/// The user IDs [`SEEKER`] finds for `term`.
async fn found(pool: &PgPool, term: &str, all_local_users: bool) -> Vec<String> {
    let query = Search {
        server_name: SERVER,
        searcher: SEEKER,
        term,
        limit: 50,
        all_local_users,
    };
    search(pool, &query)
        .await
        .expect("search")
        .into_iter()
        .map(|user| user.user_id)
        .collect()
}

#[test]
fn like_wildcards_and_the_escape_are_made_literal() {
    assert_eq!(escape_like("a%b_c\\d"), "a\\%b\\_c\\\\d", "escaped");
    assert_eq!(escape_like("plain"), "plain", "plain text is untouched");
    assert_eq!(escape_like(""), "", "empty stays empty");
}

#[tokio::test]
async fn a_local_user_in_no_rooms_is_found_only_when_all_are_searched() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool();
    let _loner = account(pool, "vis_loner").await;

    assert!(
        found(pool, "vis_loner", false).await.is_empty(),
        "no rooms, not found"
    );
    assert_eq!(
        found(pool, "vis_loner", true).await,
        ["@vis_loner:test.example"],
        "every local user is searched"
    );
}

#[tokio::test]
async fn sharing_a_private_room_makes_local_and_remote_users_visible() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool();
    let _mate = account(pool, "vis_mate").await;
    let _other = account(pool, "vis_other").await;
    let remote = "@vis_remote:remote.example";
    let far = "@vis_far:remote.example";
    room_with_join_rule(pool, "!shared:test", "invite").await;
    room_with_join_rule(pool, "!unshared:test", "invite").await;
    join(pool, "!shared:test", SEEKER).await;
    join(pool, "!shared:test", "@vis_mate:test.example").await;
    join(pool, "!shared:test", remote).await;
    join(pool, "!unshared:test", "@vis_other:test.example").await;
    join(pool, "!unshared:test", far).await;

    assert_eq!(
        found(pool, "vis_", false).await,
        ["@vis_mate:test.example", remote],
        "only those in the shared room"
    );
    assert_eq!(
        found(pool, "vis_", true).await,
        ["@vis_mate:test.example", "@vis_other:test.example", remote],
        "all local users, but remote ones still need to be visible"
    );
}

#[tokio::test]
async fn searchers_find_themselves_only_through_an_open_room() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool();
    let _seeker = account(pool, "seek_me").await;
    room_with_join_rule(pool, "!private:test", "invite").await;
    join(pool, "!private:test", SEEKER).await;
    assert!(
        found(pool, "seek_me", false).await.is_empty(),
        "a private room is not shared with oneself"
    );
    assert_eq!(found(pool, "seek_me", true).await, [SEEKER], "all users");

    room_with_join_rule(pool, "!open:test", "public").await;
    join(pool, "!open:test", SEEKER).await;
    assert_eq!(
        found(pool, "seek_me", false).await,
        [SEEKER],
        "in a public room like anyone else"
    );
}

#[tokio::test]
async fn public_and_world_readable_rooms_make_their_members_visible() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool();
    let _public = account(pool, "open_public").await;
    let _readable = account(pool, "open_readable").await;
    let _shared = account(pool, "open_shared").await;
    let remote = "@open_remote:remote.example";
    room_with_join_rule(pool, "!public:test", "public").await;
    room_with_history(pool, "!readable:test", "world_readable").await;
    room_with_history(pool, "!history:test", "shared").await;
    join(pool, "!public:test", "@open_public:test.example").await;
    join(pool, "!public:test", remote).await;
    join(pool, "!readable:test", "@open_readable:test.example").await;
    join(pool, "!history:test", "@open_shared:test.example").await;

    assert_eq!(
        found(pool, "open_", false).await,
        [
            "@open_public:test.example",
            "@open_readable:test.example",
            remote
        ],
        "members of open rooms, though the searcher is in none"
    );
}

#[tokio::test]
async fn a_public_room_this_server_has_left_shows_nobody() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool();
    room_with_join_rule(pool, "!left:remote.example", "public").await;
    join(pool, "!left:remote.example", "@stale_one:remote.example").await;

    assert!(
        found(pool, "stale_", false).await.is_empty(),
        "no local member keeps the state current"
    );
}

#[tokio::test]
async fn excluded_accounts_stay_hidden_in_both_modes() {
    let db = test_db().await.expect("test database slot");
    let pool = db.pool();
    room_with_join_rule(pool, "!all:test", "public").await;
    let deactivated = account(pool, "gone_off").await;
    let suspended = account(pool, "gone_susp").await;
    for localpart in ["gone_off", "gone_susp"] {
        join(pool, "!all:test", &format!("@{localpart}:test.example")).await;
    }
    sqlx::query("UPDATE matrix_accounts SET deactivated_at = now() WHERE user_id = $1")
        .bind(deactivated)
        .execute(pool)
        .await
        .map(drop)
        .expect("deactivate");
    sqlx::query("UPDATE users SET suspended_at = now() WHERE id = $1")
        .bind(suspended)
        .execute(pool)
        .await
        .map(drop)
        .expect("suspend");

    for all_local_users in [false, true] {
        assert!(
            found(pool, "gone_", all_local_users).await.is_empty(),
            "excluded with all_local_users = {all_local_users}"
        );
    }
}
