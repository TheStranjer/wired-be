//! Matrix reports in the admin report listing
//! (`GET /api/v1/pleroma/admin/reports`, WBE-1020): they ride beside the fedi
//! reports under `matrix_reports`, labelled "Matrix", with the reported
//! event's body unless it is encrypted, and are counted in the total.
//!
//! The reports are seeded through [`wired_be::models::matrix_report`]
//! directly; the Matrix endpoints that file them are tested in the crate.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};
use wired_be::models::{
    matrix_report::{self, MatrixReportKind, NewMatrixReport},
    user::{Flag, NewUser},
};

use crate::common;

/// The admin reports route.
const ADMIN: &str = "/api/v1/pleroma/admin/reports";

/// `GET` of the listing with `query` as `token`, asserted 200.
async fn list(app: &axum::Router, query: &str, token: &str) -> Value {
    let response = common::TestRequest::get(&format!("{ADMIN}?{query}"))
        .bearer(token)
        .send(app)
        .await;
    common::assert_answer(&response, StatusCode::OK, "a staff read");
    response.json_value()
}

/// An event report listing shows the Matrix label, the targets and the body.
#[tokio::test]
async fn the_listing_includes_matrix_reports() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let admin = common::create_local_user_with(&pool, "amr_root", |user| NewUser {
        is_admin: Flag::new(true),
        ..user
    })
    .await;
    let token = common::create_app_and_token(&pool, &admin, "admin:read:reports").await;
    let reporter = common::create_local_user(&pool, "amr_reporter").await;
    let snapshot = json!({"type": "m.room.message", "content": {"body": "buy my stuff"}});
    let event = matrix_report::insert(
        &pool,
        &NewMatrixReport {
            reporter_id: reporter.id,
            kind: MatrixReportKind::Event,
            matrix_room_id: Some("!room:remote.test"),
            matrix_event_id: Some("$spam"),
            matrix_user_id: None,
            reason: "spam",
            score: None,
            event_snapshot: Some(&snapshot),
        },
    )
    .await
    .expect("the event report inserts");
    let sealed = json!({"type": "m.room.encrypted", "content": {"ciphertext": "xyz"}});
    let _hidden = matrix_report::insert(
        &pool,
        &NewMatrixReport {
            reporter_id: reporter.id,
            kind: MatrixReportKind::Event,
            matrix_room_id: Some("!room:remote.test"),
            matrix_event_id: Some("$sealed"),
            matrix_user_id: None,
            reason: "",
            score: None,
            event_snapshot: Some(&sealed),
        },
    )
    .await
    .expect("the encrypted report inserts");

    let answer = list(&app, "", &token).await;

    assert_eq!(answer["total"], json!(2), "the Matrix reports are counted");
    assert_eq!(answer["reports"], json!([]), "no fedi reports");
    let listed = answer["matrix_reports"].as_array().expect("the array");
    assert_eq!(listed.len(), 2, "both listed");
    let shown = listed
        .iter()
        .find(|entry| entry["id"] == event.id.to_string())
        .expect("the event report is listed");
    assert_eq!(shown["label"], "Matrix", "labelled");
    assert_eq!(shown["kind"], "event", "the kind");
    assert_eq!(shown["matrix_event_id"], "$spam", "the event");
    assert_eq!(shown["matrix_room_id"], "!room:remote.test", "the room");
    assert_eq!(shown["body"], "buy my stuff", "the body of a plain event");
    assert_eq!(shown["content"], "spam", "the reason");
    assert_eq!(
        shown["actor"]["id"],
        reporter.id.to_string(),
        "the reporter"
    );
    let encrypted = listed
        .iter()
        .find(|entry| entry["matrix_event_id"] == "$sealed")
        .expect("the encrypted report is listed");
    assert!(
        encrypted.get("body").is_none(),
        "no body for an encrypted event"
    );
}

/// The `state` filter applies to Matrix reports; a rule filter selects none.
#[tokio::test]
async fn filters_apply_to_matrix_reports() {
    let db = common::test_db().await;
    let pool = db.pool().clone();
    let app = common::test_app(pool.clone());
    let admin = common::create_local_user_with(&pool, "amr_filter_root", |user| NewUser {
        is_admin: Flag::new(true),
        ..user
    })
    .await;
    let token = common::create_app_and_token(&pool, &admin, "admin:read:reports").await;
    let reporter = common::create_local_user(&pool, "amr_filter_reporter").await;
    let _filed = matrix_report::insert(
        &pool,
        &NewMatrixReport {
            reporter_id: reporter.id,
            kind: MatrixReportKind::User,
            matrix_room_id: None,
            matrix_event_id: None,
            matrix_user_id: Some("@mallory:remote.test"),
            reason: "harassment",
            score: None,
            event_snapshot: None,
        },
    )
    .await
    .expect("the user report inserts");

    let open = list(&app, "state=open", &token).await;
    assert_eq!(open["total"], json!(1), "an open report");
    assert_eq!(
        open["matrix_reports"][0]["matrix_user_id"], "@mallory:remote.test",
        "the user target"
    );
    let closed = list(&app, "state=closed", &token).await;
    assert_eq!(closed["total"], json!(0), "none closed");
    assert!(closed.get("matrix_reports").is_none(), "the key is omitted");
    let ruled = list(&app, "rule_id=01934567-89ab-7cde-f012-3456789abcde", &token).await;
    assert_eq!(ruled["total"], json!(0), "a rule filter selects none");
}
