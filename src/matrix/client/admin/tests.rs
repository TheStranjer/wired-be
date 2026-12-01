//! Tests of `GET /v3/admin/whois/{userId}`, through the whole client router.

use axum::http::StatusCode;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::{
    matrix::client::test_accounts::{Signed, TEST_AGENT, call, quiet_state, user},
    models::{
        matrix_device,
        user::admin::{Role, set_role},
    },
    state::AppState,
};

/// Makes `who` an admin.
async fn make_admin(pool: &PgPool, who: &Signed) {
    set_role(pool, who.user.id, Role::Admin, true)
        .await
        .expect("grant admin");
}

/// Writes the last-seen columns of `user_id`'s device `DEVICE1`.
async fn set_last_seen(pool: &PgPool, user_id: Uuid) {
    sqlx::query(
        "UPDATE matrix_devices
            SET last_seen_ts = to_timestamp(1700000000),
                last_seen_ip = '192.0.2.9',
                last_seen_user_agent = 'bob-client/2'
          WHERE user_id = $1 AND device_id = 'DEVICE1'",
    )
    .bind(user_id)
    .execute(pool)
    .await
    .map(drop)
    .expect("write last_seen");
}

/// `GET /v3/admin/whois/{target}` as `who`.
async fn whois(state: &AppState, who: &Signed, target: &str) -> (StatusCode, Value) {
    let path = format!("/v3/admin/whois/{target}");
    call(state, "GET", &path, &who.bearer, &json!({})).await
}

/// An admin gets every device of another user, with its last connection.
#[tokio::test]
async fn an_admin_sees_another_users_devices() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "whois_admin").await;
    let bob = user(db.pool(), &state, "whois_bob").await;
    make_admin(db.pool(), &alice).await;
    set_last_seen(db.pool(), bob.user.id).await;
    let _second = matrix_device::upsert(db.pool(), bob.user.id, "DEVICE2", None)
        .await
        .expect("a second device");

    let (status, body) = whois(&state, &alice, &bob.user_id).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "user_id": bob.user_id,
            "devices": {
                "DEVICE1": {"sessions": [{"connections": [{
                    "ip": "192.0.2.9",
                    "last_seen": 1_700_000_000_000_i64,
                    "user_agent": "bob-client/2",
                }]}]},
                "DEVICE2": {"sessions": [{"connections": []}]},
            },
        }),
        "the whole answer"
    );
}

/// A user may look themself up; the request itself is their last connection.
#[tokio::test]
async fn a_user_sees_their_own_devices() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let bob = user(db.pool(), &state, "whois_self").await;

    let (status, body) = whois(&state, &bob, &bob.user_id).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["user_id"], bob.user_id, "the user");
    let connection = &body["devices"]["DEVICE1"]["sessions"][0]["connections"][0];
    assert_eq!(connection["user_agent"], TEST_AGENT, "the agent just seen");
    assert!(connection["last_seen"].is_i64(), "a millisecond timestamp");
}

/// Anyone else is refused, and a moderator is no admin.
#[tokio::test]
async fn others_are_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "whois_alice").await;
    let bob = user(db.pool(), &state, "whois_peer").await;
    set_role(db.pool(), bob.user.id, Role::Moderator, true)
        .await
        .expect("grant moderator");

    let (status, body) = whois(&state, &bob, &alice.user_id).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "the errcode");
}

/// A refusal does not depend on whether the user exists.
#[tokio::test]
async fn a_refusal_does_not_reveal_who_exists() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let bob = user(db.pool(), &state, "whois_blind").await;
    let ghost = format!("@nobody:{}", state.config.matrix.server_name);

    let (status, body) = whois(&state, &bob, &ghost).await;

    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["errcode"], "M_FORBIDDEN", "the errcode");
}

/// An admin asking after an unknown local user gets 404.
#[tokio::test]
async fn an_unknown_user_is_not_found() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "whois_admin2").await;
    make_admin(db.pool(), &alice).await;
    let ghost = format!("@nobody:{}", state.config.matrix.server_name);

    let (status, body) = whois(&state, &alice, &ghost).await;

    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["errcode"], "M_NOT_FOUND", "the errcode");
}

/// An admin cannot look up a user of another server, or a malformed ID.
#[tokio::test]
async fn remote_and_malformed_ids_are_invalid() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = quiet_state(db.pool());
    let alice = user(db.pool(), &state, "whois_admin3").await;
    make_admin(db.pool(), &alice).await;

    for target in ["@carol:other.example", "not-a-user-id"] {
        let (status, body) = whois(&state, &alice, target).await;

        assert_eq!(status, StatusCode::BAD_REQUEST, "{target}: {body}");
        assert_eq!(body["errcode"], "M_INVALID_PARAM", "{target}: the errcode");
    }
}
