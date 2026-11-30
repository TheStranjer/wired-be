//! Tests of `POST /v3/keys/query` and [`query_keys`].

use std::{collections::BTreeMap, future::Future, sync::Mutex};

use axum::http::StatusCode;
use ruma::{OwnedDeviceId, OwnedUserId, ServerName};
use serde_json::{Value, json};

use super::{Session, add_device, device_keys, post_json, sign_in, upload_done};
use crate::{
    matrix::{
        e2ee::{
            query::query_keys,
            remote::{
                ClaimRequest, DeviceFilter, KeysByDevice, NoRemoteKeys, RemoteKeys,
                RemoteQueryAnswer,
            },
        },
        error::MatrixError,
    },
    models::matrix_device,
    test_support::app_state,
};

/// Sends `POST /v3/keys/query` as `who` and returns the answer to a 200.
async fn query_ok(state: &crate::state::AppState, who: &Session, body: &Value) -> Value {
    let (status, answer) = post_json(state, "/v3/keys/query", Some(&who.token), body).await;
    assert_eq!(status, StatusCode::OK, "query answers: {answer}");
    answer
}

/// A question put to the hook: the server and the users asked about.
type Asked = (String, Vec<String>);

/// A hook that records what it is asked and answers with canned keys or an error.
#[derive(Default)]
struct Recorder {
    /// Each query: the server and the users asked about.
    queried: Mutex<Vec<Asked>>,
    /// Whether the hook fails.
    fail: bool,
}

impl Recorder {
    /// Notes that `server` was asked about `asked`.
    fn record(&self, server: &ServerName, asked: Vec<String>) {
        self.queried
            .lock()
            .expect("lock")
            .push((server.to_string(), asked));
    }

    /// Records the question and answers it.
    fn answer(
        &self,
        server: &ServerName,
        users: &DeviceFilter,
    ) -> Result<KeysByDevice, MatrixError> {
        self.record(server, users.keys().map(ToString::to_string).collect());
        if self.fail {
            return Err(MatrixError::unknown("remote server is down"));
        }
        let mut found = BTreeMap::new();
        for user in users.keys() {
            let device = OwnedDeviceId::from("REMOTE1");
            let keys = json!({"user_id": user, "device_id": "REMOTE1"});
            let _previous = found.insert(user.clone(), BTreeMap::from([(device, keys)]));
        }
        Ok(found)
    }
}

impl RemoteKeys for Recorder {
    fn query_remote_keys(
        &self,
        server: &ServerName,
        users: &DeviceFilter,
    ) -> impl Future<Output = Result<RemoteQueryAnswer, MatrixError>> + Send {
        std::future::ready(self.answer(server, users).map(RemoteQueryAnswer::from))
    }

    fn claim_remote_keys(
        &self,
        _server: &ServerName,
        _request: &ClaimRequest,
    ) -> impl Future<Output = Result<KeysByDevice, MatrixError>> + Send {
        std::future::ready(Ok(BTreeMap::new()))
    }
}

/// The local user `who` as a [`DeviceFilter`] key.
fn user_id(who: &Session) -> OwnedUserId {
    OwnedUserId::try_from(who.matrix_id.as_str()).expect("user id")
}

/// An empty device list returns every device that has keys.
#[tokio::test]
async fn querying_all_devices() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "q_alice").await;
    let second = add_device(db.pool(), alice.user, &alice.matrix_id, "DEVICE2").await;
    let _keyless = add_device(db.pool(), alice.user, &alice.matrix_id, "DEVICE3").await;
    let bob = sign_in(db.pool(), &state, "q_bob").await;
    let first_keys = device_keys(&alice, "curve-1");
    let second_keys = device_keys(&second, "curve-2");
    upload_done(&state, &alice, &json!({"device_keys": first_keys})).await;
    upload_done(&state, &second, &json!({"device_keys": second_keys})).await;

    let answer = query_ok(
        &state,
        &bob,
        &json!({"device_keys": {alice.matrix_id.clone(): []}, "timeout": 10000}),
    )
    .await;

    assert_eq!(
        answer["device_keys"],
        json!({alice.matrix_id.clone(): {"DEVICE1": first_keys, "DEVICE2": second_keys}}),
        "only devices with keys"
    );
    assert_eq!(answer["failures"], json!({}));
    for map in ["master_keys", "self_signing_keys", "user_signing_keys"] {
        assert_eq!(answer[map], json!({}), "{map} is empty without uploads");
    }
}

/// A device list returns just those devices.
#[tokio::test]
async fn querying_one_device() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "q_one").await;
    let second = add_device(db.pool(), alice.user, &alice.matrix_id, "DEVICE2").await;
    let first_keys = device_keys(&alice, "curve-1");
    upload_done(&state, &alice, &json!({"device_keys": first_keys})).await;
    upload_done(
        &state,
        &second,
        &json!({"device_keys": device_keys(&second, "curve-2")}),
    )
    .await;

    let answer = query_ok(
        &state,
        &alice,
        &json!({"device_keys": {alice.matrix_id.clone(): ["DEVICE1", "NOSUCH"]}}),
    )
    .await;

    assert_eq!(
        answer["device_keys"],
        json!({alice.matrix_id.clone(): {"DEVICE1": first_keys}})
    );
}

/// An unknown local user, and one with no keys, appear with no devices.
#[tokio::test]
async fn querying_an_unknown_user() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "q_known").await;
    let unknown = format!("@q_nobody:{}", state.config.matrix.server_name);

    let answer = query_ok(
        &state,
        &alice,
        &json!({"device_keys": {unknown.clone(): [], alice.matrix_id.clone(): []}}),
    )
    .await;

    assert_eq!(
        answer["device_keys"],
        json!({unknown: {}, alice.matrix_id.clone(): {}})
    );
    assert_eq!(answer["failures"], json!({}));
}

/// A device's display name is added as `unsigned.device_display_name`.
#[tokio::test]
async fn display_names_are_added() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "q_names").await;
    let second = add_device(db.pool(), alice.user, &alice.matrix_id, "DEVICE2").await;
    upload_done(
        &state,
        &alice,
        &json!({"device_keys": device_keys(&alice, "curve-1")}),
    )
    .await;
    upload_done(
        &state,
        &second,
        &json!({"device_keys": device_keys(&second, "curve-2")}),
    )
    .await;
    let renamed = matrix_device::upsert(db.pool(), alice.user, "DEVICE1", Some("Alice's phone"))
        .await
        .expect("rename");
    assert_eq!(renamed.display_name.as_deref(), Some("Alice's phone"));

    let answer = query_ok(
        &state,
        &alice,
        &json!({"device_keys": {alice.matrix_id.clone(): []}}),
    )
    .await;

    let devices = &answer["device_keys"][&alice.matrix_id];
    assert_eq!(
        devices["DEVICE1"]["unsigned"],
        json!({"device_display_name": "Alice's phone"})
    );
    assert!(
        devices["DEVICE2"].get("unsigned").is_none(),
        "no name, no unsigned"
    );
    assert_eq!(
        devices["DEVICE1"]["keys"],
        device_keys(&alice, "curve-1")["keys"]
    );
}

/// A query needs an access token.
#[tokio::test]
async fn a_query_needs_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let (status, answer) =
        post_json(&state, "/v3/keys/query", None, &json!({"device_keys": {}})).await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");
    assert_eq!(answer["errcode"], "M_MISSING_TOKEN");
}

/// A body without `device_keys` is `M_BAD_JSON`.
#[tokio::test]
async fn a_query_without_device_keys_is_refused() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "q_bad").await;

    let (status, answer) =
        post_json(&state, "/v3/keys/query", Some(&alice.token), &json!({})).await;

    assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
    assert_eq!(answer["errcode"], "M_BAD_JSON");
}

/// Remote users go to the hook, one call per server, and local users do not.
#[tokio::test]
async fn remote_users_go_to_the_hook() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "q_remote").await;
    let hook = Recorder::default();
    let wanted: DeviceFilter = BTreeMap::from([
        (user_id(&alice), vec![]),
        (
            OwnedUserId::try_from("@bob:remote.example").expect("id"),
            vec![],
        ),
        (
            OwnedUserId::try_from("@carol:remote.example").expect("id"),
            vec![],
        ),
        (
            OwnedUserId::try_from("@dave:other.example").expect("id"),
            vec![],
        ),
    ]);

    let answer = query_keys(
        db.pool(),
        &state.config.matrix.server_name,
        &alice.matrix_id,
        &hook,
        &wanted,
    )
    .await
    .expect("query");

    let queried = hook.queried.lock().expect("lock").clone();
    assert_eq!(
        queried,
        [
            (
                "other.example".to_owned(),
                vec!["@dave:other.example".to_owned()]
            ),
            (
                "remote.example".to_owned(),
                vec![
                    "@bob:remote.example".to_owned(),
                    "@carol:remote.example".to_owned()
                ]
            ),
        ]
    );
    assert!(answer.failures.is_empty(), "no failures");
    assert_eq!(
        answer.device_keys.len(),
        4,
        "the local user and three remote"
    );
    let carol = OwnedUserId::try_from("@carol:remote.example").expect("id");
    assert_eq!(
        answer.device_keys[&carol][&OwnedDeviceId::from("REMOTE1")]["device_id"],
        "REMOTE1"
    );
}

/// A failing hook puts its server under `failures` and nothing else.
#[tokio::test]
async fn a_failing_hook_is_reported() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "q_fail").await;
    let hook = Recorder {
        fail: true,
        ..Recorder::default()
    };
    let wanted: DeviceFilter = BTreeMap::from([
        (user_id(&alice), vec![]),
        (
            OwnedUserId::try_from("@bob:remote.example").expect("id"),
            vec![],
        ),
    ]);

    let answer = query_keys(
        db.pool(),
        &state.config.matrix.server_name,
        &alice.matrix_id,
        &hook,
        &wanted,
    )
    .await
    .expect("a failing hook is not an error");

    assert_eq!(
        serde_json::to_value(&answer.failures).expect("json"),
        json!({"remote.example": {"errcode": "M_UNKNOWN", "error": "remote server is down"}})
    );
    assert_eq!(answer.device_keys.len(), 1, "only the local user");
}

/// Over HTTP, remote users get the no-op hook: no keys and no failures.
#[tokio::test]
async fn remote_users_over_http_find_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "q_http_remote").await;

    let answer = query_ok(
        &state,
        &alice,
        &json!({"device_keys": {"@bob:remote.example": []}}),
    )
    .await;

    assert_eq!(answer["device_keys"], json!({}));
    assert_eq!(answer["failures"], json!({}));
    let hook = NoRemoteKeys;
    let direct = query_keys(
        db.pool(),
        "unused.example",
        &alice.matrix_id,
        &hook,
        &BTreeMap::new(),
    )
    .await;
    assert!(direct.expect("query").device_keys.is_empty());
}
