//! The locale a queued email letter carries: the recipient's stored
//! `users.locale` for password reset, approval, rejection and the staff
//! report letter, and English for an invitation to an address with no
//! account.

#![cfg(test)]

use axum::{Router, http::StatusCode};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;
use wired_be::{
    config::{Config, Toggle},
    models::user::{Flag, NewUser, User},
};

use crate::common;

/// The Mastodon admin accounts route the approve and reject writes live under.
const ACCOUNTS: &str = "/api/v1/admin/accounts";
/// The Pleroma admin route that mails an invitation.
const EMAIL_INVITE: &str = "/api/v1/pleroma/admin/users/email_invite";
/// The report filing route.
const REPORTS: &str = "/api/v1/reports";

/// A config with mail up (letters really queue), invites on, and the
/// frontend on a known origin.
fn mail_config() -> Config {
    let mut config = common::test_config();
    config.smtp_host = Some("smtp.example.org".to_owned());
    config.invites_enabled = Toggle::new(true);
    config
}

/// The application with mail enabled.
fn mail_app(pool: &PgPool) -> Router {
    common::test_app_with_config(pool.clone(), mail_config())
}

/// Makes `code` the stored interface locale of `user`.
async fn set_locale(pool: &PgPool, user: Uuid, code: &str) {
    let changed = sqlx::query("UPDATE users SET locale = $2 WHERE id = $1")
        .bind(user)
        .bind(code)
        .execute(pool)
        .await
        .expect("the locale writes")
        .rows_affected();
    assert_eq!(changed, 1, "the fixture row exists");
}

/// A local staff account that gave `address`.
async fn staff(pool: &PgPool, nickname: &str, address: &str) -> User {
    common::create_local_user_with(pool, nickname, |user| NewUser {
        is_admin: Flag::new(true),
        email: Some(address.to_owned()),
        ..user
    })
    .await
}

/// Every queued `mailer.send` job's arguments, oldest first.
async fn queued_letters(pool: &PgPool) -> Vec<Value> {
    sqlx::query_scalar::<_, Value>(
        "SELECT args FROM jobs WHERE queue = 'mailer' AND kind = 'mailer.send' ORDER BY id",
    )
    .fetch_all(pool)
    .await
    .expect("the mailer queue reads back")
}

/// The queued letter addressed to `address`, which must be the only one.
async fn letter_to(pool: &PgPool, address: &str) -> Value {
    let mut found: Vec<Value> = queued_letters(pool)
        .await
        .into_iter()
        .filter(|letter| letter["to"] == json!(address))
        .collect();
    assert_eq!(found.len(), 1, "exactly one letter to {address}");
    found.remove(0)
}

/// A pending registration at `address`.
async fn pending(pool: &PgPool, nickname: &str, address: &str) -> User {
    common::create_local_user_with(pool, nickname, |user| NewUser {
        approval_pending: Flag::new(true),
        email: Some(address.to_owned()),
        ..user
    })
    .await
}

#[tokio::test]
async fn a_password_reset_letter_carries_the_account_locale() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = mail_app(&pool);
    let german = common::create_user_with_password(&pool, "resetde", "correct horse battery").await;
    let plain = common::create_user_with_password(&pool, "reseten", "correct horse battery").await;
    set_locale(&pool, german.id, "de").await;

    for nickname in ["resetde", "reseten"] {
        let response = common::TestRequest::post("/auth/password")
            .form(&[("nickname", nickname)])
            .send(&app)
            .await;
        common::assert_answer(&response, StatusCode::NO_CONTENT, "the reset request");
    }

    let to_german = letter_to(&pool, "resetde@example.org").await;
    assert_eq!(to_german["locale"], json!("de"), "the stored locale");
    let to_plain = letter_to(&pool, "reseten@example.org").await;
    assert_eq!(to_plain["locale"], json!("en"), "the column default");
    assert_eq!(plain.locale, "en", "the fixture was never set");
}

#[tokio::test]
async fn an_approval_letter_carries_the_approved_account_locale() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = mail_app(&pool);
    let root = staff(&pool, "root", "root@example.org").await;
    let token = common::create_app_and_token(&pool, &root, "admin:write:accounts").await;
    let waiting = pending(&pool, "waitde", "waitde@example.org").await;
    set_locale(&pool, waiting.id, "de").await;

    let response = common::TestRequest::post(&format!("{ACCOUNTS}/{}/approve", waiting.id))
        .bearer(&token)
        .json(&json!({}))
        .send(&app)
        .await;
    common::assert_answer(&response, StatusCode::OK, "the approval");

    let letter = letter_to(&pool, "waitde@example.org").await;
    assert_eq!(
        letter["locale"],
        json!("de"),
        "the approved account's locale"
    );
}

#[tokio::test]
async fn a_rejection_letter_carries_the_deleted_account_locale() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = mail_app(&pool);
    let root = staff(&pool, "root", "root@example.org").await;
    let token = common::create_app_and_token(&pool, &root, "admin:write:accounts").await;
    let doomed = pending(&pool, "doomedde", "doomedde@example.org").await;
    set_locale(&pool, doomed.id, "de").await;

    let response = common::TestRequest::post(&format!("{ACCOUNTS}/{}/reject", doomed.id))
        .bearer(&token)
        .json(&json!({}))
        .send(&app)
        .await;
    common::assert_answer(&response, StatusCode::OK, "the rejection");

    let letter = letter_to(&pool, "doomedde@example.org").await;
    assert_eq!(
        letter["locale"],
        json!("de"),
        "the locale read before the row was deleted"
    );
}

#[tokio::test]
async fn each_staff_report_letter_carries_its_recipient_locale() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = mail_app(&pool);
    let german = staff(&pool, "bossde", "bossde@example.org").await;
    let _plain = staff(&pool, "bossen", "bossen@example.org").await;
    set_locale(&pool, german.id, "de").await;
    let reporter = common::create_local_user(&pool, "reporter").await;
    let target = common::create_local_user(&pool, "target").await;
    let token = common::create_app_and_token(&pool, &reporter, "write:reports").await;

    let response = common::TestRequest::post(REPORTS)
        .bearer(&token)
        .json(&json!({"account_id": target.id.to_string(), "comment": "spam"}))
        .send(&app)
        .await;
    common::assert_answer(&response, StatusCode::OK, "the filing");

    let to_german = letter_to(&pool, "bossde@example.org").await;
    assert_eq!(
        to_german["locale"],
        json!("de"),
        "the German staffer's letter"
    );
    let to_plain = letter_to(&pool, "bossen@example.org").await;
    assert_eq!(
        to_plain["locale"],
        json!("en"),
        "the other staffer's letter"
    );
}

#[tokio::test]
async fn an_invitation_letter_is_english_whatever_the_inviter_speaks() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = mail_app(&pool);
    let root = staff(&pool, "inviter", "inviter@example.org").await;
    set_locale(&pool, root.id, "de").await;
    let token = common::create_app_and_token(&pool, &root, "admin:read admin:write").await;

    let response = common::TestRequest::post(EMAIL_INVITE)
        .bearer(&token)
        .json(&json!({"email": "friend@example.org"}))
        .send(&app)
        .await;
    common::assert_answer(&response, StatusCode::NO_CONTENT, "the emailed invite");

    let letter = letter_to(&pool, "friend@example.org").await;
    assert_eq!(letter["locale"], json!("en"), "the invitee has no account");
}
