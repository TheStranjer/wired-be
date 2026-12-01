//! Tests of the user-interactive auth sessions and stages.

use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use serde_json::json;
use sqlx::PgPool;

use super::*;
use crate::{
    models::{
        invite_token::{self, InviteParams},
        matrix_account,
        user::{self, NewUser},
    },
    test_fixtures::local_new,
    test_support::app_state,
    util::password::hash_password,
};

/// The password the fixture account has.
const ACCOUNT_PASSWORD: &str = "correct horse battery staple";

/// The one flow of the dummy stage.
const DUMMY_FLOWS: [Flow; 1] = [Flow::new(&[DUMMY])];
/// The one flow of the registration token stage.
const TOKEN_FLOWS: [Flow; 1] = [Flow::new(&[REGISTRATION_TOKEN])];
/// The one flow of the password stage.
const PASSWORD_FLOWS: [Flow; 1] = [Flow::new(&[PASSWORD_STAGE])];
/// The flow of two stages.
const TWO_STAGE_FLOWS: [Flow; 1] = [Flow::new(&[DUMMY, REGISTRATION_TOKEN])];
/// Two flows, either of which completes.
const EITHER_FLOWS: [Flow; 2] = [Flow::new(&[DUMMY]), Flow::new(&[REGISTRATION_TOKEN])];

/// The password stage's type.
const PASSWORD_STAGE: &str = PASSWORD;

/// A context at `now` for the signed-in `user`, if any.
fn context<'a>(state: &'a AppState, user: Option<&'a User>, now: DateTime<Utc>) -> UiaContext<'a> {
    UiaContext { state, user, now }
}

/// The current time cut to whole seconds, which the database stores exactly.
fn clock() -> DateTime<Utc> {
    DateTime::from_timestamp(Utc::now().timestamp(), 0).expect("the time is representable")
}

/// A local account `nickname` with the fixture password and a Matrix localpart `nickname`.
async fn account(pool: &PgPool, nickname: &str) -> User {
    let created = user::insert(
        pool,
        &NewUser {
            password_hash: Some(hash_password(ACCOUNT_PASSWORD).expect("the password hashes")),
            ..local_new(nickname)
        },
    )
    .await
    .expect("the user inserts");
    let wrote = matrix_account::insert_new(pool, created.id, nickname)
        .await
        .expect("the Matrix account inserts");
    assert!(wrote, "the Matrix account was written");
    created
}

/// The session id the challenge `error` carries.
fn session_of(error: &MatrixError) -> String {
    error.extra["session"]
        .as_str()
        .expect("the challenge has a session")
        .to_owned()
}

/// How many sessions are stored.
async fn session_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM matrix_uia_sessions")
        .fetch_one(pool)
        .await
        .expect("the sessions count")
}

/// A request with no `auth` is a 401 challenge that starts a session.
#[tokio::test]
async fn a_request_without_auth_is_a_challenge() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let now = Utc::now();

    let error = require_uia(&context(&state, None, now), &DUMMY_FLOWS, &json!({}))
        .await
        .expect_err("nothing was completed");

    assert_eq!(error.status, StatusCode::UNAUTHORIZED, "401");
    assert_eq!(error.errcode, "", "a challenge has no errcode");
    assert_eq!(
        error.extra["flows"],
        json!([{"stages": ["m.login.dummy"]}]),
        "the flows"
    );
    assert_eq!(error.extra["completed"], json!([]), "nothing completed yet");
    assert_eq!(
        error.extra["params"],
        json!({"m.login.dummy": {}}),
        "the stage params"
    );
    assert_eq!(session_count(db.pool()).await, 1, "a session was stored");
}

/// The dummy stage completes in the session the challenge opened.
#[tokio::test]
async fn the_dummy_stage_completes_in_the_challenged_session() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let ctx = context(&state, None, Utc::now());
    let challenge = require_uia(&ctx, &DUMMY_FLOWS, &json!({}))
        .await
        .expect_err("a challenge");
    let session = session_of(&challenge);

    let body = json!({"auth": {"type": "m.login.dummy", "session": session}});
    let done = require_uia(&ctx, &DUMMY_FLOWS, &body)
        .await
        .expect("the flow is complete");

    assert_eq!(done.session_id, session, "the same session");
    assert_eq!(done.stages, vec![DUMMY.to_owned()], "the dummy stage");
    assert!(done.has(DUMMY), "has the stage");
    assert!(!done.has(PASSWORD_STAGE), "and not another");
}

/// A client that names no session starts one and may complete the flow at once.
#[tokio::test]
async fn a_flow_completes_in_one_request_without_a_session() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let body = json!({"auth": {"type": "m.login.dummy"}});
    let done = require_uia(&context(&state, None, Utc::now()), &DUMMY_FLOWS, &body)
        .await
        .expect("the flow is complete");

    assert_eq!(done.stages, vec![DUMMY.to_owned()], "the dummy stage");
    assert_eq!(session_count(db.pool()).await, 1, "one session was opened");
}

/// An `auth` with a session and no type is the challenge again.
#[tokio::test]
async fn an_auth_without_a_type_is_a_challenge_again() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let ctx = context(&state, None, Utc::now());
    let first = require_uia(&ctx, &DUMMY_FLOWS, &json!({}))
        .await
        .expect_err("a challenge");
    let session = session_of(&first);

    let again = require_uia(&ctx, &DUMMY_FLOWS, &json!({"auth": {"session": session}}))
        .await
        .expect_err("still a challenge");

    assert_eq!(again.status, StatusCode::UNAUTHORIZED, "401");
    assert_eq!(session_of(&again), session, "the same session");
}

/// A session id nobody issued is a 400 `M_UNKNOWN`.
#[tokio::test]
async fn an_unknown_session_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let body = json!({"auth": {"type": "m.login.dummy", "session": "nope"}});
    let error = require_uia(&context(&state, None, Utc::now()), &DUMMY_FLOWS, &body)
        .await
        .expect_err("no such session");

    assert_eq!(error.status, StatusCode::BAD_REQUEST, "400");
    assert_eq!(error.errcode, "M_UNKNOWN", "errcode");
}

/// A session is accepted for 30 minutes and not after, by the injected clock.
#[tokio::test]
async fn a_session_expires_after_thirty_minutes() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let start = Utc::now();
    let challenge = require_uia(&context(&state, None, start), &DUMMY_FLOWS, &json!({}))
        .await
        .expect_err("a challenge");
    let session = session_of(&challenge);
    let body = json!({"auth": {"type": "m.login.dummy", "session": session}});

    let late = context(&state, None, start + Duration::minutes(31));
    let expired = require_uia(&late, &DUMMY_FLOWS, &body)
        .await
        .expect_err("the session is over");
    let in_time = context(&state, None, start + Duration::minutes(29));
    let done = require_uia(&in_time, &DUMMY_FLOWS, &body).await;

    assert_eq!(expired.status, StatusCode::BAD_REQUEST, "400 when late");
    assert_eq!(expired.errcode, "M_UNKNOWN", "errcode when late");
    assert!(done.is_ok(), "29 minutes in is still in time: {done:?}");
}

/// A new session sweeps the sessions that expired before it.
#[tokio::test]
async fn a_new_session_purges_the_expired_ones() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let start = clock();
    let _old = UiaSession::create(db.pool(), &json!({}), start)
        .await
        .expect("the old session");

    let fresh = UiaSession::create(db.pool(), &json!({}), start + Duration::minutes(31))
        .await
        .expect("the new session");

    assert_eq!(
        session_count(db.pool()).await,
        1,
        "only the new one is left"
    );
    assert_eq!(
        fresh.expires_at,
        start + Duration::minutes(31) + SESSION_LIFETIME,
        "it lasts the session lifetime"
    );
}

/// A deleted session is gone.
#[tokio::test]
async fn a_session_can_be_deleted() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let now = Utc::now();
    let session = UiaSession::create(db.pool(), &json!({}), now)
        .await
        .expect("the session");

    UiaSession::delete(db.pool(), &session.session_id)
        .await
        .expect("the delete runs");

    let found = UiaSession::get(db.pool(), &session.session_id, now)
        .await
        .expect("the lookup runs");
    assert_eq!(found, None, "it is gone");
}

/// A stage no flow of the endpoint holds is a 400 `M_UNRECOGNIZED`.
#[tokio::test]
async fn a_stage_outside_the_flows_is_unrecognized() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let ctx = context(&state, None, Utc::now());

    for kind in ["m.login.password", "m.login.unheard_of"] {
        let body = json!({"auth": {"type": kind}});
        let error = require_uia(&ctx, &DUMMY_FLOWS, &body)
            .await
            .expect_err("not a stage of the flow");
        assert_eq!(error.status, StatusCode::BAD_REQUEST, "{kind} status");
        assert_eq!(error.errcode, "M_UNRECOGNIZED", "{kind} errcode");
    }
}

/// An `auth` that is not an object is a 400 `M_BAD_JSON`.
#[tokio::test]
async fn an_auth_that_is_not_an_object_is_bad_json() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let error = require_uia(
        &context(&state, None, Utc::now()),
        &DUMMY_FLOWS,
        &json!({"auth": "m.login.dummy"}),
    )
    .await
    .expect_err("auth is a string");

    assert_eq!(error.errcode, "M_BAD_JSON", "errcode");
}

/// A flow of two stages is complete only when both are, and the challenge says how far the client got.
#[tokio::test]
async fn a_two_stage_flow_needs_both_stages() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let ctx = context(&state, None, Utc::now());
    let invite = invite_token::create(db.pool(), &InviteParams::one_time())
        .await
        .expect("the invite");
    let first = require_uia(&ctx, &TWO_STAGE_FLOWS, &json!({}))
        .await
        .expect_err("a challenge");
    let session = session_of(&first);

    let half = json!({"auth": {"type": "m.login.dummy", "session": session}});
    let partial = require_uia(&ctx, &TWO_STAGE_FLOWS, &half)
        .await
        .expect_err("one stage is not enough");
    let rest = json!({"auth": {
        "type": "m.login.registration_token", "session": session, "token": invite.token,
    }});
    let done = require_uia(&ctx, &TWO_STAGE_FLOWS, &rest)
        .await
        .expect("both stages are complete");

    assert_eq!(partial.status, StatusCode::UNAUTHORIZED, "401 halfway");
    assert_eq!(partial.errcode, "", "no failure halfway");
    assert_eq!(
        partial.extra["completed"],
        json!(["m.login.dummy"]),
        "halfway"
    );
    assert_eq!(
        done.stages,
        vec![DUMMY.to_owned(), REGISTRATION_TOKEN.to_owned()],
        "both, in order"
    );
}

/// Either of two flows completes the authentication.
#[tokio::test]
async fn either_flow_completes() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let ctx = context(&state, None, Utc::now());
    let invite = invite_token::create(db.pool(), &InviteParams::one_time())
        .await
        .expect("the invite");

    let by_token = json!({"auth": {"type": "m.login.registration_token", "token": invite.token}});
    let done = require_uia(&ctx, &EITHER_FLOWS, &by_token)
        .await
        .expect("the token flow is complete");

    assert_eq!(done.stages, vec![REGISTRATION_TOKEN.to_owned()], "by token");
}

/// A valid registration token passes the stage and an invalid one is a 401 failure that completes nothing.
#[tokio::test]
async fn the_registration_token_stage_checks_the_invite() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let ctx = context(&state, None, Utc::now());
    let invite = invite_token::create(db.pool(), &InviteParams::one_time())
        .await
        .expect("the invite");
    let first = require_uia(&ctx, &TOKEN_FLOWS, &json!({}))
        .await
        .expect_err("a challenge");
    let session = session_of(&first);

    let wrong = json!({"auth": {"type": REGISTRATION_TOKEN, "session": session, "token": "wrong"}});
    let missing = json!({"auth": {"type": REGISTRATION_TOKEN, "session": session}});
    let refused = require_uia(&ctx, &TOKEN_FLOWS, &wrong)
        .await
        .expect_err("a wrong token");
    let absent = require_uia(&ctx, &TOKEN_FLOWS, &missing)
        .await
        .expect_err("no token");
    let right = json!({"auth": {
        "type": REGISTRATION_TOKEN, "session": session, "token": format!(" {} ", invite.token),
    }});
    let done = require_uia(&ctx, &TOKEN_FLOWS, &right).await;

    assert_eq!(
        refused.status,
        StatusCode::UNAUTHORIZED,
        "401 for a wrong token"
    );
    assert_eq!(refused.errcode, "M_FORBIDDEN", "errcode");
    assert_eq!(refused.extra["completed"], json!([]), "nothing completed");
    assert_eq!(session_of(&refused), session, "the session goes on");
    assert_eq!(absent.errcode, "M_FORBIDDEN", "a missing token fails too");
    assert!(done.is_ok(), "the right token completes: {done:?}");
}

/// A spent or expired invite does not pass the stage.
#[tokio::test]
async fn a_spent_invite_does_not_pass() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let invite = invite_token::create(db.pool(), &InviteParams::one_time())
        .await
        .expect("the invite");
    let spent = invite_token::consume(db.pool(), invite.id)
        .await
        .expect("the consume runs");
    assert!(spent, "the invite was spent");

    let body = json!({"auth": {"type": REGISTRATION_TOKEN, "token": invite.token}});
    let error = require_uia(&context(&state, None, Utc::now()), &TOKEN_FLOWS, &body)
        .await
        .expect_err("the invite is spent");

    assert_eq!(error.errcode, "M_FORBIDDEN", "errcode");
}

/// The password stage takes the signed-in user's password, by identifier or by the deprecated `user`.
#[tokio::test]
async fn the_password_stage_checks_the_signed_in_users_password() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let ctx = context(&state, Some(&alice), Utc::now());
    let server = &state.config.matrix.server_name;
    let bodies = [
        json!({"auth": {"type": PASSWORD_STAGE, "password": ACCOUNT_PASSWORD}}),
        json!({"auth": {
            "type": PASSWORD_STAGE, "password": ACCOUNT_PASSWORD,
            "identifier": {"type": "m.id.user", "user": "alice"},
        }}),
        json!({"auth": {
            "type": PASSWORD_STAGE, "password": ACCOUNT_PASSWORD,
            "identifier": {"type": "m.id.user", "user": format!("@alice:{server}")},
        }}),
        json!({"auth": {"type": PASSWORD_STAGE, "password": ACCOUNT_PASSWORD, "user": "Alice"}}),
    ];

    for body in &bodies {
        let done = require_uia(&ctx, &PASSWORD_FLOWS, body).await;
        assert!(done.is_ok(), "{body} completes: {done:?}");
    }
}

/// A wrong password, another user's name, no password and no signed-in user all fail the stage.
#[tokio::test]
async fn the_password_stage_refuses_what_is_not_the_users_password() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let signed_in = context(&state, Some(&alice), Utc::now());
    let anonymous = context(&state, None, Utc::now());
    let cases = [
        (
            &signed_in,
            json!({"auth": {"type": PASSWORD_STAGE, "password": "wrong"}}),
            "a wrong password",
        ),
        (
            &signed_in,
            json!({"auth": {"type": PASSWORD_STAGE}}),
            "no password",
        ),
        (
            &anonymous,
            json!({"auth": {"type": PASSWORD_STAGE, "password": ACCOUNT_PASSWORD}}),
            "nobody signed in",
        ),
    ];

    for (ctx, body, why) in &cases {
        let error = require_uia(ctx, &PASSWORD_FLOWS, body)
            .await
            .expect_err(why);
        assert_eq!(error.status, StatusCode::UNAUTHORIZED, "{why}: status");
        assert_eq!(error.errcode, "M_FORBIDDEN", "{why}: errcode");
        assert_eq!(
            error.extra["completed"],
            json!([]),
            "{why}: nothing completed"
        );
    }
}

/// A password stage naming another user is a 403 `M_FORBIDDEN`, even with that user's password.
#[tokio::test]
async fn the_password_stage_forbids_another_users_name() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = account(db.pool(), "alice").await;
    let _bob = account(db.pool(), "bob").await;
    let ctx = context(&state, Some(&alice), Utc::now());
    let cases = [
        ("bob", "another user's name"),
        ("@bob:localhost", "another user's id"),
        ("@alice:other.example", "another server's id"),
    ];

    for (named, why) in cases {
        let body = json!({"auth": {
            "type": PASSWORD_STAGE, "password": ACCOUNT_PASSWORD,
            "identifier": {"type": "m.id.user", "user": named},
        }});
        let error = require_uia(&ctx, &PASSWORD_FLOWS, &body)
            .await
            .expect_err(why);
        assert_eq!(error.status, StatusCode::FORBIDDEN, "{why}: status");
        assert_eq!(error.errcode, "M_FORBIDDEN", "{why}: errcode");
        assert_eq!(error.error, "Invalid auth", "{why}: message");
        assert!(!error.extra.contains_key("flows"), "{why}: no challenge");
    }
}

/// An account without a password hash cannot pass the password stage.
#[tokio::test]
async fn an_account_without_a_password_fails_the_password_stage() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let created = user::insert(db.pool(), &local_new("nopass"))
        .await
        .expect("the user inserts");

    let body = json!({"auth": {"type": PASSWORD_STAGE, "password": ACCOUNT_PASSWORD}});
    let error = require_uia(
        &context(&state, Some(&created), Utc::now()),
        &PASSWORD_FLOWS,
        &body,
    )
    .await
    .expect_err("there is no password to match");

    assert_eq!(error.errcode, "M_FORBIDDEN", "errcode");
}

/// The invite lookup ignores whitespace and refuses blank text.
#[tokio::test]
async fn valid_invite_trims_and_refuses_blank_text() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let invite = invite_token::create(db.pool(), &InviteParams::one_time())
        .await
        .expect("the invite");
    let today = Utc::now().date_naive();

    let padded = valid_invite(db.pool(), &format!("  {}\n", invite.token), today)
        .await
        .expect("the lookup runs");
    let blank = valid_invite(db.pool(), "   ", today)
        .await
        .expect("the lookup runs");

    assert_eq!(padded.map(|found| found.id), Some(invite.id), "padded");
    assert!(blank.is_none(), "blank");
}
