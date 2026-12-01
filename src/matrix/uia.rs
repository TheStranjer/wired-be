//! User-interactive authentication (UIA), the client-server API's way of asking for proof.
//!
//! An endpoint that wants the client to prove something (registration, and
//! later the password check of a device deletion) calls [`require_uia`] with
//! the [`Flow`]s it accepts and its request body. The first request gets a 401
//! carrying the `flows`, the stages' `params`, a `session` and the `completed`
//! stages; the client retries with `auth: {type, session, ...}` until every
//! stage of one flow is complete, and [`require_uia`] then answers with the
//! [`Completed`] session.
//!
//! A session lives in `matrix_uia_sessions` for [`SESSION_LIFETIME`] and
//! survives a completed flow, so a client whose request failed after the
//! authentication (a taken username, say) can retry with the same session; the
//! endpoint calls [`UiaSession::delete`] once it has done its work. The stages
//! are `m.login.dummy`, `m.login.password` (for the signed-in user) and
//! `m.login.registration_token` (a `WiredBE` invite token). The time is
//! [`UiaContext::now`], so a test can move it.

mod session;
mod stages;
#[cfg(test)]
mod tests;

use axum::http::StatusCode;
use chrono::{DateTime, Duration, Utc};
use serde_json::{Map, Value, json};

use super::error::MatrixError;
use crate::{models::user::User, state::AppState};
pub use session::UiaSession;
pub use stages::valid_invite;
use stages::{Verdict, check_stage};

/// The stage that needs nothing from the client.
pub const DUMMY: &str = "m.login.dummy";
/// The stage that asks the signed-in user for their password.
pub const PASSWORD: &str = "m.login.password";
/// The stage that asks for a registration token, a `WiredBE` invite token.
pub const REGISTRATION_TOKEN: &str = "m.login.registration_token";

/// How long a session is accepted after it was created.
pub const SESSION_LIFETIME: Duration = Duration::minutes(30);

/// The stages [`require_uia`] can check.
const SUPPORTED_STAGES: [&str; 3] = [DUMMY, PASSWORD, REGISTRATION_TOKEN];

/// One way to authenticate: every stage in it must be completed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Flow {
    /// The stage types, in the order the client is expected to complete them.
    stages: &'static [&'static str],
}

impl Flow {
    /// A flow of `stages`.
    #[must_use]
    pub const fn new(stages: &'static [&'static str]) -> Self {
        Self { stages }
    }

    /// The stage types of the flow.
    #[must_use]
    pub const fn stages(&self) -> &'static [&'static str] {
        self.stages
    }

    /// Whether every stage of the flow is among `completed`.
    fn is_complete(&self, completed: &[String]) -> bool {
        self.stages
            .iter()
            .all(|stage| completed.iter().any(|done| done == stage))
    }
}

/// What [`require_uia`] needs to know about the request beside its body.
#[derive(Debug, Clone, Copy)]
pub struct UiaContext<'a> {
    /// The application state: the database and the config.
    pub state: &'a AppState,
    /// The signed-in user, whom `m.login.password` checks the password of.
    pub user: Option<&'a User>,
    /// The time the request is judged at; sessions expire against it.
    pub now: DateTime<Utc>,
}

/// A finished authentication: a flow whose stages are all complete.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Completed {
    /// The session the stages were completed in.
    pub session_id: String,
    /// Every stage completed in the session, in the order they were passed.
    pub stages: Vec<String>,
}

impl Completed {
    /// Whether the session passed `stage`.
    #[must_use]
    pub fn has(&self, stage: &str) -> bool {
        self.stages.iter().any(|done| done == stage)
    }
}

/// The `flows` member of a challenge.
fn flows_json(flows: &[Flow]) -> Value {
    Value::Array(
        flows
            .iter()
            .map(|flow| json!({"stages": flow.stages}))
            .collect(),
    )
}

/// The `params` of a new session: an empty object for every stage `flows` offer.
///
/// None of the supported stages needs a parameter from the server.
fn stage_params(flows: &[Flow]) -> Value {
    let mut params = Map::new();
    for stage in flows.iter().flat_map(|flow| flow.stages) {
        let _previous: Option<Value> = params.insert((*stage).to_owned(), json!({}));
    }
    Value::Object(params)
}

/// The 401 answer for `session`.
///
/// `failure` is the `(errcode, error)` of a stage that did not pass; a plain
/// challenge has none and carries neither member.
fn challenge(
    flows: &[Flow],
    session: &UiaSession,
    failure: Option<(&'static str, &str)>,
) -> MatrixError {
    let mut fields = Map::new();
    fields.extend([
        ("flows".to_owned(), flows_json(flows)),
        ("params".to_owned(), session.params.clone()),
        (
            "session".to_owned(),
            Value::from(session.session_id.clone()),
        ),
        ("completed".to_owned(), json!(session.completed_stages)),
    ]);
    match failure {
        None => MatrixError::uia_challenge(fields),
        Some((errcode, error)) => {
            let mut answer = MatrixError::new(StatusCode::UNAUTHORIZED, errcode, error);
            answer.extra = fields;
            answer
        }
    }
}

/// Refuses an `auth` without a `session` once a session was issued for `subject`.
///
/// The answer is the challenge of the newest open session about `subject`.
/// Without a `subject`, without an `auth` or with a `session`, nothing is
/// refused.
async fn refuse_sessionless(
    ctx: &UiaContext<'_>,
    flows: &[Flow],
    auth: Option<&Map<String, Value>>,
    subject: Option<&str>,
) -> Result<(), MatrixError> {
    let (Some(subject), Some(fields)) = (subject, auth) else {
        return Ok(());
    };
    if fields.get("session").and_then(Value::as_str).is_some() {
        return Ok(());
    }
    let open = UiaSession::latest_for(&ctx.state.db, subject, ctx.now).await?;
    open.map_or(Ok(()), |session| Err(challenge(flows, &session, None)))
}

/// The session a request belongs to: the one it names, or a new one.
///
/// A request with no `session` starts one, so a client may complete a flow in
/// a single request. The new session is about `subject`, if there is one.
async fn open_session(
    ctx: &UiaContext<'_>,
    flows: &[Flow],
    auth: Option<&Map<String, Value>>,
    subject: Option<&str>,
) -> Result<UiaSession, MatrixError> {
    let named = auth
        .and_then(|fields| fields.get("session"))
        .and_then(Value::as_str);
    match named {
        Some(id) => UiaSession::get(&ctx.state.db, id, ctx.now)
            .await?
            .ok_or_else(|| {
                MatrixError::new(
                    StatusCode::BAD_REQUEST,
                    "M_UNKNOWN",
                    "Unknown or expired session",
                )
            }),
        None => Ok(
            UiaSession::create_for(&ctx.state.db, &stage_params(flows), subject, ctx.now).await?,
        ),
    }
}

/// Requires the client to have completed one of `flows`.
///
/// `body` is the request body; its `auth` member carries the client's
/// attempt. With none, or with an attempt that completes no flow yet, the
/// answer is the 401 challenge with the session and the stages completed so
/// far. A stage the client fails is a 401 with `errcode` and `error` beside
/// the same fields, and the stage is not counted.
///
/// # Errors
///
/// The 401 challenge or failure above; 403 `M_FORBIDDEN` for a password stage
/// that names a user other than the signed-in one; 400 `M_BAD_JSON` for an `auth` that is
/// not an object; 400 `M_UNKNOWN` for a session that is unknown or expired;
/// 400 `M_UNRECOGNIZED` for a stage type no flow of the endpoint holds; 500
/// `M_UNKNOWN` for a database failure.
pub async fn require_uia(
    ctx: &UiaContext<'_>,
    flows: &[Flow],
    body: &Value,
) -> Result<Completed, MatrixError> {
    require_uia_about(ctx, flows, body, None).await
}

/// Like [`require_uia`], for a request that is about `subject`.
///
/// The sessions it opens are about `subject`, and once one is open, an `auth`
/// that names no `session` completes nothing: the answer is that session's
/// challenge again. Registration uses the localpart it asks for as the subject.
///
/// # Errors
///
/// The errors of [`require_uia`].
pub async fn require_uia_about(
    ctx: &UiaContext<'_>,
    flows: &[Flow],
    body: &Value,
    subject: Option<&str>,
) -> Result<Completed, MatrixError> {
    let auth = match body.get("auth") {
        None | Some(Value::Null) => None,
        Some(Value::Object(fields)) => Some(fields),
        Some(_) => return Err(MatrixError::bad_json("auth must be an object")),
    };
    refuse_sessionless(ctx, flows, auth, subject).await?;
    let mut session = open_session(ctx, flows, auth, subject).await?;
    let Some(stage) = auth
        .and_then(|fields| fields.get("type"))
        .and_then(Value::as_str)
    else {
        return Err(challenge(flows, &session, None));
    };
    let offered = flows
        .iter()
        .flat_map(|flow| flow.stages)
        .any(|known| *known == stage);
    if !offered || !SUPPORTED_STAGES.contains(&stage) {
        return Err(MatrixError::new(
            StatusCode::BAD_REQUEST,
            "M_UNRECOGNIZED",
            "Unknown authentication type",
        ));
    }
    let attempt = auth.cloned().unwrap_or_default();
    match check_stage(ctx, stage, &attempt).await? {
        Verdict::Passed => {}
        Verdict::Failed(reason) => {
            return Err(challenge(
                flows,
                &session,
                Some(("M_FORBIDDEN", reason.as_str())),
            ));
        }
        Verdict::Forbidden => return Err(MatrixError::forbidden("Invalid auth")),
    }
    session.complete(&ctx.state.db, stage).await?;
    if flows
        .iter()
        .any(|flow| flow.is_complete(&session.completed_stages))
    {
        return Ok(Completed {
            session_id: session.session_id,
            stages: session.completed_stages,
        });
    }
    Err(challenge(flows, &session, None))
}
