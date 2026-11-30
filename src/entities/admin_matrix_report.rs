//! The admin API's entity for a Matrix report (WBE-1020).
//!
//! A [`MatrixReportRow`] is the sibling of a fedi report: it names a Matrix
//! event, room or user rather than an account. The admin report listing
//! (`GET /api/v1/pleroma/admin/reports`) carries these under `matrix_reports`,
//! each labelled `"Matrix"` and showing the reported event's `body` unless the
//! event is encrypted.

use serde::Serialize;
use serde_json::Value;

use crate::{
    config::Config,
    entities::admin_account::AdminAccount,
    models::{matrix_report::MatrixReport as MatrixReportRow, user::User},
    util::time::mastodon_time,
};

/// The label every Matrix report carries, so a console can tell it from a fedi report.
const LABEL: &str = "Matrix";

/// The event type of an end-to-end encrypted event, whose body is never shown.
const ENCRYPTED_TYPE: &str = "m.room.encrypted";

/// One Matrix report as the admin report listing renders it.
#[derive(Debug, Serialize)]
pub struct AdminMatrixReport {
    /// The row's `UUIDv7` as lowercase hyphenated text.
    pub id: String,
    /// Always `"Matrix"`.
    pub label: &'static str,
    /// What is reported: `event`, `room` or `user`.
    pub kind: &'static str,
    /// Where the report stands: `open`, `closed` or `resolved`.
    pub state: &'static str,
    /// The reporting account, as an admin sees it.
    pub actor: AdminAccount,
    /// The reporter's own words, verbatim.
    pub content: String,
    /// When the report was filed, in the Mastodon time format.
    pub created_at: String,
    /// The reported room, for event and room reports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matrix_room_id: Option<String>,
    /// The reported event, for event reports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matrix_event_id: Option<String>,
    /// The reported user, for user reports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matrix_user_id: Option<String>,
    /// The legacy score the client sent, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<i64>,
    /// The reported event's text body; absent when it is encrypted or has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// The text body of the snapshotted event, unless it is encrypted or has none.
fn reported_body(snapshot: &Value) -> Option<String> {
    if snapshot.get("type").and_then(Value::as_str) == Some(ENCRYPTED_TYPE) {
        return None;
    }
    snapshot
        .get("content")
        .and_then(|content| content.get("body"))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

impl AdminMatrixReport {
    /// Renders one `matrix_reports` row filed by `reporter`.
    #[must_use]
    pub fn from_row(row: &MatrixReportRow, reporter: &User, config: &Config) -> Self {
        Self {
            id: row.id.to_string(),
            label: LABEL,
            kind: row.kind.as_str(),
            state: row.state.as_str(),
            actor: AdminAccount::from_user(reporter, config),
            content: row.reason.clone(),
            created_at: mastodon_time(&row.inserted_at),
            matrix_room_id: row.matrix_room_id.clone(),
            matrix_event_id: row.matrix_event_id.clone(),
            matrix_user_id: row.matrix_user_id.clone(),
            score: row.score,
            body: row.event_snapshot.as_ref().and_then(reported_body),
        }
    }
}

#[cfg(test)]
mod tests {
    use chrono::Utc;
    use serde_json::json;
    use uuid::Uuid;

    use super::*;
    use crate::models::{matrix_report::MatrixReportKind, report::ReportState};

    /// A row of `kind` carrying `snapshot`.
    fn row(kind: MatrixReportKind, snapshot: Option<Value>) -> MatrixReportRow {
        MatrixReportRow {
            id: Uuid::nil(),
            reporter_id: Uuid::nil(),
            kind,
            matrix_room_id: Some("!room:remote.test".to_owned()),
            matrix_event_id: Some("$event".to_owned()),
            matrix_user_id: None,
            reason: "rude".to_owned(),
            score: None,
            event_snapshot: snapshot,
            state: ReportState::Open,
            inserted_at: Utc::now(),
            updated_at: Utc::now(),
        }
    }

    /// A plain text event shows its body; an encrypted one and one without a body do not.
    #[test]
    fn the_body_is_shown_unless_encrypted() {
        let text = json!({"type": "m.room.message", "content": {"body": "hello"}});
        assert_eq!(reported_body(&text).as_deref(), Some("hello"), "text body");
        let sealed =
            json!({"type": "m.room.encrypted", "content": {"body": "x", "ciphertext": "y"}});
        assert_eq!(
            reported_body(&sealed),
            None,
            "encrypted events show nothing"
        );
        let bare = json!({"type": "m.room.topic", "content": {"topic": "t"}});
        assert_eq!(reported_body(&bare), None, "no body, nothing shown");
    }

    /// The entity carries the label, the targets and the body, and omits what is unset.
    #[tokio::test]
    async fn the_entity_is_labelled_and_sparse() {
        let db = crate::test_db::test_db().await.expect("test database slot");
        let reporter = crate::test_fixtures::local_user(db.pool(), "amr_reporter").await;
        let snapshot = json!({"type": "m.room.message", "content": {"body": "hello"}});
        let entity = AdminMatrixReport::from_row(
            &row(MatrixReportKind::Event, Some(snapshot)),
            &reporter,
            &Config::for_tests(),
        );
        let value = serde_json::to_value(entity).expect("the entity serializes");
        assert_eq!(value["label"], "Matrix", "the label");
        assert_eq!(value["kind"], "event", "the kind");
        assert_eq!(value["state"], "open", "the state");
        assert_eq!(value["content"], "rude", "the reason");
        assert_eq!(value["matrix_event_id"], "$event", "the event");
        assert_eq!(value["body"], "hello", "the body");
        assert!(value.get("matrix_user_id").is_none(), "no user target");
        assert!(value.get("score").is_none(), "no score");
        assert_eq!(value["actor"]["id"], reporter.id.to_string(), "the actor");
    }
}
