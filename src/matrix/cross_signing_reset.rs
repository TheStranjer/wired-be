//! `POST /api/v1/wired/matrix/cross_signing_reset`: approve replacing cross-signing keys.
//!
//! A Matrix client signed in through OAuth cannot pass user-interactive auth
//! with a password, so it sends the user to the account-management page
//! (`org.matrix.cross_signing_reset`), where `WiredFE` asks the user to
//! confirm and then calls this route. The approval is a row in
//! `matrix_cross_signing_reset_approvals` that lasts [`APPROVAL_TTL`]; while
//! it is live `POST /keys/device_signing/upload` replaces the keys without
//! user-interactive auth, and the first successful replacement uses it up.
//!
//! The route is a Wired extension (`docs/ARCHITECTURE.md` decision 17), so it
//! speaks the Mastodon API's conventions rather than Matrix's: [`AuthUser`]
//! with the `write` scope, [`AppError`] answers and a JSON `{expires_at}`. It
//! is mounted by the Matrix adapter, so it exists only while `matrix` is
//! enabled. An account with two-factor auth must also send a current TOTP
//! code as `mfa_code`.

use axum::{Json, Router, extract::State, routing::post};
use chrono::{DateTime, SubsecRound as _, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    auth::AuthUser,
    error::{AppError, AppResult},
    extract::ApiBody,
    models::{
        matrix_account,
        user::{User, mfa::MfaSettings},
    },
    oauth::scopes::WRITE,
    protocols::matrix::matrix_user_id,
    state::AppState,
    util::totp,
};

/// The path of the route.
pub const PATH: &str = "/api/v1/wired/matrix/cross_signing_reset";

/// How long an approval lasts.
pub const APPROVAL_TTL: TimeDelta = TimeDelta::minutes(10);

/// What a request is told when the account has two-factor auth and sent no code.
const MFA_REQUIRED: &str = "mfa_code is required for an account with two-factor authentication";

/// What a request is told when the code does not verify.
const MFA_INVALID: &str = "Invalid mfa_code";

/// What a request is told when no Matrix user ID can be formed for the account.
const NO_USER_ID: &str = "The account's Matrix user ID is not valid";

/// The statement behind [`store_approval`]: one approval per user, the latest wins.
const UPSERT_SQL: &str = "INSERT INTO matrix_cross_signing_reset_approvals (user_id, expires_at)
     VALUES ($1, $2)
ON CONFLICT (user_id) DO UPDATE SET expires_at = EXCLUDED.expires_at";

/// The body of the request.
#[derive(Debug, Default, Deserialize)]
struct Params {
    /// A current TOTP code; needed only by an account with two-factor auth.
    #[serde(default)]
    mfa_code: Option<String>,
}

/// The answer: when the approval ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Approval {
    /// The instant the approval stops letting a replacement through.
    expires_at: DateTime<Utc>,
}

/// The route, with its full path.
pub fn router() -> Router<AppState> {
    Router::new().route(PATH, post(approve))
}

/// `POST /api/v1/wired/matrix/cross_signing_reset`.
///
/// # Errors
///
/// As [`approve_reset`], and [`Unauthorized`](AppError::Unauthorized) /
/// [`Forbidden`](AppError::Forbidden) from [`AuthUser`] and the `write` scope.
async fn approve(
    State(state): State<AppState>,
    auth: AuthUser,
    ApiBody(params): ApiBody<Params>,
) -> AppResult<Json<Approval>> {
    auth.require(WRITE)?;
    let expires_at = approve_reset(&state, &auth.0, params.mfa_code.as_deref(), Utc::now()).await?;
    Ok(Json(Approval { expires_at }))
}

/// Approves `user` replacing their cross-signing keys until [`APPROVAL_TTL`] after `now`.
///
/// Returns when the approval ends. An earlier approval is replaced.
///
/// # Errors
///
/// [`NotFound`](AppError::NotFound) when the account has no Matrix identity;
/// [`Unprocessable`](AppError::Unprocessable) when the account has two-factor
/// auth and `mfa_code` is missing or wrong; any database failure.
pub async fn approve_reset(
    state: &AppState,
    user: &User,
    mfa_code: Option<&str>,
    now: DateTime<Utc>,
) -> AppResult<DateTime<Utc>> {
    let account = matrix_account::get(&state.db, user.id)
        .await?
        .ok_or(AppError::NotFound)?;
    check_mfa(user, mfa_code, now)?;
    let matrix_id = matrix_user_id(&state.config.matrix, &account.localpart)
        .ok_or_else(|| AppError::InternalMessage(NO_USER_ID.to_owned()))?;
    // Postgres keeps microseconds, so the answer is cut to what the row holds.
    let expires_at = now
        .checked_add_signed(APPROVAL_TTL)
        .ok_or_else(|| AppError::Internal("the approval's end is out of range".to_owned()))?
        .trunc_subsecs(6);
    store_approval(state, matrix_id.as_str(), expires_at).await?;
    Ok(expires_at)
}

/// Checks `mfa_code` against `user`'s TOTP secret when the account has two-factor auth.
fn check_mfa(user: &User, mfa_code: Option<&str>, now: DateTime<Utc>) -> AppResult<()> {
    let settings = MfaSettings::for_user(user);
    if !settings.enabled && !settings.totp_enabled() {
        return Ok(());
    }
    let code = mfa_code.ok_or_else(|| AppError::Unprocessable(MFA_REQUIRED.to_owned()))?;
    let verified = settings
        .totp
        .secret
        .as_deref()
        .is_some_and(|secret| totp::verify(secret, code, now.timestamp()));
    if verified {
        Ok(())
    } else {
        Err(AppError::Unprocessable(MFA_INVALID.to_owned()))
    }
}

/// Writes the approval of `matrix_id`, replacing any earlier one.
async fn store_approval(
    state: &AppState,
    matrix_id: &str,
    expires_at: DateTime<Utc>,
) -> AppResult<()> {
    sqlx::query(UPSERT_SQL)
        .bind(matrix_id)
        .bind(expires_at)
        .execute(&state.db)
        .await
        .map(drop)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use sqlx::PgPool;

    use super::*;
    use crate::{models::user::mfa, test_fixtures::local_user, test_support::app_state};

    /// A fixed instant to measure from.
    fn instant(unix: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(unix, 0).expect("a valid timestamp")
    }

    /// The stored approval end of `matrix_id`, if it has one.
    async fn stored(pool: &PgPool, matrix_id: &str) -> Option<DateTime<Utc>> {
        sqlx::query_scalar(
            "SELECT expires_at FROM matrix_cross_signing_reset_approvals WHERE user_id = $1",
        )
        .bind(matrix_id)
        .fetch_optional(pool)
        .await
        .expect("read the approval")
    }

    /// A new account `nickname` with a Matrix identity.
    async fn matrix_account_user(pool: &PgPool, nickname: &str) -> User {
        let user = local_user(pool, nickname).await;
        let wrote = matrix_account::insert_new(pool, user.id, nickname)
            .await
            .expect("account");
        assert!(wrote, "the Matrix account was written");
        user
    }

    /// `user` with TOTP confirmed under `secret`, as the database now has it.
    async fn with_totp(pool: &PgPool, user: &User, secret: &str) -> User {
        let mut settings = MfaSettings::default();
        settings.setup_totp(secret);
        settings.confirm_totp();
        mfa::save(pool, user.id, &settings).await.expect("save");
        User {
            mfa_settings: settings.to_value(),
            ..user.clone()
        }
    }

    /// The approval lasts ten minutes from `now` and is stored under the Matrix user ID.
    #[tokio::test]
    async fn an_approval_ends_ten_minutes_after_now() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = matrix_account_user(db.pool(), "csr_basic").await;
        let now = instant(1_800_000_000);

        let ends = approve_reset(&state, &user, None, now)
            .await
            .expect("approved");

        assert_eq!(ends, instant(1_800_000_600), "ten minutes on");
        let id = format!("@csr_basic:{}", state.config.matrix.server_name);
        assert_eq!(stored(db.pool(), &id).await, Some(ends), "stored");
    }

    /// A second approval replaces the first rather than adding a row.
    #[tokio::test]
    async fn a_new_approval_replaces_the_old() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = matrix_account_user(db.pool(), "csr_twice").await;
        let _first = approve_reset(&state, &user, None, instant(1_800_000_000))
            .await
            .expect("first");

        let second = approve_reset(&state, &user, None, instant(1_800_000_300))
            .await
            .expect("second");

        let id = format!("@csr_twice:{}", state.config.matrix.server_name);
        assert_eq!(stored(db.pool(), &id).await, Some(second), "the later end");
    }

    /// An account without a Matrix identity is not found and gets no approval.
    #[tokio::test]
    async fn no_matrix_identity_is_not_found() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = local_user(db.pool(), "csr_none").await;

        let result = approve_reset(&state, &user, None, instant(1_800_000_000)).await;

        assert!(matches!(result, Err(AppError::NotFound)), "404");
        let id = format!("@csr_none:{}", state.config.matrix.server_name);
        assert_eq!(stored(db.pool(), &id).await, None, "nothing stored");
    }

    /// An account with two-factor auth needs a correct code, checked at `now`.
    #[tokio::test]
    async fn two_factor_accounts_need_a_current_code() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = matrix_account_user(db.pool(), "csr_mfa").await;
        let secret = totp::generate_secret();
        let user = with_totp(db.pool(), &user, &secret).await;
        let now = instant(1_800_000_000);
        let code = totp::code_at(&secret, now.timestamp()).expect("a code");
        let id = format!("@csr_mfa:{}", state.config.matrix.server_name);

        let missing = approve_reset(&state, &user, None, now).await;
        assert!(
            matches!(&missing, Err(AppError::Unprocessable(text)) if text == MFA_REQUIRED),
            "a missing code is refused"
        );
        let wrong = approve_reset(&state, &user, Some("000000"), now).await;
        assert!(
            matches!(&wrong, Err(AppError::Unprocessable(text)) if text == MFA_INVALID),
            "a wrong code is refused"
        );
        let an_hour_on = approve_reset(&state, &user, Some(&code), instant(1_800_003_600)).await;
        assert!(
            an_hour_on.is_err(),
            "a code from an hour earlier is refused"
        );
        assert_eq!(stored(db.pool(), &id).await, None, "nothing stored yet");

        let ends = approve_reset(&state, &user, Some(&code), now)
            .await
            .expect("the right code");
        assert_eq!(stored(db.pool(), &id).await, Some(ends), "stored");
    }

    /// An account without two-factor auth ignores a code it sends.
    #[tokio::test]
    async fn a_code_is_not_needed_without_two_factor() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let state = app_state(db.pool());
        let user = matrix_account_user(db.pool(), "csr_nomfa").await;

        let result = approve_reset(&state, &user, Some("123456"), instant(1_800_000_000)).await;

        assert!(result.is_ok(), "approved");
    }
}
