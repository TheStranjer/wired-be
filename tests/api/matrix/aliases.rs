//! The `r0` client prefix, an alias of `v3`, and `M_UNRECOGNIZED` for unknown `/_matrix` paths.

#![cfg(test)]

use axum::http::StatusCode;
use serde_json::{Value, json};

use crate::common::{
    self,
    matrix::{assert_errcode, matrix_app, matrix_user},
    matrix_federation::matrix_app_federating,
};

/// `body` without the `unsigned.age` of its events, which grows with the clock.
fn without_age(mut body: Value) -> Value {
    if let Some(events) = body["chunk"].as_array_mut() {
        for event in events {
            if let Some(unsigned) = event["unsigned"].as_object_mut() {
                let _age = unsigned.remove("age");
            }
        }
    }
    body
}

/// `r0` answers the messages and `joined_members` of a room as `v3` does.
#[tokio::test]
async fn r0_answers_like_v3() {
    let db = common::test_db().await;
    let app = matrix_app_federating(&db).await.app;
    let alice = matrix_user(&app, "alice").await;
    let (status, room) = alice.post("/v3/createRoom", &json!({"name": "Old"})).await;
    assert_eq!(status, StatusCode::OK, "createRoom answers {room}");
    let room_id = room["room_id"].as_str().expect("a room id");

    for tail in ["messages?dir=b&limit=5", "joined_members"] {
        let v3 = alice.get(&format!("/v3/rooms/{room_id}/{tail}")).await;
        let r0 = alice.get(&format!("/r0/rooms/{room_id}/{tail}")).await;
        assert_eq!(v3.0, StatusCode::OK, "v3 {tail} answers {}", v3.1);
        assert_eq!(r0.0, v3.0, "r0 {tail} has the v3 status");
        assert_eq!(
            without_age(r0.1),
            without_age(v3.1),
            "r0 {tail} is the v3 answer"
        );
    }
}

/// `r0` is served for writes too, keeps the authentication rules, and has no `v1` alias.
#[tokio::test]
async fn r0_serves_writes_and_checks_the_token() {
    let db = common::test_db().await;
    let app = matrix_app_federating(&db).await.app;
    let alice = matrix_user(&app, "alice").await;
    let (status, room) = alice.post("/r0/createRoom", &json!({"name": "Old"})).await;
    assert_eq!(status, StatusCode::OK, "createRoom over r0 answers {room}");

    let anonymous = common::TestRequest::get("/_matrix/client/r0/joined_rooms")
        .send(&app.router)
        .await;
    assert_eq!(anonymous.status, StatusCode::UNAUTHORIZED, "no token");
    let body: Value = serde_json::from_str(&anonymous.text()).expect("a JSON error");
    assert_eq!(body["errcode"], json!("M_MISSING_TOKEN"), "the v3 error");

    let nothing = alice.get("/r0/no/such/endpoint").await;
    assert_errcode(&nothing, StatusCode::NOT_FOUND, "M_UNRECOGNIZED");
    let wrong_method = alice.delete("/r0/joined_rooms").await;
    assert_errcode(
        &wrong_method,
        StatusCode::METHOD_NOT_ALLOWED,
        "M_UNRECOGNIZED",
    );
}

/// An unknown `/_matrix` path is 404 `M_UNRECOGNIZED` with CORS, in a known family or not.
#[tokio::test]
async fn an_unknown_matrix_path_is_m_unrecognized() {
    let db = common::test_db().await;
    let app = matrix_app(&db);

    for path in [
        "/_matrix/unknown",
        "/_matrix/foo/bar",
        "/_matrix",
        "/_matrix/client",
    ] {
        let response = common::TestRequest::get(path).send(&app.router).await;
        assert_eq!(response.status, StatusCode::NOT_FOUND, "{path} is a 404");
        assert_eq!(
            response.header("x-wired-fallback"),
            None,
            "{path} is Matrix's"
        );
        assert_eq!(
            response.header("access-control-allow-origin"),
            Some("*"),
            "{path} has CORS"
        );
        let body: Value = serde_json::from_str(&response.text()).expect("a JSON error");
        assert_eq!(
            body,
            json!({"errcode": "M_UNRECOGNIZED", "error": "Unrecognized request"}),
            "{path} has the spec's body"
        );
    }
}
