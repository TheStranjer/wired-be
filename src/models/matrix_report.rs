//! The `matrix_reports` table: a Matrix user's report of an event, a room or a
//! user, kept beside `reports` for the moderators.
//!
//! The reported thing may live on another server and has no `users` row, which
//! `reports.target_id` requires, so these reports are a sibling table whose
//! target is text: [`MatrixReport::matrix_room_id`],
//! [`matrix_event_id`](MatrixReport::matrix_event_id) and
//! [`matrix_user_id`](MatrixReport::matrix_user_id). An event report also keeps
//! a snapshot of the reported PDU as stored when it was filed. [`insert`] is
//! the only writer; [`list`] and [`count`] are the admin listing's reads. The
//! state is the same [`ReportState`] the `reports` table uses.

use chrono::{DateTime, Utc};
use serde_json::Value;
use sqlx::{PgExecutor, Postgres, QueryBuilder};
use uuid::Uuid;

use crate::{error::AppResult, models::report::ReportState, util::id::new_id};

/// [`insert`]: the row, with the state and both timestamps left to their defaults.
const INSERT_SQL: &str = "INSERT INTO matrix_reports (
     id, reporter_id, kind, matrix_room_id, matrix_event_id, matrix_user_id,
     reason, score, event_snapshot
) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING *";

/// [`list`]: the start of the page statement; the filter and window follow.
const LIST_SQL: &str = "SELECT * FROM matrix_reports";

/// [`count`]: the start of the total statement; the filter follows.
const COUNT_SQL: &str = "SELECT count(*) FROM matrix_reports";

/// What a Matrix report is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "lowercase")]
pub enum MatrixReportKind {
    /// One event of a room.
    Event,
    /// A whole room.
    Room,
    /// A user.
    User,
}

impl MatrixReportKind {
    /// The kind's lowercase name, as stored and as the admin listing shows it.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Event => "event",
            Self::Room => "room",
            Self::User => "user",
        }
    }
}

/// One row of `matrix_reports`.
#[derive(Clone, Debug, PartialEq, Eq, sqlx::FromRow)]
pub struct MatrixReport {
    /// `UUIDv7` primary key, minted by [`insert`].
    pub id: Uuid,
    /// The local account that filed the report.
    pub reporter_id: Uuid,
    /// What the report is about.
    pub kind: MatrixReportKind,
    /// The reported room; set for event and room reports.
    pub matrix_room_id: Option<String>,
    /// The reported event; set for event reports.
    pub matrix_event_id: Option<String>,
    /// The reported user; set for user reports.
    pub matrix_user_id: Option<String>,
    /// What the reporter wrote; empty when they said nothing.
    pub reason: String,
    /// The legacy `score` of an event report, when the client sent one.
    pub score: Option<i64>,
    /// The reported event's PDU as stored when the report was filed.
    pub event_snapshot: Option<Value>,
    /// Where the report stands.
    pub state: ReportState,
    /// When the report was filed.
    pub inserted_at: DateTime<Utc>,
    /// When the row last changed.
    pub updated_at: DateTime<Utc>,
}

/// What [`insert`] stores for one report.
#[derive(Clone, Copy, Debug)]
pub struct NewMatrixReport<'a> {
    /// The local account that files the report.
    pub reporter_id: Uuid,
    /// What the report is about; the target fields must match it.
    pub kind: MatrixReportKind,
    /// The reported room; required for event and room reports.
    pub matrix_room_id: Option<&'a str>,
    /// The reported event; required for event reports.
    pub matrix_event_id: Option<&'a str>,
    /// The reported user; required for user reports.
    pub matrix_user_id: Option<&'a str>,
    /// The reporter's words; may be empty.
    pub reason: &'a str,
    /// The legacy score, when sent.
    pub score: Option<i64>,
    /// The reported event's PDU, for an event report.
    pub event_snapshot: Option<&'a Value>,
}

/// Files a report and returns the stored row, open and unassigned.
///
/// # Errors
///
/// A target that does not match the kind violates the table's check; any
/// database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn insert<'e, E: PgExecutor<'e>>(
    executor: E,
    new: &NewMatrixReport<'_>,
) -> AppResult<MatrixReport> {
    let row = sqlx::query_as::<_, MatrixReport>(INSERT_SQL)
        .bind(new_id())
        .bind(new.reporter_id)
        .bind(new.kind)
        .bind(new.matrix_room_id)
        .bind(new.matrix_event_id)
        .bind(new.matrix_user_id)
        .bind(new.reason)
        .bind(new.score)
        .bind(new.event_snapshot)
        .fetch_one(executor)
        .await?;
    Ok(row)
}

/// Appends the optional state filter to `builder`.
fn push_state_filter(builder: &mut QueryBuilder<Postgres>, state: Option<ReportState>) {
    if let Some(state) = state {
        let _filter: &mut _ = builder.push(" WHERE state = ").push_bind(state);
    }
}

/// One window of reports, newest filing first, optionally only those in `state`.
///
/// `limit` rows after skipping `offset`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn list<'e, E: PgExecutor<'e>>(
    executor: E,
    state: Option<ReportState>,
    limit: i64,
    offset: i64,
) -> AppResult<Vec<MatrixReport>> {
    let mut builder = QueryBuilder::<Postgres>::new(LIST_SQL);
    push_state_filter(&mut builder, state);
    let _window: &mut _ = builder
        .push(" ORDER BY id DESC LIMIT ")
        .push_bind(limit)
        .push(" OFFSET ")
        .push_bind(offset);
    let rows = builder
        .build_query_as::<MatrixReport>()
        .fetch_all(executor)
        .await?;
    Ok(rows)
}

/// How many reports are in `state`, or all of them when it is `None`.
///
/// # Errors
///
/// Any database failure arrives as [`AppError::Database`](crate::error::AppError).
pub async fn count<'e, E: PgExecutor<'e>>(
    executor: E,
    state: Option<ReportState>,
) -> AppResult<i64> {
    let mut builder = QueryBuilder::<Postgres>::new(COUNT_SQL);
    push_state_filter(&mut builder, state);
    let total = builder
        .build_query_scalar::<i64>()
        .fetch_one(executor)
        .await?;
    Ok(total)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{error::AppError, test_fixtures::local_user};

    /// A room report for `reporter_id` with `reason`.
    const fn room_report(reporter_id: Uuid, reason: &str) -> NewMatrixReport<'_> {
        NewMatrixReport {
            reporter_id,
            kind: MatrixReportKind::Room,
            matrix_room_id: Some("!room:remote.test"),
            matrix_event_id: None,
            matrix_user_id: None,
            reason,
            score: None,
            event_snapshot: None,
        }
    }

    /// Each kind stores its own target columns and the snapshot, open by default.
    #[tokio::test]
    async fn insert_stores_each_kind() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_report_model").await;
        let snapshot = json!({"type": "m.room.message", "content": {"body": "hi"}});

        let event = insert(
            db.pool(),
            &NewMatrixReport {
                kind: MatrixReportKind::Event,
                matrix_event_id: Some("$event"),
                score: Some(-50),
                event_snapshot: Some(&snapshot),
                ..room_report(user.id, "rude")
            },
        )
        .await
        .expect("an event report inserts");
        assert_eq!(event.kind, MatrixReportKind::Event, "kind");
        assert_eq!(event.matrix_event_id.as_deref(), Some("$event"), "event id");
        assert_eq!(event.event_snapshot, Some(snapshot), "snapshot");
        assert_eq!(event.score, Some(-50), "score");
        assert_eq!(event.state, ReportState::Open, "a fresh report is open");

        let room = insert(db.pool(), &room_report(user.id, ""))
            .await
            .expect("a room report inserts");
        assert_eq!(
            room.matrix_room_id.as_deref(),
            Some("!room:remote.test"),
            "room id"
        );
        assert!(room.event_snapshot.is_none(), "no snapshot for a room");

        let target = insert(
            db.pool(),
            &NewMatrixReport {
                kind: MatrixReportKind::User,
                matrix_room_id: None,
                matrix_user_id: Some("@bad:remote.test"),
                ..room_report(user.id, "spam")
            },
        )
        .await
        .expect("a user report inserts");
        assert_eq!(
            target.matrix_user_id.as_deref(),
            Some("@bad:remote.test"),
            "user id"
        );
    }

    /// A target that does not fit the kind is refused by the table.
    #[tokio::test]
    async fn a_mismatched_target_is_refused() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_report_check").await;
        let bad = NewMatrixReport {
            kind: MatrixReportKind::User,
            ..room_report(user.id, "x")
        };
        let refused = insert(db.pool(), &bad)
            .await
            .expect_err("a user report without a user target is refused");
        assert!(
            matches!(refused, AppError::Database(_)),
            "the check constraint is a database error: {refused}"
        );
    }

    /// Listing is newest first, windowed, and filtered and counted by state.
    #[tokio::test]
    async fn list_and_count_follow_state_and_window() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let user = local_user(db.pool(), "matrix_report_list").await;
        let first = insert(db.pool(), &room_report(user.id, "one"))
            .await
            .expect("first");
        let second = insert(db.pool(), &room_report(user.id, "two"))
            .await
            .expect("second");
        sqlx::query("UPDATE matrix_reports SET state = 'closed' WHERE id = $1")
            .bind(first.id)
            .execute(db.pool())
            .await
            .map(drop)
            .expect("close one");

        let all = list(db.pool(), None, 10, 0).await.expect("list all");
        let ids: Vec<Uuid> = all.iter().map(|row| row.id).collect();
        assert_eq!(ids, vec![second.id, first.id], "newest first");
        let page = list(db.pool(), None, 1, 1).await.expect("second page");
        assert_eq!(page.len(), 1, "one row in the window");
        assert_eq!(page.first().map(|row| row.id), Some(first.id), "offset");
        let open = list(db.pool(), Some(ReportState::Open), 10, 0)
            .await
            .expect("list open");
        assert_eq!(open.len(), 1, "one open report");
        assert_eq!(count(db.pool(), None).await.expect("count all"), 2, "all");
        assert_eq!(
            count(db.pool(), Some(ReportState::Closed))
                .await
                .expect("count closed"),
            1,
            "closed"
        );
    }
}
