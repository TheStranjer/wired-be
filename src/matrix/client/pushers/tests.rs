//! Tests of the pusher endpoints, through the real router.

use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header::AUTHORIZATION},
};
use http_body_util::BodyExt as _;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt as _;
use uuid::Uuid;

use super::router;
use crate::{
    models::{
        matrix_account, matrix_device,
        matrix_pusher::{self, NewPusher},
        oauth_app::{NewOauthApp, create as create_app},
        oauth_token::{NewToken, create_token},
    },
    state::AppState,
    test_fixtures::local_user,
    test_support::app_state,
};

/// A gateway URL every `http` pusher in these tests may use.
const GATEWAY: &str = "https://push.example/_matrix/push/v1/notify";

/// A Matrix account with a device and the token bound to it.
struct Signed {
    /// The account's id.
    user_id: Uuid,
    /// The access token string.
    token: String,
}

/// A user named `nickname` with a Matrix account, device `DEVICE1` and its token.
async fn signed(pool: &PgPool, nickname: &str) -> Signed {
    let user = local_user(pool, nickname).await;
    let app = create_app(
        pool,
        &NewOauthApp {
            client_name: "matrix-client".to_owned(),
            redirect_uris: "https://client.example/callback".to_owned(),
            scopes: "read".to_owned(),
            website: None,
            user_id: None,
        },
    )
    .await
    .expect("app");
    let token = create_token(
        pool,
        &NewToken {
            user_id: Some(user.id),
            app_id: app.id,
            scopes: "read".to_owned(),
            ttl: None,
        },
    )
    .await
    .expect("token");
    let wrote = matrix_account::insert_new(pool, user.id, nickname)
        .await
        .expect("account");
    assert!(wrote, "the Matrix account was written");
    let _device = matrix_device::upsert(pool, user.id, "DEVICE1", None)
        .await
        .expect("device");
    let bound = matrix_device::bind_token(pool, user.id, "DEVICE1", token.id)
        .await
        .expect("bind");
    assert!(bound, "the token was bound");
    Signed {
        user_id: user.id,
        token: token.token,
    }
}

/// Sends `method` `uri` with `token` and an optional JSON body to the pusher routes.
async fn call(
    state: &AppState,
    method: Method,
    uri: &str,
    token: Option<&str>,
    body: Option<&Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = token {
        builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
    }
    let payload = body.map_or_else(Body::empty, |value| Body::from(value.to_string()));
    let response = router()
        .with_state(state.clone())
        .oneshot(builder.body(payload).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// `POST /v3/pushers/set` of `body` as `who`.
async fn set(state: &AppState, who: &Signed, body: &Value) -> (StatusCode, Value) {
    call(
        state,
        Method::POST,
        "/v3/pushers/set",
        Some(&who.token),
        Some(body),
    )
    .await
}

/// The `pushers` array `GET /v3/pushers` gives `who`.
async fn pushers_of(state: &AppState, who: &Signed) -> Vec<Value> {
    let (status, body) = call(state, Method::GET, "/v3/pushers", Some(&who.token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    body["pushers"].as_array().expect("pushers array").clone()
}

/// A complete `http` pusher body with `pushkey` under the app `app.test`.
fn http_body(pushkey: &str) -> Value {
    json!({
        "kind": "http",
        "app_id": "app.test",
        "pushkey": pushkey,
        "app_display_name": "Test App",
        "device_display_name": "Alice's Phone",
        "profile_tag": "xyz",
        "lang": "en-US",
        "data": { "url": GATEWAY, "format": "event_id_only" },
    })
}

/// Asserts a rejection's status and `errcode`.
fn assert_rejected(result: &(StatusCode, Value), status: StatusCode, errcode: &str) {
    assert_eq!(result.0, status, "status of {}", result.1);
    assert_eq!(result.1["errcode"], errcode, "errcode of {}", result.1);
}

/// A pusher that was set is listed in the spec's format.
#[tokio::test]
async fn a_set_pusher_is_listed_in_spec_format() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_list").await;

    assert!(pushers_of(&state, &alice).await.is_empty(), "none at first");
    let (status, body) = set(&state, &alice, &http_body("key1")).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({}), "an empty object");
    assert_eq!(
        pushers_of(&state, &alice).await,
        vec![http_body("key1")],
        "the stored pusher, as it was sent"
    );
}

/// Setting the same `(app_id, pushkey)` again updates the pusher in place.
#[tokio::test]
async fn setting_a_pusher_again_updates_it() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_update").await;

    let _first = set(&state, &alice, &http_body("key1")).await;
    let mut changed = http_body("key1");
    changed["device_display_name"] = json!("Alice's Tablet");
    changed["profile_tag"] = Value::Null;
    let (status, body) = set(&state, &alice, &changed).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let listed = pushers_of(&state, &alice).await;
    assert_eq!(listed.len(), 1, "still one pusher");
    let pusher = listed.first().expect("a pusher");
    assert_eq!(pusher["device_display_name"], "Alice's Tablet", "renamed");
    assert!(pusher.get("profile_tag").is_none(), "tag cleared");
}

/// A pusher records the device that registered it.
#[tokio::test]
async fn a_pusher_records_the_registering_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_device").await;

    let _set = set(&state, &alice, &http_body("key1")).await;
    let stored = matrix_pusher::list_for_user(db.pool(), alice.user_id)
        .await
        .expect("list");

    assert_eq!(stored.len(), 1, "one pusher");
    assert_eq!(
        stored.first().map(|pusher| pusher.device_id.as_str()),
        Some("DEVICE1"),
        "registering device"
    );
}

/// `kind: null` deletes the pusher, and deleting an absent one is fine.
#[tokio::test]
async fn kind_null_deletes_the_pusher() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_delete").await;
    let _kept = set(&state, &alice, &http_body("keep")).await;
    let _doomed = set(&state, &alice, &http_body("doomed")).await;

    let removal = json!({ "kind": null, "app_id": "app.test", "pushkey": "doomed" });
    let (status, body) = set(&state, &alice, &removal).await;
    let (again, _body) = set(&state, &alice, &removal).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(again, StatusCode::OK, "deleting twice is fine");
    let listed = pushers_of(&state, &alice).await;
    assert_eq!(listed, vec![http_body("keep")], "only the other remains");
}

/// A `kind: null` of one account never touches another account's pusher.
#[tokio::test]
async fn deleting_leaves_other_accounts_alone() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_del_a").await;
    let bob = signed(db.pool(), "pusher_del_b").await;
    let _alice = set(&state, &alice, &http_body("shared")).await;
    let mut appended = http_body("shared");
    appended["append"] = json!(true);
    let _bob = set(&state, &bob, &appended).await;

    let removal = json!({ "kind": null, "app_id": "app.test", "pushkey": "shared" });
    let _removed = set(&state, &alice, &removal).await;

    assert!(pushers_of(&state, &alice).await.is_empty(), "alice's gone");
    assert_eq!(pushers_of(&state, &bob).await.len(), 1, "bob's stays");
}

/// Without `append`, other accounts' pushers with the same key are removed.
#[tokio::test]
async fn append_false_removes_other_accounts_pushers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_app_a").await;
    let bob = signed(db.pool(), "pusher_app_b").await;
    let _other = set(&state, &bob, &http_body("unrelated")).await;
    let _alice = set(&state, &alice, &http_body("shared")).await;

    let (status, body) = set(&state, &bob, &http_body("shared")).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        pushers_of(&state, &alice).await.is_empty(),
        "alice's removed"
    );
    assert_eq!(pushers_of(&state, &bob).await.len(), 2, "bob has both keys");
}

/// With `append: true`, both accounts keep their pusher.
#[tokio::test]
async fn append_true_keeps_other_accounts_pushers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_keep_a").await;
    let bob = signed(db.pool(), "pusher_keep_b").await;
    let _alice = set(&state, &alice, &http_body("shared")).await;

    let mut appended = http_body("shared");
    appended["append"] = json!(true);
    let (status, body) = set(&state, &bob, &appended).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        pushers_of(&state, &alice).await.len(),
        1,
        "alice keeps hers"
    );
    assert_eq!(pushers_of(&state, &bob).await.len(), 1, "bob has his");
}

/// An explicit `append: false` behaves like the default.
#[tokio::test]
async fn explicit_append_false_removes_other_accounts_pushers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_exp_a").await;
    let bob = signed(db.pool(), "pusher_exp_b").await;
    let _alice = set(&state, &alice, &http_body("shared")).await;

    let mut explicit = http_body("shared");
    explicit["append"] = json!(false);
    let _bob = set(&state, &bob, &explicit).await;

    assert!(
        pushers_of(&state, &alice).await.is_empty(),
        "alice's removed"
    );
}

/// Only `https` gateway URLs ending in `/_matrix/push/v1/notify` are accepted.
#[tokio::test]
async fn gateway_urls_are_validated() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_url").await;
    let bad_data = [
        json!({ "url": "http://push.example/_matrix/push/v1/notify" }),
        json!({ "url": "https://push.example/other/path" }),
        json!({ "url": "https://push.example/" }),
        json!({ "url": "not a url" }),
        json!({ "url": 7 }),
        json!({ "format": "event_id_only" }),
    ];

    for data in bad_data {
        let mut body = http_body("key1");
        body["data"] = data;
        let result = set(&state, &alice, &body).await;
        assert_rejected(&result, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    }

    assert!(
        pushers_of(&state, &alice).await.is_empty(),
        "nothing stored"
    );
    let mut nested = http_body("key2");
    nested["data"] = json!({ "url": "https://push.example/prefix/_matrix/push/v1/notify" });
    let (status, body) = set(&state, &alice, &nested).await;
    assert_eq!(status, StatusCode::OK, "a prefixed path is fine: {body}");
}

/// Kinds other than `http` and `email`, and malformed fields, are rejected.
#[tokio::test]
async fn malformed_pushers_are_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_bad").await;

    let mut unknown_kind = http_body("key1");
    unknown_kind["kind"] = json!("apns");
    let mut long_app_id = http_body("key1");
    long_app_id["app_id"] = json!("a".repeat(65));
    let long_pushkey = http_body(&"k".repeat(513));
    let empty_pushkey = http_body("");
    let mut array_data = http_body("key1");
    array_data["data"] = json!([]);

    for body in [
        unknown_kind,
        long_app_id,
        long_pushkey,
        empty_pushkey,
        array_data,
    ] {
        let result = set(&state, &alice, &body).await;
        assert_rejected(&result, StatusCode::BAD_REQUEST, "M_INVALID_PARAM");
    }
    for field in ["app_display_name", "device_display_name", "lang", "data"] {
        let mut body = http_body("key1");
        body[field] = Value::Null;
        let result = set(&state, &alice, &body).await;
        assert_rejected(&result, StatusCode::BAD_REQUEST, "M_MISSING_PARAM");
    }
    let no_kind = json!({ "app_id": "app.test", "pushkey": "key1" });
    let result = set(&state, &alice, &no_kind).await;
    assert_rejected(&result, StatusCode::BAD_REQUEST, "M_BAD_JSON");
    assert!(
        pushers_of(&state, &alice).await.is_empty(),
        "nothing stored"
    );
}

/// An `email` pusher needs no URL and is stored.
#[tokio::test]
async fn an_email_pusher_is_stored() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_email").await;
    let body = json!({
        "kind": "email",
        "app_id": "m.email",
        "pushkey": "alice@example.com",
        "app_display_name": "Email Notifications",
        "device_display_name": "alice@example.com",
        "lang": "en",
        "data": {},
    });

    let (status, reply) = set(&state, &alice, &body).await;

    assert_eq!(status, StatusCode::OK, "{reply}");
    assert_eq!(pushers_of(&state, &alice).await, vec![body], "stored");
}

/// Deleting a device deletes the pushers it registered, and only those.
#[tokio::test]
async fn deleting_a_device_deletes_its_pushers() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_cascade").await;
    let _first = set(&state, &alice, &http_body("on-device-1")).await;
    let _device = matrix_device::upsert(db.pool(), alice.user_id, "DEVICE2", None)
        .await
        .expect("second device");
    let data = json!({ "url": GATEWAY });
    matrix_pusher::set(
        db.pool(),
        alice.user_id,
        &NewPusher {
            app_id: "app.test",
            pushkey: "on-device-2",
            kind: "http",
            app_display_name: "Test App",
            device_display_name: "Tablet",
            profile_tag: None,
            lang: "en",
            data: &data,
            device_id: "DEVICE2",
        },
        false,
    )
    .await
    .expect("pusher of device 2");
    assert_eq!(pushers_of(&state, &alice).await.len(), 2, "both stored");

    let outcome = matrix_device::delete(db.pool(), alice.user_id, "DEVICE1")
        .await
        .expect("delete device");

    assert!(
        matches!(outcome, matrix_device::DeleteOutcome::Deleted { .. }),
        "the device existed"
    );
    let stored = matrix_pusher::list_for_user(db.pool(), alice.user_id)
        .await
        .expect("list");
    let keys: Vec<&str> = stored
        .iter()
        .map(|pusher| pusher.pushkey.as_str())
        .collect();
    assert_eq!(keys, vec!["on-device-2"], "only device 2's pusher remains");
}

/// The model's `delete` reports whether it removed a pusher.
#[tokio::test]
async fn model_delete_reports_whether_it_removed_one() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_model_del").await;
    let _set = set(&state, &alice, &http_body("key1")).await;

    let first = matrix_pusher::delete(db.pool(), alice.user_id, "app.test", "key1")
        .await
        .expect("first delete");
    let second = matrix_pusher::delete(db.pool(), alice.user_id, "app.test", "key1")
        .await
        .expect("second delete");

    assert!(first, "the pusher was removed");
    assert!(!second, "nothing left to remove");
}

/// Both endpoints refuse a request without a token.
#[tokio::test]
async fn both_endpoints_require_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let listing = call(&state, Method::GET, "/v3/pushers", None, None).await;
    let setting = call(
        &state,
        Method::POST,
        "/v3/pushers/set",
        None,
        Some(&http_body("key1")),
    )
    .await;

    assert_rejected(&listing, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
    assert_rejected(&setting, StatusCode::UNAUTHORIZED, "M_MISSING_TOKEN");
}

/// A body that is not JSON is `M_NOT_JSON`.
#[tokio::test]
async fn a_non_json_body_is_rejected() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = signed(db.pool(), "pusher_notjson").await;

    let request = Request::builder()
        .method(Method::POST)
        .uri("/v3/pushers/set")
        .header(AUTHORIZATION, format!("Bearer {}", alice.token))
        .body(Body::from("nope"))
        .unwrap();
    let response = router().with_state(state).oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body: Value = serde_json::from_slice(&bytes).unwrap();

    assert_eq!(status, StatusCode::BAD_REQUEST, "status");
    assert_eq!(body["errcode"], "M_NOT_JSON", "errcode");
}
