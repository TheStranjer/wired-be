//! Tests of the endpoints that change push rules, through the area's router.

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::tests::{Signed, app, get, ids, signed};
use crate::{models::matrix_push_rule::latest_stream_id, state::AppState, test_support::app_state};

/// Sends `method` to `uri` as `who` with the JSON `body`.
async fn send(
    state: &AppState,
    method: Method,
    uri: &str,
    who: &Signed,
    body: &Value,
) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header(AUTHORIZATION, format!("Bearer {}", who.token))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app(state.clone()).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// Sends the request and asserts it answered `expected`; returns the body.
async fn expect(
    state: &AppState,
    who: &Signed,
    request: (Method, &str, &Value),
    expected: StatusCode,
) -> Value {
    let (method, uri, body) = request;
    let (status, answer) = send(state, method.clone(), uri, who, body).await;
    assert_eq!(status, expected, "{method} {uri} {body}: {answer}");
    answer
}

/// Sends the request and asserts it answered 200; returns the body.
async fn ok(state: &AppState, who: &Signed, method: Method, uri: &str, body: &Value) -> Value {
    expect(state, who, (method, uri, body), StatusCode::OK).await
}

/// `GET`s `uri` as `who`, asserting 200; returns the body.
async fn read(state: &AppState, who: &Signed, uri: &str) -> Value {
    let (status, answer) = get(state, uri, Some(&who.token)).await;
    assert_eq!(status, StatusCode::OK, "{uri}: {answer}");
    answer
}

/// `PUT`s the content rule `rule_id` matching `pattern` at `query` (`""` or `"?before=x"`).
async fn put_content(state: &AppState, who: &Signed, rule_id: &str, query: &str, pattern: &str) {
    let uri = format!("/v3/pushrules/global/content/{rule_id}{query}");
    let body = json!({"actions": ["notify"], "pattern": pattern});
    let answer = ok(state, who, Method::PUT, &uri, &body).await;
    assert_eq!(answer, json!({}), "{uri}: an empty object");
}

/// The caller's `content` rule IDs.
async fn content_ids(state: &AppState, who: &Signed) -> Vec<String> {
    ids(&read(state, who, "/v3/pushrules/global/").await, "content")
}

/// The caller's push-rules stream position.
async fn position(pool: &PgPool, id: Uuid) -> i64 {
    latest_stream_id(pool, id).await.unwrap()
}

/// New rules go first, `before` and `after` place relative to a rule, a replace keeps its place.
#[tokio::test]
async fn put_creates_orders_and_replaces() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_put").await;
    let expected = ["b", "c", "d", "a", ".m.rule.contains_user_name"];

    put_content(&state, &who, "a", "", "a").await;
    put_content(&state, &who, "b", "", "b").await;
    put_content(&state, &who, "c", "?after=b", "c").await;
    put_content(&state, &who, "d", "?before=a", "d").await;
    assert_eq!(
        content_ids(&state, &who).await,
        expected,
        "user rules by position, ahead of the defaults"
    );

    put_content(&state, &who, "c", "", "changed").await;
    assert_eq!(
        content_ids(&state, &who).await,
        expected,
        "a replace keeps its place"
    );
    let rule = read(&state, &who, "/v3/pushrules/global/content/c").await;
    assert_eq!(rule["pattern"], "changed", "the new pattern");
    assert_eq!(rule["default"], false, "a user rule");
}

/// Other kinds take their own body fields; the deprecated actions are accepted.
#[tokio::test]
async fn put_accepts_each_kind() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_kinds").await;
    let conditions = json!([{"kind": "event_match", "key": "type", "pattern": "m.room.message"}]);

    let cases = [
        (
            "override",
            "mine",
            json!({"actions": ["dont_notify"], "conditions": conditions}),
        ),
        ("underride", "last", json!({"actions": ["coalesce"]})),
        ("room", "!room:example.org", json!({"actions": ["notify"]})),
        (
            "sender",
            "@bob:example.org",
            json!({"actions": [{"set_tweak": "sound", "value": "ping"}]}),
        ),
    ];
    for (kind, id, body) in cases {
        let uri = format!("/v3/pushrules/global/{kind}/{id}");
        let created = ok(&state, &who, Method::PUT, &uri, &body).await;
        assert_eq!(created, json!({}), "{kind}");
        let rule = read(&state, &who, &uri).await;
        assert_eq!(rule["rule_id"], id, "{kind}: the rule is stored");
        assert_eq!(rule["default"], false, "{kind}: a user rule");
    }
    let mine = read(&state, &who, "/v3/pushrules/global/override/mine").await;
    assert_eq!(mine["conditions"], conditions, "the conditions");
}

/// Reserved IDs, bad bodies, an unknown kind and absent anchors are refused.
#[tokio::test]
async fn put_refuses_bad_requests() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_refuse").await;
    let valid = json!({"actions": ["notify"], "pattern": "x"});

    for uri in [
        "/v3/pushrules/global/content/.mine",
        "/v3/pushrules/global/override/.m.rule.master",
    ] {
        let refused = expect(
            &state,
            &who,
            (Method::PUT, uri, &valid),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(refused["errcode"], "M_INVALID_PARAM", "{uri}");
    }

    let cases = [
        (
            "/v3/pushrules/global/content/x",
            json!({"actions": ["explode"], "pattern": "x"}),
            "M_INVALID_PARAM",
        ),
        (
            "/v3/pushrules/global/content/x",
            json!({"actions": ["notify"]}),
            "M_MISSING_PARAM",
        ),
        (
            "/v3/pushrules/global/content/x",
            json!({"pattern": "x"}),
            "M_BAD_JSON",
        ),
        (
            "/v3/pushrules/global/override/x",
            json!({"actions": ["notify"], "conditions": [{"kind": 3}]}),
            "M_INVALID_PARAM",
        ),
    ];
    for (uri, body, errcode) in cases {
        let refused = expect(
            &state,
            &who,
            (Method::PUT, uri, &body),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(refused["errcode"], errcode, "{uri} {body}");
    }

    for uri in [
        "/v3/pushrules/global/bogus/x",
        "/v3/pushrules/global/content/x?before=nobody",
        "/v3/pushrules/global/content/x?after=nobody",
    ] {
        let missing = expect(
            &state,
            &who,
            (Method::PUT, uri, &valid),
            StatusCode::NOT_FOUND,
        )
        .await;
        assert_eq!(missing["errcode"], "M_NOT_FOUND", "{uri}");
    }
    assert_eq!(
        content_ids(&state, &who).await,
        [".m.rule.contains_user_name"],
        "nothing was created"
    );
}

/// A user rule is deleted, a default rule is refused, an absent rule is 404.
#[tokio::test]
async fn delete_removes_user_rules_only() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_delete_http").await;
    put_content(&state, &who, "gone", "", "x").await;
    let none = json!({});
    let uri = "/v3/pushrules/global/content/gone";
    let default = "/v3/pushrules/global/override/.m.rule.master";

    let deleted = ok(&state, &who, Method::DELETE, uri, &none).await;
    assert_eq!(deleted, json!({}), "an empty object");
    let (gone_status, _) = get(&state, uri, Some(&who.token)).await;
    assert_eq!(gone_status, StatusCode::NOT_FOUND, "it is gone");

    let again = expect(
        &state,
        &who,
        (Method::DELETE, uri, &none),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(again["errcode"], "M_NOT_FOUND", "deleting twice");

    let refused = expect(
        &state,
        &who,
        (Method::DELETE, default, &none),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(refused["errcode"], "M_INVALID_PARAM", "a default rule");
    let kept = read(&state, &who, default).await;
    assert_eq!(kept["default"], true, "the default is still there");

    put_content(&state, &who, "gone", "", "y").await;
    let revived = read(&state, &who, uri).await;
    assert_eq!(revived["pattern"], "y", "the ID can be used again");
}

/// `enabled` works for a default rule and a user rule, and reads back.
#[tokio::test]
async fn enabled_works_for_default_and_user_rules() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_enabled").await;
    put_content(&state, &who, "mine", "", "x").await;

    for base in [
        "/v3/pushrules/global/override/.m.rule.master",
        "/v3/pushrules/global/content/mine",
    ] {
        let uri = format!("{base}/enabled");
        let was = read(&state, &who, &uri).await["enabled"]
            .as_bool()
            .expect("a boolean");
        let flip = json!({"enabled": !was});
        let changed = ok(&state, &who, Method::PUT, &uri, &flip).await;
        assert_eq!(changed, json!({}), "{uri}");
        assert_eq!(read(&state, &who, &uri).await, flip, "{uri}: flipped");
        let rule = read(&state, &who, base).await;
        assert_eq!(rule["enabled"], !was, "{base}: the rule shows it");
    }

    let absent = "/v3/pushrules/global/content/nope/enabled";
    let (absent_status, _) = get(&state, absent, Some(&who.token)).await;
    assert_eq!(
        absent_status,
        StatusCode::NOT_FOUND,
        "GET of an absent rule"
    );
    let on = json!({"enabled": true});
    let put_absent = expect(
        &state,
        &who,
        (Method::PUT, absent, &on),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(
        put_absent["errcode"], "M_NOT_FOUND",
        "PUT of an absent rule"
    );
    let empty = json!({});
    let no_field = expect(
        &state,
        &who,
        (Method::PUT, absent, &empty),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(no_field["errcode"], "M_BAD_JSON", "no `enabled`");
}

/// `actions` works for a default rule and a user rule, and bad actions are refused.
#[tokio::test]
async fn actions_work_for_default_and_user_rules() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_actions").await;
    put_content(&state, &who, "mine", "", "x").await;
    let new_actions = json!([{"set_tweak": "sound", "value": "ping"}, "notify"]);
    let change = json!({"actions": new_actions});
    let bad = json!({"actions": ["explode"]});

    for base in [
        "/v3/pushrules/global/underride/.m.rule.encrypted",
        "/v3/pushrules/global/content/mine",
    ] {
        let uri = format!("{base}/actions");
        let before = read(&state, &who, &uri).await;
        assert!(before["actions"].is_array(), "{uri}: {before}");

        let changed = ok(&state, &who, Method::PUT, &uri, &change).await;
        assert_eq!(changed, json!({}), "{uri}");
        assert_eq!(read(&state, &who, &uri).await, change, "{uri}: changed");
        let rule = read(&state, &who, base).await;
        assert_eq!(rule["actions"], new_actions, "{base}: the rule shows it");

        let refused = expect(
            &state,
            &who,
            (Method::PUT, uri.as_str(), &bad),
            StatusCode::BAD_REQUEST,
        )
        .await;
        assert_eq!(refused["errcode"], "M_INVALID_PARAM", "{uri}");
    }

    let absent = "/v3/pushrules/global/content/nope/actions";
    let missing = expect(
        &state,
        &who,
        (Method::PUT, absent, &json!({"actions": []})),
        StatusCode::NOT_FOUND,
    )
    .await;
    assert_eq!(missing["errcode"], "M_NOT_FOUND", "PUT of an absent rule");
}

/// A default rule's `enabled` and `actions` changes do not undo each other.
#[tokio::test]
async fn default_changes_combine() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_combine").await;
    let base = "/v3/pushrules/global/underride/.m.rule.encrypted";

    let off = ok(
        &state,
        &who,
        Method::PUT,
        &format!("{base}/enabled"),
        &json!({"enabled": false}),
    )
    .await;
    let silent = ok(
        &state,
        &who,
        Method::PUT,
        &format!("{base}/actions"),
        &json!({"actions": []}),
    )
    .await;
    assert_eq!((off, silent), (json!({}), json!({})), "both accepted");
    let rule = read(&state, &who, base).await;
    assert_eq!(rule["enabled"], false, "still disabled");
    assert_eq!(rule["actions"], json!([]), "and re-acted");
}

/// Every kind of change moves the push-rules stream position.
#[tokio::test]
async fn every_change_bumps_the_stream_position() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let who = signed(db.pool(), "push_stream").await;
    let pool = db.pool();
    let mut last = position(pool, who.id).await;

    let changes = [
        (
            Method::PUT,
            "/v3/pushrules/global/content/s",
            json!({"actions": ["notify"], "pattern": "s"}),
        ),
        (
            Method::PUT,
            "/v3/pushrules/global/content/s/enabled",
            json!({"enabled": false}),
        ),
        (
            Method::PUT,
            "/v3/pushrules/global/content/s/actions",
            json!({"actions": []}),
        ),
        (
            Method::PUT,
            "/v3/pushrules/global/override/.m.rule.master/enabled",
            json!({"enabled": true}),
        ),
        (
            Method::PUT,
            "/v3/pushrules/global/override/.m.rule.master/actions",
            json!({"actions": ["notify"]}),
        ),
        (Method::DELETE, "/v3/pushrules/global/content/s", json!({})),
    ];
    for (method, uri, body) in changes {
        let answer = ok(&state, &who, method.clone(), uri, &body).await;
        assert_eq!(answer, json!({}), "{method} {uri}");
        let now = position(pool, who.id).await;
        assert!(now > last, "{method} {uri} moved the position");
        last = now;
    }

    let reserved = json!({"actions": [], "pattern": "x"});
    let refused = expect(
        &state,
        &who,
        (Method::PUT, "/v3/pushrules/global/content/.x", &reserved),
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(refused["errcode"], "M_INVALID_PARAM", "reserved ID");
    assert_eq!(
        position(pool, who.id).await,
        last,
        "a refusal moves nothing"
    );
}

/// The changes need an access token.
#[tokio::test]
async fn changes_need_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    for (method, uri) in [
        (Method::PUT, "/v3/pushrules/global/content/x"),
        (Method::DELETE, "/v3/pushrules/global/content/x"),
        (Method::PUT, "/v3/pushrules/global/content/x/enabled"),
        (Method::PUT, "/v3/pushrules/global/content/x/actions"),
    ] {
        let request = Request::builder()
            .method(method.clone())
            .uri(uri)
            .header("content-type", "application/json")
            .body(Body::from("{}"))
            .unwrap();
        let response = app(state.clone()).oneshot(request).await.unwrap();
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "{method} {uri}"
        );
    }
}
