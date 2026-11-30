//! Tests of the reset approval `WiredFE` makes (`cross_signing_reset`) and
//! `POST /v3/keys/device_signing/upload` spending it.

use axum::http::StatusCode;
use chrono::{TimeDelta, Utc};
use sqlx::PgPool;

use super::cross_signing::{
    CrossKeys, answer_of, device_signing, sign_in_with_password, upload_cross_keys,
};
use crate::{
    matrix::cross_signing_reset::approve_reset,
    models::user::{User, get_by_id},
    test_support::app_state,
};

/// The account behind `who`, as the database has it.
async fn account(pool: &PgPool, who: &super::Session) -> User {
    get_by_id(pool, who.user)
        .await
        .expect("the lookup works")
        .expect("the account exists")
}

/// How many approvals `matrix_id` has stored.
async fn approvals(pool: &PgPool, matrix_id: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT COUNT(*) FROM matrix_cross_signing_reset_approvals WHERE user_id = $1",
    )
    .bind(matrix_id)
    .fetch_one(pool)
    .await
    .expect("count approvals")
}

/// An approval lets one replacement through without auth and is then spent.
#[tokio::test]
async fn an_approval_skips_auth_once_and_is_consumed() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in_with_password(db.pool(), &state, "ra_once").await;
    upload_cross_keys(&state, &alice, &CrossKeys::new()).await;
    let user = account(db.pool(), &alice).await;
    let _ends = approve_reset(&state, &user, None, Utc::now())
        .await
        .expect("approved");
    assert_eq!(approvals(db.pool(), &alice.matrix_id).await, 1, "stored");

    let replaced = device_signing(&state, &alice, &CrossKeys::new().body(&alice.matrix_id)).await;
    let _done = answer_of(replaced, StatusCode::OK);
    assert_eq!(approvals(db.pool(), &alice.matrix_id).await, 0, "used up");

    let again = device_signing(&state, &alice, &CrossKeys::new().body(&alice.matrix_id)).await;
    let _challenge = answer_of(again, StatusCode::UNAUTHORIZED);
}

/// An approval made more than ten minutes ago no longer skips auth.
#[tokio::test]
async fn an_expired_approval_does_not_skip_auth() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in_with_password(db.pool(), &state, "ra_late").await;
    upload_cross_keys(&state, &alice, &CrossKeys::new()).await;
    let user = account(db.pool(), &alice).await;
    let approved_at = Utc::now() - TimeDelta::minutes(11);
    let _ends = approve_reset(&state, &user, None, approved_at)
        .await
        .expect("approved");

    let late = device_signing(&state, &alice, &CrossKeys::new().body(&alice.matrix_id)).await;

    let _challenge = answer_of(late, StatusCode::UNAUTHORIZED);
    assert_eq!(approvals(db.pool(), &alice.matrix_id).await, 1, "kept");
}
