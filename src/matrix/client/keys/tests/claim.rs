//! Tests of `POST /v3/keys/claim` and [`claim_keys`].

use std::{collections::BTreeMap, future::Future, sync::Mutex};

use axum::http::StatusCode;
use ruma::{OwnedDeviceId, OwnedUserId, ServerName};
use serde_json::{Value, json};
use sqlx::PgPool;

use super::{Session, add_device, object, one_time, post_json, sign_in, upload_done};
use crate::{
    matrix::{
        e2ee::{
            claim::claim_keys,
            keys::one_time_key_counts,
            remote::{ClaimRequest, DeviceFilter, KeysByDevice, RemoteKeys, RemoteQueryAnswer},
        },
        error::MatrixError,
    },
    state::AppState,
    test_support::app_state,
};

/// Sends `POST /v3/keys/claim` as `who` for `device` of `target`, wanting `algorithm`.
async fn claim_ok(state: &AppState, who: &Session, target: &Session, algorithm: &str) -> Value {
    let body = json!({
        "one_time_keys": {target.matrix_id.clone(): {target.device.clone(): algorithm}},
        "timeout": 1000,
    });
    let (status, answer) = post_json(state, "/v3/keys/claim", Some(&who.token), &body).await;
    assert_eq!(status, StatusCode::OK, "claim answers: {answer}");
    answer
}

/// The keys claimed from `target` in `answer`.
fn claimed(answer: &Value, target: &Session) -> Value {
    answer["one_time_keys"][&target.matrix_id][&target.device].clone()
}

/// A question put to the hook: the server and the users asked about.
type Asked = (String, Vec<String>);

/// A hook that records what it is asked and answers with an error or nothing.
#[derive(Default)]
struct Recorder {
    /// Each claim: the server and the users asked about.
    claimed: Mutex<Vec<Asked>>,
    /// Whether the hook fails.
    fail: bool,
}

impl Recorder {
    /// Notes that `server` was asked about `asked`.
    fn record(&self, server: &ServerName, asked: Vec<String>) {
        self.claimed
            .lock()
            .expect("lock")
            .push((server.to_string(), asked));
    }

    /// Records the question and answers it.
    fn answer(
        &self,
        server: &ServerName,
        request: &ClaimRequest,
    ) -> Result<KeysByDevice, MatrixError> {
        self.record(server, request.keys().map(ToString::to_string).collect());
        if self.fail {
            return Err(MatrixError::unknown("remote server is down"));
        }
        let mut found = BTreeMap::new();
        for user in request.keys() {
            let device = OwnedDeviceId::from("REMOTE1");
            let key = json!({"signed_curve25519:RK": {"key": "remote"}});
            let _previous = found.insert(user.clone(), BTreeMap::from([(device, key)]));
        }
        Ok(found)
    }
}

impl RemoteKeys for Recorder {
    fn query_remote_keys(
        &self,
        _server: &ServerName,
        _users: &DeviceFilter,
    ) -> impl Future<Output = Result<RemoteQueryAnswer, MatrixError>> + Send {
        std::future::ready(Ok(RemoteQueryAnswer::default()))
    }

    fn claim_remote_keys(
        &self,
        server: &ServerName,
        request: &ClaimRequest,
    ) -> impl Future<Output = Result<KeysByDevice, MatrixError>> + Send {
        std::future::ready(self.answer(server, request))
    }
}

/// How many fallback keys of `who` are marked used.
async fn used_fallbacks(pool: &PgPool, who: &Session) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM matrix_fallback_keys WHERE user_id = $1 AND used")
        .bind(who.user)
        .fetch_one(pool)
        .await
        .expect("count used fallbacks")
}

/// A claim hands out one key of the pool and removes it.
#[tokio::test]
async fn a_claim_takes_one_key() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "c_alice").await;
    let bob = sign_in(db.pool(), &state, "c_bob").await;
    let keys = object(vec![one_time("AAAAAA", "k1"), one_time("AAAAAB", "k2")]);
    upload_done(&state, &alice, &json!({"one_time_keys": keys})).await;

    let first = claim_ok(&state, &bob, &alice, "signed_curve25519").await;
    let second = claim_ok(&state, &bob, &alice, "signed_curve25519").await;
    let third = claim_ok(&state, &bob, &alice, "signed_curve25519").await;

    assert_eq!(first["failures"], json!({}));
    assert_eq!(
        claimed(&first, &alice),
        json!({"signed_curve25519:AAAAAA": {"key": "k1", "signatures": {}}})
    );
    assert_eq!(
        claimed(&second, &alice),
        json!({"signed_curve25519:AAAAAB": {"key": "k2", "signatures": {}}})
    );
    assert_eq!(third["one_time_keys"], json!({}), "the pool is empty");
    let counts = one_time_key_counts(db.pool(), alice.user, &alice.device).await;
    assert!(counts.expect("counts").is_empty(), "both were removed");
}

/// Keys are claimed in the order they were uploaded, not in key id order.
#[tokio::test]
async fn keys_are_claimed_oldest_upload_first() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "c_order").await;
    let bob = sign_in(db.pool(), &state, "c_order_bob").await;
    let late_id = object(vec![one_time("1", "uploaded-first")]);
    upload_done(&state, &alice, &json!({"one_time_keys": late_id})).await;
    let early_id = object(vec![one_time("0", "uploaded-second")]);
    upload_done(&state, &alice, &json!({"one_time_keys": early_id})).await;

    let first = claim_ok(&state, &bob, &alice, "signed_curve25519").await;
    let second = claim_ok(&state, &bob, &alice, "signed_curve25519").await;

    assert_eq!(
        claimed(&first, &alice),
        json!({"signed_curve25519:1": {"key": "uploaded-first", "signatures": {}}})
    );
    assert_eq!(
        claimed(&second, &alice),
        json!({"signed_curve25519:0": {"key": "uploaded-second", "signatures": {}}})
    );
}

/// Two concurrent claims of a single key: exactly one of them gets it.
#[tokio::test]
async fn a_key_is_claimed_exactly_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "c_race").await;
    let upload = json!({"one_time_keys": object(vec![one_time("AAAAAA", "only")])});
    upload_done(&state, &alice, &upload).await;
    let wanted: ClaimRequest = BTreeMap::from([(
        OwnedUserId::try_from(alice.matrix_id.as_str()).expect("id"),
        BTreeMap::from([(
            OwnedDeviceId::from("DEVICE1"),
            "signed_curve25519".to_owned(),
        )]),
    )]);
    let server = &state.config.matrix.server_name;
    let hook = Recorder::default();

    let (one, two) = tokio::join!(
        claim_keys(db.pool(), server, &hook, &wanted),
        claim_keys(db.pool(), server, &hook, &wanted),
    );

    let winners = [one.expect("claim"), two.expect("claim")]
        .iter()
        .filter(|answer| !answer.one_time_keys.is_empty())
        .count();
    assert_eq!(winners, 1, "the key went to exactly one claim");
    let counts = one_time_key_counts(db.pool(), alice.user, &alice.device).await;
    assert!(counts.expect("counts").is_empty(), "and is gone");
}

/// With the pool empty the fallback key is returned and marked used.
#[tokio::test]
async fn the_fallback_key_is_used_when_the_pool_is_empty() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "c_fallback").await;
    let bob = sign_in(db.pool(), &state, "c_fb_bob").await;
    let fallback = json!({"key": "fb", "fallback": true});
    let body = json!({
        "one_time_keys": object(vec![one_time("AAAAAA", "k1")]),
        "fallback_keys": {"signed_curve25519:FB1": fallback},
    });
    upload_done(&state, &alice, &body).await;

    let pooled = claim_ok(&state, &bob, &alice, "signed_curve25519").await;
    assert_eq!(used_fallbacks(db.pool(), &alice).await, 0, "pool first");
    let fell_back = claim_ok(&state, &bob, &alice, "signed_curve25519").await;
    let again = claim_ok(&state, &bob, &alice, "signed_curve25519").await;
    let other_algorithm = claim_ok(&state, &bob, &alice, "curve25519").await;

    assert!(claimed(&pooled, &alice)["signed_curve25519:AAAAAA"].is_object());
    assert_eq!(
        claimed(&fell_back, &alice),
        json!({"signed_curve25519:FB1": fallback})
    );
    assert_eq!(used_fallbacks(db.pool(), &alice).await, 1, "marked used");
    assert_eq!(claimed(&again, &alice), claimed(&fell_back, &alice));
    assert_eq!(other_algorithm["one_time_keys"], json!({}), "no such keys");
}

/// Each device is claimed from separately, and unknown users and devices are skipped.
#[tokio::test]
async fn several_devices_are_claimed_at_once() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "c_multi").await;
    let second = add_device(db.pool(), alice.user, &alice.matrix_id, "DEVICE2").await;
    for who in [&alice, &second] {
        let keys = object(vec![one_time("AAAAAA", &who.device)]);
        upload_done(&state, who, &json!({"one_time_keys": keys})).await;
    }
    let unknown = format!("@c_nobody:{}", state.config.matrix.server_name);
    let body = json!({"one_time_keys": {
        alice.matrix_id.clone(): {
            "DEVICE1": "signed_curve25519",
            "DEVICE2": "signed_curve25519",
            "DEVICE9": "signed_curve25519",
        },
        unknown: {"DEVICE1": "signed_curve25519"},
    }});

    let (status, answer) = post_json(&state, "/v3/keys/claim", Some(&alice.token), &body).await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    let devices = &answer["one_time_keys"][&alice.matrix_id];
    assert_eq!(
        devices["DEVICE1"]["signed_curve25519:AAAAAA"]["key"],
        "DEVICE1"
    );
    assert_eq!(
        devices["DEVICE2"]["signed_curve25519:AAAAAA"]["key"],
        "DEVICE2"
    );
    assert!(devices.get("DEVICE9").is_none(), "no such device");
    assert_eq!(
        answer["one_time_keys"]
            .as_object()
            .map(serde_json::Map::len),
        Some(1)
    );
}

/// Remote users go to the hook, one call per server, and local users do not.
#[tokio::test]
async fn remote_users_go_to_the_hook() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "c_remote").await;
    let hook = Recorder::default();
    let device = || BTreeMap::from([(OwnedDeviceId::from("D"), "signed_curve25519".to_owned())]);
    let wanted: ClaimRequest = BTreeMap::from([
        (
            OwnedUserId::try_from(alice.matrix_id.as_str()).expect("id"),
            device(),
        ),
        (
            OwnedUserId::try_from("@bob:remote.example").expect("id"),
            device(),
        ),
        (
            OwnedUserId::try_from("@carol:remote.example").expect("id"),
            device(),
        ),
        (
            OwnedUserId::try_from("@dave:other.example").expect("id"),
            device(),
        ),
    ]);

    let answer = claim_keys(db.pool(), &state.config.matrix.server_name, &hook, &wanted)
        .await
        .expect("claim");

    let asked = hook.claimed.lock().expect("lock").clone();
    assert_eq!(
        asked,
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
    assert_eq!(answer.one_time_keys.len(), 3, "the remote users only");
}

/// A failing hook puts its server under `failures`.
#[tokio::test]
async fn a_failing_hook_is_reported() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let hook = Recorder {
        fail: true,
        ..Recorder::default()
    };
    let wanted: ClaimRequest = BTreeMap::from([(
        OwnedUserId::try_from("@bob:remote.example").expect("id"),
        BTreeMap::from([(OwnedDeviceId::from("D"), "signed_curve25519".to_owned())]),
    )]);

    let answer = claim_keys(db.pool(), &state.config.matrix.server_name, &hook, &wanted)
        .await
        .expect("a failing hook is not an error");

    assert_eq!(
        serde_json::to_value(&answer.failures).expect("json"),
        json!({"remote.example": {"errcode": "M_UNKNOWN", "error": "remote server is down"}})
    );
    assert!(answer.one_time_keys.is_empty());
}

/// Over HTTP a remote user finds nothing, with no failure.
#[tokio::test]
async fn remote_users_over_http_find_nothing() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());
    let alice = sign_in(db.pool(), &state, "c_http_remote").await;
    let body = json!({"one_time_keys": {"@bob:remote.example": {"D": "signed_curve25519"}}});

    let (status, answer) = post_json(&state, "/v3/keys/claim", Some(&alice.token), &body).await;

    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(answer, json!({"failures": {}, "one_time_keys": {}}));
}

/// A claim needs an access token.
#[tokio::test]
async fn a_claim_needs_a_token() {
    let db = crate::test_db::test_db().await.expect("test database slot");
    let state = app_state(db.pool());

    let (status, answer) = post_json(
        &state,
        "/v3/keys/claim",
        None,
        &json!({"one_time_keys": {}}),
    )
    .await;

    assert_eq!(status, StatusCode::UNAUTHORIZED, "{answer}");
    assert_eq!(answer["errcode"], "M_MISSING_TOKEN");
}
