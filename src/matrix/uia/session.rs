//! The `matrix_uia_sessions` table: one row per user-interactive auth session.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::PgPool;

use super::SESSION_LIFETIME;
use crate::{error::AppResult, util::token::random_token};

/// The random bytes behind a session id.
const SESSION_BYTES: usize = 16;

/// A user-interactive auth session.
#[derive(Debug, Clone, PartialEq, Eq, sqlx::FromRow)]
pub struct UiaSession {
    /// The `session` the client sends back with every attempt.
    pub session_id: String,
    /// The stage types the client has passed, in order.
    pub completed_stages: Vec<String>,
    /// The `params` of the challenge: what each stage tells the client.
    pub params: Value,
    /// When the session stops being accepted.
    pub expires_at: DateTime<Utc>,
}

impl UiaSession {
    /// Starts a session with `params` that lasts [`SESSION_LIFETIME`] from `now`.
    ///
    /// Sessions already expired at `now` are deleted on the way, so the table
    /// does not grow without a job to clean it.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn create(pool: &PgPool, params: &Value, now: DateTime<Utc>) -> AppResult<Self> {
        Self::create_for(pool, params, None, now).await
    }

    /// Starts a session about `subject`, like [`create`](Self::create).
    ///
    /// [`latest_for`](Self::latest_for) finds the session by its subject.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn create_for(
        pool: &PgPool,
        params: &Value,
        subject: Option<&str>,
        now: DateTime<Utc>,
    ) -> AppResult<Self> {
        let purged = sqlx::query("DELETE FROM matrix_uia_sessions WHERE expires_at <= $1")
            .bind(now)
            .execute(pool)
            .await?
            .rows_affected();
        tracing::debug!(purged, "purged expired UIA sessions");
        let session = sqlx::query_as::<_, Self>(
            "INSERT INTO matrix_uia_sessions (session_id, params, expires_at, subject) \
             VALUES ($1, $2, $3, $4) RETURNING *",
        )
        .bind(random_token(SESSION_BYTES))
        .bind(params)
        .bind(now + SESSION_LIFETIME)
        .bind(subject)
        .fetch_one(pool)
        .await?;
        Ok(session)
    }

    /// The newest session about `subject` that has not expired at `now`.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn latest_for(
        pool: &PgPool,
        subject: &str,
        now: DateTime<Utc>,
    ) -> AppResult<Option<Self>> {
        let session = sqlx::query_as::<_, Self>(
            "SELECT * FROM matrix_uia_sessions WHERE subject = $1 AND expires_at > $2 \
             ORDER BY expires_at DESC LIMIT 1",
        )
        .bind(subject)
        .bind(now)
        .fetch_optional(pool)
        .await?;
        Ok(session)
    }

    /// The session `session_id` as long as it has not expired at `now`.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn get(
        pool: &PgPool,
        session_id: &str,
        now: DateTime<Utc>,
    ) -> AppResult<Option<Self>> {
        let session = sqlx::query_as::<_, Self>(
            "SELECT * FROM matrix_uia_sessions WHERE session_id = $1 AND expires_at > $2",
        )
        .bind(session_id)
        .bind(now)
        .fetch_optional(pool)
        .await?;
        Ok(session)
    }

    /// Records that the client passed `stage`; a stage already passed stays as it is.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn complete(&mut self, pool: &PgPool, stage: &str) -> AppResult<()> {
        if self.completed_stages.iter().any(|done| done == stage) {
            return Ok(());
        }
        let stages = sqlx::query_scalar::<_, Vec<String>>(
            "UPDATE matrix_uia_sessions \
             SET completed_stages = array_append(completed_stages, $2) \
             WHERE session_id = $1 AND NOT ($2 = ANY (completed_stages)) \
             RETURNING completed_stages",
        )
        .bind(&self.session_id)
        .bind(stage)
        .fetch_optional(pool)
        .await?;
        match stages {
            Some(all) => self.completed_stages = all,
            None => self.completed_stages.push(stage.to_owned()),
        }
        Ok(())
    }

    /// Deletes the session `session_id`, for an endpoint that has used it up.
    ///
    /// # Errors
    ///
    /// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
    pub async fn delete(pool: &PgPool, session_id: &str) -> AppResult<()> {
        sqlx::query("DELETE FROM matrix_uia_sessions WHERE session_id = $1")
            .bind(session_id)
            .execute(pool)
            .await
            .map(drop)?;
        Ok(())
    }
}
