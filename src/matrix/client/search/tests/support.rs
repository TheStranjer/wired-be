//! Helpers of the search tests: requests, fixtures and readings of answers.

use axum::{
    Router,
    body::Body,
    http::{
        Request, StatusCode,
        header::{AUTHORIZATION, CONTENT_TYPE},
    },
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;

use crate::{
    matrix::client::{
        messages::tests::support::{Spec, Timeline},
        search::router,
    },
    models::matrix_event::MatrixEvent,
    state::AppState,
};

/// Sends `body` to `POST /v3/search` with `query` (with its `?`, or empty) and `token`.
pub(super) async fn post(
    state: &AppState,
    query: &str,
    body: &Value,
    token: Option<&str>,
) -> (StatusCode, Value) {
    let app = Router::new()
        .nest("/_matrix/client", router())
        .with_state(state.clone());
    let mut builder = Request::post(format!("/_matrix/client/v3/search{query}"))
        .header(CONTENT_TYPE, "application/json");
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let request = builder
        .body(Body::from(body.to_string()))
        .expect("the request is valid");
    let response = app.oneshot(request).await.expect("the router answers");
    let status = response.status();
    let bytes = response
        .into_body()
        .collect()
        .await
        .expect("the body collects")
        .to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// The `room_events` of the answer to a search with `criteria`, read from `query`'s page.
pub(super) async fn page(state: &AppState, token: &str, query: &str, criteria: &Value) -> Value {
    let body = json!({"search_categories": {"room_events": criteria}});
    let answer = post(state, query, &body, Some(token)).await;
    assert_eq!(answer.0, StatusCode::OK, "status of {}", answer.1);
    answer.1["search_categories"]["room_events"].clone()
}

/// The `room_events` of the answer to a search with `criteria`.
pub(super) async fn search(state: &AppState, token: &str, criteria: Value) -> Value {
    page(state, token, "", &criteria).await
}

/// The IDs of the events of the results of `room_events`, in order.
pub(super) fn found(room_events: &Value) -> Vec<String> {
    room_events["results"].as_array().map_or_default(|list| {
        list.iter()
            .filter_map(|hit| hit["result"]["event_id"].as_str().map(str::to_owned))
            .collect()
    })
}

/// The query string that reads the page after the one `room_events` is.
pub(super) fn next(room_events: &Value) -> String {
    let token = room_events["next_batch"]
        .as_str()
        .expect("the page has a next_batch");
    let encoded: String = url::form_urlencoded::byte_serialize(token.as_bytes()).collect();
    format!("?next_batch={encoded}")
}

/// Stores a text message `name` with `body` from `sender`.
pub(super) async fn say(
    timeline: &mut Timeline,
    sender: &str,
    name: &str,
    body: &str,
) -> MatrixEvent {
    timeline
        .event(&Spec {
            name,
            kind: "m.room.message",
            state_key: None,
            sender,
            content: json!({"msgtype": "m.text", "body": body}),
        })
        .await
}

/// A second room, created and joined by its owner.
#[derive(Debug)]
pub(super) struct Other {
    /// The room's ID.
    pub(super) id: String,
    /// Its timeline.
    pub(super) timeline: Timeline,
}

/// A room named after `suffix` that `owner` created and joined.
pub(super) async fn second_room(pool: &PgPool, suffix: &str, owner: &str) -> Other {
    let id = format!("!{suffix}:example.test");
    let mut timeline = Timeline::new(pool, &id, owner).await;
    let create = format!("create_{suffix}");
    let _create = timeline
        .state(&Spec {
            name: &create,
            kind: "m.room.create",
            state_key: Some(""),
            sender: owner,
            content: json!({"room_version": "11"}),
        })
        .await;
    let _join = timeline
        .member(&format!("join_{suffix}"), owner, "join")
        .await;
    Other { id, timeline }
}
