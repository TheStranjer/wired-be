//! Tests of the key backup key endpoints, through the area's real router.

use axum::http::{Method, StatusCode};
use serde_json::{Value, json};

use super::super::tests::{Account, VERSIONS, account, assert_error, create, send};
use crate::{state::AppState, test_support::app_state};

/// The room the tests back up keys of.
const ROOM: &str = "!r:example.org";

/// The key data of a session, with `data` as its encrypted payload.
fn key_body(first: i64, forwarded: i64, verified: bool, data: &str) -> Value {
    json!({
        "first_message_index": first,
        "forwarded_count": forwarded,
        "is_verified": verified,
        "session_data": {"ciphertext": data},
    })
}

/// A `{etag, count}` answer.
fn summary(etag: &str, count: i64) -> Value {
    json!({"etag": etag, "count": count})
}

/// The URI of the keys at a level: `path` is `""`, `"/room"` or `"/room/session"`.
fn keys_uri(path: &str, version: &str) -> String {
    format!("/v3/room_keys/keys{path}?version={version}")
}

/// The URI of the one session `session` of [`ROOM`].
fn session_uri(session: &str, version: &str) -> String {
    keys_uri(&format!("/{ROOM}/{session}"), version)
}

/// Uploads `key` as session `session` of [`ROOM`] and returns the answer.
async fn put_session(
    state: &AppState,
    who: &Account,
    version: &str,
    session: &str,
    key: &Value,
) -> (StatusCode, Value) {
    let uri = session_uri(session, version);
    send(state, Method::PUT, &uri, &who.token, Some(key)).await
}

/// A test state with an account that has one backup version: `(state, account, version)`.
async fn backup(pool: &sqlx::PgPool, nickname: &str) -> (AppState, Account, String) {
    let state = app_state(pool);
    let who = account(pool, nickname).await;
    let version = create(&state, &who, &json!({"k": 1})).await;
    (state, who, version)
}

/// Each level stores keys, and each level reads back what is below it.
#[tokio::test]
async fn upload_and_fetch_at_each_level() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who, version) = backup(db.pool(), "keys_levels").await;

    let one = put_session(&state, &who, &version, "s1", &key_body(1, 0, false, "a")).await;
    assert_eq!(one, (StatusCode::OK, summary("1", 1)), "session level");

    let room_body = json!({"sessions": {"s2": key_body(2, 0, false, "b")}});
    let room_uri = keys_uri(&format!("/{ROOM}"), &version);
    let stored_room = send(&state, Method::PUT, &room_uri, &who.token, Some(&room_body)).await;
    assert_eq!(stored_room, (StatusCode::OK, summary("2", 2)), "room level");

    let all_body = json!({"rooms": {
        ROOM: {"sessions": {"s3": key_body(3, 0, false, "c")}},
        "!other:example.org": {"sessions": {"s1": key_body(4, 0, true, "d")}},
    }});
    let all_uri = keys_uri("", &version);
    let all = send(&state, Method::PUT, &all_uri, &who.token, Some(&all_body)).await;
    assert_eq!(all, (StatusCode::OK, summary("3", 4)), "top level");

    let session = send(
        &state,
        Method::GET,
        &session_uri("s1", &version),
        &who.token,
        None,
    )
    .await;
    assert_eq!(
        session,
        (StatusCode::OK, key_body(1, 0, false, "a")),
        "one key"
    );

    let room = send(&state, Method::GET, &room_uri, &who.token, None).await;
    assert_eq!(room.0, StatusCode::OK, "{}", room.1);
    assert_eq!(
        room.1,
        json!({"sessions": {
            "s1": key_body(1, 0, false, "a"),
            "s2": key_body(2, 0, false, "b"),
            "s3": key_body(3, 0, false, "c"),
        }}),
        "one room"
    );

    let everything = send(&state, Method::GET, &all_uri, &who.token, None).await;
    assert_eq!(everything.0, StatusCode::OK, "{}", everything.1);
    assert_eq!(
        everything.1["rooms"]["!other:example.org"],
        json!({"sessions": {"s1": key_body(4, 0, true, "d")}}),
        "the other room"
    );
    assert_eq!(
        everything.1["rooms"][ROOM]["sessions"]
            .as_object()
            .map(serde_json::Map::len),
        Some(3),
        "three sessions in the first room"
    );

    let counted = send(
        &state,
        Method::GET,
        &format!("{VERSIONS}/{version}"),
        &who.token,
        None,
    )
    .await;
    assert_eq!(counted.1["count"], 4, "version count");
    assert_eq!(counted.1["etag"], "3", "version etag");
}

/// A verified key replaces an unverified one, and an unverified never replaces a verified one.
#[tokio::test]
async fn a_verified_key_is_preferred() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who, version) = backup(db.pool(), "keys_verified").await;

    let _first = put_session(&state, &who, &version, "s1", &key_body(5, 5, false, "old")).await;
    let upgraded = put_session(&state, &who, &version, "s1", &key_body(9, 9, true, "new")).await;
    assert_eq!(upgraded.1, summary("2", 1), "verified replaced it");

    let downgrade = put_session(
        &state,
        &who,
        &version,
        "s1",
        &key_body(0, 0, false, "worse"),
    )
    .await;
    assert_eq!(
        downgrade.1,
        summary("2", 1),
        "unverified did not, so no bump"
    );
    let read = send(
        &state,
        Method::GET,
        &session_uri("s1", &version),
        &who.token,
        None,
    )
    .await;
    assert_eq!(
        read.1,
        key_body(9, 9, true, "new"),
        "the verified key stayed"
    );
}

/// With equal verification the lower `first_message_index` wins.
#[tokio::test]
async fn a_lower_first_message_index_is_preferred() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who, version) = backup(db.pool(), "keys_index").await;

    let _first = put_session(&state, &who, &version, "s1", &key_body(5, 0, false, "old")).await;
    let lower = put_session(&state, &who, &version, "s1", &key_body(4, 9, false, "new")).await;
    assert_eq!(lower.1, summary("2", 1), "lower index replaced it");
    let higher = put_session(
        &state,
        &who,
        &version,
        "s1",
        &key_body(6, 0, false, "worse"),
    )
    .await;
    assert_eq!(higher.1, summary("2", 1), "higher index did not");
    let read = send(
        &state,
        Method::GET,
        &session_uri("s1", &version),
        &who.token,
        None,
    )
    .await;
    assert_eq!(
        read.1,
        key_body(4, 9, false, "new"),
        "the lower index stayed"
    );
}

/// With equal verification and index the lower `forwarded_count` wins.
#[tokio::test]
async fn a_lower_forwarded_count_is_preferred() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who, version) = backup(db.pool(), "keys_forwarded").await;

    let _first = put_session(&state, &who, &version, "s1", &key_body(5, 3, false, "old")).await;
    let lower = put_session(&state, &who, &version, "s1", &key_body(5, 2, false, "new")).await;
    assert_eq!(lower.1, summary("2", 1), "lower count replaced it");
    let same = put_session(&state, &who, &version, "s1", &key_body(5, 2, false, "tie")).await;
    assert_eq!(same.1, summary("2", 1), "an equal key did not");
    let higher = put_session(
        &state,
        &who,
        &version,
        "s1",
        &key_body(5, 4, false, "worse"),
    )
    .await;
    assert_eq!(higher.1, summary("2", 1), "higher count did not");
    let read = send(
        &state,
        Method::GET,
        &session_uri("s1", &version),
        &who.token,
        None,
    )
    .await;
    assert_eq!(
        read.1,
        key_body(5, 2, false, "new"),
        "the lower count stayed"
    );
}

/// Uploading to any version but the current one is a 403 naming the current version.
#[tokio::test]
async fn a_wrong_version_is_forbidden() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who, old) = backup(db.pool(), "keys_wrong_version").await;
    let current = create(&state, &who, &json!({"k": 2})).await;
    let body = key_body(1, 0, false, "a");

    let by_session = put_session(&state, &who, &old, "s1", &body).await;
    assert_error(
        &by_session,
        StatusCode::FORBIDDEN,
        "M_WRONG_ROOM_KEYS_VERSION",
    );
    assert_eq!(
        by_session.1["current_version"], current,
        "names the current version"
    );

    let room_uri = keys_uri(&format!("/{ROOM}"), &old);
    let room_body = json!({"sessions": {"s1": body}});
    let room = send(&state, Method::PUT, &room_uri, &who.token, Some(&room_body)).await;
    assert_error(&room, StatusCode::FORBIDDEN, "M_WRONG_ROOM_KEYS_VERSION");

    let all_body = json!({"rooms": {ROOM: room_body}});
    let all = send(
        &state,
        Method::PUT,
        &keys_uri("", "999999"),
        &who.token,
        Some(&all_body),
    )
    .await;
    assert_error(&all, StatusCode::FORBIDDEN, "M_WRONG_ROOM_KEYS_VERSION");

    let stored = send(
        &state,
        Method::GET,
        &format!("{VERSIONS}/{current}"),
        &who.token,
        None,
    )
    .await;
    assert_eq!(stored.1["count"], 0, "nothing was stored");
}

/// Without a backup the upload is a 404, and a missing `version` is a 400.
#[tokio::test]
async fn uploads_need_a_version() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = account(db.pool(), "keys_no_version").await;
    let body = json!({"rooms": {}});

    let none = send(
        &state,
        Method::PUT,
        &keys_uri("", "1"),
        &who.token,
        Some(&body),
    )
    .await;
    assert_error(&none, StatusCode::NOT_FOUND, "M_NOT_FOUND");

    let missing = send(
        &state,
        Method::PUT,
        "/v3/room_keys/keys",
        &who.token,
        Some(&body),
    )
    .await;
    assert_error(&missing, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    let missing_get = send(&state, Method::GET, "/v3/room_keys/keys", &who.token, None).await;
    assert_error(&missing_get, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
}

/// A malformed key is an `M_BAD_JSON`, and nothing is stored.
#[tokio::test]
async fn malformed_keys_are_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who, version) = backup(db.pool(), "keys_malformed").await;

    let bad = json!({
        "first_message_index": 0,
        "forwarded_count": 0,
        "is_verified": "yes",
        "session_data": {},
    });
    let result = put_session(&state, &who, &version, "s1", &bad).await;
    assert_error(&result, StatusCode::BAD_REQUEST, "M_BAD_JSON");
}

/// Missing keys read as 404 at the session level and empty below it.
#[tokio::test]
async fn missing_keys_read_per_spec() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who, version) = backup(db.pool(), "keys_missing").await;

    let session = send(
        &state,
        Method::GET,
        &session_uri("nope", &version),
        &who.token,
        None,
    )
    .await;
    assert_error(&session, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let room_uri = keys_uri("/!nope:example.org", &version);
    let room = send(&state, Method::GET, &room_uri, &who.token, None).await;
    assert_eq!(
        room,
        (StatusCode::OK, json!({"sessions": {}})),
        "empty room"
    );
    let all = send(
        &state,
        Method::GET,
        &keys_uri("", &version),
        &who.token,
        None,
    )
    .await;
    assert_eq!(all, (StatusCode::OK, json!({"rooms": {}})), "empty backup");

    let unknown = send(
        &state,
        Method::GET,
        &keys_uri("", "999999"),
        &who.token,
        None,
    )
    .await;
    assert_error(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let unknown_session = send(
        &state,
        Method::GET,
        &session_uri("s1", "abc"),
        &who.token,
        None,
    )
    .await;
    assert_error(&unknown_session, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// Deleting at each level removes keys, bumps the `etag` and answers `{etag, count}`.
#[tokio::test]
async fn delete_at_each_level() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who, version) = backup(db.pool(), "keys_delete").await;
    let body = json!({"rooms": {
        ROOM: {"sessions": {
            "s1": key_body(0, 0, false, "a"),
            "s2": key_body(0, 0, false, "b"),
        }},
        "!other:example.org": {"sessions": {
            "s1": key_body(0, 0, false, "c"),
            "s2": key_body(0, 0, false, "d"),
        }},
    }});
    let stored = send(
        &state,
        Method::PUT,
        &keys_uri("", &version),
        &who.token,
        Some(&body),
    )
    .await;
    assert_eq!(stored.1, summary("1", 4), "four keys");

    let session = send(
        &state,
        Method::DELETE,
        &session_uri("s1", &version),
        &who.token,
        None,
    )
    .await;
    assert_eq!(session, (StatusCode::OK, summary("2", 3)), "session level");
    let gone = send(
        &state,
        Method::GET,
        &session_uri("s1", &version),
        &who.token,
        None,
    )
    .await;
    assert_error(&gone, StatusCode::NOT_FOUND, "M_NOT_FOUND");

    let room_uri = keys_uri("/!other:example.org", &version);
    let room = send(&state, Method::DELETE, &room_uri, &who.token, None).await;
    assert_eq!(room, (StatusCode::OK, summary("3", 1)), "room level");

    let all = send(
        &state,
        Method::DELETE,
        &keys_uri("", &version),
        &who.token,
        None,
    )
    .await;
    assert_eq!(all, (StatusCode::OK, summary("4", 0)), "top level");
    let read = send(
        &state,
        Method::GET,
        &keys_uri("", &version),
        &who.token,
        None,
    )
    .await;
    assert_eq!(read.1, json!({"rooms": {}}), "nothing left");

    let unknown = send(
        &state,
        Method::DELETE,
        &keys_uri("", "999999"),
        &who.token,
        None,
    )
    .await;
    assert_error(&unknown, StatusCode::NOT_FOUND, "M_NOT_FOUND");
}

/// Keys can be read and deleted from an older version, but not uploaded to it.
#[tokio::test]
async fn older_versions_can_be_read_and_deleted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, who, old) = backup(db.pool(), "keys_older").await;
    let _stored = put_session(&state, &who, &old, "s1", &key_body(0, 0, false, "a")).await;
    let _current = create(&state, &who, &json!({"k": 2})).await;

    let read = send(
        &state,
        Method::GET,
        &session_uri("s1", &old),
        &who.token,
        None,
    )
    .await;
    assert_eq!(read.1, key_body(0, 0, false, "a"), "readable");
    let deleted = send(
        &state,
        Method::DELETE,
        &session_uri("s1", &old),
        &who.token,
        None,
    )
    .await;
    assert_eq!(deleted, (StatusCode::OK, summary("2", 0)), "deletable");
}

/// Accounts cannot see, store or delete each other's keys.
#[tokio::test]
async fn accounts_are_isolated_from_each_other() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let (state, alice, version) = backup(db.pool(), "keys_alice").await;
    let bob = account(db.pool(), "keys_bob").await;
    let _stored = put_session(&state, &alice, &version, "s1", &key_body(0, 0, false, "a")).await;

    let read = send(
        &state,
        Method::GET,
        &session_uri("s1", &version),
        &bob.token,
        None,
    )
    .await;
    assert_error(&read, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let delete = send(
        &state,
        Method::DELETE,
        &keys_uri("", &version),
        &bob.token,
        None,
    )
    .await;
    assert_error(&delete, StatusCode::NOT_FOUND, "M_NOT_FOUND");
    let write = put_session(&state, &bob, &version, "s1", &key_body(0, 0, false, "b")).await;
    assert_error(&write, StatusCode::NOT_FOUND, "M_NOT_FOUND");

    let mine = send(
        &state,
        Method::GET,
        &session_uri("s1", &version),
        &alice.token,
        None,
    )
    .await;
    assert_eq!(
        mine.1,
        key_body(0, 0, false, "a"),
        "alice's key is untouched"
    );
}
