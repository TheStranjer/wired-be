//! The stages [`require_uia`](super::require_uia) can check.

use chrono::NaiveDate;
use serde_json::{Map, Value};
use sqlx::PgPool;

use super::{DUMMY, PASSWORD, REGISTRATION_TOKEN, UiaContext};
use crate::{
    error::AppResult,
    matrix::{client::auth::localpart_of, error::MatrixError},
    models::{
        invite_token::{self, InviteToken},
        matrix_account,
    },
    util::password::verify_password,
};

/// The identifier type of a password stage that names the user.
const USER_IDENTIFIER: &str = "m.id.user";
/// What a client is told about a password that does not fit the signed-in user.
const INVALID_PASSWORD: &str = "Invalid password";
/// What a client is told about a registration token that is not valid.
const INVALID_TOKEN: &str = "Invalid registration token";

/// How a client's attempt at a stage went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Verdict {
    /// The stage is passed.
    Passed,
    /// The stage is not passed, for the reason the client is told.
    Failed(String),
    /// The attempt is for another user than the one signed in: no retry helps.
    Forbidden,
}

impl Verdict {
    /// A failure with `reason`.
    fn failed(reason: &str) -> Self {
        Self::Failed(reason.to_owned())
    }
}

/// Checks the client's `attempt` at `stage`.
///
/// # Errors
///
/// 500 `M_UNKNOWN` for a database failure; a wrong answer is a
/// [`Verdict::Failed`], not an error.
pub(super) async fn check_stage(
    ctx: &UiaContext<'_>,
    stage: &str,
    attempt: &Map<String, Value>,
) -> Result<Verdict, MatrixError> {
    match stage {
        DUMMY => Ok(Verdict::Passed),
        PASSWORD => password(ctx, attempt).await,
        REGISTRATION_TOKEN => registration_token(ctx, attempt).await,
        _unsupported => Ok(Verdict::failed("Unsupported authentication type")),
    }
}

/// The user an attempt names, by `identifier` or else the deprecated `user`.
fn named_user(attempt: &Map<String, Value>) -> Option<&str> {
    let identified = attempt
        .get("identifier")
        .and_then(Value::as_object)
        .filter(|identifier| {
            identifier.get("type").and_then(Value::as_str) == Some(USER_IDENTIFIER)
        })
        .and_then(|identifier| identifier.get("user"))
        .and_then(Value::as_str);
    identified.or_else(|| attempt.get("user").and_then(Value::as_str))
}

/// `m.login.password`: the signed-in user's own password.
///
/// A user the attempt names has to be the signed-in one; another user is
/// [`Verdict::Forbidden`], whatever password comes with the name.
async fn password(
    ctx: &UiaContext<'_>,
    attempt: &Map<String, Value>,
) -> Result<Verdict, MatrixError> {
    let Some(owner) = ctx.user else {
        return Ok(Verdict::failed(
            "Password authentication needs a signed-in user",
        ));
    };
    let Some(given) = attempt.get("password").and_then(Value::as_str) else {
        return Ok(Verdict::failed("Missing password"));
    };
    if let Some(named) = named_user(attempt) {
        let account = matrix_account::get(&ctx.state.db, owner.id).await?;
        let is_owner = account.is_some_and(|own| {
            localpart_of(&ctx.state.config.matrix, named).as_deref() == Some(own.localpart.as_str())
        });
        if !is_owner {
            return Ok(Verdict::Forbidden);
        }
    }
    let matches = owner
        .password_hash
        .as_deref()
        .is_some_and(|hash| verify_password(given, hash));
    Ok(if matches {
        Verdict::Passed
    } else {
        Verdict::failed(INVALID_PASSWORD)
    })
}

/// `m.login.registration_token`: a valid invite token.
async fn registration_token(
    ctx: &UiaContext<'_>,
    attempt: &Map<String, Value>,
) -> Result<Verdict, MatrixError> {
    let Some(text) = attempt.get("token").and_then(Value::as_str) else {
        return Ok(Verdict::failed("Missing registration token"));
    };
    let invite = valid_invite(&ctx.state.db, text, ctx.now.date_naive()).await?;
    Ok(if invite.is_some() {
        Verdict::Passed
    } else {
        Verdict::failed(INVALID_TOKEN)
    })
}

/// The invite whose token is `text`, if it can still register someone on `today`.
///
/// Surrounding whitespace is ignored; an unknown, spent, expired or exhausted
/// token is `None`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn valid_invite(
    pool: &PgPool,
    text: &str,
    today: NaiveDate,
) -> AppResult<Option<InviteToken>> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let found = invite_token::get_by_token(pool, trimmed).await?;
    Ok(found.filter(|invite| invite.is_valid(today)))
}
